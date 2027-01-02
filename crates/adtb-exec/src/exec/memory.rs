use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Waker;

use super::allotment::Decoding;
use super::ledger::{Admission, Caller, Fits, Ledger, Unfit};
use super::sched::{Entry, Priority};
use super::{Error, Exceeded};
use crate::ranks;
use crate::runtime::Instant;

/// The query memory of a process: what the grants of running queries may hold together, and
/// the queue of calls waiting for a grant that does not fit.
#[derive(Debug)]
pub struct Budget {
    limit: usize,
    queue: Mutex<Queue>,
    /// What the messages now decoded take.
    decoding: Mutex<Decoding>,
}

/// Highest class first, then highest rank, then the oldest transaction, then the earliest
/// queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Order {
    class: Reverse<Priority>,
    rank: Reverse<u8>,
    start: Instant,
    id: u64,
}

/// What the running calls of a bundle hold.
#[derive(Clone, Copy, Debug, Default)]
struct BundleHeld {
    bytes: usize,
    workers: usize,
}

#[derive(Debug)]
struct Queue {
    granted: usize,
    next: u64,
    waiting: BTreeMap<Order, Waiting>,
    /// What the waiting calls count for.
    held: Ledger,
    /// The grants admitted to calls that left the queue and have not taken them.
    admitted: BTreeMap<u64, Arc<Grant>>,
    /// What the running calls of each bundle with a quota hold.
    bundles: BTreeMap<u32, BundleHeld>,
    /// The key of each bundle named in a quota.
    keys: BTreeMap<String, u32>,
}

#[derive(Debug)]
struct Waiting {
    caller: Caller,
    grant: usize,
    bytes: usize,
    quota: Option<Quota>,
    waker: Option<Waker>,
}

/// What the running calls of one bundle may hold together: at most `bytes` of grants, and at
/// most `workers` worker threads, each running call occupying at least one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quota {
    bundle: u32,
    bytes: Option<usize>,
    workers: Option<usize>,
}

impl Quota {
    /// Returns the quota of bundle `bundle`, a key no other bundle shares, of `bytes` of grants
    /// and `workers` workers, each unbounded when `None`.
    pub fn new(bundle: u32, bytes: Option<usize>, workers: Option<usize>) -> Quota {
        Quota {
            bundle,
            bytes,
            workers: workers.map(|w| w.max(1)),
        }
    }
}

/// Why [`Budget::request`] refused a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Declined {
    /// The queue would pass its bounds, or the caller its share of them. The same call may be
    /// granted later.
    Overloaded,
    /// The call holds more than `most` bytes, the most any waiting call may, or asks a grant of
    /// more than `most`, the budget.
    TooLarge { most: usize },
}

/// Whether a call asks for its first grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
    First,
    /// It ran, and gave its grant back before a wait.
    Again,
}

/// How a request for a grant ended.
#[derive(Debug)]
pub enum Requested {
    Granted(Arc<Grant>),
    /// The call waits in the budget's queue until the ticket yields its grant.
    Queued(Ticket),
}

/// A call's place in a budget's queue, given up when dropped.
#[derive(Debug)]
pub struct Ticket {
    budget: Arc<Budget>,
    order: Order,
}

impl Budget {
    /// Returns a budget of `limit` bytes whose queue is bounded as [`Admission::default`] is.
    pub fn new(limit: usize) -> Arc<Budget> {
        Budget::bounded(limit, Admission::default())
    }

    /// Returns a budget of `limit` bytes whose queue holds at most `bound.entries` calls and
    /// `bound.bytes` of their bytes.
    pub fn bounded(limit: usize, bound: Admission) -> Arc<Budget> {
        Arc::new(Budget {
            limit,
            queue: Mutex::new(Queue {
                granted: 0,
                next: 0,
                waiting: BTreeMap::new(),
                held: Ledger::new(bound),
                admitted: BTreeMap::new(),
                bundles: BTreeMap::new(),
                keys: BTreeMap::new(),
            }),
            decoding: Mutex::new(Decoding::new(bound)),
        })
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Returns the key of the bundle `name` within this budget, the same for every call.
    pub fn bundle(&self, name: &str) -> u32 {
        let mut q = self.lock();
        let next = u32::try_from(q.keys.len()).expect("fewer than 2^32 bundles");
        *q.keys.entry(name.to_owned()).or_insert(next)
    }

    /// Returns the most bytes a call may hold to wait in the queue.
    pub fn largest_call(&self) -> usize {
        self.lock().held.largest_call()
    }

    /// Returns the bytes the grants now admitted hold.
    #[cfg(any(test, feature = "testing"))]
    pub fn granted(&self) -> usize {
        self.lock().granted
    }

    /// Returns how many calls wait in the queue.
    #[cfg(any(test, feature = "testing"))]
    pub fn waiting(&self) -> usize {
        self.lock().waiting.len()
    }

    pub(super) fn decoding(&self) -> MutexGuard<'_, Decoding> {
        (self.decoding.lock()).unwrap_or_else(PoisonError::into_inner)
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn grant(self: &Arc<Budget>, bytes: usize) -> Arc<Grant> {
        self.grant_of(bytes, None)
    }

    fn grant_of(self: &Arc<Budget>, bytes: usize, share: Option<(u32, usize)>) -> Arc<Grant> {
        Arc::new(Grant {
            budget: self.clone(),
            share,
            limit: bytes,
            used: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            spilled: AtomicUsize::new(0),
        })
    }

    /// Admit a query whose grant is `bytes`. Returns `None`, admitting nothing, when a call
    /// waits in the queue, or when the grants of running queries and this one together would
    /// exceed the budget.
    pub fn admit(self: &Arc<Budget>, bytes: usize) -> Option<Arc<Grant>> {
        let mut q = self.lock();
        let next = q.granted.checked_add(bytes).filter(|n| *n <= self.limit)?;
        if !q.waiting.is_empty() {
            return None;
        }
        q.granted = next;
        drop(q);
        Some(self.grant(bytes))
    }

    /// Request a grant of `bytes` for the call `entry` describes, its `turn`th, of a bundle holding
    /// `quota` when given: granted at once when no call ahead of it in the queue's order waits,
    /// else queued by the entry's priority, rank and start. A grant past the quota's bytes is cut
    /// to them.
    ///
    /// Refuse, queueing nothing: with `TooLarge` when the call holds more than half the queue's
    /// byte bound or `bytes` pass the budget; and with `Overloaded` when the call would wait and,
    /// with it counted, the waiting calls would pass the queue's bounds or, on its first turn,
    /// those of its caller would hold more of them than stays free, in calls or in bytes.
    pub fn request(
        self: &Arc<Budget>,
        entry: &Entry,
        turn: Turn,
        bytes: usize,
        quota: Option<Quota>,
    ) -> Result<Requested, Declined> {
        if bytes > self.limit {
            return Err(Declined::TooLarge { most: self.limit });
        }
        let grant = quota.and_then(|q| q.bytes).map_or(bytes, |b| bytes.min(b));
        let mut woken = Vec::new();
        let fits = match turn {
            Turn::First => Fits::Share,
            Turn::Again => Fits::Whole,
        };
        let mut q = self.lock();
        let full = match q.held.check(entry.caller, entry.bytes, fits) {
            Ok(()) => false,
            Err(Unfit::Full) => true,
            Err(Unfit::TooLarge { most }) => return Err(Declined::TooLarge { most }),
        };
        let order = Order {
            class: Reverse(entry.priority),
            rank: Reverse(entry.rank),
            start: entry.start,
            id: q.next,
        };
        q.next += 1;
        q.held.enter(entry.caller, entry.bytes);
        let waiting = Waiting {
            caller: entry.caller,
            grant,
            bytes: entry.bytes,
            quota,
            waker: None,
        };
        q.waiting.insert(order, waiting);
        let heads = self.heads(&q);
        if full && !heads.iter().any(|(o, _)| *o == order) {
            q.waiting.remove(&order);
            q.held.leave(entry.caller, entry.bytes);
            return Err(Declined::Overloaded);
        }
        self.admit_all(&mut q, heads, &mut woken);
        let requested = match q.admitted.remove(&order.id) {
            Some(g) => Ok(Requested::Granted(g)),
            None => Ok(Requested::Queued(Ticket {
                budget: self.clone(),
                order,
            })),
        };
        drop(q);
        for w in woken {
            w.wake();
        }
        requested
    }

    /// Return `bytes` of a released grant and what it held of its bundle's quota, then admit
    /// the queue's heads as [`Budget::admit_heads`] does, waking each call admitted.
    ///
    /// Panic, in debug builds, whether or not a call waits, if the calling thread holds a lock not
    /// ranked below the calls lock, which a wake takes.
    fn release(self: &Arc<Budget>, bytes: usize, share: Option<(u32, usize)>) {
        ranks::CALLS.check();
        let mut woken = Vec::new();
        {
            let mut q = self.lock();
            q.granted -= bytes;
            if let Some((bundle, workers)) = share {
                let held = q.bundles.entry(bundle).or_default();
                held.bytes -= bytes;
                held.workers -= workers;
            }
            self.admit_heads(&mut q, &mut woken);
        }
        for w in woken {
            w.wake();
        }
    }

    /// Admit the waiting calls [`Budget::heads`] returns, waking each.
    fn admit_heads(self: &Arc<Budget>, q: &mut Queue, woken: &mut Vec<Waker>) {
        let heads = self.heads(q);
        self.admit_all(q, heads, woken);
    }

    /// Returns the waiting calls to admit now, in the queue's order while the head's grant fits
    /// the budget, each with the bundle and the workers it takes of its quota. A call whose grant
    /// fits the budget but not its bundle's quota, in bytes or in free workers, waits, and so
    /// does every later call of its bundle; calls of other bundles pass it. A call admitted with
    /// a workers quota occupies every free worker of its bundle.
    fn heads(&self, q: &Queue) -> Vec<(Order, Option<(u32, usize)>)> {
        let mut out = Vec::new();
        let mut granted = q.granted;
        let mut bundles = q.bundles.clone();
        let mut blocked = BTreeSet::new();
        for (order, w) in &q.waiting {
            if w.quota.is_some_and(|k| blocked.contains(&k.bundle)) {
                continue;
            }
            if granted + w.grant > self.limit {
                break;
            }
            let share = match w.quota {
                None => None,
                Some(k) => {
                    let held = bundles.entry(k.bundle).or_default();
                    let free = k.workers.map(|most| most.saturating_sub(held.workers));
                    if k.bytes.is_some_and(|most| held.bytes + w.grant > most) || free == Some(0) {
                        blocked.insert(k.bundle);
                        continue;
                    }
                    let workers = free.unwrap_or(0);
                    held.bytes += w.grant;
                    held.workers += workers;
                    Some((k.bundle, workers))
                }
            };
            granted += w.grant;
            out.push((*order, share));
        }
        out
    }

    fn admit_all(
        self: &Arc<Budget>,
        q: &mut Queue,
        heads: Vec<(Order, Option<(u32, usize)>)>,
        woken: &mut Vec<Waker>,
    ) {
        for (order, share) in heads {
            let w = q.waiting.remove(&order).expect("a head waits");
            q.granted += w.grant;
            q.held.leave(w.caller, w.bytes);
            if let Some((bundle, workers)) = share {
                let held = q.bundles.entry(bundle).or_default();
                held.bytes += w.grant;
                held.workers += workers;
            }
            q.admitted.insert(order.id, self.grant_of(w.grant, share));
            woken.extend(w.waker);
        }
    }
}

impl Ticket {
    /// Returns the grant the queue admitted the call to, once it has; else register `waker`
    /// to be woken when it does.
    pub fn poll(&self, waker: &Waker) -> Option<Arc<Grant>> {
        let mut q = self.budget.lock();
        if let Some(g) = q.admitted.remove(&self.order.id) {
            return Some(g);
        }
        if let Some(w) = q.waiting.get_mut(&self.order) {
            w.waker = Some(waker.clone());
        }
        None
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut woken = Vec::new();
        let unclaimed = {
            let mut q = self.budget.lock();
            if let Some(w) = q.waiting.remove(&self.order) {
                q.held.leave(w.caller, w.bytes);
                self.budget.admit_heads(&mut q, &mut woken);
            }
            q.admitted.remove(&self.order.id)
        };
        drop(unclaimed);
        for w in woken {
            w.wake();
        }
    }
}

/// The memory one query may hold, returned to its budget when the query's last holder drops it.
///
/// Invariant: `used` never exceeds `limit`.
#[derive(Debug)]
pub struct Grant {
    budget: Arc<Budget>,
    /// The bundle whose quota the grant counts against, and the workers it occupies of it.
    share: Option<(u32, usize)>,
    limit: usize,
    used: AtomicUsize,
    peak: AtomicUsize,
    spilled: AtomicUsize,
}

impl Grant {
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Returns the most worker threads the query may occupy at once, `None` when its bundle
    /// bounds none.
    pub fn workers(&self) -> Option<usize> {
        self.share.filter(|(_, w)| *w > 0).map(|(_, w)| w)
    }

    pub fn used(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }

    /// Returns the bytes the query has left to take.
    pub(super) fn room(&self) -> usize {
        self.limit.saturating_sub(self.used())
    }

    /// Returns the most the query held at once.
    pub fn peak(&self) -> usize {
        self.peak.load(Ordering::Acquire)
    }

    /// Returns the bytes the query wrote to its spill file.
    pub fn spilled(&self) -> usize {
        self.spilled.load(Ordering::Acquire)
    }

    pub(super) fn note_spill(&self, bytes: usize) {
        self.spilled.fetch_add(bytes, Ordering::AcqRel);
    }

    /// Returns an arena of this grant holding nothing.
    pub fn arena(self: &Arc<Grant>) -> Arena {
        Arena {
            grant: self.clone(),
            bytes: 0,
        }
    }

    /// Take `bytes` of the grant until the returned arena is dropped. Fails with the statement
    /// limit, taking nothing, when the grant has less than `bytes` left.
    pub fn take(self: &Arc<Grant>, bytes: usize) -> Result<Arena, Error> {
        self.reserve(bytes)?;
        Ok(Arena {
            grant: self.clone(),
            bytes,
        })
    }

    fn reserve(&self, bytes: usize) -> Result<(), Error> {
        let mut now = self.used.load(Ordering::Acquire);
        loop {
            let next = now.checked_add(bytes).filter(|n| *n <= self.limit).ok_or(
                Error::StatementLimit(Exceeded::Memory { limit: self.limit }),
            )?;
            match self
                .used
                .compare_exchange(now, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    self.peak.fetch_max(next, Ordering::AcqRel);
                    break;
                }
                Err(seen) => now = seen,
            }
        }
        Ok(())
    }
}

impl Drop for Grant {
    fn drop(&mut self) {
        self.budget.release(self.limit, self.share);
    }
}

/// Memory taken from a grant, returned to it when dropped.
#[derive(Debug)]
pub struct Arena {
    grant: Arc<Grant>,
    bytes: usize,
}

impl Arena {
    pub(super) fn grant(&self) -> &Arc<Grant> {
        &self.grant
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Take `bytes` more into this arena.
    pub fn grow(&mut self, bytes: usize) -> Result<(), Error> {
        self.grant.reserve(bytes)?;
        self.bytes += bytes;
        Ok(())
    }

    /// Return up to `bytes` of this arena to the grant.
    pub fn release(&mut self, bytes: usize) {
        let n = bytes.min(self.bytes);
        self.bytes -= n;
        self.grant.used.fetch_sub(n, Ordering::AcqRel);
    }

    /// Returns an arena holding up to `bytes` of this one's charge, taken from it.
    pub fn part(&mut self, bytes: usize) -> Arena {
        let n = bytes.min(self.bytes);
        self.bytes -= n;
        Arena {
            grant: self.grant.clone(),
            bytes: n,
        }
    }

    /// Take over what `other` holds.
    pub fn absorb(&mut self, mut other: Arena) {
        assert!(
            Arc::ptr_eq(&self.grant, &other.grant),
            "an arena absorbs only arenas of its own grant"
        );
        self.bytes += std::mem::take(&mut other.bytes);
    }
}

impl Drop for Arena {
    /// Panic as [`Budget::release`] does, whether or not another holder of the grant is left.
    fn drop(&mut self) {
        ranks::CALLS.check();
        self.grant.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// Returns what malloc takes for a block of `bytes`.
pub(super) fn block(bytes: usize) -> usize {
    (bytes + size_of::<usize>()).next_multiple_of(16).max(32)
}

/// Returns what an `Arc` of `bytes` takes, its counts included.
pub fn shared(bytes: usize) -> usize {
    block(2 * size_of::<usize>() + bytes)
}

/// The fields of a leaf of a `BTreeMap`: its parent, its place and length, its keys and values.
type Leaf<K, V> = (usize, [u16; 2], [K; 11], [V; 11]);

/// Returns the most the nodes of a B-tree of `len` entries take: each node but the root holds at
/// least 5 of its 11 entries, and each inner one has at least 6 edges of its 12.
pub fn nodes<K, V>(len: usize) -> usize {
    let all = len.div_ceil(5);
    let edges = 12 * size_of::<usize>();
    all * block(size_of::<Leaf<K, V>>()) + all.div_ceil(6) * edges
}

/// Returns what one entry more adds to the charge of a B-tree of `len`.
pub fn slot<K, V>(len: usize) -> usize {
    nodes::<K, V>(len + 1) - nodes::<K, V>(len)
}

/// Returns what a `Vec` of `capacity` items takes for their slots.
fn slots<T>(capacity: usize) -> usize {
    match capacity * size_of::<T>() {
        0 => 0,
        n => block(n),
    }
}

/// The bytes a value held in a grant takes outside its own slot, its shared parts counted whole.
pub trait Footprint {
    fn footprint(&self) -> usize {
        0
    }
}

impl Footprint for crate::key::Tid {}
impl Footprint for u32 {}
impl Footprint for u8 {}
impl Footprint for adtb_lang::types::RelId {}
impl Footprint for crate::plan::IndexId {}
/// A row held elsewhere in the grant, with its constructor.
impl Footprint for (u32, &super::Val) {}

impl<A: Footprint, B: Footprint> Footprint for (A, B) {
    fn footprint(&self) -> usize {
        self.0.footprint() + self.1.footprint()
    }
}

impl<T: Footprint> Footprint for Option<T> {
    fn footprint(&self) -> usize {
        self.as_ref().map_or(0, Footprint::footprint)
    }
}

impl<T: Footprint> Footprint for [T] {
    fn footprint(&self) -> usize {
        self.iter().map(Footprint::footprint).sum()
    }
}

impl Footprint for String {
    fn footprint(&self) -> usize {
        slots::<u8>(self.capacity())
    }
}

impl<T: Footprint> Footprint for Vec<T> {
    fn footprint(&self) -> usize {
        slots::<T>(self.capacity()) + self.as_slice().footprint()
    }
}

impl<T: Footprint> Footprint for BTreeSet<T> {
    fn footprint(&self) -> usize {
        nodes::<T, ()>(self.len()) + self.iter().map(Footprint::footprint).sum::<usize>()
    }
}

impl<K: Footprint, V: Footprint> Footprint for BTreeMap<K, V> {
    fn footprint(&self) -> usize {
        let held = self.iter().map(|(k, v)| k.footprint() + v.footprint());
        nodes::<K, V>(self.len()) + held.sum::<usize>()
    }
}

impl Footprint for crate::key::Value {
    fn footprint(&self) -> usize {
        use crate::key::Value as V;
        match self {
            V::Text(t) | V::ZonedDateTime { zone: t, .. } => t.footprint(),
            V::Bytes(b) | V::SortKey(b) => b.footprint(),
            V::Record(fs) | V::Sum { fields: fs, .. } => fs.footprint(),
            _ => 0,
        }
    }
}

/// A collection whose items are charged to a grant before they are held and returned to it
/// as they leave.
#[derive(Debug)]
pub struct Held<C> {
    items: C,
    arena: Arena,
}

impl Grant {
    /// Returns an empty collection of this grant.
    pub fn held<C: Default>(self: &Arc<Grant>) -> Held<C> {
        Held {
            items: C::default(),
            arena: self.arena(),
        }
    }
}

impl Grant {
    /// Returns `t` held in this grant. Fails with the statement limit, holding nothing, when
    /// the grant has less than its footprint left.
    pub fn hold<T: Footprint>(self: &Arc<Grant>, t: T) -> Result<Held<T>, Error> {
        Ok(Held {
            arena: self.take(t.footprint())?,
            items: t,
        })
    }
}

impl Grant {
    /// Returns the set of `vals`, each charged only its slot.
    ///
    /// Preconditions: each of `vals` shares its memory with a value held in this grant while the
    /// set lives.
    pub fn share(
        self: &Arc<Grant>,
        vals: impl IntoIterator<Item = super::Val>,
    ) -> Result<Shared, Error> {
        let mut arena = self.take(shared(size_of::<BTreeSet<super::Val>>()))?;
        let mut set = BTreeSet::new();
        for v in vals {
            let n = slot::<super::Val, ()>(set.len());
            arena.grow(n)?;
            if !set.insert(v) {
                arena.release(n);
            }
        }
        Ok(Shared {
            set: super::Val::set(set),
            _arena: arena,
        })
    }
}

/// A set of values that share their memory with values held elsewhere in the grant, charged
/// only their slots.
#[derive(Debug)]
pub struct Shared {
    set: super::Val,
    _arena: Arena,
}

impl std::ops::Deref for Shared {
    type Target = super::Val;

    fn deref(&self) -> &super::Val {
        &self.set
    }
}

impl<C> std::ops::Deref for Held<C> {
    type Target = C;

    fn deref(&self) -> &C {
        &self.items
    }
}

impl<C> Held<C> {
    /// Returns what it holds, returning its charge to the grant.
    pub fn into_inner(self) -> C {
        self.items
    }
}

impl<T: Footprint> Held<T> {
    /// Returns `f` of what it holds, charged in its place: the difference taken from the grant
    /// when the result is larger, returned when smaller.
    pub fn try_map<U: Footprint, E: From<Error>>(
        mut self,
        f: impl FnOnce(T) -> Result<U, E>,
    ) -> Result<Held<U>, E> {
        let before = self.arena.bytes();
        let u = f(self.items)?;
        let after = u.footprint();
        if after > before {
            self.arena.grow(after - before)?;
        } else {
            self.arena.release(before - after);
        }
        Ok(Held {
            items: u,
            arena: self.arena,
        })
    }
}

impl Held<BTreeSet<super::Val>> {
    /// Returns the set it holds as a value, charged as the value is.
    pub fn into_value(mut self) -> Result<Held<super::Val>, Error> {
        let v = super::Val::set(self.items);
        self.arena
            .grow(v.footprint().saturating_sub(self.arena.bytes()))?;
        Ok(Held {
            items: v,
            arena: self.arena,
        })
    }
}

impl Held<super::Val> {
    /// Returns the elements of the set it holds, keeping its charge. Fails when it holds no set.
    pub fn into_set(self) -> Result<Held<BTreeSet<super::Val>>, Error> {
        let items = match self.items {
            super::Val::Set(s) => Arc::unwrap_or_clone(s),
            other => return Err(super::value::mistyped("a set", &other)),
        };
        Ok(Held {
            items,
            arena: self.arena,
        })
    }
}

impl<T: Footprint> Held<Vec<T>> {
    pub fn push(&mut self, t: T) -> Result<(), Error> {
        let held = self.items.capacity();
        if self.items.len() == held {
            let more = held.max(4);
            let grown = slots::<T>(held + more) - slots::<T>(held);
            self.arena.grow(grown)?;
            self.items.reserve_exact(more);
        }
        self.arena.grow(t.footprint())?;
        self.items.push(t);
        Ok(())
    }

    pub fn sort(&mut self)
    where
        T: Ord,
    {
        self.items.sort();
    }
}

impl<T: Ord + Footprint> Held<BTreeSet<T>> {
    /// Add `t`. Returns whether it was absent.
    pub fn insert(&mut self, t: T) -> Result<bool, Error> {
        let n = slot::<T, ()>(self.items.len()) + t.footprint();
        self.arena.grow(n)?;
        let fresh = self.items.insert(t);
        if !fresh {
            self.arena.release(n);
        }
        Ok(fresh)
    }

    /// Remove `t`, returning its charge. Returns whether it was present.
    pub fn remove(&mut self, t: &T) -> bool {
        let gone = self.items.remove(t);
        if gone {
            self.arena
                .release(slot::<T, ()>(self.items.len()) + t.footprint());
        }
        gone
    }

    /// Move every item of `other` into this set with its charge, returning the charge of each
    /// it already held.
    pub fn append(&mut self, other: Held<BTreeSet<T>>) {
        let Held { items, arena } = other;
        self.arena.absorb(arena);
        let apart = nodes::<T, ()>(self.items.len()) + nodes::<T, ()>(items.len());
        for t in items {
            let n = t.footprint();
            if !self.items.insert(t) {
                self.arena.release(n);
            }
        }
        self.arena.release(apart - nodes::<T, ()>(self.items.len()));
    }

    /// Returns the items `f` holds true of, with their charge, leaving the rest. Fails with the
    /// statement limit when the grant has too little left for the nodes of two sets, leaving the
    /// set empty with the charge of all it held.
    pub fn split_off_where(
        &mut self,
        mut f: impl FnMut(&T) -> bool,
    ) -> Result<Held<BTreeSet<T>>, Error> {
        let (taken, kept): (BTreeSet<T>, BTreeSet<T>) = std::mem::take(&mut self.items)
            .into_iter()
            .partition(|t| f(t));
        let apart = nodes::<T, ()>(kept.len()) + nodes::<T, ()>(taken.len());
        self.arena
            .grow(apart - nodes::<T, ()>(kept.len() + taken.len()))?;
        self.items = kept;
        Ok(Held {
            arena: self.arena.part(taken.footprint()),
            items: taken,
        })
    }
}

impl<K: Ord + Footprint, V: Footprint> Held<BTreeMap<K, V>> {
    /// Remove `k`, returning its charge to the grant. Returns its value.
    pub fn remove(&mut self, k: &K) -> Option<V> {
        let v = self.items.remove(k)?;
        let slot = slot::<K, V>(self.items.len());
        self.arena.release(slot + k.footprint() + v.footprint());
        Some(v)
    }

    /// Apply `f` to the value `k` maps to, or to a default one, charging the grant for what the
    /// entry grows by before it is held and returning what it shrinks by. Fails with the
    /// statement limit, dropping the entry, when the grant has too little left.
    pub fn alter(&mut self, k: K, f: impl FnOnce(&mut V)) -> Result<(), Error>
    where
        V: Default,
    {
        let old = self.items.remove(&k);
        let own = slot::<K, V>(self.items.len()) + k.footprint();
        let (mut v, was) = match old {
            Some(v) => {
                let n = own + v.footprint();
                (v, n)
            }
            None => (V::default(), 0),
        };
        f(&mut v);
        let now = own + v.footprint();
        if now > was {
            if let Err(e) = self.arena.grow(now - was) {
                self.arena.release(was);
                return Err(e);
            }
        } else {
            self.arena.release(was - now);
        }
        self.items.insert(k, v);
        Ok(())
    }

    /// Map `k` to `v`, returning to the grant what the value `k` mapped to and the replaced key
    /// were charged.
    pub fn insert(&mut self, k: K, v: V) -> Result<(), Error> {
        let key = slot::<K, V>(self.items.len()) + k.footprint();
        self.arena.grow(key + v.footprint())?;
        if let Some(old) = self.items.insert(k, v) {
            self.arena.release(key + old.footprint());
        }
        Ok(())
    }
}

impl<C> IntoIterator for Held<C>
where
    C: IntoIterator,
    C::Item: Footprint,
{
    type Item = C::Item;
    type IntoIter = Released<C::IntoIter>;

    fn into_iter(self) -> Released<C::IntoIter> {
        Released {
            items: self.items.into_iter(),
            arena: self.arena,
        }
    }
}

/// The items of a [`Held`] collection, what each takes outside its slot returned to the grant as it
/// is taken, and the slots once it is dropped.
#[derive(Debug)]
pub struct Released<I> {
    items: I,
    arena: Arena,
}

impl<I> Iterator for Released<I>
where
    I: Iterator,
    I::Item: Footprint,
{
    type Item = I::Item;

    fn next(&mut self) -> Option<I::Item> {
        let t = self.items.next()?;
        self.arena.release(t.footprint());
        Some(t)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::task::Waker;

    use super::{Budget, Declined, Footprint, Held, Requested, Ticket, Turn};
    use crate::exec::ledger::{Admission, Caller};
    use crate::exec::sched::{Entry, Priority};
    use crate::exec::value::{F32, F64, Val};
    use crate::runtime::Instant;

    fn entry(priority: Priority, start: u64, bytes: usize) -> Entry {
        Entry {
            caller: Caller::Process,
            priority,
            rank: u8::MAX,
            start: Instant::from_nanos(start),
            bytes,
            deadline: None,
        }
    }

    fn queued(b: &Arc<Budget>, e: &Entry) -> Ticket {
        match b.request(e, Turn::First, 10, None) {
            Ok(Requested::Queued(t)) => t,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_released_grant_admits_the_queue_by_priority_then_start_within_its_bounds() {
        let b = Budget::bounded(
            20,
            Admission {
                entries: 6,
                bytes: 60,
            },
        );
        let held: Vec<_> = (0..2)
            .map(
                |i| match b.request(&entry(Priority::AdHoc, i, 0), Turn::First, 10, None) {
                    Ok(Requested::Granted(g)) => g,
                    other => panic!("{other:?}"),
                },
            )
            .collect();
        let late = queued(&b, &entry(Priority::AdHoc, 5, 10));
        let early = queued(&b, &entry(Priority::AdHoc, 1, 10));
        let high = queued(&b, &entry(Priority::Regular, 9, 10));
        assert_eq!(
            Declined::Overloaded,
            b.request(&entry(Priority::Regular, 0, 0), Turn::First, 10, None)
                .unwrap_err()
        );
        assert_eq!(
            Declined::TooLarge { most: 30 },
            b.request(&entry(Priority::Regular, 0, 31), Turn::First, 10, None)
                .unwrap_err()
        );
        assert!(b.admit(10).is_none());
        let mut taken = Vec::new();
        let mut admitted = Vec::new();
        for g in held {
            drop(g);
            admitted.push([&high, &early, &late].map(|t| match t.poll(Waker::noop()) {
                Some(g) => {
                    taken.push(g);
                    true
                }
                None => false,
            }));
        }
        assert_eq!(vec![[true, false, false], [false, true, false]], admitted);
        drop(taken.pop());
        assert!(late.poll(Waker::noop()).is_some());
        assert_eq!(0, b.waiting());
    }

    /// Returns `f`'s value and the heap it left allocated.
    fn allocated<T>(f: impl FnOnce() -> T) -> (T, usize) {
        let before = adtb_heap_cap::live();
        let t = f();
        (t, adtb_heap_cap::live() - before)
    }

    /// Returns a distinct value of each type for `i`, of length `i` modulo 40 where it has one.
    fn value(of: usize, i: usize) -> Val {
        let n = i as i64;
        let long = format!("{i:05}{}", "x".repeat(i % 40));
        let text = Val::text(&long);
        let mut all = [
            Val::Int(n),
            Val::F32(F32::new(n as f32)),
            Val::F64(F64::new(n as f64)),
            Val::Decimal(n.into()),
            Val::Instant(n),
            Val::Date(i as i32),
            Val::Time(n),
            Val::DateTime(n),
            Val::Duration(n),
            Val::Period {
                months: 0,
                days: i as i32,
            },
            Val::Bytes(long.as_bytes().into()),
            Val::SortKey(long.as_bytes().into()),
            Val::Zoned {
                local: n,
                zone: long.into(),
            },
            text.clone(),
            Val::some(Val::Int(n)),
            Val::record(vec![Val::record(vec![Val::Int(n)]), text]),
            Val::set((i..i + 1 + i % 13).map(|j| Val::Int(j as i64)).collect()),
        ];
        std::mem::replace(&mut all[of], Val::Int(0))
    }

    #[track_caller]
    fn judged<C>(outside: usize, make: impl FnOnce() -> Held<C>) {
        let (held, took) = allocated(make);
        let charged = held.arena.bytes();
        assert!(charged >= took + outside, "{charged} of {took} + {outside}");
    }

    /// Contract: a held collection is charged at least what it allocates, and what its values
    /// take outside their slots at less than a fifth over that, but for the sets among them.
    #[test]
    fn a_held_collection_is_charged_at_least_what_it_allocates() {
        let grant = Budget::new(1 << 30).admit(1 << 30).expect("it fits");
        for (of, n) in (0..17).flat_map(|of| (1..40).chain([100, 1000]).map(move |n| (of, n))) {
            let (vals, took) = allocated(|| (0..n).map(|i| value(of, i)).collect::<Vec<_>>());
            let outside = took - super::slots::<Val>(n);
            let counted = vals.as_slice().footprint();
            assert!(counted >= outside, "{of}, {n}: {counted} of {outside}");
            assert!(of == 16 || 5 * counted <= 6 * outside, "{of}, {n}");
            let set = |order: &mut dyn Iterator<Item = usize>| {
                let mut set: Held<BTreeSet<Val>> = grant.held();
                for i in order {
                    set.insert(vals[i].clone()).expect("it fits");
                }
                set
            };
            judged(outside, || set(&mut (0..n)));
            judged(outside, || set(&mut (0..n).rev()));
            judged(outside, || set(&mut (0..n).map(|i| i * 7919 % n)));
            let whole = || grant.hold(vals.iter().cloned().collect::<BTreeSet<_>>());
            judged(outside, || whole().expect("it fits"));
            judged(outside, || {
                let mut s = set(&mut (0..n).step_by(2));
                s.append(set(&mut (0..n).filter(|i| i % 3 > 0 || i % 2 > 0)));
                s
            });
            judged(outside, || {
                let mut list: Held<Vec<Val>> = grant.held();
                for v in &vals {
                    list.push(v.clone()).expect("it fits");
                }
                list
            });
            let kept = vals.iter().step_by(4).map(Footprint::footprint).sum();
            judged(kept, || {
                let mut s = set(&mut (0..n));
                for i in (0..n).filter(|i| i % 4 > 0) {
                    s.remove(&vals[i]);
                }
                s
            });
        }
        assert_eq!(
            0,
            grant.used(),
            "a dropped collection gives its charge back"
        );
    }
}

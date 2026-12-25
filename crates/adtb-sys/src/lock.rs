//! Wait for locks through a runtime's scheduler.

use std::ops::{Deref, DerefMut};
use std::sync::{
    Mutex as HostMutex, MutexGuard as HostGuard, PoisonError, RwLockReadGuard, RwLockWriteGuard,
    TryLockError, TryLockResult,
};

use crate::runtime::{LockWait, ThreadId, Threads};
use crate::sync::{AtomicUsize, Condvar, Mutex, MutexGuard, Ordering, fence};
use crate::worker;

pub(crate) use rank::{Aside, check_latch, latched};
pub use rank::{HeldRank, Here, Rank, held_beside};
#[cfg(any(debug_assertions, feature = "latch-checks"))]
pub(crate) use rank::{latch_released, latch_taken};

/// The groups of ranks, lowest first, by how their locks and page latches nest.
///
/// Page latches are ordered among themselves by their holders.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Place {
    /// Waited for by no thread that holds a page latch.
    AboveLatches,
    /// Waited for under latches of some pages, and held in a wait for latches of others, which
    /// the order of latches puts later.
    AmongLatches,
    /// Its holder waits for no page latch, and neither does one of any later place.
    BelowLatches,
    /// The one rank of every lock built without one.
    Leaf,
    /// Waited for wherever a thread calls into the runtime, so under any lock of the engine.
    AboveLeaves,
    /// A simulated runtime's own.
    Runtime,
}

/// Ranks kept per thread, in debug builds and when `latch-checks` is on.
#[cfg(any(debug_assertions, feature = "latch-checks"))]
mod rank {
    use std::cell::Cell;
    use std::fmt;
    use std::marker::PhantomData;
    use std::ops::Deref;
    use std::panic::Location;

    use super::Place;
    use crate::sync::thread_local;

    /// The most locks one thread holds at once, those set aside included.
    const MOST: usize = 64;

    /// The level of an entry whose lock was released before one taken after it.
    const RELEASED: u32 = 0;

    /// The least level under which no page latch is waited for.
    const BELOW_LATCHES: u32 = level(Place::BelowLatches, 0);

    /// The least level waited for under a page latch.
    const AMONG_LATCHES: u32 = level(Place::AmongLatches, 0);

    thread_local! {
        /// What the calling thread holds. It has no destructor, so it is read as a plain static.
        static HELD: Stack = const {
            Stack {
                entries: [const { Cell::new(Held::RELEASED) }; MOST],
                base: Cell::new(0),
                len: Cell::new(0),
                top: Cell::new(RELEASED),
                latched: Cell::new(0),
            }
        };
    }

    /// The locks a thread holds, in the order it took them.
    ///
    /// Invariants:
    ///
    /// - The entries from `len` on are free, and the last from `base` on, if any, is held.
    /// - `top` is the highest level of the entries from `base` on, [`RELEASED`] for none, and the
    ///   `under` of each is that of the entries before it.
    #[derive(Debug)]
    pub struct Stack {
        entries: [Cell<Held>; MOST],
        /// The first entry not set aside.
        base: Cell<usize>,
        len: Cell<usize>,
        top: Cell<u32>,
        /// How many page latches the thread holds.
        latched: Cell<usize>,
    }

    /// The calling thread's [`Stack`], which lives as long as the thread.
    #[derive(Clone, Copy, Debug)]
    pub struct Here(*const Stack);

    /// Returns what the calling thread holds.
    pub(super) fn here() -> Here {
        HELD.with(|h| Here(h))
    }

    impl Deref for Here {
        type Target = Stack;

        #[inline(always)]
        fn deref(&self) -> &Stack {
            // SAFETY: the pointer is to the static of the thread that made it. A raw pointer is
            // not `Send`, so that thread runs now, and the static has no destructor.
            unsafe { &*self.0 }
        }
    }

    #[derive(Clone, Copy, Debug)]
    struct Held {
        rank: Rank,
        /// The address of the lock, 0 for a rank held with no lock.
        lock: usize,
        shared: bool,
        under: u32,
    }

    impl Held {
        const RELEASED: Held = Held {
            rank: Rank {
                level: RELEASED,
                name: Name::Table(""),
            },
            lock: 0,
            shared: false,
            under: RELEASED,
        };
    }

    /// Returns the order of the `nth` rank of `place` among all, above [`RELEASED`].
    const fn level(place: Place, nth: u16) -> u32 {
        ((place as u32 + 1) << 16) | nth as u32
    }

    /// A lock's place in the order locks are taken in: a thread waits for a lock only while
    /// every lock it holds has a lower rank.
    #[derive(Clone, Copy, Debug)]
    pub struct Rank {
        level: u32,
        name: Name,
    }

    #[derive(Clone, Copy, Debug)]
    enum Name {
        Table(&'static str),
        /// Where the leaf was built.
        Leaf(&'static Location<'static>),
    }

    impl fmt::Display for Rank {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self.name {
                Name::Table(name) => f.write_str(name),
                Name::Leaf(at) => write!(f, "the leaf lock built at {at}"),
            }
        }
    }

    impl Stack {
        /// Returns the entries not set aside, a released one among them.
        fn live(&self) -> impl Iterator<Item = Held> + '_ {
            self.entries[self.base.get()..self.len.get()]
                .iter()
                .map(Cell::get)
        }

        /// Returns the held lock of the highest rank.
        fn highest(&self) -> Option<Rank> {
            self.live()
                .map(|h| h.rank)
                .find(|r| r.level != RELEASED && r.level == self.top.get())
        }

        /// Release the entry at `at`, wherever it stands.
        #[cold]
        fn release(&self, at: usize) {
            self.entries[at].set(Held::RELEASED);
            self.settle();
        }

        /// Make the invariants hold after an entry was released or `base` moved back.
        fn settle(&self) {
            let (base, mut len) = (self.base.get(), self.len.get());
            while len > base && self.entries[len - 1].get().rank.level == RELEASED {
                len -= 1;
            }
            self.len.set(len);
            let mut top = RELEASED;
            for entry in &self.entries[base..len] {
                let held = entry.get();
                entry.set(Held { under: top, ..held });
                top = top.max(held.rank.level);
            }
            self.top.set(top);
        }
    }

    impl Rank {
        /// Returns the `nth` rank of `place`, of the lock `name` names in a panic.
        ///
        /// Preconditions: no two locks of one place share an `nth`.
        pub const fn new(place: Place, nth: u16, name: &'static str) -> Rank {
            Rank {
                level: level(place, nth),
                name: Name::Table(name),
            }
        }

        /// Returns the rank every leaf shares, named by where the caller is.
        #[track_caller]
        pub const fn leaf() -> Rank {
            Rank {
                level: level(Place::Leaf, 0),
                name: Name::Leaf(Location::caller()),
            }
        }

        /// Returns whether the calling thread holds a lock of this rank.
        pub fn held_here(&self) -> bool {
            HELD.with(|h| h.top.get() >= self.level && h.live().any(|h| h.rank.level == self.level))
        }

        /// Panic unless this rank is above every rank the calling thread holds and, when its
        /// place is above the page latches, the thread holds no page latch. Returns the thread's
        /// held locks, for [`Rank::hold_in`] once the lock is taken.
        #[inline(always)]
        #[track_caller]
        pub fn check(&self) -> Here {
            let h = here();
            if self.level <= h.top.get() || (self.level < AMONG_LATCHES && h.latched.get() > 0) {
                self.broken();
            }
            h
        }

        #[cold]
        #[track_caller]
        fn broken(&self) -> ! {
            if self.level < AMONG_LATCHES && latched() > 0 {
                panic!("{self} taken while holding a page latch breaks the lock order");
            }
            let top = HELD.with(Stack::highest).expect("a lock is held");
            panic!("{self} taken while holding {top} breaks the lock order");
        }

        /// Count a lock of this rank held by the calling thread until the returned mark drops.
        pub fn hold(&self) -> HeldRank {
            self.hold_in(here(), 0, false)
        }

        /// Count the lock at address `lock`, 0 for none, as held in `here`, as [`Rank::hold`]
        /// does.
        #[inline(always)]
        pub fn hold_in(&self, here: Here, lock: usize, shared: bool) -> HeldRank {
            let (at, under) = (here.len.get(), here.top.get());
            let Some(entry) = here.entries.get(at) else {
                full();
            };
            entry.set(Held {
                rank: *self,
                lock,
                shared,
                under,
            });
            here.len.set(at + 1);
            here.top.set(under.max(self.level));
            HeldRank { here, at }
        }
    }

    #[cold]
    fn full() -> ! {
        panic!("a thread holds at most {MOST} locks at once");
    }

    /// The locks the calling thread held, set aside until this drops.
    #[derive(Debug)]
    pub(crate) struct Aside {
        base: usize,
        _thread: PhantomData<*const ()>,
    }

    impl Aside {
        /// Panic, unless the thread already does, if it holds a page latch or a lock not ranked
        /// above the page latches.
        #[track_caller]
        pub(crate) fn new() -> Aside {
            HELD.with(|h| {
                let top = h.top.get();
                if (h.latched.get() > 0 || top >= AMONG_LATCHES) && !std::thread::panicking() {
                    assert!(
                        h.latched.get() == 0,
                        "the embedder's code runs under a page latch"
                    );
                    let held = h.highest().expect("a lock is held");
                    panic!("the embedder's code runs while this thread holds {held}");
                }
                h.top.set(RELEASED);
                Aside {
                    base: h.base.replace(h.len.get()),
                    _thread: PhantomData,
                }
            })
        }
    }

    impl Drop for Aside {
        fn drop(&mut self) {
            HELD.with(|h| {
                h.base.set(self.base);
                h.settle();
            });
        }
    }

    /// Returns whether the calling thread holds the lock at address `lock` shared.
    pub(super) fn shares(lock: usize) -> bool {
        HELD.with(|h| h.top.get() != RELEASED && h.live().any(|h| h.shared && h.lock == lock))
    }

    /// Returns the name of a lock the calling thread holds whose rank no list of `allowed` has.
    pub fn held_beside(allowed: &[&[Rank]]) -> Option<String> {
        HELD.with(|h| {
            h.live()
                .filter(|h| h.rank.level != RELEASED)
                .find(|h| {
                    !allowed
                        .iter()
                        .any(|a| a.iter().any(|a| a.level == h.rank.level))
                })
                .map(|h| h.rank.to_string())
        })
    }

    /// Panic if the calling thread holds a lock under which no page latch is waited for.
    #[inline(always)]
    #[track_caller]
    pub(crate) fn check_latch() {
        HELD.with(|h| {
            if h.top.get() >= BELOW_LATCHES {
                let rank = h.highest().expect("a lock is held");
                panic!("a page latch taken while holding {rank} breaks the lock order");
            }
        });
    }

    #[inline(always)]
    pub(crate) fn latch_taken() {
        HELD.with(|h| h.latched.set(h.latched.get() + 1));
    }

    #[inline(always)]
    pub(crate) fn latch_released() {
        HELD.with(|h| h.latched.set(h.latched.get() - 1));
    }

    #[inline(always)]
    pub(crate) fn latched() -> usize {
        HELD.with(|h| h.latched.get())
    }

    /// A lock of one rank the calling thread holds. Not `Send`: it is released on the thread
    /// that took it.
    #[derive(Debug)]
    pub struct HeldRank {
        here: Here,
        at: usize,
    }

    impl Drop for HeldRank {
        #[inline(always)]
        fn drop(&mut self) {
            let (h, at, base) = (&self.here, self.at, self.here.base.get());
            let last = at + 1 == h.len.get() && at >= base;
            if !last || at > base && h.entries[at - 1].get().rank.level == RELEASED {
                return h.release(at);
            }
            h.top.set(h.entries[at].get().under);
            h.len.set(at);
        }
    }
}

/// Ranks that hold nothing and check nothing, in release builds without `latch-checks`.
#[cfg(not(any(debug_assertions, feature = "latch-checks")))]
mod rank {
    use std::marker::PhantomData;

    use super::Place;

    /// A lock's place in the order locks are taken in, unchecked.
    #[derive(Clone, Copy, Debug)]
    pub struct Rank;

    /// What the calling thread holds, of which nothing is kept.
    #[derive(Clone, Copy, Debug)]
    pub struct Here;

    impl Rank {
        pub const fn new(_place: Place, _nth: u16, _name: &'static str) -> Rank {
            Rank
        }

        pub const fn leaf() -> Rank {
            Rank
        }

        /// Returns `false`: no rank is kept.
        pub fn held_here(&self) -> bool {
            false
        }

        pub fn check(&self) -> Here {
            Here
        }

        pub fn hold(&self) -> HeldRank {
            HeldRank(PhantomData)
        }

        pub fn hold_in(&self, _here: Here, _lock: usize, _shared: bool) -> HeldRank {
            HeldRank(PhantomData)
        }
    }

    /// The locks the calling thread held, of which none is kept.
    #[derive(Debug)]
    pub(crate) struct Aside;

    impl Aside {
        pub(crate) fn new() -> Aside {
            Aside
        }
    }

    pub(super) fn here() -> Here {
        Here
    }

    /// Returns `false`: no rank is kept.
    pub(super) fn shares(_lock: usize) -> bool {
        false
    }

    /// Returns `None`: no rank is kept.
    pub fn held_beside(_allowed: &[&[Rank]]) -> Option<String> {
        None
    }

    pub(crate) fn check_latch() {}

    pub(crate) fn latched() -> usize {
        0
    }

    /// A lock of one rank the calling thread holds, unrecorded.
    #[derive(Debug)]
    pub struct HeldRank(PhantomData<*const ()>);

    const _: () = assert!(size_of::<Rank>() + size_of::<HeldRank>() == 0);
}

/// A held lock's guard and what drops once it has released the lock.
#[derive(Debug)]
pub struct Guard<G, A> {
    guard: G,
    /// Declared after the guard, so dropped after it.
    _after: A,
}

impl<G, A> Guard<G, A> {
    /// Returns the guard with `guard` as its lock's guard and `after` to drop once it has.
    #[inline(always)]
    pub fn new(guard: G, after: A) -> Guard<G, A> {
        Guard {
            guard,
            _after: after,
        }
    }

    /// Returns the guard with the lock's guard that `wait` returns for its own, as a wait on a
    /// condition variable does.
    #[must_use]
    pub fn waited(self, wait: impl FnOnce(G) -> G) -> Guard<G, A> {
        Guard {
            guard: wait(self.guard),
            _after: self._after,
        }
    }
}

impl<G: Deref, A> Deref for Guard<G, A> {
    type Target = G::Target;

    #[inline(always)]
    fn deref(&self) -> &G::Target {
        &self.guard
    }
}

impl<G: DerefMut, A> DerefMut for Guard<G, A> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut G::Target {
        &mut self.guard
    }
}

/// The threads that wait for a condition other threads change and announce.
#[derive(Debug)]
pub struct Changes {
    waiting: AtomicUsize,
    /// The number of announcements made while a thread waited.
    announced: Mutex<u64>,
    wake: Condvar,
    /// The threads that wait in [`Changes::park`].
    parked: Mutex<Vec<ThreadId>>,
}

impl Default for Changes {
    fn default() -> Changes {
        Changes {
            waiting: AtomicUsize::new(0),
            announced: Mutex::new(0),
            wake: Condvar::new(),
            parked: Mutex::new(Vec::new()),
        }
    }
}

/// The calling thread's place among the parked threads of a [`Changes`], given up at the drop.
struct Parked<'a> {
    changes: &'a Changes,
    thread: ThreadId,
}

impl<'a> Parked<'a> {
    fn new(changes: &'a Changes, thread: ThreadId) -> Parked<'a> {
        changes.parked().push(thread);
        changes.join();
        Parked { changes, thread }
    }
}

impl Drop for Parked<'_> {
    fn drop(&mut self) {
        self.changes.waiting.fetch_sub(1, Ordering::Relaxed);
        let mut parked = self.changes.parked();
        if let Some(i) = parked.iter().position(|&t| t == self.thread) {
            parked.remove(i);
        }
    }
}

impl Changes {
    /// Return what `look` returns once it returns something, looking again after each
    /// announcement, or after each yield where [`Threads::lock_wait`] says so.
    ///
    /// Preconditions: a thread that makes `look` succeed calls [`Changes::announce`] afterwards.
    pub fn wait<T>(&self, threads: &impl Threads, mut look: impl FnMut() -> Option<T>) -> T {
        if let Some(found) = look() {
            return found;
        }
        match threads.lock_wait() {
            LockWait::Yield => loop {
                threads.yield_waiting();
                if let Some(found) = look() {
                    return found;
                }
            },
            LockWait::Block => self.sleep(look),
        }
    }

    /// Return what `look` returns once it returns something, the calling thread parked through
    /// `threads` between looks. A scheduler's worker hands on the completions on its queue before
    /// each park, and one that arrives while it is parked unparks it.
    ///
    /// Preconditions: a thread that makes `look` succeed calls [`Changes::announce`] afterwards.
    pub fn park<T>(&self, threads: &impl Threads, mut look: impl FnMut() -> Option<T>) -> T {
        if let Some(found) = look() {
            return found;
        }
        let _place = Parked::new(self, threads.current());
        loop {
            if let Some(found) = look() {
                return found;
            }
            worker::hand_on();
            threads.park();
        }
    }

    /// Count the calling thread as waiting.
    fn join(&self) {
        self.waiting.fetch_add(1, Ordering::Relaxed);
        // Pairs with the fence of an announcement: it counts this thread, or this thread's look
        // sees the change it announces.
        fence(Ordering::SeqCst);
    }

    fn sleep<T>(&self, mut look: impl FnMut() -> Option<T>) -> T {
        self.join();
        loop {
            let seen = *self.announced();
            if let Some(found) = look() {
                self.waiting.fetch_sub(1, Ordering::Relaxed);
                return found;
            }
            let mut announced = self.announced();
            while *announced == seen {
                announced = (self.wake.wait(announced)).unwrap_or_else(PoisonError::into_inner);
            }
        }
    }

    /// Have each waiting thread look again.
    ///
    /// Preconditions: the change is made already.
    pub fn announce(&self, threads: &impl Threads) {
        if self.wake_blocked() {
            // A simulated unpark may switch threads, so none runs under the host lock.
            let parked = self.parked().clone();
            for thread in parked {
                threads.unpark(thread);
            }
        }
    }

    /// Have each thread in [`Changes::wait`], and none in [`Changes::park`], look again. Returns
    /// whether any thread waits in either.
    ///
    /// Preconditions: the change is made already.
    fn wake_blocked(&self) -> bool {
        fence(Ordering::SeqCst);
        let waited = self.waiting.load(Ordering::Relaxed) > 0;
        if waited {
            *self.announced() += 1;
            self.wake.notify_all();
        }
        waited
    }

    fn parked(&self) -> MutexGuard<'_, Vec<ThreadId>> {
        self.parked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn announced(&self) -> MutexGuard<'_, u64> {
        self.announced
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Returns the guard a try took, a poisoned lock's included.
fn taken<G>(tried: TryLockResult<G>) -> Option<G> {
    match tried {
        Ok(g) => Some(g),
        Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// A mutex whose waiters wait as [`Threads::lock_wait`] says, so a scheduler that switches
/// threads only at its own calls can run the holder.
///
/// A holder may block in the runtime, as on I/O, but must not park waiting for a thread that
/// needs the lock.
///
/// In debug builds and under `latch-checks`, a wait for the lock panics first if the calling
/// thread holds a lock not ranked below it.
#[derive(Debug)]
pub struct Lock<T> {
    lock: HostMutex<T>,
    rank: Rank,
}

/// The guard of a [`Lock`].
pub type LockGuard<'a, T> = Guard<HostGuard<'a, T>, HeldRank>;

impl<T: Default> Default for Lock<T> {
    #[cfg_attr(any(debug_assertions, feature = "latch-checks"), track_caller)]
    fn default() -> Lock<T> {
        Lock::new(T::default())
    }
}

impl<T> Lock<T> {
    /// Returns a leaf: its holder waits only for locks ranked above the leaves.
    #[cfg_attr(any(debug_assertions, feature = "latch-checks"), track_caller)]
    pub const fn new(value: T) -> Lock<T> {
        Lock::ranked(Rank::leaf(), value)
    }

    pub const fn ranked(rank: Rank, value: T) -> Lock<T> {
        Lock {
            lock: HostMutex::new(value),
            rank,
        }
    }

    /// Returns the guard if no other thread holds the lock, without waiting or checking the
    /// order.
    pub fn try_lock(&self) -> Option<LockGuard<'_, T>> {
        Some(self.held(rank::here(), taken(self.lock.try_lock())?))
    }

    #[cfg_attr(any(debug_assertions, feature = "latch-checks"), track_caller)]
    pub fn lock(&self, threads: &impl Threads) -> LockGuard<'_, T> {
        let here = self.rank.check();
        loop {
            if let Some(g) = taken(self.lock.try_lock()) {
                return self.held(here, g);
            }
            match threads.lock_wait() {
                LockWait::Block => {
                    let g = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
                    return self.held(here, g);
                }
                LockWait::Yield => threads.yield_waiting(),
            }
        }
    }

    #[inline(always)]
    fn held<'a>(&'a self, here: Here, guard: HostGuard<'a, T>) -> LockGuard<'a, T> {
        Guard::new(guard, self.rank.hold_in(here, address(self), false))
    }
}

fn address<T>(lock: &T) -> usize {
    std::ptr::from_ref(lock).addr()
}

/// A mutex whose waiters wait as [`Changes::park`] does, for one held across I/O.
///
/// The holder rules and the check of [`Lock`] hold.
#[derive(Debug)]
pub struct ParkLock<T> {
    lock: Lock<T>,
    released: Changes,
}

/// Has each thread parked for a lock look again when it drops.
#[derive(Debug)]
pub struct Unpark<'a, R: Threads> {
    released: &'a Changes,
    threads: &'a R,
}

impl<R: Threads> Drop for Unpark<'_, R> {
    fn drop(&mut self) {
        self.released.announce(self.threads);
    }
}

/// The guard of a [`ParkLock`]. Its drop calls into the runtime.
pub type ParkGuard<'a, T, R> = Guard<LockGuard<'a, T>, Unpark<'a, R>>;

impl<T> ParkLock<T> {
    /// Returns a leaf, as [`Lock::new`] does.
    #[cfg_attr(any(debug_assertions, feature = "latch-checks"), track_caller)]
    pub fn new(value: T) -> ParkLock<T> {
        ParkLock::ranked(Rank::leaf(), value)
    }

    pub fn ranked(rank: Rank, value: T) -> ParkLock<T> {
        ParkLock {
            lock: Lock::ranked(rank, value),
            released: Changes::default(),
        }
    }

    #[cfg_attr(any(debug_assertions, feature = "latch-checks"), track_caller)]
    pub fn lock<'a, R: Threads>(&'a self, threads: &'a R) -> ParkGuard<'a, T, R> {
        self.lock.rank.check();
        self.released.park(threads, || self.try_lock(threads))
    }

    /// Wait for the lock as [`ParkLock::lock`] does, or until `done` holds. Returns `None` once
    /// it holds.
    ///
    /// Preconditions: a thread that makes `done` hold holds the lock meanwhile.
    #[cfg_attr(any(debug_assertions, feature = "latch-checks"), track_caller)]
    pub fn lock_unless<'a, R: Threads>(
        &'a self,
        threads: &'a R,
        done: impl Fn() -> bool,
    ) -> Option<ParkGuard<'a, T, R>> {
        self.lock.rank.check();
        self.released.park(threads, || {
            if done() {
                return Some(None);
            }
            self.try_lock(threads).map(Some)
        })
    }

    fn try_lock<'a, R: Threads>(&'a self, threads: &'a R) -> Option<ParkGuard<'a, T, R>> {
        let released = &self.released;
        Some(Guard::new(
            self.lock.try_lock()?,
            Unpark { released, threads },
        ))
    }
}

/// A readers-writer lock whose waiters wait as [`Lock`]'s do, checked alike.
///
/// A reader waits only while a writer holds the lock, never for a writer that waits, so a thread
/// may read a lock it already holds shared, whatever else it holds.
#[derive(Debug)]
pub struct RwLock<T> {
    lock: std::sync::RwLock<T>,
    rank: Rank,
    released: Changes,
}

/// Announces the release of a lock when it drops.
#[derive(Debug)]
pub struct Release<'a>(&'a Changes);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0.wake_blocked();
    }
}

/// The guard of an [`RwLock`] held shared.
pub type ReadGuard<'a, T> = Guard<RwLockReadGuard<'a, T>, (HeldRank, Release<'a>)>;

/// The guard of an [`RwLock`] held alone.
pub type WriteGuard<'a, T> = Guard<RwLockWriteGuard<'a, T>, (HeldRank, Release<'a>)>;

impl<T: Default> Default for RwLock<T> {
    #[cfg_attr(any(debug_assertions, feature = "latch-checks"), track_caller)]
    fn default() -> RwLock<T> {
        RwLock::new(T::default())
    }
}

impl<T> RwLock<T> {
    /// Returns a leaf, as [`Lock::new`] does.
    #[cfg_attr(any(debug_assertions, feature = "latch-checks"), track_caller)]
    pub fn new(value: T) -> RwLock<T> {
        RwLock::ranked(Rank::leaf(), value)
    }

    pub fn ranked(rank: Rank, value: T) -> RwLock<T> {
        RwLock {
            lock: std::sync::RwLock::new(value),
            rank,
            released: Changes::default(),
        }
    }

    fn after(&self, shared: bool) -> (HeldRank, Release<'_>) {
        let rank = self.rank.hold_in(rank::here(), address(self), shared);
        (rank, Release(&self.released))
    }

    /// Returns the guard if no reader or writer holds the lock, without waiting or checking the
    /// order.
    pub fn try_write(&self) -> Option<WriteGuard<'_, T>> {
        let guard = taken(self.lock.try_write())?;
        Some(Guard::new(guard, self.after(false)))
    }

    /// Returns the guard if no writer holds the lock, without waiting or checking the order.
    pub fn try_read(&self) -> Option<ReadGuard<'_, T>> {
        let guard = taken(self.lock.try_read())?;
        Some(Guard::new(guard, self.after(true)))
    }

    /// Wait while a writer holds the lock, then share it with other readers.
    #[cfg_attr(any(debug_assertions, feature = "latch-checks"), track_caller)]
    pub fn read(&self, threads: &impl Threads) -> ReadGuard<'_, T> {
        if !rank::shares(address(self)) {
            self.rank.check();
        }
        self.released.wait(threads, || self.try_read())
    }

    /// Wait until no reader or writer holds the lock, then hold it alone.
    #[cfg_attr(any(debug_assertions, feature = "latch-checks"), track_caller)]
    pub fn write(&self, threads: &impl Threads) -> WriteGuard<'_, T> {
        self.rank.check();
        self.released.wait(threads, || self.try_write())
    }
}

#[cfg(all(test, adtb_loom))]
#[path = "tests/lock.rs"]
mod loom_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const LOW: Rank = Rank::new(Place::AboveLatches, 1, "the low lock");
    const HIGH: Rank = Rank::new(Place::AboveLatches, 2, "the high lock");

    fn panic_of<T>(f: impl FnOnce() -> T) -> Option<String> {
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        ran.err().and_then(|p| p.downcast_ref::<String>().cloned())
    }

    #[test]
    fn a_wait_below_a_held_rank_panics_naming_both_locks() {
        let _high = HIGH.hold();
        assert_eq!(
            Some("the low lock taken while holding the high lock breaks the lock order".into()),
            panic_of(|| LOW.check())
        );
    }

    #[test]
    fn a_second_lock_of_a_held_rank_panics() {
        let _low = LOW.hold();
        assert_eq!(
            Some("the low lock taken while holding the low lock breaks the lock order".into()),
            panic_of(|| LOW.check())
        );
    }

    /// Returns a leaf and the name a panic gives it.
    #[track_caller]
    fn leaf() -> (Lock<()>, String) {
        let at = std::panic::Location::caller();
        (Lock::new(()), format!("the leaf lock built at {at}"))
    }

    #[test]
    fn a_leaf_waited_for_under_a_leaf_panics_and_the_ranks_above_leaves_do_not() {
        let (held, holding) = leaf();
        let (wanted, taken) = leaf();
        let _held = held.try_lock().expect("no one holds it");
        assert_eq!(
            Some(format!(
                "{taken} taken while holding {holding} breaks the lock order"
            )),
            panic_of(|| wanted.rank.check())
        );
        assert_eq!(
            Some(format!(
                "the high lock taken while holding {holding} breaks the lock order"
            )),
            panic_of(|| HIGH.check())
        );
        Rank::new(Place::AboveLeaves, 0, "a lock above the leaves").check();
    }

    #[test]
    fn an_order_set_aside_starts_anew_and_comes_back() {
        let low = LOW.hold();
        let high = HIGH.hold();
        let aside = Aside::new();
        LOW.check();
        drop(LOW.hold());
        drop(aside);
        assert_eq!((true, true), (LOW.held_here(), HIGH.held_here()));
        drop(low);
        assert_eq!((false, true), (LOW.held_here(), HIGH.held_here()));
        drop(high);
        let (held, holding) = leaf();
        let _held = held.try_lock().expect("no one holds it");
        assert_eq!(
            Some(format!(
                "the embedder's code runs while this thread holds {holding}"
            )),
            panic_of(|| drop(Aside::new()))
        );
    }

    /// Over drawn sequences of holds, releases in any order and embedder's calls, a wait is
    /// refused exactly when a lock at or above its rank is held and not set aside.
    #[test]
    fn a_wait_is_refused_as_a_plain_list_of_the_held_ranks_says() {
        let ranks = [1, 2, 3, 4].map(|n| Rank::new(Place::AboveLatches, n, "a drawn lock"));
        let mut state = 7_u64;
        let mut draw = |n: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) as usize % n
        };
        let mut frames: Vec<Vec<(usize, HeldRank)>> = vec![Vec::new()];
        let mut asides = Vec::new();
        let (mut refused, mut crossed, mut called) = (0, 0, 0);
        for _ in 0..if cfg!(miri) { 60 } else { 600 } {
            let frame = frames.last_mut().expect("the first frame stays");
            match draw(8) {
                0..=2 if frame.len() < 6 => {
                    let n = draw(ranks.len());
                    frame.push((n, ranks[n].hold()));
                }
                3..=5 if !frame.is_empty() => {
                    let at = draw(frame.len());
                    crossed += usize::from(at + 1 < frame.len());
                    drop(frame.remove(at));
                }
                6 if asides.len() < 3 => {
                    asides.push(Aside::new());
                    frames.push(Vec::new());
                    called += 1;
                }
                7 if frame.is_empty() && !asides.is_empty() => {
                    frames.pop();
                    drop(asides.pop());
                }
                _ => {}
            }
            let frame = frames.last().expect("the first frame stays");
            for (n, rank) in ranks.iter().enumerate() {
                let want = frame.iter().any(|(held, _)| *held >= n);
                refused += usize::from(want);
                assert_eq!(want, panic_of(|| rank.check()).is_some());
            }
        }
        for count in [refused, crossed, called] {
            assert!(
                count >= 1,
                "{refused} refused, {crossed} crossed, {called} called"
            );
        }
        while asides.pop().is_some() {
            frames.pop();
        }
    }

    #[test]
    fn a_try_lock_below_a_held_rank_takes_it_unchecked_and_counts_it() {
        let high = Lock::ranked(HIGH, ());
        let low = Lock::ranked(LOW, ());
        let _high = high.try_lock().expect("no one holds it");
        let held = low.try_lock().expect("no one holds it");
        assert!(LOW.held_here());
        drop(held);
        assert!(!LOW.held_here());
    }

    #[test]
    fn try_read_shares_with_readers_misses_a_writer_and_survives_poison() {
        let lock = RwLock::new(7);
        {
            let first = lock.try_read().expect("no writer holds it");
            let second = lock.try_read().expect("readers share it");
            assert_eq!(14, *first + *second);
        }
        {
            let writer = lock.lock.write().expect("no one poisoned it");
            assert!(lock.try_read().is_none());
            drop(writer);
        }
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _writer = lock.lock.write().expect("no one poisoned it");
            panic!("poison the lock");
        }));
        let payload = panicked.expect_err("the writer panics");
        assert_eq!(Some(&"poison the lock"), payload.downcast_ref::<&str>());
        assert_eq!(7, *lock.try_read().expect("poison leaves it readable"));
    }
}

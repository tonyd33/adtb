use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::task::{Wake, Waker};

use crate::runtime::{Runtime, ThreadId};

use super::conflict::deadlock;
use super::{Conflict, Xid};
use adtb_sys::lock::Lock;

#[derive(Debug, Default)]
struct State {
    running: BTreeSet<Xid>,
    /// The wakers registered on each running transaction, each with the transaction it waits as.
    watchers: BTreeMap<Xid, Vec<(Option<Xid>, Waker)>>,
    waits_for: BTreeMap<Xid, Xid>,
    /// The transactions whose statement runs the program's code, each with the transactions of the
    /// statements that code runs, on several threads at once.
    calling: BTreeMap<Xid, BTreeSet<Xid>>,
    /// The transactions whose statements hold a memory grant, with how many they hold.
    granted: BTreeMap<Xid, usize>,
    /// The transactions waiting in the budget's queue for a grant. Each waits for every
    /// transaction in `granted`.
    queued: BTreeSet<Xid>,
    /// The waiters refused to break a cycle through a grant wait, with the cycle.
    refused: BTreeMap<Xid, Vec<Xid>>,
    /// The thread each running transaction began on.
    #[cfg(any(test, feature = "testing"))]
    begun_on: BTreeMap<Xid, ThreadId>,
}

impl State {
    /// Returns the transactions `x` waits for, those holding a grant it is queued for left out.
    fn next(&self, x: Xid) -> impl Iterator<Item = Xid> + '_ {
        let called = self.calling.get(&x).into_iter().flatten();
        self.waits_for.get(&x).into_iter().chain(called).copied()
    }

    /// Returns the transactions from `from` on, each waiting for the next, to one `ends` holds of,
    /// `None` when `from` waits for none such.
    fn path(&self, from: Xid, ends: impl Fn(Xid) -> bool) -> Option<Vec<Xid>> {
        let mut before = BTreeMap::from([(from, from)]);
        let mut looked = vec![from];
        while let Some(x) = looked.pop() {
            if ends(x) {
                let mut path = vec![x];
                while path.last() != Some(&from) {
                    path.extend(path.last().map(|x| before[x]));
                }
                path.reverse();
                return Some(path);
            }
            for next in self.next(x) {
                if let Entry::Vacant(e) = before.entry(next) {
                    e.insert(x);
                    looked.push(next);
                }
            }
        }
        None
    }

    /// Returns the path from `from` to a transaction waiting for `me`.
    fn cycle(&self, from: Xid, me: Xid) -> Option<Vec<Xid>> {
        self.path(from, |x| self.next(x).any(|next| next == me))
    }

    /// Register `waker` on `on` as `me`, unless `on` has ended.
    fn register(&mut self, me: Option<Xid>, on: Xid, waker: &Waker) -> Watch {
        if !self.running.contains(&on) {
            return Watch::Ended;
        }
        if let Some(me) = me {
            self.waits_for.insert(me, on);
        }
        self.watchers
            .entry(on)
            .or_default()
            .push((me, waker.clone()));
        Watch::Pending
    }
}

/// What a registration with [`Waits::watch`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Watch {
    /// The transaction had already ended; nothing was registered.
    Ended,
    /// The waker is registered and is woken once the transaction ends.
    Pending,
}

/// A pseudo-transaction no begin assigns, running while a [`Gated`] of it lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    /// Running while an offline rebuild holds writes to a relation.
    Offline,
    /// Running while a thread holds the vacuum lock.
    VacuumHolder,
}

impl Gate {
    /// Returns the id waiters wait on.
    pub fn xid(self) -> Xid {
        match self {
            Gate::Offline => Xid::SENTINELS[1],
            Gate::VacuumHolder => Xid::SENTINELS[0],
        }
    }
}

/// A gate started in the waits, ended when dropped.
#[must_use]
#[derive(Debug)]
pub struct Gated<'a, R: Runtime> {
    waits: &'a Waits<R>,
    gate: Gate,
}

impl<R: Runtime> Drop for Gated<'_, R> {
    fn drop(&mut self) {
        self.waits.ended(self.gate.xid());
    }
}

/// The waits of one transaction for another to end, as wakers woken when it ends.
///
/// Preconditions on the caller:
///
/// - `started` runs before any version names the transaction, and `ended` after the commit log
///   records its end or its end is kept unresolved. [`Transactions`](super::Transactions) runs
///   both for every transaction of its waits.
/// - No latch is held across `wait`, nor while a call registered by `watch` is suspended.
#[derive(Debug)]
pub struct Waits<R: Runtime> {
    rt: R,
    state: Lock<State>,
}

struct Unpark<R: Runtime> {
    rt: R,
    thread: ThreadId,
}

impl<R: Runtime> Wake for Unpark<R> {
    fn wake(self: Arc<Self>) {
        self.rt.unpark(self.thread);
    }
}

impl<R: Runtime> Waits<R> {
    pub fn new(rt: R) -> Waits<R> {
        Waits {
            rt,
            state: Lock::ranked(crate::ranks::WAITS, State::default()),
        }
    }

    pub(super) fn started(&self, x: Xid) {
        let mut st = self.state.lock(&self.rt);
        st.running.insert(x);
        #[cfg(any(test, feature = "testing"))]
        st.begun_on.insert(x, self.rt.current());
    }

    /// Returns the transactions started and not yet ended.
    #[cfg(any(test, feature = "testing"))]
    pub fn running(&self) -> BTreeSet<Xid> {
        self.state.lock(&self.rt).running.clone()
    }

    /// Returns the transactions some waker is registered on.
    #[cfg(any(test, feature = "testing"))]
    pub fn watched(&self) -> BTreeSet<Xid> {
        self.state.lock(&self.rt).watchers.keys().copied().collect()
    }

    /// Returns whether some waker is registered on a transaction begun on `thread`.
    #[cfg(any(test, feature = "testing"))]
    pub fn watched_on(&self, thread: ThreadId) -> bool {
        let st = self.state.lock(&self.rt);
        st.watchers
            .keys()
            .any(|x| st.begun_on.get(x) == Some(&thread))
    }

    /// Start `gate`, running until the returned [`Gated`] drops.
    pub fn gate(&self, gate: Gate) -> Gated<'_, R> {
        self.started(gate.xid());
        Gated { waits: self, gate }
    }

    /// Start `x` as [`Transactions`](super::Transactions) starts a transaction it begins.
    #[cfg(any(test, feature = "testing"))]
    pub fn started_tested(&self, x: Xid) {
        self.started(x);
    }

    /// End `x` as [`Transactions`](super::Transactions) ends a transaction it begins.
    #[cfg(any(test, feature = "testing"))]
    pub fn ended_tested(&self, x: Xid) {
        self.ended(x);
    }

    /// Wake every waker registered on `x`, outside the state lock.
    pub(super) fn ended(&self, x: Xid) {
        let watchers = {
            let mut st = self.state.lock(&self.rt);
            st.running.remove(&x);
            #[cfg(any(test, feature = "testing"))]
            st.begun_on.remove(&x);
            st.waits_for.remove(&x);
            st.refused.remove(&x);
            st.queued.remove(&x);
            let watchers = st.watchers.remove(&x).unwrap_or_default();
            for (me, _) in &watchers {
                if let Some(me) = me
                    && st.waits_for.get(me) == Some(&x)
                {
                    st.waits_for.remove(me);
                }
            }
            watchers
        };
        for (_, w) in watchers {
            w.wake();
        }
    }

    /// Register `waker` to be woken once `on` has ended. `me` is the waiting transaction, if it
    /// has an xid, waiting to write a version of heap `heap`.
    ///
    /// Fail, registering nothing, if `on` already waits for `me` directly or through others.
    /// Panic, in debug builds and under `latch-checks`, if the calling thread holds a page latch
    /// or an index latch.
    ///
    /// Postconditions: on `Pending`, `me` waits for `on`, and unless the registration is
    /// withdrawn first, `waker` is woken once `on` has ended.
    pub fn watch(
        &self,
        me: Option<Xid>,
        on: Xid,
        heap: u32,
        waker: &Waker,
    ) -> Result<Watch, Conflict> {
        crate::ranks::unlatched(format_args!("a wait on {on:?} is registered"));
        let mut st = self.state.lock(&self.rt);
        if let Some(me) = me
            && st.running.contains(&on)
        {
            let queued = || {
                let holds = st.granted.contains_key(&me);
                holds.then(|| st.path(on, |x| st.queued.contains(&x)))?
            };
            if let Some(cycle) = st.cycle(on, me).or_else(queued) {
                return Err(deadlock(cycle, heap));
            }
        }
        Ok(st.register(me, on, waker))
    }

    /// Register `waker` to be woken once `gate` has ended, as [`Waits::watch`] does for `me`
    /// waiting at the gate. No gate waits for a transaction, so the wait closes no cycle.
    pub fn watch_gate(&self, me: Option<Xid>, gate: Gate, waker: &Waker) -> Watch {
        crate::ranks::unlatched(format_args!("a wait at {gate:?} is registered"));
        self.state.lock(&self.rt).register(me, gate.xid(), waker)
    }

    /// Register `waker` to be woken once `on` has ended, as [`Waits::watch`] does for a waiter
    /// with no xid, which no transaction can wait for.
    pub fn watch_as_reader(&self, on: Xid, waker: &Waker) -> Watch {
        crate::ranks::unlatched(format_args!("a wait on {on:?} is registered"));
        self.state.lock(&self.rt).register(None, on, waker)
    }

    /// Withdraw the registration of `waker` on `on` made as `me`, if `on` has not ended.
    pub fn withdraw(&self, me: Option<Xid>, on: Xid, waker: &Waker) {
        let mut st = self.state.lock(&self.rt);
        if let Some(ws) = st.watchers.get_mut(&on) {
            ws.retain(|(m, w)| !(*m == me && w.will_wake(waker)));
            if ws.is_empty() {
                st.watchers.remove(&on);
            }
        }
        if let Some(me) = me
            && st.waits_for.get(&me) == Some(&on)
        {
            st.waits_for.remove(&me);
        }
    }

    /// Wait until `on` has ended, as a waiter with no xid, running `pause` between looks. Fail
    /// with the failure of `pause`, which withdraws the wait.
    ///
    /// Preconditions: `pause` parks the calling thread, returning when it is unparked, as it is
    /// once `on` has ended.
    pub fn wait_as_reader<E>(
        &self,
        on: Xid,
        mut pause: impl FnMut() -> Result<(), E>,
    ) -> Result<(), E> {
        let waker = Waker::from(Arc::new(Unpark {
            rt: self.rt.clone(),
            thread: self.rt.current(),
        }));
        if self.watch_as_reader(on, &waker) == Watch::Ended {
            return Ok(());
        }
        while self.state.lock(&self.rt).running.contains(&on) {
            if let Err(e) = pause() {
                self.withdraw(None, on, &waker);
                return Err(e);
            }
        }
        Ok(())
    }

    /// Wait as `me` until `on` has ended, running `pause` between looks. Fail as
    /// [`watch`](Waits::watch) does, or with the failure of `pause`, which withdraws the wait.
    pub fn wait_pausing<E: From<Conflict>>(
        &self,
        me: Xid,
        on: Xid,
        heap: u32,
        mut pause: impl FnMut() -> Result<(), E>,
    ) -> Result<(), E> {
        let waker = Waker::noop();
        if self.watch(Some(me), on, heap, waker)? == Watch::Ended {
            return Ok(());
        }
        loop {
            {
                let mut st = self.state.lock(&self.rt);
                if let Some(cycle) = st.refused.remove(&me) {
                    drop(st);
                    self.withdraw(Some(me), on, waker);
                    return Err(deadlock(cycle, heap).into());
                }
                if !st.running.contains(&on) {
                    st.refused.remove(&me);
                    return Ok(());
                }
            }
            if let Err(e) = pause() {
                self.withdraw(Some(me), on, waker);
                return Err(e);
            }
        }
    }

    /// Count `caller` as waiting for `called`, whose statement the program's code runs within one
    /// of `caller`, until [`Waits::returned`]. It is never refused to break a cycle.
    pub fn calls(&self, caller: Xid, called: Xid) {
        let mut st = self.state.lock(&self.rt);
        st.calling.entry(caller).or_default().insert(called);
    }

    pub fn returned(&self, caller: Xid, called: Xid) {
        let mut st = self.state.lock(&self.rt);
        if let Entry::Occupied(mut e) = st.calling.entry(caller) {
            e.get_mut().remove(&called);
            if e.get().is_empty() {
                e.remove();
            }
        }
    }

    /// Count a memory grant the statements of `x` hold, until [`Waits::released_grant`].
    pub fn holds_grant(&self, x: Xid) {
        *self.state.lock(&self.rt).granted.entry(x).or_default() += 1;
    }

    pub fn released_grant(&self, x: Xid) {
        let mut st = self.state.lock(&self.rt);
        if let Some(n) = st.granted.get_mut(&x) {
            *n -= 1;
            if *n == 0 {
                st.granted.remove(&x);
            }
        }
    }

    /// Record `me` as waiting in the budget's queue, for every transaction holding a grant, until
    /// [`Waits::left_queue`], and break a cycle that wait closes, as [`Waits::break_cycle`] does.
    pub fn queued(&self, me: Xid) {
        self.state.lock(&self.rt).queued.insert(me);
        self.break_cycle(me);
    }

    pub fn left_queue(&self, me: Xid) {
        self.state.lock(&self.rt).queued.remove(&me);
    }

    /// Refuse, with a deadlock, one transaction holding a grant that waits, directly or through
    /// others, for `me`, queued for a grant, unless one refused still holds its grant. Its
    /// [`Waits::wait_pausing`] fails, and its grant goes back to the budget.
    pub fn break_cycle(&self, me: Xid) {
        let mut st = self.state.lock(&self.rt);
        let pending = st.refused.keys().any(|r| st.granted.contains_key(r));
        if pending {
            return;
        }
        let waiting = |h: &&Xid| **h != me && st.waits_for.contains_key(h);
        let closed = st.granted.keys().filter(waiting).find_map(|&h| {
            let mut cycle = st.cycle(h, me)?;
            cycle.push(me);
            Some((h, cycle))
        });
        let Some((refused, mut cycle)) = closed else {
            return;
        };
        cycle.remove(0);
        let Some(&on) = st.waits_for.get(&refused) else {
            return;
        };
        let woken: Vec<Waker> = st.watchers.get(&on).map_or_else(Vec::new, |ws| {
            ws.iter()
                .filter(|(m, _)| *m == Some(refused))
                .map(|(_, w)| w.clone())
                .collect()
        });
        st.refused.insert(refused, cycle);
        drop(st);
        for w in woken {
            w.wake();
        }
    }
}

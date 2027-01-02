//! The transaction and idle limits of interactive transactions, and the thread that ends a
//! transaction between its calls at the limit it passes.

use std::sync::{Arc, Weak};
use std::time::Duration;

use adtb_store::daemon::{Daemon, Role, Running, Standstill};
use adtb_sys::gated::GatedWeak;
use adtb_sys::lock::{Lock, LockGuard};

use crate::runtime::{Instant, Runtime, ThreadId};
use crate::write::Txn;

use super::error::RejectReason;
use super::settings::Settings;
use super::{Engine, Error, TxnId};

/// When an interactive transaction passes its transaction limit and its idle limit.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Expiry {
    /// When the transaction began, and its transaction limit.
    open: Option<(Instant, Duration)>,
    /// When the transaction's last call ended, else when it began, and its idle limit.
    idle: Option<(Instant, Duration)>,
    /// The requests received that wait to be let in, beside which it is not idle.
    coming: isize,
    /// When the session that began it was terminated.
    terminated: Option<Instant>,
}

impl Expiry {
    /// Returns the expiry of a transaction beginning at `now` under the file settings `s`.
    pub(super) fn new(now: Instant, s: &Settings) -> Expiry {
        Expiry {
            open: s.transaction().map(|l| (now, l)),
            idle: s.idle().map(|l| (now, l)),
            coming: 0,
            terminated: None,
        }
    }

    /// Returns when the transaction passes its transaction limit, and the limit.
    fn limit(&self) -> Option<(Instant, Duration)> {
        self.open.map(|(began, limit)| (began + limit, limit))
    }

    /// Returns each instant the transaction ends at while no call of it runs, with the reason.
    fn ends(&self) -> impl Iterator<Item = (Instant, RejectReason)> {
        let past = |limit, idle| RejectReason::TransactionExpired { limit, idle };
        let open = self.limit().map(|(at, limit)| (at, past(limit, false)));
        let idle = (self.idle).map(|(since, limit)| (since + limit, past(limit, true)));
        let terminated = (self.terminated).map(|at| (at, RejectReason::UnknownTransaction));
        [open, idle, terminated].into_iter().flatten()
    }

    /// Returns when the transaction ends while no call of it runs.
    fn due(&self) -> Option<Instant> {
        self.ends().map(|(at, _)| at).min()
    }

    /// Start the idle limit again at `now`, as a call ends.
    fn rest(&mut self, now: Instant) {
        if let Some((since, _)) = &mut self.idle {
            *since = now;
        }
    }

    /// Returns the refusal of a transaction that ends by `now`, naming what ended it first, or the
    /// transaction limit when it passed both limits at once.
    fn passed(&mut self, now: Instant) -> Option<Error> {
        if self.coming > 0 {
            self.rest(now);
        }
        let ended = self.ends().filter(|(at, _)| *at <= now);
        let (_, reason) = ended.min_by_key(|(at, _)| *at)?;
        Some(Error::rejected(reason))
    }
}

/// Close the transaction `h` holds. Returns it when it was open, and the failure of the reaper's
/// abort of it.
fn closed(h: &mut Held) -> (Option<Box<Txn>>, Option<Error>) {
    let unrecorded = h.unrecorded.take();
    match std::mem::replace(&mut h.state, State::Closed) {
        State::Open(tx) => (Some(tx), unrecorded),
        State::Running | State::Ending | State::Ended(_) | State::Closed => (None, unrecorded),
    }
}

#[derive(Debug)]
enum State {
    Open(Box<Txn>),
    /// A call of the transaction holds it.
    Running,
    /// The reaper is aborting it, past a limit.
    Ending,
    /// Aborted by the engine with this error.
    Ended(Error),
    Closed,
}

/// An interactive transaction between its calls, shared by its handle and the reaper.
#[derive(Debug)]
pub(super) struct Slot<R: Runtime> {
    rt: R,
    id: TxnId,
    reaper: Weak<Reaper<R>>,
    held: Lock<Held>,
}

#[derive(Debug)]
struct Held {
    state: State,
    expiry: Expiry,
    /// The failure of the abort record of a transaction the reaper ended, its damage mapped,
    /// owed to the next call, commit or rollback of it.
    unrecorded: Option<Error>,
    /// The threads waiting for the reaper to end the transaction.
    waiting: Vec<ThreadId>,
}

/// A request of a transaction that waits to be let in, beside which the transaction is not idle.
/// Dropped, it starts the idle limit anew.
#[derive(Debug)]
pub struct Coming<R: Runtime>(Arc<Slot<R>>);

impl<R: Runtime> Coming<R> {
    pub(super) fn new(slot: &Arc<Slot<R>>) -> Coming<R> {
        slot.comes(1);
        Coming(slot.clone())
    }
}

impl<R: Runtime> Drop for Coming<R> {
    fn drop(&mut self) {
        self.0.comes(-1);
    }
}

/// What a call found of its transaction.
pub(super) enum Took {
    /// The transaction, for the call to hold until it hands it back.
    Open(Box<Txn>),
    /// The transaction, past a limit and now ended with this refusal, for the caller to abandon.
    Expired(Box<Txn>, Error),
    /// The transaction had ended with this error, or the reaper's abort of it failed so.
    Ended(Error),
    Closed,
}

impl<R: Runtime> Slot<R> {
    /// Returns the slot of `tx`, the transaction `id` limited by `expiry`, which `reaper` ends at
    /// the limit it passes between its calls.
    pub(super) fn new(
        rt: R,
        id: TxnId,
        tx: Txn,
        expiry: Expiry,
        reaper: &Arc<Reaper<R>>,
    ) -> Arc<Slot<R>> {
        let slot = Arc::new(Slot {
            rt,
            id,
            reaper: Arc::downgrade(reaper),
            held: Lock::new(Held {
                state: State::Open(Box::new(tx)),
                expiry,
                unrecorded: None,
                waiting: Vec::new(),
            }),
        });
        reaper.watch(&slot);
        slot
    }

    /// Returns the slot's state once the reaper is not ending the transaction, waiting for it.
    fn settled(&self) -> LockGuard<'_, Held> {
        loop {
            let mut h = self.held.lock(&self.rt);
            if !matches!(h.state, State::Ending) {
                return h;
            }
            h.waiting.push(self.rt.current());
            drop(h);
            adtb_sys::worker::hand_on();
            self.rt.park();
        }
    }

    /// Take the transaction for a call at `now`, ending it when it is past a limit.
    pub(super) fn take(&self, now: Instant) -> Took {
        let mut h = self.settled();
        if let Some(failed) = h.unrecorded.take() {
            return Took::Ended(failed);
        }
        match std::mem::replace(&mut h.state, State::Running) {
            State::Open(tx) => match h.expiry.passed(now) {
                Some(cause) => {
                    h.state = State::Ended(cause.clone());
                    Took::Expired(tx, cause)
                }
                None => Took::Open(tx),
            },
            State::Ended(e) => {
                h.state = State::Ended(e.clone());
                Took::Ended(e)
            }
            State::Running | State::Ending | State::Closed => {
                h.state = State::Closed;
                Took::Closed
            }
        }
    }

    /// Start the idle limit again at `now`, as a request that may not have taken the transaction
    /// ends.
    pub(super) fn rest(&self, now: Instant) {
        self.held.lock(&self.rt).expiry.rest(now);
    }

    /// Count `n` more requests that wait to be let in, and start the idle limit again.
    fn comes(&self, n: isize) {
        let mut h = self.held.lock(&self.rt);
        h.expiry.coming += n;
        h.expiry.rest(self.rt.now());
    }

    /// Have the reaper end the transaction now, or as the call that holds it ends.
    pub(super) fn terminate(self: &Arc<Self>) {
        {
            let mut h = self.held.lock(&self.rt);
            h.expiry.terminated = Some(self.rt.now());
        }
        if let Some(reaper) = self.reaper.upgrade() {
            reaper.watch(self);
        }
    }

    /// Put back `tx`, taken by [`Slot::take`], as its call ends, starting the idle limit again, and
    /// have the reaper end it at the next limit it passes.
    fn put(&self, tx: Box<Txn>) {
        let due = {
            let mut h = self.held.lock(&self.rt);
            h.state = State::Open(tx);
            h.expiry.rest(self.rt.now());
            h.expiry.due()
        };
        if let (Some(at), Some(reaper)) = (due, self.reaper.upgrade()) {
            reaper.look_by(at);
        }
    }

    /// End the transaction taken for a call with `cause`.
    pub(super) fn ended(&self, cause: Error) {
        let was = std::mem::replace(&mut self.held.lock(&self.rt).state, State::Ended(cause));
        drop(was);
    }

    /// Close the transaction. Returns it when it was open, for the caller to end, and the failure
    /// of the reaper's abort of it.
    pub(super) fn close(&self) -> (Option<Box<Txn>>, Option<Error>) {
        closed(&mut self.settled())
    }

    /// Close the transaction as [`Slot::close`] does when it is open or the engine ended it.
    /// Returns `None` when it was closed, or taken and not put back, as [`Slot::take`] then
    /// finds it.
    pub(super) fn close_open(&self) -> Option<(Option<Box<Txn>>, Option<Error>)> {
        let mut h = self.settled();
        (!matches!(h.state, State::Running | State::Closed)).then(|| closed(&mut h))
    }

    /// Returns the error the engine ended the transaction with, once it has.
    pub(super) fn outcome(&self) -> Option<Error> {
        match &self.held.lock(&self.rt).state {
            State::Ended(e) => Some(e.clone()),
            State::Open(_) | State::Running | State::Ending | State::Closed => None,
        }
    }

    /// Returns when the transaction passes its transaction limit, and the limit.
    pub(super) fn limit(&self) -> Option<(Instant, Duration)> {
        self.held.lock(&self.rt).expiry.limit()
    }

    /// Returns `f` of the open transaction, `None` once it has ended.
    #[cfg(any(test, feature = "testing"))]
    pub(super) fn with_open<T>(&self, f: impl FnOnce(&Txn) -> T) -> Option<T> {
        let tx = {
            let mut h = self.settled();
            match std::mem::replace(&mut h.state, State::Running) {
                State::Open(tx) => tx,
                other => {
                    h.state = other;
                    return None;
                }
            }
        };
        let found = f(&tx);
        self.put(tx);
        Some(found)
    }

    /// Returns whether the engine ended the transaction with a serialization failure.
    pub(super) fn serialization_failed(&self) -> bool {
        matches!(&self.held.lock(&self.rt).state, State::Ended(e) if e.is_serialization())
    }

    /// Abort the transaction when it is open and past a limit at `now`, as `engine` abandons a
    /// call's transaction, the slot's lock not held while it does. Returns whether to watch it
    /// still, and when it next passes a limit.
    fn reap(&self, engine: &Engine<R>, now: Instant) -> Watched {
        let (tx, cause) = {
            let mut h = self.held.lock(&self.rt);
            match h.state {
                State::Open(_) => {}
                State::Running => return Watched::Due(None),
                State::Ending | State::Ended(_) | State::Closed => return Watched::Done,
            }
            let Some(cause) = h.expiry.passed(now) else {
                return Watched::Due(h.expiry.due());
            };
            let State::Open(tx) = std::mem::replace(&mut h.state, State::Ending) else {
                unreachable!("the state was open under the same lock");
            };
            (tx, cause)
        };
        let ending = Ending { slot: self, engine };
        let ended = engine.abandon_expired(self.id, tx, cause.clone());
        {
            let mut h = self.held.lock(&self.rt);
            match ended {
                Ok(Ok(_)) => h.state = State::Ended(cause),
                Ok(Err(failed)) => {
                    h.state = State::Ended(cause);
                    h.unrecorded = Some(failed);
                }
                Err(tx) => h.state = State::Open(tx),
            }
        }
        drop(ending);
        Watched::Done
    }
}

/// The reaper's end of a transaction. As it drops, it wakes the threads that wait for it; when the
/// fatal I/O failure that stopped the database unwinds it, the transaction ended with that.
struct Ending<'s, R: Runtime> {
    slot: &'s Slot<R>,
    engine: &'s Engine<R>,
}

impl<R: Runtime> Drop for Ending<'_, R> {
    fn drop(&mut self) {
        let mut h = self.slot.held.lock(&self.slot.rt);
        if matches!(h.state, State::Ending) {
            let failed = self.engine.failed_storage();
            h.state = State::Ended(failed.unwrap_or_else(Error::closed));
        }
        for t in h.waiting.drain(..) {
            self.slot.rt.unpark(t);
        }
    }
}

/// What the reaper found of a transaction.
enum Watched {
    /// It is ended, or the engine is closed.
    Done,
    /// It is open, passing a limit at the instant given, or held by a call, which arms the reaper
    /// again as it puts it back.
    Due(Option<Instant>),
}

/// A transaction taken from its slot for a call, put back when dropped unconsumed, as a call
/// that unwinds drops it.
pub(super) struct Lent<R: Runtime> {
    slot: Arc<Slot<R>>,
    tx: Option<Box<Txn>>,
}

impl<R: Runtime> Lent<R> {
    pub(super) fn new(slot: &Arc<Slot<R>>, tx: Box<Txn>) -> Lent<R> {
        Lent {
            slot: slot.clone(),
            tx: Some(tx),
        }
    }

    pub(super) fn txn(&self) -> &Txn {
        self.tx
            .as_ref()
            .expect("a lent transaction is held until consumed")
    }

    /// Returns the transaction, which its slot no longer gets back.
    pub(super) fn consume(mut self) -> Box<Txn> {
        self.tx
            .take()
            .expect("a lent transaction is held until consumed")
    }
}

impl<R: Runtime> Drop for Lent<R> {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            self.slot.put(tx);
        }
    }
}

/// The thread ending each interactive transaction at the limit it passes while no call of it
/// runs, releasing its locks and its snapshot then.
pub(super) struct Reaper<R: Runtime> {
    rt: R,
    engine: Lock<GatedWeak<Engine<R>>>,
    control: Lock<Control<R>>,
    daemon: Arc<Daemon<R>>,
}

struct Control<R: Runtime> {
    slots: Vec<Weak<Slot<R>>>,
    /// When the thread looks at the transactions next, `None` while it looks or while none
    /// passes a limit.
    until: Option<Instant>,
}

impl<R: Runtime> Reaper<R> {
    pub(super) fn new(rt: R, standstill: &Arc<Standstill>) -> Arc<Reaper<R>> {
        Arc::new(Reaper {
            control: Lock::ranked(
                crate::ranks::REAPER,
                Control {
                    slots: Vec::new(),
                    until: None,
                },
            ),
            engine: Lock::new(GatedWeak::new()),
            daemon: Daemon::changing(rt.clone(), Role::Reaper, standstill),
            rt,
        })
    }

    /// Abort transactions through `engine`, the engine whose transactions the reaper watches.
    pub(super) fn start(&self, engine: GatedWeak<Engine<R>>) {
        *self.engine.lock(&self.rt) = engine;
    }

    /// Watch `slot`, when its transaction has a limit, starting the thread unless it runs or has
    /// been stopped.
    fn watch(self: &Arc<Self>, slot: &Arc<Slot<R>>) {
        let Some(at) = slot.held.lock(&self.rt).expiry.due() else {
            return;
        };
        if self.daemon.stopped() {
            return;
        }
        self.control.lock(&self.rt).slots.push(Arc::downgrade(slot));
        let me = self.clone();
        self.daemon.start(move |run| me.run(run));
        self.look_by(at);
    }

    /// Look at the transactions by `at`.
    fn look_by(&self, at: Instant) {
        let mut c = self.control.lock(&self.rt);
        if c.until.is_some_and(|u| u <= at) {
            return;
        }
        c.until = Some(at);
        self.daemon.poke();
    }

    /// Stop the thread and wait for it to return, unless it is the calling thread. No later
    /// watch starts it again.
    pub(super) fn stop(&self) {
        self.daemon.stop();
    }

    /// Look at the transactions each time the instant to look next comes, until stopped.
    fn run(&self, run: &mut Running<R>) {
        while self.wait(run) {
            self.reap();
        }
    }

    /// Wait until the instant to look at the transactions next. Returns `false` once stopped.
    fn wait(&self, run: &mut Running<R>) -> bool {
        let mut armed = None;
        loop {
            run.poll();
            if run.stopped() {
                return false;
            }
            let until = self.control.lock(&self.rt).until;
            if until.is_some_and(|at| run.now() >= at) {
                return true;
            }
            if until != armed {
                if let Some(at) = until {
                    run.timer(at);
                }
                armed = until;
            }
            run.park();
        }
    }

    /// End each watched transaction past a limit, and look next when the first of the others
    /// passes one.
    fn reap(&self) {
        let slots: Vec<Arc<Slot<R>>> = {
            let mut c = self.control.lock(&self.rt);
            c.until = None;
            c.slots.iter().filter_map(Weak::upgrade).collect()
        };
        let Some(engine) = self.engine.lock(&self.rt).upgrade() else {
            return;
        };
        let engine = engine.enter();
        let now = self.rt.now();
        let mut next: Option<Instant> = None;
        let mut done = Vec::new();
        for slot in &slots {
            match slot.reap(&engine, now) {
                Watched::Done => done.push(Arc::as_ptr(slot)),
                Watched::Due(at) => next = next.into_iter().chain(at).min(),
            }
        }
        let mut c = self.control.lock(&self.rt);
        c.slots
            .retain(|s| s.strong_count() > 0 && !done.contains(&s.as_ptr()));
        c.until = c.until.into_iter().chain(next).min();
    }
}

#[cfg(test)]
#[path = "tests/expiry.rs"]
mod tests;

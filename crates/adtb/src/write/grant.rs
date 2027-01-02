use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Waker;

use crate::exec::{self, Budget, Caller, Declined, Entry, Priority, Quota, Requested, Turn};
use crate::runtime::{Instant, Runtime};

use crate::mvcc::{Conflict, Gate, Waits, Watch, Xid};
use crate::ranks;

use super::{Bounds, Database, Error, OnWait, Stop, Txn, Underway};

/// What a call asks of the query memory budget besides its place in the queue: the budget a
/// bundle states for its calls, when the call is a bundle's.
#[derive(Clone, Debug, Default)]
pub(crate) struct Ask {
    bundle: Option<(Arc<str>, Share)>,
    /// It asks nothing and waits for nothing: the ask of a call that stops others, which may hold
    /// the whole budget.
    pub(crate) outside: bool,
}

/// The largest fraction of the query memory budget a bundle's running calls may hold together,
/// and the most worker threads they may occupy, each unbounded when `None`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Share {
    memory: Option<exec::F64>,
    workers: Option<usize>,
}

impl Share {
    /// Returns the share of `memory`, a fraction in `(0, 1]`, and `workers`, at least one.
    pub(crate) fn new(memory: Option<f64>, workers: Option<usize>) -> Share {
        Share {
            memory: memory.map(exec::F64::new),
            workers,
        }
    }

    pub(crate) fn memory(self) -> Option<f64> {
        self.memory.map(exec::F64::get)
    }

    pub(crate) fn workers(self) -> Option<usize> {
        self.workers
    }
}

impl Ask {
    /// Returns the ask of a call of bundle `name`, which states `share`.
    pub(crate) fn bundle(name: &str, share: Share) -> Ask {
        let bounded = share.memory.is_some() || share.workers.is_some();
        Ask {
            bundle: bounded.then(|| (Arc::from(name), share)),
            ..Ask::default()
        }
    }
}

/// The most the last run of statements to end held of its grant at once, and the bytes it
/// spilled.
#[derive(Debug, Default)]
pub(super) struct Charged {
    peak: AtomicUsize,
    spilled: AtomicUsize,
}

/// What notes the peak and spill of a run's grant once the run ends, and counts the grant as
/// held by the run's transaction in the waits until then.
pub(super) struct PeakNoted<'d, R: Runtime> {
    charged: &'d Charged,
    grant: Arc<exec::Grant>,
    held: Option<(&'d Waits<R>, Xid)>,
    /// The transaction whose statement waits for this run, of the other, to end, in the waits until
    /// then.
    caller: Option<(&'d Waits<R>, Xid, Xid)>,
    _running: Underway,
}

impl<R: Runtime> Drop for PeakNoted<'_, R> {
    fn drop(&mut self) {
        if let Some((waits, x)) = self.held {
            waits.released_grant(x);
        }
        if let Some((waits, caller, called)) = self.caller {
            waits.returned(caller, called);
        }
        self.charged
            .peak
            .store(self.grant.peak(), Ordering::Release);
        self.charged
            .spilled
            .store(self.grant.spilled(), Ordering::Release);
    }
}

/// What a statement the engine runs itself takes its memory from.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Charge<'a> {
    /// The grant of the call it runs for.
    Call(&'a Arc<exec::Grant>),
    /// A grant from the budget.
    Own,
}

/// Returns a grant of no limit.
pub(super) fn unbounded() -> Arc<exec::Grant> {
    outside(usize::MAX)
}

/// Returns a grant of `bytes` outside the query memory budget.
fn outside(bytes: usize) -> Arc<exec::Grant> {
    Budget::new(bytes)
        .admit(bytes)
        .expect("a budget admits its whole limit")
}

impl<R: Runtime> Database<R> {
    /// Returns a grant outside the query memory budget, of the per-query bound, for work
    /// that may wait for none.
    pub(crate) fn engine_grant(&self) -> Arc<exec::Grant> {
        outside(self.grant)
    }

    /// Returns the grant `charge` names, waiting in the budget's queue as `stop` says. Fail with
    /// `Cancelled` once the engine closes.
    pub(crate) fn charge(
        &self,
        charge: Charge<'_>,
        stop: &Stop,
    ) -> Result<Arc<exec::Grant>, Error> {
        match charge {
            Charge::Call(grant) => Ok(grant.clone()),
            Charge::Own => {
                let began = self.rt.now();
                self.admit_grant(Priority::AdHoc, began, None, stop)
            }
        }
    }

    /// Returns `bounds` with its grant, else one admitted from the budget for the statements of
    /// `tx`, and what notes the grant's peak once the statements end, which counts them as run by
    /// the calling thread until then.
    pub(super) fn granted(
        &self,
        tx: &Txn,
        bounds: Bounds,
    ) -> Result<(Bounds, PeakNoted<'_, R>), Error> {
        let running = self.running_statement(tx.xid());
        let grant = self.grant_of(tx, &bounds)?;
        let waits = self.session.waits();
        let caller = tx
            .xid()
            .zip(self.calling_transaction())
            .map(|(me, caller)| {
                waits.calls(caller, me);
                (waits, caller, me)
            });
        let held = tx.xid().map(|x| {
            waits.holds_grant(x);
            (waits, x)
        });
        let noted = PeakNoted {
            charged: &self.charged,
            grant: grant.clone(),
            held,
            caller,
            _running: running,
        };
        let bounds = Bounds {
            grant: Some(grant),
            ..bounds
        };
        Ok((bounds, noted))
    }

    /// Returns the most the last run of statements to end held of its grant at once, and the
    /// bytes it spilled.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn charged(&self) -> (usize, usize) {
        let c = &self.charged;
        (
            c.peak.load(Ordering::Acquire),
            c.spilled.load(Ordering::Acquire),
        )
    }

    /// Returns the bytes the grants now admitted hold and how many calls wait for one.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn granted_and_waiting(&self) -> (usize, usize) {
        (self.budget.granted(), self.budget.waiting())
    }

    /// Returns the grant of `bounds`, else one admitted from the budget for the engine's reads in
    /// `tx`, waiting in the queue until the cancel or deadline of `bounds` stops it.
    pub(crate) fn grant_of(&self, tx: &Txn, bounds: &Bounds) -> Result<Arc<exec::Grant>, Error> {
        match &bounds.grant {
            Some(g) => Ok(g.clone()),
            None => {
                let own = bounds.wait.parks()?;
                let stop = Stop::of(bounds, None, OnWait::Park(own));
                self.admit_grant(Priority::AdHoc, tx.began(), tx.xid(), &stop)
            }
        }
    }

    /// Returns a grant of the database's per-call memory from its budget for work of the engine's
    /// own, of `priority` whose transaction began at `began`, blocking the calling thread while it
    /// waits in the budget's queue. A transaction `me` waits there, in the waits, for every
    /// transaction holding a grant, and one of those that waits for `me` is refused with a
    /// deadlock. Fail with what stops `stop`, and with `Cancelled` once the engine closes,
    /// leaving the queue.
    pub(crate) fn admit_grant(
        &self,
        priority: Priority,
        began: Instant,
        me: Option<Xid>,
        stop: &Stop,
    ) -> Result<Arc<exec::Grant>, Error> {
        let entry = Entry {
            caller: Caller::Engine,
            priority,
            rank: u8::MAX,
            start: began,
            bytes: 0,
            deadline: None,
        };
        self.admit_entry(&entry, &Ask::default(), me, stop)
    }

    /// Returns a grant of the database's per-call memory for the call `entry` describes, of
    /// transaction `me`, waiting in the budget's queue as [`Database::admit_grant`] does. A call
    /// the program's code makes within work of this thread is refused where it would wait.
    pub(crate) fn admit_entry(
        &self,
        entry: &Entry,
        ask: &Ask,
        me: Option<Xid>,
        stop: &Stop,
    ) -> Result<Arc<exec::Grant>, Error> {
        let ticket = match self.request_grant(entry, Turn::First, ask)? {
            Requested::Granted(g) => return Ok(g),
            Requested::Queued(t) => t,
        };
        self.outside_own_work("query memory, of which none is free,")?;
        let waits = self.session.waits();
        let _queued = me.map(|x| {
            waits.queued(x);
            Queued { waits, me: x }
        });
        stop.wait.parks()?;
        loop {
            if let Some(g) = ticket.poll(Waker::noop()) {
                return Ok(g);
            }
            if let Some(x) = me {
                waits.break_cycle(x);
            }
            self.pause(stop, "query memory")?;
        }
    }

    /// Register `waker` to be woken once transaction `on` has ended, as
    /// [`crate::mvcc::Waits::watch`] does. `me` is the waiting transaction, if it has an xid,
    /// waiting to write a version of heap `heap`.
    pub(crate) fn watch(
        &self,
        me: Option<Xid>,
        on: Xid,
        heap: u32,
        waker: &Waker,
    ) -> Result<Watch, Conflict> {
        self.session.waits().watch(me, on, heap, waker)
    }

    /// Register `waker` to be woken once `gate` has ended, as
    /// [`crate::mvcc::Waits::watch_gate`] does.
    pub(crate) fn watch_gate(&self, me: Option<Xid>, gate: Gate, waker: &Waker) -> Watch {
        self.session.waits().watch_gate(me, gate, waker)
    }

    /// Register `waker` to be woken once `on` has ended, as
    /// [`crate::mvcc::Waits::watch_as_reader`] does.
    pub(crate) fn watch_as_reader(&self, on: Xid, waker: &Waker) -> Watch {
        self.session.waits().watch_as_reader(on, waker)
    }

    /// Withdraw the registration of `waker` on `on` made as `me`, if `on` has not ended.
    pub(crate) fn withdraw(&self, me: Option<Xid>, on: Xid, waker: &Waker) {
        self.session.waits().withdraw(me, on, waker);
    }

    /// Record transaction `me` as waiting in the budget's queue, as [`Database::admit_grant`]
    /// does, until [`Database::left_grant_queue`] or its end.
    pub(crate) fn queued_for_grant(&self, me: Xid) {
        self.session.waits().queued(me);
    }

    pub(crate) fn left_grant_queue(&self, me: Xid) {
        self.session.waits().left_queue(me);
    }

    /// Request a grant of the database's per-call memory for the call `entry` describes, its
    /// `turn`th, asking `ask` of the budget: one outside it, at once, when `ask` is so.
    ///
    /// Fail, queueing nothing, with `Overloaded` when the budget's queue is full, or on a first
    /// turn the caller's share of it, and with the statement limit of the most bytes a call may
    /// wait with when it holds more.
    ///
    /// Precondition: the calling thread does not hold the bundle writer lock, which the holder of
    /// a grant may wait for.
    pub(crate) fn request_grant(
        &self,
        entry: &Entry,
        turn: Turn,
        ask: &Ask,
    ) -> Result<Requested, Error> {
        assert!(
            !ranks::BUNDLE_WRITER.held_here(),
            "a grant of the query memory budget is asked for under the bundle writer lock"
        );
        if ask.outside {
            return Ok(Requested::Granted(self.engine_grant()));
        }
        let quota = ask.bundle.as_ref().map(|(name, share)| {
            let bytes = self.quota_bytes(*share);
            Quota::new(self.budget.bundle(name), bytes, share.workers)
        });
        self.budget
            .request(entry, turn, self.grant, quota)
            .map_err(|r| match r {
                Declined::Overloaded => Error::Exec(exec::Error::Overloaded),
                Declined::TooLarge { most } => past(most),
            })
    }

    /// Returns the grant each call of a bundle stating `share` takes, `None` for a call of no
    /// bundle: the per-query bound, cut to the bundle's memory quota when smaller.
    pub(crate) fn call_grant(&self, share: Option<Share>) -> usize {
        share
            .and_then(|s| self.quota_bytes(s))
            .map_or(self.grant, |b| b.min(self.grant))
    }

    /// Returns the bytes of the budget the memory fraction of `share` allows, if it states one.
    fn quota_bytes(&self, share: Share) -> Option<usize> {
        let limit = self.budget.limit();
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "permanent: a share in (0, 1] of the budget is at most the budget"
        )]
        share.memory().map(|m| (m * limit as f64) as usize)
    }

    /// Refuse a call that would hold `bytes` while it waits with the statement limit of the most a
    /// call may wait with when they pass it.
    pub(crate) fn may_wait(&self, bytes: usize) -> Result<(), Error> {
        let most = self.largest_call();
        if bytes > most {
            return Err(past(most));
        }
        Ok(())
    }

    /// Returns room for a message of `connection` of `role` to decode, `waker` told when its
    /// turn in line comes.
    pub(crate) fn allotment(&self, role: i64, connection: u64, waker: &Waker) -> exec::Allotment {
        exec::Allotment::new(&self.budget, role, connection, waker)
    }

    /// Returns the most bytes a call may wait with.
    fn largest_call(&self) -> usize {
        self.budget.largest_call()
    }
}

/// Returns the refusal of a call that asks more than `limit` bytes.
fn past(limit: usize) -> Error {
    Error::Exec(exec::Error::StatementLimit(exec::Exceeded::Memory {
        limit,
    }))
}

/// A transaction's place in the waits while it waits in the budget's queue.
struct Queued<'w, R: Runtime> {
    waits: &'w Waits<R>,
    me: Xid,
}

impl<R: Runtime> Drop for Queued<'_, R> {
    fn drop(&mut self) {
        self.waits.left_queue(self.me);
    }
}

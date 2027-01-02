//! How a request of a role session ends. A request owes one answer from its submit, and with it
//! its row of the audit, the outcome of its request number and what it leaves its transaction.
//! Its [`Ending`] is decided once, under the lock its owner's requests take, so a request to stop
//! it either is the ending or changes nothing of it, and every one of the four states the same.
//! One that has not started is answered as its owner asks, and its ending follows.

use std::collections::VecDeque;
use std::sync::{Arc, Weak};
use std::task::Waker;
use std::time::Duration;

use adtb_sys::lock::Lock;
use adtb_wire::wire;

use crate::api::entered::{Enters, Handle, RETRY, WeakHandle};
use crate::catalog::saturated;
use crate::exec::{self, Grant, Refusal, Refused as Unqueued, Resumable, Step, Stopped, Val};
use crate::runtime::{Clock, FatalIo, Runtime};
use crate::write::Txn;

use super::super::carried::Carrying;
use super::super::door::Entrance;
use super::super::expiry::Lent;
use super::super::{
    CancelToken, Closes, Entered, Error, Limit, Position, RejectReason, RetryReason, TxnId,
    Unreturned,
};
use super::activity::{Facts, Wait};
use super::requests::Runs;
use super::result::{Completion, Kept, Layout, ResultBatch};
use super::session::RoleSession;
use super::store::{self, Changes};
use super::tables::{CallOrigin, CommitBy, Tables, service};
use super::task::Observation;
use super::transaction::{Claim, Open};

/// A call as the audit states it, but for its outcome.
pub(super) struct CallRow {
    pub(super) role: String,
    pub(super) caller: Val,
    pub(super) origin: CallOrigin,
    /// The hash of its arguments, `None` until they are known.
    pub(super) args: Option<[u8; 32]>,
}

impl CallRow {
    /// Returns the row of a call of `origin` by `session`, for the role's own principal.
    pub(super) fn new<R: Runtime>(
        session: &RoleSession<R>,
        origin: CallOrigin,
    ) -> Result<CallRow, Error> {
        let e = session.engine.upgrade().ok_or_else(Error::closed)?;
        Ok(CallRow {
            role: session.name.clone(),
            caller: service(e.enter().schema(), &session.name),
            origin,
            args: None,
        })
    }

    /// Returns the answer to a request its submit refuses with `refused`, once its row is written:
    /// a `Denied` row for a lack of privilege, a `Call` row for text or a call that was checked,
    /// and none for any other.
    pub(super) fn refuse<R: Runtime>(&self, handle: &Handle<R>, refused: GateRefusal) -> Error {
        let GateRefusal { error, checked } = refused;
        if !checked && !is_denied(&error) {
            return error;
        }
        let e = match handle.within() {
            Ok(e) => e,
            Err(closed) => return closed,
        };
        let error = unjudged(&e, error);
        self.write(&e, Some(&error), None).err().unwrap_or(error)
    }

    /// Record the call, in a transaction of its own charged to `grant`: a refusal for a lack of
    /// privilege as a `Denied` row, any other end as a `Call` row. A mark on the audit, found
    /// before or by the write, leaves the row unwritten and the call's answer standing.
    fn write<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        failed: Option<&Error>,
        grant: Option<&Arc<Grant>>,
    ) -> Result<(), Error> {
        let denied = failed.is_some_and(is_denied);
        e.audit_unless_marked(|| {
            let seq = if denied { None } else { Some(e.audit_seq()?) };
            store::run_under(e, true, grant, &mut |e, _, id, changes| {
                let t = Tables::new(e.schema(), id, grant);
                let Some(seq) = seq else {
                    return t.audit_denied(e, changes, self);
                };
                changes.insert(t.audit_relation(), t.call_row(e, seq, self, failed)?);
                Ok(())
            })
        })
    }

    /// Add the row of the call, which succeeded, to `tx`, its transaction `id`, before its commit,
    /// charged to `grant`.
    fn write_in<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        id: TxnId,
        tx: &Txn,
        grant: Option<&Arc<Grant>>,
    ) -> Result<(), Error> {
        let seq = e.audit_seq()?;
        let t = Tables::new(e.schema(), id, grant);
        let mut changes = Changes::default();
        changes.insert(t.audit_relation(), t.call_row(e, seq, self, None)?);
        (changes.apply(e, tx, grant, e.waited())).map_err(|error| e.write_error(id, error))
    }
}

/// Why the gate refuses a request, and whether it was checked, which the audit records.
#[derive(Debug)]
pub(super) struct GateRefusal {
    pub(super) error: Error,
    pub(super) checked: bool,
}

impl GateRefusal {
    pub(super) fn checked(error: Error) -> GateRefusal {
        GateRefusal {
            error,
            checked: true,
        }
    }
}

impl From<Error> for GateRefusal {
    fn from(error: Error) -> GateRefusal {
        GateRefusal {
            error,
            checked: false,
        }
    }
}

/// Returns `err`, a refusal of the gate, or that of a database quarantined whole in place of a lack
/// of privilege, which its grants cannot show.
pub(super) fn unjudged<R: Runtime>(e: &Entered<'_, R>, err: Error) -> Error {
    match e.refusal() {
        Some(quarantined) if is_denied(&err) => quarantined,
        _ => err,
    }
}

/// Returns whether `err` refuses a call for a lack of privilege, that of a request sent again whose
/// role may not read its reply among them.
pub(super) fn is_denied(err: &Error) -> bool {
    matches!(
        err,
        Error::Rejected {
            reason: RejectReason::Denied { .. }
                | RejectReason::RequestCommitted {
                    unreturned: Unreturned::NotPermitted,
                    ..
                }
        }
    )
}

/// How a request ended, which its transaction, its number and its answer take from the one value.
/// Only [`Due`] makes one.
pub(super) struct Reply(Result<Completion, Error>);

impl Reply {
    pub(super) fn get(&self) -> &Result<Completion, Error> {
        &self.0
    }
}

/// What a request owes until it is answered. Dropped before, as a fatal I/O failure unwinds, it
/// answers with that failure; dropped before otherwise, it panics.
pub(super) struct Due<R: Runtime> {
    engine: WeakHandle<R>,
    shared: Arc<Shared<R>>,
    /// The row of a role's call.
    row: Option<CallRow>,
    /// The number of a request that runs under one.
    runs: Option<Runs<R>>,
    /// The interactive transaction the request is a call of, and what the call carries of it from
    /// its first statement.
    open: Option<Arc<Open<R>>>,
    pub(super) carrying: Option<Carrying>,
    /// Whether it ends with no result, so none is left to send.
    pub(super) resultless: bool,
    answered: bool,
}

impl<R: Runtime> Due<R> {
    /// Decide that the request ends as `reply` says, or as its owner asked before. No request of
    /// its owner replaces the reply of one whose transaction has ended or may have committed.
    fn decide(&self, reply: Result<Completion, Error>) -> Reply {
        self.shared.defer(|s| {
            let asked = s.request.filter(|_| !s.fixed && !s.committing);
            let reply = asked.map_or(reply, |r| Err(r.error())).map_err(served);
            s.decided = true;
            s.kept = reply.is_ok();
            s.provisional = matches!(reply, Ok(Completion::Provisional { .. }));
            (Reply(reply), [None, None])
        })
    }

    /// Decide that the request `due` ends as `completion` and write its row of the audit, charged to
    /// `grant`. Fail, leaving the request to end so, when its owner asked it to stop before or its
    /// row fails.
    pub(super) fn end(
        due: &mut Option<Due<R>>,
        e: &Entered<'_, R>,
        completion: Completion,
        grant: Option<&Arc<Grant>>,
    ) -> Result<Ending<R>, Error> {
        let owes = due.as_ref().expect("a request ends once");
        let reply = owes.decide(Ok(completion));
        reply.0.as_ref().map_err(Error::clone)?;
        if let Some(row) = &owes.row {
            row.write(e, None, grant)?;
        }
        let due = due.take().expect("a request ends once");
        Ok(Ending { due, reply })
    }

    /// Leave the request's transaction what its call carries, end its number and answer it.
    fn give(&mut self, reply: &Reply) {
        self.answered = true;
        if let Some(runs) = self.runs.take() {
            runs.ended(reply);
        }
        if let (Some(open), Some(carrying)) = (&self.open, self.carrying.take()) {
            open.leave(carrying, reply);
        }
        self.shared.defer(|s| {
            s.produced |= self.resultless;
            s.abandoned &= !self.resultless;
            s.settle(reply.0.clone().unwrap_or_else(Completion::Failed));
            if matches!(s.request.take(), Some(Request::Idle(_) | Request::Drop)) {
                s.abandon();
            }
            ((), s.wakers())
        });
    }
}

impl<R: Runtime> Drop for Due<R> {
    fn drop(&mut self) {
        if self.answered {
            return;
        }
        assert!(std::thread::panicking(), "a request is answered");
        let engine = self.engine.upgrade();
        let failure = engine.and_then(|e| e.enter().failed_storage());
        let reply = self.decide(Err(failure.unwrap_or_else(Error::closed)));
        self.give(&reply);
    }
}

/// How a request ended, decided and its row of the audit written: its reply with the outcome of its
/// request number and what it leaves its transaction.
#[must_use]
pub(super) struct Ending<R: Runtime> {
    due: Due<R>,
    reply: Reply,
}

impl<R: Runtime> Ending<R> {
    /// End the request, leaving its transaction the `carrying` its statements ran with. Keep the
    /// wakers to wake for [`Shared::notify`].
    pub(super) fn answer(mut self, carrying: Option<Carrying>) {
        self.due.carrying = carrying;
        self.due.give(&self.reply);
    }
}

/// A request from its submit to its end, and what its call holds meanwhile.
pub(super) struct Owed<R: Runtime> {
    engine: WeakHandle<R>,
    close: Closes,
    pub(super) shared: Arc<Shared<R>>,
    /// `None` once the request has ended, and while its statements run.
    pub(super) due: Option<Due<R>>,
    /// The request's claim on its interactive transaction.
    pub(super) claim: Option<Claim<R>>,
    pub(super) grant: Option<Arc<Grant>>,
    /// What stopped the request, while its audit row waits.
    stopping: Option<Error>,
    /// How a step that begins a transaction comes to the engine, its place kept while it waits.
    entrance: Entrance<R>,
    /// The engine that admitted the request, by its generation, or the one its row of the audit
    /// waits for once it is stopped.
    generation: u64,
}

impl<R: Runtime> Owed<R> {
    pub(super) fn new(
        handle: &Handle<R>,
        shared: Arc<Shared<R>>,
        row: Option<CallRow>,
        runs: Option<Runs<R>>,
        claim: Option<Claim<R>>,
    ) -> Owed<R> {
        let engine = handle.downgrade();
        Owed {
            close: handle.enter().close.clone(),
            due: Some(Due {
                engine: engine.clone(),
                shared: shared.clone(),
                row,
                runs,
                open: claim.as_ref().map(|c| c.open().clone()),
                carrying: None,
                resultless: false,
                answered: false,
            }),
            engine,
            shared,
            claim,
            grant: None,
            stopping: None,
            entrance: Entrance::beginning(),
            generation: handle.enter().generation,
        }
    }

    /// Returns what stopped the request before, else the error of a stop for `why`.
    fn stopped_for(&mut self, why: Stopped) -> Error {
        self.stopping.take().unwrap_or_else(|| stopped(why))
    }

    pub(super) fn engine(&self) -> Option<Handle<R>> {
        self.engine.upgrade()
    }

    /// Returns whether the request owes a row of the audit.
    pub(super) fn audited(&self) -> bool {
        self.due.as_ref().is_some_and(|d| d.row.is_some())
    }

    /// Returns what `judge` makes of the row of the audit the request owes, noting in it what it
    /// learns of the call, or `None` when it owes none.
    pub(super) fn judged<T>(&mut self, judge: impl FnOnce(&mut CallRow) -> T) -> Option<T> {
        self.due.as_mut()?.row.as_mut().map(judge)
    }

    /// Returns whether the commit of the request records its reply.
    pub(super) fn records(&self) -> bool {
        self.due.as_ref().is_some_and(|d| d.runs.is_some())
    }

    /// End the request as `completion`. Fail when it ends otherwise, as [`Due::end`] does.
    pub(super) fn succeed(
        &mut self,
        e: &Entered<'_, R>,
        completion: Completion,
    ) -> Result<(), Error> {
        Due::end(&mut self.due, e, completion, self.grant.as_ref())?.answer(None);
        Ok(())
    }

    /// Take the request's interactive transaction, as [`Open::take`] does. One that has ended is
    /// the reply, whatever the owner asked.
    pub(super) fn lent(&self, e: &Entered<'_, R>) -> Result<Lent<R>, Error> {
        let claim = self
            .claim
            .as_ref()
            .expect("a request of one holds its claim");
        (claim.open().take(e)).inspect_err(|_| self.shared.fix())
    }

    /// Commit `tx`, the transaction `id` of the request's attempt `attempts`, with the request's row
    /// of the audit and the record of its number, which holds `reply`. The `Commit` row states `by`
    /// for a request that is no call of a role. Returns the ending.
    ///
    /// On a failure `tx` is aborted: returns `Ok` with why once the abort is recorded, else `Err`
    /// with the abort record's failure.
    pub(super) fn commit(
        &mut self,
        e: &Entered<'_, R>,
        id: TxnId,
        tx: Txn,
        reply: Result<Vec<u8>, Error>,
        attempts: u32,
        by: &CommitBy<'_>,
    ) -> Result<Ending<R>, Result<Error, Error>> {
        let grant = self.grant.as_ref();
        let due = self.due.as_mut().expect("a request commits once");
        let marked = due.row.as_ref().and_then(|_| e.audit_unwritable());
        let written = match (&due.row, marked) {
            (Some(_), Some(marked)) if tx.wrote() => Err(marked),
            (Some(row), None) => row.write_in(e, id, &tx, grant),
            _ => Ok(()),
        }
        .and_then(|()| match &mut due.runs {
            Some(r) => r.record(e, id, &tx, reply?, attempts, grant),
            None => Ok(()),
        })
        .and_then(|()| self.shared.passes(|s| s.committing = true));
        if let Err(err) = written {
            return Err(e.abandon(id, tx, || err));
        }
        let at = match e.commit_by(id, tx, &due.by(by), grant) {
            Ok(at) => at,
            Err(ended) => {
                self.shared.state.lock(&self.shared.rt).committing = false;
                return Err(ended);
            }
        };
        due.row = None;
        let completion = Completion::Committed {
            position: Position::from(at),
            attempts,
            incomplete: false,
        };
        Due::end(&mut self.due, e, completion, None).map_err(Ok)
    }

    /// Commit `tx`, the transaction `id` the request only read in, as [`Owed::commit`] does.
    pub(super) fn commit_read(
        &self,
        e: &Entered<'_, R>,
        id: TxnId,
        tx: Txn,
        by: &CommitBy<'_>,
    ) -> Result<Position, Error> {
        let due = self.due.as_ref().expect("a read ends once");
        let done = e.commit_by(id, tx, &due.by(by), self.grant.as_ref());
        done.map(Position::from).map_err(|ended| {
            if ended.is_err() {
                self.shared.fix();
            }
            crate::write::either(ended)
        })
    }

    pub(super) fn take_grant(&mut self, grant: Arc<Grant>) {
        self.shared.defer(|s| {
            s.grant = Arc::downgrade(&grant);
            s.granted = true;
            s.waiting = None;
            ((), [None, None])
        });
        self.grant = Some(grant);
    }

    pub(super) fn give_back_grant(&mut self) {
        self.grant = None;
        self.shared.defer(|s| {
            s.released();
            ((), [None, None])
        });
    }

    /// Wake the wakers kept, once the close has ended while the engine closes.
    fn wake(&self) {
        let wakers = self.shared.deferred();
        let now = match self.close.lock(&self.shared.rt).as_mut() {
            Some(c) => {
                c.kept.extend(wakers);
                Vec::new()
            }
            None => wakers,
        };
        now.into_iter().for_each(Waker::wake);
    }
}

impl<R: Runtime> Due<R> {
    /// Returns whom the `Commit` row of the request's transaction states, `by` for a request that
    /// is no call of a role.
    fn by<'a>(&'a self, by: &CommitBy<'a>) -> CommitBy<'a> {
        self.row.as_ref().map_or(*by, |r| CommitBy {
            role: &r.role,
            caller: &r.caller,
            origin: &r.origin,
        })
    }
}

impl<R: Runtime> Drop for Owed<R> {
    /// Let go of the request's grant and output, then make its answer observable.
    fn drop(&mut self) {
        self.grant = None;
        self.due = None;
        self.shared.with(|s| {
            s.released();
            ((), [s.observer.take(), None])
        });
        self.shared.notify();
    }
}

/// What a request does in steps on the engine's workers.
pub(super) trait Doing: Send + 'static {
    type R: Runtime;

    fn owed(&mut self) -> &mut Owed<Self::R>;

    /// Run the request until it ends or waits. Returns `Done` once it was answered, and fails with
    /// what it is then answered.
    fn step(&mut self, e: &Entered<'_, Self::R>, waker: &Waker) -> Result<Step, Error>;

    /// Returns whether its next step may begin a transaction, being part of none.
    fn begins(&self) -> bool;

    /// Leave the queue for a grant, as a step that waits at the door does.
    fn leave_queue(&mut self) {}

    /// Withdraw the request's waker and end the transaction it holds. Returns the failure of the
    /// record of the abort.
    fn release(&mut self) -> Option<Error>;

    /// Returns `err`, a failure of the request, as its client is shown it.
    fn shown(&mut self, _: &Entered<'_, Self::R>, err: Error) -> Error {
        err
    }
}

/// A request as a call of the scheduler.
pub(super) struct Serving<D: Doing>(pub(super) D);

impl<D: Doing> Serving<D> {
    /// End the request as failed with `err`, its row of the audit written when `e` is given. The
    /// output of one that has ended is abandoned. Returns the failure it is answered with.
    fn fail(&mut self, e: Option<&Entered<'_, D::R>>, err: Error) -> Option<Error> {
        let record = self.0.release();
        if record.is_some() {
            self.0.owed().shared.fix();
        }
        let err = match (record, e) {
            (Some(record), _) => record,
            (None, Some(e)) => self.0.shown(e, err),
            (None, None) => err,
        };
        let owed = self.0.owed();
        let grant = owed.grant.clone();
        let err = err.within(grant.as_ref().map_or(usize::MAX, |g| g.limit()));
        let Some(mut due) = owed.due.take() else {
            return owed.shared.defer(|s| {
                s.abandon();
                (None, s.wakers())
            });
        };
        let mut reply = due.decide(Err(err));
        if let (Some(e), Some(row)) = (e, due.row.take())
            && let Err(err) = row.write(e, reply.0.as_ref().err(), owed.grant.as_ref())
        {
            reply = Reply(Err(served(err)));
        }
        if let Err(Error::Rejected {
            reason: RejectReason::Violated { .. },
        }) = &reply.0
        {
            let mut s = owed.shared.state.lock(&owed.shared.rt);
            s.reply = grant.map(|_grant| Kept {
                _grant,
                _call: s.facts.upgrade(),
            });
            s.waiting = Some(Wait::Report);
        }
        due.give(&reply);
        reply.0.err()
    }

    /// End the request as failed with `err`, which kept it out of the engine, unless `kept`, what
    /// stopped it before, is its reply whatever its owner asks.
    fn unentered(&mut self, kept: Option<Error>, err: Error) {
        let shared = &self.0.owed().shared;
        let fixed = shared.state.lock(&shared.rt).fixed;
        self.fail(None, kept.filter(|_| fixed).unwrap_or(err));
    }

    /// End a request its submit refuses with `err` once it has a number or a row to answer for.
    /// Returns the answer.
    pub(super) fn refuse(mut self, handle: &Handle<D::R>, err: Error) -> Error {
        let failed = match handle.within() {
            Ok(e) => self.fail(Some(&e), err),
            Err(closed) => self.fail(None, closed),
        };
        failed.expect("a refused request ends as failed")
    }
}

impl<D: Doing> Resumable for Serving<D> {
    fn run(&mut self, waker: &Waker) -> Step {
        let handle = self.0.owed().engine();
        let begins = self.0.begins() && self.0.owed().stopping.is_none();
        let mut passing = Entrance::within();
        let owed = self.0.owed();
        let entrance = if begins {
            &mut owed.entrance
        } else {
            &mut passing
        };
        let entered = (handle.as_ref()).map_or_else(|| Err(Error::closed()), |h| h.step(entrance));
        let step = match entered {
            Ok(Some(e)) if e.generation != owed.generation => {
                let err = owed.stopped_for(Stopped::ShutDown);
                self.fail(Some(&e), err);
                Step::Done
            }
            Ok(Some(e)) => {
                let owed = self.0.owed();
                owed.shared.resumed();
                let done = match owed.stopping.take() {
                    Some(err) => Err(err),
                    None => self.0.step(&e, waker),
                };
                done.unwrap_or_else(|err| {
                    self.fail(Some(&e), err);
                    Step::Done
                })
            }
            Ok(None) => {
                if begins && handle.as_ref().is_some_and(|h| h.enter().door.is_shut()) {
                    self.0.leave_queue();
                    self.0.owed().give_back_grant();
                    self.0.owed().shared.waits(Wait::Switch);
                }
                return Step::WaitUntil(self.0.owed().shared.rt.now() + RETRY);
            }
            Err(err) => {
                let kept = self.0.owed().stopping.take();
                self.unentered(kept, err);
                Step::Done
            }
        };
        self.0.owed().shared.notify();
        step
    }

    /// End the request as stopped, in a later step while its audit row waits for the engine.
    fn stop(mut self: Box<Self>, why: Stopped) {
        let owed = self.0.owed();
        let err = owed.stopped_for(why);
        let (audited, admitted) = (owed.audited(), owed.generation);
        match owed
            .engine()
            .filter(|_| !matches!(why, Stopped::Refused(_)))
        {
            None => drop(self.fail(None, err)),
            Some(handle) => match handle.step(&mut Entrance::within()) {
                Ok(Some(e)) => drop(self.fail(Some(&e), err)),
                Ok(None)
                    if audited
                        && (why != Stopped::ShutDown || handle.enter().generation != admitted) =>
                {
                    let record = self.0.release();
                    let owed = self.0.owed();
                    if record.is_some() {
                        owed.shared.fix();
                    }
                    owed.give_back_grant();
                    let e = handle.enter();
                    let switches = e.door.is_shut();
                    let err = owed.shared.stopped(record.unwrap_or(err), switches);
                    owed.stopping = Some(err);
                    owed.generation = e.generation;
                    if owed.due.as_ref().is_none_or(|d| d.carrying.is_none()) {
                        owed.claim = None;
                    }
                    owed.wake();
                    return e.scheduler().resume(self);
                }
                unanswered => {
                    let ended = unanswered.err().unwrap_or_else(|| stopped(why));
                    self.unentered(Some(err), ended);
                }
            },
        }
        self.0.owed().wake();
    }

    fn fatal(mut self: Box<Self>, failure: FatalIo) {
        self.fail(None, Error::stopped(&failure));
        self.0.owed().wake();
    }
}

/// Why the task's owner asked it to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Request {
    Cancel,
    Idle(Duration),
    Drop,
    Terminate,
}

impl Request {
    pub(super) fn error(self) -> Error {
        match self {
            Request::Cancel | Request::Drop => Error::rejected(RejectReason::Cancelled),
            Request::Terminate => Error::rejected(RejectReason::Terminated),
            Request::Idle(limit) => Error::Retry {
                reason: RetryReason::StreamIdle { limit },
            },
        }
    }
}

pub(super) enum Out {
    Layout(Arc<Layout>),
    Batch(ResultBatch),
}

/// What a task's handle and its call share.
#[derive(Default)]
pub(super) struct State {
    pub(super) out: VecDeque<Out>,
    /// What a request or a failure discarded, dropped once the lock is released: a batch may hold
    /// the last of its call's grant, whose release wakes a call that waits for one.
    discarded: VecDeque<Out>,
    /// The bytes of batches the call may still form.
    pub(super) room: usize,
    /// Set once the call has formed its last batch.
    pub(super) produced: bool,
    pub(super) drained: bool,
    settled: Option<Completion>,
    pub(super) request: Option<Request>,
    /// Set once the call starts: a request before then is its answer at once.
    pub(super) started: bool,
    /// Set while a text is checked: a request then waits for the check's outcome.
    pub(super) checking: bool,
    /// Set while the call commits, and once its commit may be durable: the reply is then the
    /// outcome of the commit.
    committing: bool,
    /// Set once the call's transaction has ended, or the record of its abort failed: the reply is
    /// then that failure.
    fixed: bool,
    /// Set once how the request ends is decided: a later request changes nothing of it.
    decided: bool,
    /// Set once the request ended without failing: a cancel leaves its output, any other request
    /// abandons it.
    kept: bool,
    /// Set once a call of an interactive transaction has run its statements: a cancel then abandons
    /// its output too and leaves its effects.
    provisional: bool,
    /// Set once the output of a committed or provisional call is abandoned, which marks its
    /// completion incomplete whenever it settles.
    abandoned: bool,
    /// The transport's waker, which wakes with the waking thread unmarked.
    pub(super) observer: Option<Waker>,
    /// The call's waker while it waits for capacity or the drain acknowledgement.
    pub(super) producer: Option<Waker>,
    pub(super) grant: Weak<Grant>,
    pub(super) facts: Weak<Facts>,
    /// Set while the call holds its grant, from its start until it is dropped.
    granted: bool,
    /// The grant of a call that violated a constraint, kept for the report.
    pub(super) reply: Option<Kept>,
    /// Wakers a step of the call notifies once it has left the engine.
    deferred: Vec<Waker>,
    /// What the call waits for, `None` while it runs a step or has returned.
    waiting: Option<Wait>,
    /// Set for a Begin, Commit or Rollback, which no request of the owner stops.
    control: bool,
}

impl State {
    /// Record that the call no longer holds its grant.
    pub(super) fn released(&mut self) {
        self.granted = false;
    }

    /// Settle the task with `c` unless it has settled, discarding unobserved batches of a
    /// failure.
    fn settle(&mut self, c: Completion) {
        if self.settled.is_some() {
            return;
        }
        if matches!(c, Completion::Failed(_)) {
            self.discard();
        }
        self.produced |= self.control || matches!(c, Completion::Failed(_));
        self.settled = Some(c);
        self.mark_abandoned();
    }

    /// Abandon the output of a committed or provisional call: discard unobserved batches and,
    /// when a batch is discarded or still to come, mark its completion incomplete, now or when it
    /// settles. A no-op once the output has been produced and drained.
    fn abandon(&mut self) {
        if self.drained && self.produced {
            return;
        }
        self.abandoned |= !self.out.is_empty() || !self.produced;
        self.discard();
        self.produced = true;
        self.mark_abandoned();
    }

    fn discard(&mut self) {
        self.discarded.append(&mut self.out);
    }

    fn mark_abandoned(&mut self) {
        if !self.abandoned {
            return;
        }
        match &mut self.settled {
            Some(
                Completion::Committed { incomplete, .. }
                | Completion::Provisional { incomplete, .. },
            ) => *incomplete = true,
            Some(
                Completion::Read { .. }
                | Completion::Begun { .. }
                | Completion::RolledBack
                | Completion::Failed(_),
            )
            | None => {}
        }
    }

    /// Returns the next observation of the task, taking the output it hands out, or `None` while
    /// there is none.
    pub(super) fn observed(&mut self) -> Option<Observation> {
        if let Some(o) = self.out.pop_front() {
            return Some(match o {
                Out::Layout(l) => Observation::Layout(l),
                Out::Batch(b) => Observation::Batch(b),
            });
        }
        let cut_short = matches!(
            self.settled,
            Some(
                Completion::Failed(_)
                    | Completion::Committed {
                        incomplete: true,
                        ..
                    }
            )
        );
        match &self.settled {
            Some(c) if cut_short && !self.granted => return Some(Observation::Done(c.clone())),
            Some(c) if self.drained && !self.granted => return Some(Observation::Done(c.clone())),
            _ => {}
        }
        // A task cut short settles once its call lets go of its grant, never through the end of
        // its batches.
        if self.produced && !self.drained && !cut_short {
            return Some(Observation::End);
        }
        None
    }

    pub(super) fn wakers(&mut self) -> [Option<Waker>; 2] {
        [self.observer.take(), self.producer.take()]
    }
}

pub(super) struct Shared<R: Runtime> {
    pub(super) rt: R,
    pub(super) state: Lock<State>,
}

impl<R: Runtime> Shared<R> {
    /// Returns what the handle and the call of a new task share, a Begin, Commit or Rollback when
    /// `control`.
    pub(super) fn new(rt: R, control: bool) -> Arc<Shared<R>> {
        let state = State {
            control,
            ..State::default()
        };
        Arc::new(Shared {
            rt,
            state: Lock::new(state),
        })
    }
}

/// What a call is doing.
pub(super) struct Observed {
    pub(super) started: bool,
    /// What it waits for.
    pub(super) waiting: Option<Wait>,
    /// The bytes of the grant it holds.
    pub(super) grant: usize,
}

impl<R: Runtime> Shared<R> {
    pub(super) fn observed(&self) -> Observed {
        let (started, waiting, grant) = {
            let s = self.state.lock(&self.rt);
            let grant = s.grant.upgrade();
            (s.started, s.waiting.clone(), grant)
        };
        Observed {
            started,
            waiting,
            grant: grant.map_or(0, |g| g.limit()),
        }
    }

    /// Returns whether the call has ended and its report holds its grant.
    pub(super) fn reports(&self) -> bool {
        self.state.lock(&self.rt).waiting == Some(Wait::Report)
    }

    /// Fail with what the call's owner asked, once it has asked the call to stop.
    pub(super) fn requested(&self) -> Result<(), Error> {
        self.passes(|_| {})
    }

    /// Decide that a call stopped with `err`, whose row of the audit waits for the engine, is
    /// answered so, or as its owner asked before. Answer it at once when it has not started, or
    /// when the engine `switches`; else its row commits first. Returns the answer.
    fn stopped(&self, err: Error, switches: bool) -> Error {
        self.defer(|s| {
            let asked = s.request.filter(|_| !s.fixed);
            let err = served(asked.map_or(err, Request::error));
            if !switches && (s.started || s.checking) {
                return (err, [None, None]);
            }
            s.fixed = true;
            s.settle(Completion::Failed(err.clone()));
            (err, s.wakers())
        })
    }

    /// Record that the reply is the failure met, whatever the call's owner asks.
    pub(super) fn fix(&self) {
        self.state.lock(&self.rt).fixed = true;
    }

    /// Record with `pass` that the call goes on, unless its owner has asked it to stop: then fail
    /// with what it asked.
    pub(super) fn passes(&self, pass: impl FnOnce(&mut State)) -> Result<(), Error> {
        let mut s = self.state.lock(&self.rt);
        if let Some(r) = s.request {
            return Err(r.error());
        }
        pass(&mut s);
        Ok(())
    }

    /// Record that the call waits for `wait`, keeping the instant it queued for its grant.
    pub(super) fn waits(&self, wait: Wait) {
        let mut s = self.state.lock(&self.rt);
        if !matches!(
            (&s.waiting, &wait),
            (Some(Wait::Admission { .. }), Wait::Admission { .. })
        ) {
            s.waiting = Some(wait);
        }
    }

    /// Record that the call runs a step, still queued for its grant if it was.
    fn resumed(&self) {
        let mut s = self.state.lock(&self.rt);
        if !matches!(s.waiting, Some(Wait::Admission { .. })) {
            s.waiting = None;
        }
    }

    /// Run `f` on the state, then wake the wakers it returns once the lock is released.
    pub(super) fn with<T>(&self, f: impl FnOnce(&mut State) -> (T, [Option<Waker>; 2])) -> T {
        let (t, wakers) = self.change(f);
        for w in wakers.into_iter().flatten() {
            w.wake();
        }
        t
    }

    /// Run `f` on the state, keeping the wakers it returns for [`notify`](Shared::notify).
    pub(super) fn defer<T>(&self, f: impl FnOnce(&mut State) -> (T, [Option<Waker>; 2])) -> T {
        self.change(|s| {
            let (t, wakers) = f(s);
            s.deferred.extend(wakers.into_iter().flatten());
            t
        })
    }

    /// Run `f` on the state, then drop what it discarded once the lock is released.
    fn change<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        let (t, discarded) = {
            let mut s = self.state.lock(&self.rt);
            let t = f(&mut s);
            (t, std::mem::take(&mut s.discarded))
        };
        drop(discarded);
        t
    }

    /// Wake the wakers [`defer`](Shared::defer) kept.
    fn notify(&self) {
        for w in self.deferred() {
            w.wake();
        }
    }

    /// Returns the wakers [`defer`](Shared::defer) kept, keeping none.
    fn deferred(&self) -> Vec<Waker> {
        std::mem::take(&mut self.state.lock(&self.rt).deferred)
    }

    /// Record the owner's request `r`, and stop the call unless it has committed, settled, or
    /// produced and drained its output: cancel its running statement through `token` and
    /// withdraw it from the scheduler. A call that committed keeps its output on a cancel. A Begin,
    /// Commit or Rollback only takes another step, in which a Begin finds its session terminated.
    pub(super) fn request(&self, admitted: &exec::Admitted<R>, r: Request, token: &CancelToken) {
        if self.state.lock(&self.rt).control {
            return admitted.waker().wake();
        }
        let stop = self.with(|s| {
            if (s.drained && s.produced) || (s.decided && !s.kept) {
                return (false, [None, None]);
            }
            if s.kept {
                if r != Request::Cancel || s.provisional {
                    s.abandon();
                    return (true, s.wakers());
                }
                return (false, [None, None]);
            }
            let r = *s.request.get_or_insert(r);
            if !s.started && !s.checking {
                s.settle(Completion::Failed(r.error()));
                return (true, s.wakers());
            }
            (!s.committing, [None, None])
        });
        if stop {
            if !self.state.lock(&self.rt).kept {
                token.cancel();
            }
            admitted.cancel();
        }
    }
}

/// Returns `e` as a server answers it: a call the closing database refused or stopped fails
/// with `Retry { Shutdown }`, never with `Closed`, which only the in-process API raises.
pub(super) fn served(e: Error) -> Error {
    match e {
        Error::Rejected {
            reason: RejectReason::Closed,
        } => Error::Retry {
            reason: RetryReason::Shutdown,
        },
        e => e,
    }
}

/// Answer a request the admission queue refused, which writes no row of the audit. Returns the
/// answer.
pub(super) fn refuse(unqueued: Unqueued) -> Error {
    let Unqueued { reason, call } = unqueued;
    call.stop(Stopped::Refused(reason));
    refusal(reason)
}

/// Returns the refusal of values of a call that `err` kept from decoding.
pub(super) fn undecoded(err: wire::Error) -> Error {
    match err {
        wire::Error::Memory { most } => refusal(Refusal::TooLarge { most }),
        wire::Error::NoRoom => refusal(Refusal::Overloaded),
        other => Error::malformed(other.to_string()),
    }
}

/// Returns the error of a call the admission queue refused.
pub(super) fn refusal(reason: Refusal) -> Error {
    match reason {
        Refusal::Overloaded => Error::Retry {
            reason: RetryReason::Overloaded {
                retry_after: Duration::ZERO,
            },
        },
        Refusal::TooLarge { most } => Error::rejected(RejectReason::StatementLimit {
            limit: Limit::Memory {
                bytes: saturated(most),
            },
        }),
        Refusal::ShutDown => Error::Retry {
            reason: RetryReason::Shutdown,
        },
    }
}

/// Returns the error of a call the scheduler stopped for `why`.
pub(super) fn stopped(why: Stopped) -> Error {
    match why {
        Stopped::Cancelled => Error::rejected(RejectReason::Cancelled),
        Stopped::DeadlineExceeded => Error::rejected(RejectReason::DeadlineExceeded),
        Stopped::ShutDown => refusal(Refusal::ShutDown),
        Stopped::Refused(why) => refusal(why),
    }
}

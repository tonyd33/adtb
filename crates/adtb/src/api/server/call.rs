//! The call a task runs: a self-contained transaction of its own, run in steps on the engine's
//! workers, its output formed into batches as the task's capacity allows.

use crate::api::entered::{Enters, Handle, RETRY, WeakHandle};
use std::cell::Cell;
use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;
use std::task::Waker;

use adtb_lang::schema::Committed as CommittedSchema;
use adtb_lang::types::Ty;

use crate::exec::{
    self, Arena, Entry, Exceeded, Grant, Requested, Resumable, Step, Stopped, Ticket, Turn, Val,
};
use crate::mvcc::{Watch, Xid};
use crate::runtime::{FatalIo, Instant, Runtime};

use crate::write::{
    self, Awaited, HoldWait, Local, OnWait, Outcome, Produced, Production, Rerun, Txn, either,
};

use super::super::admitted::Admitted;
use super::super::arrow::BATCH_ROWS;
use super::super::carried::{Carrying, RunsAt};
use super::super::command::changes_data;
use super::super::registered::Bound;
use super::super::statements::{CallTxn, Progress};
use super::super::text::DynRows;
use super::super::vacuuming::Asking;
use super::super::{
    Closes, Engine, Entered, Error, Halted, OWNER_ROLE, Position, RejectReason, TxnId,
};
use super::activity::{Facts, Live, Wait};
use super::deferring::Deferring;
use super::gate::Readmission;
use super::manage::Issued;
use super::requests::{self, Admission};
use super::result::{Completion, Layout};
use super::store::Changes;
use super::tables::{CallOrigin, CallRow, CommitBy};
use super::task::{Ending, Out, Request, Shared, TaskOptions, stop, wake_ended};
use super::transaction::{Claim, Open};
use crate::api::expiry::Lent;
use crate::api::txn::expired;

/// What a task calls.
pub(super) enum Work {
    Registered(Box<Bound>),
    Text,
    /// A statement of roles or peer mappings, whose text runs nothing else.
    Manage(Box<Issued>),
}

/// A program admitted to run as a call: what it does, and what a role's call keeps.
pub(super) struct Submission<R: Runtime> {
    pub(super) admitted: Admitted,
    pub(super) work: Work,
    pub(super) role_call: Option<RoleCall<R>>,
}

/// What a role's call keeps for its audit row and its recheck.
pub(super) struct RoleCall<R: Runtime> {
    pub(super) role: String,
    /// The session making the call.
    pub(super) session: Arc<Live>,
    pub(super) origin: CallOrigin,
    pub(super) args: [u8; 32],
    pub(super) readmission: Option<Readmission<R>>,
}

/// Where a call is.
enum Phase<R: Runtime> {
    Start,
    Deferring(Deferring),
    Writing(Writing),
    Commanding(Commanding),
    /// A call of an interactive transaction running its statements.
    InTxn(Interactive<R>),
    Output(Output<R>),
    /// A read's output is formed; its transaction stays open until the drain is acknowledged.
    Drain(Option<(TxnId, Txn)>),
    Over,
}

impl<R: Runtime> Phase<R> {
    fn runs_statements(&self) -> bool {
        matches!(
            self,
            Phase::Start
                | Phase::Deferring(_)
                | Phase::Writing(_)
                | Phase::Commanding(_)
                | Phase::InTxn(_)
        )
    }

    /// Returns the id of the phase's open transaction, if it writes.
    fn xid(&self) -> Option<Xid> {
        match self {
            Phase::Writing(w) => w.tx.as_ref().and_then(|(_, tx)| tx.xid()),
            Phase::InTxn(i) => i.lent.as_ref().and_then(|l| l.txn().xid()),
            _ => None,
        }
    }

    /// Returns when the phase's open transaction began.
    fn began(&self) -> Option<Instant> {
        match self {
            Phase::Deferring(d) => Some(d.tx.began()),
            Phase::Writing(Writing { tx, .. }) | Phase::Commanding(Commanding { tx, .. }) => {
                tx.as_ref().map(|(_, tx)| tx.began())
            }
            Phase::InTxn(i) => Some(i.began),
            _ => None,
        }
    }
}

/// A write's attempt in progress.
#[derive(Default)]
struct Writing {
    tx: Option<(TxnId, Txn)>,
    attempts: u32,
    rerun: Option<Rerun>,
    progress: Progress,
    /// The transaction the waker is registered on.
    watched: Option<(Xid, Waker)>,
}

/// A call of an interactive transaction, and the transaction while its statements wait.
struct Interactive<R: Runtime> {
    began: Instant,
    lent: Option<Lent<R>>,
    rerun: Option<Rerun>,
    progress: Progress,
    /// The transaction the waker is registered on.
    watched: Option<(Xid, Waker)>,
}

/// A read whose items run whole, and its commands, which may wait.
#[derive(Default)]
struct Commanding {
    /// Its transaction, kept over a wait when it is deferrable or a command has run, so that every
    /// item reads at one snapshot, the safe one of a deferrable read.
    tx: Option<(TxnId, Txn)>,
    rerun: Option<Rerun>,
    progress: Progress,
    /// The transaction the waker is registered on.
    watched: Option<(Xid, Waker)>,
}

/// Each result's layout and elements, in item order.
type Results<R> = VecDeque<(Arc<Layout>, Source<R>)>;

/// Results being formed into batches.
struct Output<R: Runtime> {
    results: Results<R>,
    /// Whether the front result's layout has been handed out.
    announced: bool,
    /// A read's transaction, held until the drain is acknowledged.
    tx: Option<(TxnId, Txn)>,
}

enum Source<R: Runtime> {
    /// Elements formed whole, and the reservation they hold.
    Whole(std::vec::IntoIter<Val>, Arena),
    Stream(Box<Stream<R>>),
}

/// A set result produced a unit at a time, each element handed out once.
struct Stream<R: Runtime> {
    production: Production<R>,
    more: bool,
    pending: VecDeque<Val>,
    /// The elements handed out so far, with the reservation they hold.
    sent: BTreeSet<Val>,
    held: Arena,
    schema: Arc<CommittedSchema>,
    elem: Ty,
}

pub(super) struct Call<R: Runtime> {
    engine: WeakHandle<R>,
    close: Closes,
    shared: Arc<Shared<R>>,
    admitted: Admitted,
    work: Work,
    /// A role's call not yet recorded in the audit.
    role_call: Option<RoleCall<R>>,
    /// What a role's call is, which its row of `sys::calls` shows while the call is held.
    facts: Option<Arc<Facts>>,
    opts: TaskOptions,
    /// The statement limit: the call's own, else the file's as the call was made, whatever the
    /// setting says later.
    limit: Option<std::time::Duration>,
    /// How often the call reruns on a serialization failure, fixed as the call was made.
    reruns: u64,
    ticket: Option<Ticket>,
    /// Whether it asks for its first grant.
    turn: Turn,
    grant: Option<Arc<Grant>>,
    phase: Phase<R>,
    /// The read whose safe snapshot a `verify` of the call reads at, begun once one waits for it.
    safe: Option<Deferring>,
    /// The vacuum a `vacuum` of the call waits for.
    asking: Asking,
    /// Set once an abort record of the call's transaction failed: that failure is then the
    /// call's reply, and no request of its owner replaces it.
    unrecorded: Cell<bool>,
    /// What the statement whose failure the call last met violated.
    violated: Option<write::Violated>,
    /// The call's claim on its interactive transaction, for a call of one.
    txn: Option<Claim<R>>,
    /// What a call of an interactive transaction carries, until its reply is decided.
    carrying: Option<Carrying>,
    /// What the gate decided for the request id the call carries.
    request: Option<Admission<R>>,
    /// What stopped the call, while its audit row waits.
    stopping: Option<Error>,
}

/// How a phase of a step ended.
enum Then {
    Next,
    Step(Step),
}

/// Whether the call may form another batch.
enum Room {
    Open,
    /// It waits for capacity.
    Full,
    /// Its committed output was abandoned.
    Abandoned,
    /// Its owner asked it to stop before it committed.
    Stopped(Error),
}

impl<R: Runtime> Call<R> {
    pub(super) fn new(
        engine: &Handle<R>,
        shared: Arc<Shared<R>>,
        submission: Submission<R>,
        facts: Option<Arc<Facts>>,
        opts: TaskOptions,
        txn: Option<Claim<R>>,
        request: Option<Admission<R>>,
    ) -> Call<R> {
        let Submission {
            admitted,
            work,
            role_call,
        } = submission;
        let e = engine.enter();
        let limit = (opts.call.limit).or_else(|| e.settings.lock(&e.rt).statement());
        let reruns = e.reruns(admitted.prepared(), opts.call.retry);
        Call {
            engine: engine.downgrade(),
            close: e.close.clone(),
            shared,
            admitted,
            work,
            role_call,
            facts,
            opts,
            limit,
            reruns,
            ticket: None,
            turn: Turn::First,
            grant: None,
            phase: Phase::Start,
            safe: None,
            asking: Asking::default(),
            unrecorded: Cell::new(false),
            violated: None,
            txn,
            carrying: None,
            request,
            stopping: None,
        }
    }

    /// Refuse a call whose role may no longer make it, once, when the call leaves the queue. A
    /// refusal has its `Denied` row and writes no `Call` row.
    fn readmit(&mut self, e: &Entered<'_, R>) -> Result<(), Error> {
        let Some(call) = self.role_call.as_mut() else {
            return Ok(());
        };
        let Some(readmission) = call.readmission.take() else {
            return Ok(());
        };
        let holds = readmission.check(e, &self.admitted).inspect_err(|err| {
            if is_denied(err) {
                self.role_call = None;
            }
        })?;
        if let Some(holds) = holds
            && let Some(issuer) = self.admitted.issuer_mut()
        {
            issuer.holds = Some(holds);
        }
        Ok(())
    }

    /// Returns `tx`, the transaction `id`, as the call runs its items in it, reading at no safe
    /// snapshot.
    fn in_txn<'c>(&'c self, id: TxnId, tx: &'c Txn) -> CallTxn<'c> {
        CallTxn {
            id,
            tx,
            safe: None,
            asking: &self.asking,
        }
    }

    fn call_row<'c>(&'c self, call: &'c RoleCall<R>, failed: Option<&'c Error>) -> CallRow<'c> {
        CallRow {
            role: &call.role,
            caller: self.admitted.prepared().caller(),
            origin: &call.origin,
            args: &call.args,
            failed,
        }
    }

    /// Record a call that did not write, in a transaction of its own, unless it is recorded: a
    /// refusal for a lack of privilege as a `Denied` row, any other end as a `Call` row.
    fn audit(&mut self, e: &Entered<'_, R>, failed: Option<&Error>) -> Result<(), Error> {
        match self.role_call.take() {
            Some(call) => self.recorded(e, &call, failed),
            None => Ok(()),
        }
    }

    /// Record `call`, the role's call, as [`Call::audit`] does.
    fn recorded(
        &self,
        e: &Entered<'_, R>,
        call: &RoleCall<R>,
        failed: Option<&Error>,
    ) -> Result<(), Error> {
        if failed.is_some_and(is_denied) {
            let caller = self.admitted.prepared().caller();
            return e.audit_denied(&call.role, caller, &call.origin, self.grant.as_ref());
        }
        e.audit_call(&self.call_row(call, failed), self.grant.as_ref())
    }

    /// Record the failure `err`, or the owner's request that replaces it. Returns the error to
    /// settle with.
    fn audited(&mut self, e: &Entered<'_, R>, err: Error) -> Error {
        let request = self.shared.state.lock(&self.shared.rt).request;
        let shown = match request {
            Some(r) if !self.unrecorded.get() => r.error(),
            _ => match &self.work {
                Work::Registered(bound) => bound.reported(err),
                Work::Text | Work::Manage(_) => err,
            },
        };
        let shown = match self
            .admitted
            .prepared()
            .issuer
            .as_ref()
            .and_then(|i| i.holds.as_ref())
        {
            Some(holds) => holds.redact(e, shown, self.violated),
            None => shown,
        };
        match self.audit(e, Some(&shown)) {
            Ok(()) => shown,
            Err(failed) => failed,
        }
    }

    /// Run the call's phases until one waits. A phase that runs statements holds the call's
    /// grant only while it runs: the grant goes back to the budget before any wait, and the
    /// call queues for it again, ordered by its transaction's start, before the phase resumes.
    fn advance(&mut self, e: &Entered<'_, R>, waker: &Waker) -> Result<Step, Error> {
        loop {
            if self.txn.as_ref().is_some_and(|c| c.turn(waker).is_none()) {
                self.shared.waits(Wait::Claim);
                let deadline = self.admitted.entry().deadline;
                return Ok(deadline.map_or(Step::Wait, Step::WaitUntil));
            }
            if !self.admitted(e, waker)? {
                self.shared.waits(Wait::Admission { since: e.clock() });
                return Ok(self
                    .admitted
                    .entry()
                    .deadline
                    .map_or(Step::Wait, Step::WaitUntil));
            }
            let then = match std::mem::replace(&mut self.phase, Phase::Over) {
                Phase::Start => self.start(e, waker)?,
                Phase::Deferring(d) => self.defer(e, d, waker)?,
                Phase::Writing(w) => self.write(e, w, waker)?,
                Phase::Commanding(c) => self.commanding(e, c, waker)?,
                Phase::InTxn(i) => self.interactive(e, i, waker)?,
                Phase::Output(o) => self.output(e, o, waker)?,
                Phase::Drain(tx) => self.drain(e, tx, waker)?,
                Phase::Over => Then::Step(Step::Done),
            };
            if !self.phase.runs_statements() {
                self.end_safe(e);
            }
            if let Then::Step(s) = then {
                if self.phase.runs_statements() {
                    self.give_back_grant();
                }
                return Ok(s);
            }
        }
    }

    /// Returns whether the call holds its grant, taking it from the budget's queue when its
    /// phase runs statements; else register `waker` with the queue. Fail with what stops the
    /// call while it waits.
    fn admitted(&mut self, e: &Entered<'_, R>, waker: &Waker) -> Result<bool, Error> {
        if self.grant.is_some() || !self.phase.runs_statements() {
            return Ok(true);
        }
        let me = self.phase.xid();
        let ticket = match self.ticket.take() {
            Some(t) => t,
            None => {
                let entry = Entry {
                    start: self.phase.began().unwrap_or(self.admitted.entry().start),
                    ..self.admitted.entry()
                };
                match e.db.request_grant(&entry, self.turn, self.admitted.ask()) {
                    Ok(Requested::Granted(g)) => {
                        self.take_grant(g);
                        return Ok(true);
                    }
                    Ok(Requested::Queued(t)) => {
                        if let Some(x) = me {
                            e.db.queued_for_grant(x);
                        }
                        t
                    }
                    Err(err) => return Err(e.write_error(TxnId::NONE, err)),
                }
            }
        };
        if let Some(g) = ticket.poll(waker) {
            if let Some(x) = me {
                e.db.left_grant_queue(x);
            }
            self.take_grant(g);
            return Ok(true);
        }
        let requested = self.shared.state.lock(&self.shared.rt).request;
        if let Some(r) = requested {
            return Err(r.error());
        }
        self.opts.call.stops().check(&e.rt)?;
        self.ticket = Some(ticket);
        Ok(false)
    }

    /// Name `tx`, the transaction `id`, as the call's in the activity relations.
    fn tag(&self, e: &Entered<'_, R>, id: TxnId, tx: &Txn) {
        if let Some(facts) = &self.facts {
            e.db.tag(tx, id.get(), facts.session().id(), false);
            e.db.tag_query(tx, facts.query());
        }
    }

    fn take_grant(&mut self, grant: Arc<Grant>) {
        self.shared.defer(|s| {
            s.granted(&grant);
            ((), [None, None])
        });
        self.grant = Some(grant);
        self.turn = Turn::Again;
    }

    fn give_back_grant(&mut self) {
        self.grant = None;
        self.shared.defer(|s| {
            s.released();
            ((), [None, None])
        });
    }

    fn start(&mut self, e: &Entered<'_, R>, waker: &Waker) -> Result<Then, Error> {
        let requested = self.shared.defer(|s| {
            s.started = s.request.is_none();
            (s.request, [None, None])
        });
        if let Some(r) = requested {
            return Err(r.error());
        }
        self.opts.call.stops().check(&e.rt)?;
        if let Some(then) = self.resent(e, waker)? {
            return Ok(then);
        }
        e.reads_after(self.opts.call.after)?;
        if let Work::Registered(b) = &self.work
            && b.due
        {
            e.renew(b.name());
        }
        if let Some(claim) = &self.txn {
            self.phase = Phase::InTxn(Interactive {
                began: claim.open().began(),
                lent: None,
                rerun: None,
                progress: Progress::default(),
                watched: None,
            });
            return Ok(Then::Next);
        }
        let p = self.admitted.prepared();
        if self.role_call.is_some()
            && p.commands().iter().any(|c| changes_data(&c.command))
            && let Some(marked) = e.audit_unwritable()
        {
            return Err(marked);
        }
        let bounds = self.bounds(e);
        if let Some(rows) = e.verify_without_transaction(p, HoldWait::of(&bounds)) {
            let rows = match rows {
                Ok(rows) => rows,
                Err(write::Error::Blocked { on, .. }) => {
                    self.phase = Phase::Start;
                    let (watch, _) = self.watch(e, TxnId::NONE, None, on, waker)?;
                    self.shared.waits(awaited(e, on));
                    return Ok(match watch {
                        Watch::Ended => Then::Next,
                        Watch::Pending => Then::Step(waiting(e, on, None)),
                    });
                }
                Err(err) => return Err(e.write_error(TxnId::NONE, err)),
            };
            self.phase = Phase::Output(Output {
                results: self.whole(e, vec![rows])?,
                announced: false,
                tx: None,
            });
            self.audit(e, None)?;
            self.settle(Completion::Read {
                snapshot: Position::from(e.pager.position(e.pager.durable())),
            });
            return Ok(Then::Next);
        }
        self.phase = if p.writes {
            Phase::Writing(Writing {
                attempts: 1,
                ..Writing::default()
            })
        } else if p.deferrable {
            let d = Deferring::begin(e, e.txn_id())?;
            self.tag(e, d.id, &d.tx);
            Phase::Deferring(d)
        } else if !p.commands().is_empty() {
            Phase::Commanding(Commanding::default())
        } else {
            let id = e.txn_id();
            let tx = e.begin_read(id)?;
            self.tag(e, id, &tx);
            self.read(e, id, tx)?
        };
        Ok(Then::Next)
    }

    /// Form the recorded reply of a request that committed, or wait for the call of the request
    /// this call resends and form its reply. Returns `None` for a call that runs.
    fn resent(&mut self, e: &Entered<'_, R>, waker: &Waker) -> Result<Option<Then>, Error> {
        let Some(Admission::Resent(resent)) = &self.request else {
            return Ok(None);
        };
        let Some(row) = resent.outcome(waker) else {
            self.phase = Phase::Start;
            return Ok(Some(Then::Step(Step::Wait)));
        };
        let row = row?;
        let results = self.whole(e, row.rows(self.admitted.prepared())?)?;
        self.audit(e, None)?;
        let (position, attempts) = row.completion();
        self.shared.defer(|s| {
            s.committed = true;
            s.settled = Some(Completion::Committed {
                position,
                attempts,
                incomplete: false,
            });
            ((), [None, None])
        });
        self.phase = Phase::Output(Output {
            results,
            announced: false,
            tx: None,
        });
        Ok(Some(Then::Next))
    }

    /// Wait, without the worker, until the deferrable read's snapshot is safe, for at most the
    /// statement limit, then begin its output.
    fn defer(&mut self, e: &Entered<'_, R>, d: Deferring, waker: &Waker) -> Result<Then, Error> {
        let d = d.poll(e, waker)?;
        if d.safe {
            self.phase = self.read(e, d.id, d.tx)?;
            return Ok(Then::Next);
        }
        let (id, until) = (d.id, self.limit.map(|after| (after, d.since + after)));
        self.phase = Phase::Deferring(d);
        self.shared.waits(Wait::SafeSnapshot);
        match until {
            Some((after, at)) if at <= e.rt.now() => {
                let limit = exec::Error::StatementLimit(Exceeded::Time { after });
                Err(e.write_error(id, limit.into()))
            }
            Some((_, at)) => Ok(Then::Step(Step::WaitUntil(at))),
            None => Ok(Then::Step(Step::Wait)),
        }
    }

    /// Register `waker` with what `on` names, for the transaction `id`, whose xid is `me`. Returns
    /// whether the wait has ended, and the transaction the waker is registered on for the phase
    /// to withdraw.
    fn watch(
        &mut self,
        e: &Entered<'_, R>,
        id: TxnId,
        me: Option<Xid>,
        on: Awaited,
        waker: &Waker,
    ) -> Result<(Watch, Option<(Xid, Waker)>), Error> {
        let (watch, xid) = match on {
            Awaited::Writer { xid, heap } => {
                let watch = e.db.watch(me, xid, heap, waker);
                (watch.map_err(|f| e.write_error(id, f.into()))?, xid)
            }
            Awaited::Gate(gate) => (e.db.watch_gate(me, gate, waker), gate.xid()),
            Awaited::SafeSnapshot => {
                let d = match self.safe.take() {
                    Some(d) => d,
                    None => Deferring::begin(e, e.txn_id())?,
                };
                let d = self.safe.insert(d.poll(e, waker)?);
                let watch = if d.safe { Watch::Ended } else { Watch::Pending };
                return Ok((watch, None));
            }
            Awaited::Vacuum => {
                let asking = self.asking.borrow();
                let watch = asking.as_ref().map(|a| a.watch(&e.rt, waker));
                return Ok((watch.unwrap_or(Watch::Ended), None));
            }
            Awaited::BundleWriter => return Ok((Watch::Pending, None)),
        };
        let watched = (watch == Watch::Pending).then(|| (xid, waker.clone()));
        Ok((watch, watched))
    }

    /// End the read a `verify` of the call reads at.
    fn end_safe(&mut self, e: &Engine<R>) {
        if let Some(d) = self.safe.take() {
            let (_, tx) = d.withdrawn(e);
            e.db.end_read(tx);
        }
    }

    /// Returns the transaction whose snapshot is safe for a `verify` of the call to read at.
    fn safe(&self) -> Option<&Txn> {
        self.safe.as_ref().filter(|d| d.safe).map(|d| &d.tx)
    }

    fn bounds(&self, e: &Entered<'_, R>) -> write::Bounds {
        write::Bounds {
            grant: self.grant.clone(),
            confined: true,
            limit: self.limit,
            ..(self.opts.call.stops()).bounds(e, self.opts.call.fix_rounds, OnWait::Suspend(()))
        }
    }

    /// Returns the phase of the read `tx`, the transaction `id`: the output of one set-valued query
    /// produced a unit at a time, else the run of its items and commands, where any may wait.
    fn read(&mut self, e: &Entered<'_, R>, id: TxnId, tx: Txn) -> Result<Phase<R>, Error> {
        let p = self.admitted.prepared();
        let streams = p.commands().is_empty()
            && p.items().len() == 1
            && matches!(p.terms().ty(p.items()[0]), Ty::Set(_) | Ty::NonEmpty(_));
        tx.count_in(p.tally().cloned());
        let produced = if streams {
            e.db.produce(self.admitted.leave(), &tx, e.text(p), &self.bounds(e))
        } else {
            Ok(None)
        };
        let results = match produced {
            Ok(Some(Produced::Stream(production))) => self.stream(production),
            Ok(Some(Produced::Whole(result))) => {
                let outcome = Outcome {
                    result,
                    inserted: write::Counts::new(),
                    deleted: write::Counts::new(),
                };
                p.results(p.schema(), vec![outcome], Vec::new())
                    .and_then(|rows| self.whole(e, rows))
            }
            Ok(None) => {
                return Ok(Phase::Commanding(Commanding {
                    tx: Some((id, tx)),
                    ..Commanding::default()
                }));
            }
            Err(err) => Err(e.write_error(id, err)),
        };
        match results {
            Ok(results) => Ok(Phase::Output(Output {
                results,
                announced: false,
                tx: Some((id, tx)),
            })),
            Err(err) => Err(either(self.abandon(e, id, tx, || err))),
        }
    }

    fn stream(&self, production: Production<R>) -> Result<Results<R>, Error> {
        let p = self.admitted.prepared();
        let (Ty::Set(elem) | Ty::NonEmpty(elem)) = p.terms().ty(p.items()[0]) else {
            unreachable!("a streamed result is a set")
        };
        let elem = elem.as_ref().clone();
        let (schema, ty) = match &self.work {
            Work::Registered(b) => {
                let rows = b.elements(p.schema(), elem.clone(), Vec::new())?;
                (b.schema().clone(), rows.ty().clone())
            }
            Work::Text | Work::Manage(_) => (p.schema().clone(), elem.clone()),
        };
        let ordered = p.ordered(p.items()[0]);
        let layout = Arc::new(Layout::new(&schema, ty, ordered, self.opts.format)?);
        let stream = Stream {
            production,
            more: true,
            pending: VecDeque::new(),
            sent: BTreeSet::new(),
            held: self.arena(),
            schema: p.schema().clone(),
            elem,
        };
        Ok(VecDeque::from([(layout, Source::Stream(Box::new(stream)))]))
    }

    /// Returns `rows`, the results of the call's items, as whole sources charged to its grant.
    fn whole(&self, e: &Entered<'_, R>, rows: Vec<DynRows>) -> Result<Results<R>, Error> {
        let (schema, rows) = match &self.work {
            Work::Registered(b) => (b.schema().clone(), vec![b.result(e, rows)?]),
            Work::Text | Work::Manage(_) => (self.admitted.prepared().schema().clone(), rows),
        };
        let mut out = VecDeque::new();
        for r in rows {
            let layout = Arc::new(Layout::new(
                &schema,
                r.ty().clone(),
                r.ordered(),
                self.opts.format,
            )?);
            let vals: Vec<Val> = r.collect::<Result<_, _>>()?;
            let mut held = self.arena();
            held.grow(vals.iter().map(Val::size).sum())
                .map_err(|err| e.write_error(TxnId::NONE, err.into()))?;
            out.push_back((layout, Source::Whole(vals.into_iter(), held)));
        }
        Ok(out)
    }

    fn arena(&self) -> Arena {
        self.grant
            .as_ref()
            .expect("a started call has its grant")
            .arena()
    }

    /// Run the write's attempts until one commits, fails, or waits for a transaction.
    fn write(&mut self, e: &Entered<'_, R>, mut w: Writing, waker: &Waker) -> Result<Then, Error> {
        loop {
            let managing = matches!(self.work, Work::Manage(_));
            let writer = managing.then(|| e.try_bundle_writer());
            if let Some(None) = writer {
                self.shared.waits(Wait::BundleWriter);
                self.phase = Phase::Writing(w);
                return Ok(Then::Step(waiting(e, Awaited::BundleWriter, None)));
            }
            let (id, tx) = match w.tx.take() {
                Some(t) => t,
                None => {
                    self.opts.call.stops().check(&e.rt)?;
                    w.rerun = None;
                    w.progress = Progress::default();
                    let id = e.txn_id();
                    let tx = e.begin(id)?;
                    self.tag(e, id, &tx);
                    (id, tx)
                }
            };
            w.watched = None;
            let bounds = write::Bounds {
                rerun: w.rerun,
                ..self.bounds(e)
            };
            let limit = bounds.limit;
            let local = &mut Local::default();
            match e.resumable(
                self.in_txn(id, &tx),
                &self.admitted,
                &mut w.progress,
                local,
                bounds,
                &mut Ok,
            ) {
                Ok(rows) => {
                    let Work::Manage(issued) = &self.work else {
                        return self.commit(e, w, id, tx, rows);
                    };
                    let m = &issued.statement;
                    let mut changes = Changes::default();
                    let applied = m
                        .apply(e, &tx, id, &mut changes, &issued.by)
                        .and_then(|()| {
                            (changes.apply(e, &tx, self.grant.as_ref()))
                                .map_err(|err| e.write_error(id, err))
                        });
                    match applied {
                        Ok(()) => return self.commit(e, w, id, tx, rows),
                        Err(err) => {
                            let err = self.abandon(e, id, tx, || err)?;
                            self.retry(&mut w, err, false)?;
                        }
                    }
                }
                Err(Halted::Blocked { on, rerun }) => {
                    w.rerun = Some(rerun);
                    let until = limit.map(|l| (l, rerun.limit_at(l)));
                    if let Some((after, at)) = until
                        && at <= e.rt.now()
                    {
                        let limit =
                            write::Error::from(exec::Error::StatementLimit(Exceeded::Time {
                                after,
                            }));
                        return Err(either(self.abandon(e, id, tx, || e.write_error(id, limit))));
                    }
                    match self.watch(e, id, tx.xid(), on, waker) {
                        Ok((Watch::Ended, _)) => w.tx = Some((id, tx)),
                        Ok((Watch::Pending, watched)) => {
                            self.shared.waits(awaited(e, on));
                            w.watched = watched;
                            w.tx = Some((id, tx));
                            self.phase = Phase::Writing(w);
                            return Ok(Then::Step(waiting(e, on, until.map(|(_, at)| at))));
                        }
                        Err(f) => {
                            let err = self.abandon(e, id, tx, || f)?;
                            let commanded = w.progress.commanded();
                            self.retry(&mut w, err, commanded)?;
                        }
                    }
                }
                Err(Halted::Failed(f)) => {
                    self.violated = f.violated();
                    let err = self.abandon(e, id, tx, || f.error)?;
                    self.retry(&mut w, err, f.commanded)?;
                }
            }
        }
    }

    /// Run a read's items and commands, waiting without the worker while a command waits, and
    /// running each command once. Each run of a read that is not deferrable has a transaction of its
    /// own until a command has run.
    fn commanding(
        &mut self,
        e: &Entered<'_, R>,
        mut c: Commanding,
        waker: &Waker,
    ) -> Result<Then, Error> {
        match (self.run_commands(e, &mut c, waker), c.tx.take()) {
            (Err(err), Some((id, tx))) => Err(either(self.abandon(e, id, tx, || err))),
            (Ok(Then::Step(step)), tx) => {
                self.phase = Phase::Commanding(Commanding { tx, ..c });
                Ok(Then::Step(step))
            }
            (done, _) => done,
        }
    }

    /// Run the read as [`Call::commanding`] does. Returns the step that waits, or the next phase
    /// set. On a failure, `c` holds the transaction still open, if any.
    fn run_commands(
        &mut self,
        e: &Entered<'_, R>,
        c: &mut Commanding,
        waker: &Waker,
    ) -> Result<Then, Error> {
        loop {
            self.opts.call.stops().check(&e.rt)?;
            c.watched = None;
            let bounds = write::Bounds {
                rerun: c.rerun,
                ..self.bounds(e)
            };
            let limit = bounds.limit;
            let (id, tx) = match c.tx.take() {
                Some(t) => t,
                None => {
                    let id = e.txn_id();
                    let tx = e.begin_read(id)?;
                    self.tag(e, id, &tx);
                    (id, tx)
                }
            };
            let (on, rerun) = match e.resumable(
                CallTxn {
                    safe: self.safe(),
                    ..self.in_txn(id, &tx)
                },
                &self.admitted,
                &mut c.progress,
                &mut Local::default(),
                bounds,
                &mut Ok,
            ) {
                Ok(rows) => {
                    return match self.whole(e, rows) {
                        Ok(results) => {
                            self.phase = Phase::Output(Output {
                                results,
                                announced: false,
                                tx: Some((id, tx)),
                            });
                            Ok(Then::Next)
                        }
                        Err(err) => Err(either(self.abandon(e, id, tx, || err))),
                    };
                }
                Err(Halted::Failed(f)) => {
                    self.violated = f.violated();
                    return Err(either(self.abandon(e, id, tx, || f.error)));
                }
                Err(Halted::Blocked { on, rerun }) => {
                    if c.progress.commanded() || self.admitted.prepared().deferrable {
                        c.tx = Some((id, tx));
                    } else {
                        #[expect(
                            clippy::disallowed_methods,
                            reason = "permanent: a read blocked on a wait ends with no failure and reruns"
                        )]
                        e.abort(id, tx)?;
                    }
                    (on, rerun)
                }
            };
            c.rerun = Some(rerun);
            let until = limit.map(|l| (l, rerun.limit_at(l)));
            if let Some((after, at)) = until
                && at <= e.rt.now()
            {
                let limit =
                    write::Error::from(exec::Error::StatementLimit(Exceeded::Time { after }));
                return Err(e.write_error(id, limit));
            }
            if let (Watch::Pending, watched) = self.watch(e, id, None, on, waker)? {
                self.shared.waits(awaited(e, on));
                c.watched = watched;
                return Ok(Then::Step(waiting(e, on, until.map(|(_, at)| at))));
            }
        }
    }

    /// Returns what the call carries of its transaction `open`, taken from it at its first
    /// statement.
    fn carried(&mut self, open: &Open<R>) -> Result<Carrying, Error> {
        if let Some(carrying) = self.carrying.take() {
            return Ok(carrying);
        }
        let at = match &self.work {
            Work::Registered(b) => RunsAt::Pinned(b.version()),
            Work::Text | Work::Manage(_) => RunsAt::Snapshot,
        };
        open.carries(at, self.admitted.prepared())
    }

    /// Run the call's statements in its interactive transaction, waiting without the worker while
    /// one waits for another transaction, then settle it as provisional. A failure takes back
    /// the call's effects, and ends the transaction when its class ends one.
    fn interactive(
        &mut self,
        e: &Entered<'_, R>,
        mut i: Interactive<R>,
        waker: &Waker,
    ) -> Result<Then, Error> {
        let claim = (self.txn.as_ref()).expect("a call in a transaction holds its claim");
        let open = claim.open().clone();
        let lent = match i.lent.take() {
            Some(lent) => lent,
            None => open.take(e)?,
        };
        i.watched = None;
        let bounds = self.bounds(e);
        let mut carrying = self.carried(&open)?;
        let mut role_call = self.role_call.take();
        let expires = open.expires();
        let ends = expires.as_ref().map(|d| d.at);
        let bounds = write::Bounds {
            rerun: i.rerun,
            deadline: [bounds.deadline.clone(), expires]
                .into_iter()
                .flatten()
                .min_by_key(|d| d.at),
            ..bounds
        };
        let limit = bounds.limit;
        let id = open.id();
        let call = &*self;
        // The statements' end and a request of the owner are ordered under the task's lock:
        // a request recorded first takes the call's effects back, one after leaves them.
        let mut finish = |rows| {
            let results = call.whole(e, rows)?;
            let requested = call.shared.defer(|s| {
                s.provisional = s.request.is_none();
                (s.request, [None, None])
            });
            if let Some(r) = requested {
                return Err(r.error());
            }
            if let Some(made) = &role_call {
                call.recorded(e, made, None)?;
                role_call = None;
            }
            Ok(results)
        };
        let ran = e.resumable(
            self.in_txn(id, lent.txn()),
            &self.admitted,
            &mut i.progress,
            &mut carrying.local,
            bounds,
            &mut finish,
        );
        self.role_call = role_call;
        self.carrying = Some(carrying);
        match ran {
            Ok(results) => {
                self.leave(Ok(()));
                let snapshot = Position::from(e.db.read_position(lent.txn()));
                drop(lent);
                self.settle(Completion::Provisional {
                    snapshot,
                    incomplete: false,
                });
                self.phase = Phase::Output(Output {
                    results,
                    announced: false,
                    tx: None,
                });
                Ok(Then::Next)
            }
            Err(Halted::Blocked { on, rerun }) => {
                i.rerun = Some(rerun);
                let until = limit.map(|l| (l, rerun.limit_at(l)));
                if let Some((after, at)) = until
                    && at <= e.rt.now()
                {
                    let limit = exec::Error::StatementLimit(Exceeded::Time { after });
                    return Err(e.write_error(id, write::Error::from(limit)));
                }
                let tx = lent.txn();
                match self.watch(e, id, tx.xid(), on, waker) {
                    Ok((Watch::Ended, _)) => {
                        i.lent = Some(lent);
                        self.phase = Phase::InTxn(i);
                        Ok(Then::Next)
                    }
                    Ok((Watch::Pending, watched)) => {
                        self.shared.waits(awaited(e, on));
                        i.watched = watched;
                        i.lent = Some(lent);
                        self.phase = Phase::InTxn(i);
                        let at = until.map(|(_, at)| at).into_iter().chain(ends).min();
                        Ok(Then::Step(waiting(e, on, at)))
                    }
                    Err(f) => Err(open.end(e, lent, f)),
                }
            }
            Err(Halted::Failed(f)) => {
                self.violated = f.violated();
                if f.ends || expired(&f.error) {
                    return Err(open.end(e, lent, f.error));
                }
                Err(f.error)
            }
        }
    }

    /// Count another attempt after the failure `err` of an aborted one, or return `err` when
    /// it is no serialization failure, a command has run, the call has no reruns left, or its
    /// owner asked it to stop.
    fn retry(&self, w: &mut Writing, err: Error, commanded: bool) -> Result<(), Error> {
        let requested = self.shared.state.lock(&self.shared.rt).request;
        if let Some(r) = requested {
            return Err(r.error());
        }
        let p = self.admitted.prepared();
        if crate::api::reruns_after(p, self.reruns, w.attempts, &err, commanded) {
            w.attempts += 1;
            Ok(())
        } else {
            Err(err)
        }
    }

    /// Commit the attempt that returned `rows`, unless the owner asked the call to stop first.
    fn commit(
        &mut self,
        e: &Entered<'_, R>,
        mut w: Writing,
        id: TxnId,
        tx: Txn,
        rows: Vec<DynRows>,
    ) -> Result<Then, Error> {
        let reply = match &self.request {
            Some(Admission::Runs(_)) => Some(requests::reply(self.admitted.prepared(), &rows)),
            _ => None,
        };
        let results = match self
            .opts
            .call
            .stops()
            .check(&e.rt)
            .and_then(|()| self.whole(e, rows))
        {
            Ok(r) => r,
            Err(err) => return Err(either(self.abandon(e, id, tx, || err))),
        };
        let commanded = !self.admitted.prepared().commands().is_empty();
        let marked = self.role_call.as_ref().and_then(|_| e.audit_unwritable());
        let row = match (&self.role_call, marked) {
            (Some(_), Some(marked)) if tx.wrote() => {
                return Err(either(self.abandon(e, id, tx, || marked)));
            }
            (Some(text), None) => {
                e.audit_call_in(&tx, id, &self.call_row(text, None), self.grant.as_ref())
            }
            _ => Ok(()),
        }
        .and_then(|()| match (&mut self.request, reply) {
            (Some(Admission::Runs(r)), Some(reply)) => {
                r.record(e, id, &tx, reply?, w.attempts, self.grant.as_ref())
            }
            _ => Ok(()),
        });
        if let Err(err) = row {
            let err = self.abandon(e, id, tx, || err)?;
            self.retry(&mut w, err, commanded)?;
            self.phase = Phase::Writing(w);
            return Ok(Then::Next);
        }
        let requested = self.shared.defer(|s| {
            s.committing = s.request.is_none();
            (s.request, [None, None])
        });
        if let Some(r) = requested {
            return Err(either(self.abandon(e, id, tx, || r.error())));
        }
        let done = self.commit_ending(e, id, tx);
        if let Ok(at) = &done {
            self.role_call = None;
            if let Some(Admission::Runs(r)) = &mut self.request {
                r.committed(Position::from(*at));
            }
        }
        let after = self.shared.defer(|s| {
            s.committing = false;
            if let Ok(at) = &done {
                s.committed = true;
                s.settled = Some(Completion::Committed {
                    position: Position::from(*at),
                    attempts: w.attempts,
                    incomplete: false,
                });
                if matches!(s.request, Some(Request::Idle(_) | Request::Drop)) {
                    s.abandon();
                    return (true, s.wakers());
                }
            }
            (false, [None, None])
        });
        match done {
            Ok(_) if after => Ok(Then::Step(Step::Done)),
            Ok(_) => {
                self.phase = Phase::Output(Output {
                    results,
                    announced: false,
                    tx: None,
                });
                Ok(Then::Next)
            }
            Err(Ok(err)) => {
                self.retry(&mut w, err, commanded)?;
                self.phase = Phase::Writing(w);
                Ok(Then::Next)
            }
            Err(Err(record)) => Err(record),
        }
    }

    /// Commit `tx`, the transaction `id`, its `Commit` row naming the role call's role and
    /// origin, or the schema owner and the text's origin for a call of no role. On a failure,
    /// returns `Ok` with the commit's failure once the abort is recorded, else `Err` with the
    /// abort record's failure, which no request of the call's owner replaces.
    fn commit_ending(
        &self,
        e: &Entered<'_, R>,
        id: TxnId,
        tx: Txn,
    ) -> Result<adtb_store::storage::Position, Result<Error, Error>> {
        let p = self.admitted.prepared();
        let (role, origin) = match &self.role_call {
            Some(call) => (call.role.as_str(), &call.origin),
            None => (OWNER_ROLE, &p.audit),
        };
        let by = CommitBy {
            role,
            caller: p.caller(),
            origin,
        };
        e.commit_by(id, tx, &by, self.grant.as_ref())
            .inspect_err(|ended| {
                if ended.is_err() {
                    self.unrecorded.set(true);
                }
            })
    }

    /// Form batches while capacity remains, then wait for more or end the output. On a failure,
    /// abort the read.
    fn output(
        &mut self,
        e: &Entered<'_, R>,
        mut o: Output<R>,
        waker: &Waker,
    ) -> Result<Then, Error> {
        match self.fill(e, &mut o, waker) {
            Ok(Some(step)) => {
                self.phase = Phase::Output(o);
                Ok(Then::Step(step))
            }
            Ok(None) => {
                self.phase = match o.tx {
                    Some(tx) => Phase::Drain(Some(tx)),
                    None if self.txn.is_some() => Phase::Drain(None),
                    None => Phase::Over,
                };
                Ok(Then::Next)
            }
            Err(err) => Err(match o.tx.take() {
                Some((id, tx)) => either(self.abandon(e, id, tx, || err)),
                None => err,
            }),
        }
    }

    /// Form batches of `o` while capacity remains. Returns the step that waits for more, or
    /// `None` once the output is formed.
    fn fill(
        &self,
        e: &Entered<'_, R>,
        o: &mut Output<R>,
        waker: &Waker,
    ) -> Result<Option<Step>, Error> {
        while let Some((layout, source)) = o.results.front_mut() {
            let layout = layout.clone();
            let announce = !std::mem::replace(&mut o.announced, true);
            let room = self.shared.defer(|s| {
                if let Some(r) = s.request.filter(|_| !s.committed) {
                    return (Room::Stopped(r.error()), [None, None]);
                }
                if s.produced {
                    return (Room::Abandoned, [None, None]);
                }
                if announce {
                    s.out.push_back(Out::Layout(layout.clone()));
                }
                let observer = if announce { s.observer.take() } else { None };
                if s.room == 0 {
                    s.producer = Some(waker.clone());
                    return (Room::Full, [observer, None]);
                }
                (Room::Open, [observer, None])
            });
            match room {
                Room::Open => {}
                Room::Full => {
                    self.shared.waits(Wait::Capacity);
                    return Ok(Some(Step::Wait));
                }
                Room::Abandoned => return Ok(None),
                Room::Stopped(err) => return Err(err),
            }
            let id = o.tx.as_ref().map_or(TxnId::NONE, |(id, _)| *id);
            let rows = self.take(e, id, source)?;
            if rows.is_empty() {
                if source.finished() {
                    o.results.pop_front();
                    o.announced = false;
                }
                continue;
            }
            let bytes = rows.iter().map(Val::size).sum();
            if let Source::Whole(_, held) = source {
                held.release(bytes);
            }
            let mut held = self.arena();
            held.grow(bytes)
                .map_err(|err| e.write_error(id, err.into()))?;
            let batch = layout.batch(rows, held)?;
            self.shared.defer(|s| {
                s.room = s.room.saturating_sub(bytes);
                s.out.push_back(Out::Batch(batch));
                ((), [s.observer.take(), None])
            });
        }
        self.shared.defer(|s| {
            s.produced = true;
            ((), [s.observer.take(), None])
        });
        Ok(None)
    }

    /// Returns up to a batch of the next elements of `source`, running a unit of a production
    /// when none is pending.
    fn take(
        &self,
        e: &Entered<'_, R>,
        id: TxnId,
        source: &mut Source<R>,
    ) -> Result<Vec<Val>, Error> {
        match source {
            Source::Whole(it, _) => Ok(it.by_ref().take(BATCH_ROWS).collect()),
            Source::Stream(s) => {
                if s.pending.is_empty() && s.more {
                    let mut fresh = Vec::new();
                    s.more = s
                        .production
                        .next(&mut fresh)
                        .map_err(|err| e.write_error(id, err))?;
                    let fresh = match &self.work {
                        Work::Registered(b) => b
                            .elements(&s.schema, s.elem.clone(), fresh)?
                            .collect::<Result<Vec<_>, _>>()?,
                        Work::Text | Work::Manage(_) => fresh,
                    };
                    let mut added = 0;
                    for v in fresh {
                        if !s.sent.contains(&v) {
                            s.held
                                .grow(v.size())
                                .map_err(|err| e.write_error(id, err.into()))?;
                            s.sent.insert(v.clone());
                            s.pending.push_back(v);
                            added += 1;
                        }
                    }
                    if let Some(t) = self.admitted.prepared().tally() {
                        t.returned(added);
                    }
                }
                let n = s.pending.len().min(BATCH_ROWS);
                Ok(s.pending.drain(..n).collect())
            }
        }
    }

    /// Wait for the drain acknowledgement, then commit the read and settle it.
    fn drain(
        &mut self,
        e: &Entered<'_, R>,
        tx: Option<(TxnId, Txn)>,
        waker: &Waker,
    ) -> Result<Then, Error> {
        let drained = self.shared.defer(|s| {
            if !s.drained {
                s.producer = Some(waker.clone());
            }
            (s.drained, [None, None])
        });
        if !drained {
            self.shared.waits(Wait::Drain);
            self.phase = Phase::Drain(tx);
            return Ok(Then::Step(Step::Wait));
        }
        if let Some((id, tx)) = tx {
            let at = Position::from(self.commit_ending(e, id, tx).map_err(either)?);
            self.audit(e, None)?;
            self.settle(match &self.work {
                Work::Registered(b) if b.commits() => Completion::Committed {
                    position: at,
                    attempts: 1,
                    incomplete: false,
                },
                _ => Completion::Read { snapshot: at },
            });
        }
        Ok(Then::Step(Step::Done))
    }

    /// Abandon `tx`, the transaction `id`, as [`Engine::abandon`] does. Returns `cause()` once
    /// the abort is recorded; else fail with the record's failure, which no request of the
    /// call's owner replaces.
    fn abandon(
        &self,
        e: &Entered<'_, R>,
        id: TxnId,
        tx: Txn,
        cause: impl FnOnce() -> Error,
    ) -> Result<Error, Error> {
        let reply = e.abandon(id, tx, cause);
        if reply.is_err() {
            self.unrecorded.set(true);
        }
        reply
    }

    fn settle(&self, c: Completion) {
        self.shared.defer(|s| {
            s.settle(c);
            ((), [s.observer.take(), None])
        });
    }

    /// Abort what the call holds and settle it as failed with `err`, or as its owner's request
    /// asked, unless it has committed. Keep the wakers to wake for [`Shared::notify`].
    fn fail(&mut self, err: Error) {
        if let Some(Admission::Runs(r)) = &self.request {
            r.failed(&err);
        }
        self.release();
        let reply = self.shared.defer(|s| {
            let reply = match s.request {
                Some(r) if !self.unrecorded.get() => r.error(),
                _ => err,
            };
            if s.committed || matches!(s.settled, Some(Completion::Provisional { .. })) {
                s.abandon();
            } else {
                s.settle(Completion::Failed(reply.clone()));
            }
            (reply, s.wakers())
        });
        self.leave(Err(&reply));
    }

    /// Leave on the call's interactive transaction what the call carries, its `reply` decided: no
    /// request of its owner replaces it any more.
    fn leave(&mut self, reply: Result<(), &Error>) {
        if let (Some(carrying), Some(claim)) = (self.carrying.take(), &self.txn) {
            claim.open().leave(carrying, reply);
        }
    }

    /// Withdraw the call's waker and abort its open transaction.
    fn release(&mut self) {
        let phase = std::mem::replace(&mut self.phase, Phase::Over);
        let Some(handle) = self.engine.upgrade() else {
            return;
        };
        let e = handle.enter();
        self.end_safe(&e);
        let tx = match phase {
            Phase::Deferring(d) => Some(d.withdrawn(&e)),
            Phase::Writing(w) => {
                if let (Some((_, tx)), Some((on, waker))) = (&w.tx, &w.watched) {
                    e.db.withdraw(tx.xid(), *on, waker);
                }
                w.tx
            }
            Phase::Commanding(c) => {
                if let Some((on, waker)) = &c.watched {
                    e.db.withdraw(None, *on, waker);
                }
                c.tx
            }
            Phase::InTxn(i) => {
                if let (Some(lent), Some((on, waker))) = (&i.lent, &i.watched) {
                    e.db.withdraw(lent.txn().xid(), *on, waker);
                }
                None
            }
            Phase::Output(o) => o.tx,
            Phase::Drain(tx) => tx,
            Phase::Start | Phase::Over => None,
        };
        let tx = tx.filter(|_| e.failed_storage().is_none());
        let failed = tx.and_then(|(id, tx)| match handle.try_serve() {
            Some(e) => {
                let record = |r| Some(e.write_error(id, r));
                e.db.abandon(tx, || None, record).err().flatten()
            }
            None => {
                let record = |_| Some(Error::closed());
                e.db.abandon(tx, || None, record).err().flatten()
            }
        });
        if let Some(err) = failed {
            self.shared.with(|s| {
                s.settle(Completion::Failed(err));
                ((), [None, None])
            });
        }
    }
}

impl<R: Runtime> Source<R> {
    fn finished(&self) -> bool {
        match self {
            Source::Whole(it, _) => it.len() == 0,
            Source::Stream(s) => !s.more && s.pending.is_empty(),
        }
    }
}

impl<R: Runtime> Drop for Call<R> {
    /// Let go of the call's grant and output, then make its completion observable.
    fn drop(&mut self) {
        self.grant = None;
        self.phase = Phase::Over;
        self.shared.with(|s| {
            s.released();
            ((), [s.observer.take(), None])
        });
    }
}

impl<R: Runtime> Resumable for Call<R> {
    fn run(&mut self, waker: &Waker) -> Step {
        let step = match self.engine.upgrade() {
            Some(e) => match e.step() {
                Ok(Some(e)) => {
                    self.shared.resumed();
                    match self.stopping.take() {
                        Some(err) => Err(err),
                        None => (self.readmit(&e)).and_then(|()| self.advance(&e, waker)),
                    }
                    .map_err(|err| self.audited(&e, err))
                }
                Ok(None) => return Step::WaitUntil(self.shared.rt.now() + RETRY),
                Err(err) => Err(err),
            },
            None => Err(Error::closed()),
        };
        let step = step.unwrap_or_else(|err| {
            self.fail(err);
            Step::Done
        });
        self.shared.notify();
        step
    }

    fn stop(self: Box<Self>, why: Stopped) {
        stop(self, why);
    }

    fn fatal(mut self: Box<Self>, failure: FatalIo) {
        wake_ended(&mut *self, Error::stopped(&failure));
    }
}

impl<R: Runtime> Ending<R> for Call<R> {
    fn engine(&self) -> Option<Handle<R>> {
        self.engine.upgrade()
    }

    fn close(&self) -> &Closes {
        &self.close
    }

    fn shared(&self) -> &Arc<Shared<R>> {
        &self.shared
    }

    fn stopping(&mut self) -> Option<Error> {
        self.stopping.take()
    }

    fn unrecorded(&self) -> bool {
        self.role_call.is_some()
    }

    fn audited(&mut self, e: &Entered<'_, R>, err: Error) -> Error {
        Call::audited(self, e, err)
    }

    fn give_back(&mut self, err: Error) {
        self.stopping = Some(err);
        self.release();
        self.give_back_grant();
    }

    fn fail(&mut self, err: Error) {
        Call::fail(self, err);
    }
}

/// Returns the step of a call that waits for `on` until `until` at most, woken when `on` ends or
/// looking again after [`RETRY`] where nothing wakes it.
fn waiting<R: Runtime>(e: &Entered<'_, R>, on: Awaited, until: Option<Instant>) -> Step {
    let look = (on == Awaited::BundleWriter).then(|| e.rt.now() + RETRY);
    (look.into_iter().chain(until).min()).map_or(Step::Wait, Step::WaitUntil)
}

/// Returns what a call waiting on `on` waits for.
fn awaited<R: Runtime>(e: &Entered<'_, R>, on: Awaited) -> Wait {
    match on {
        Awaited::Writer { heap, .. } => Wait::Writer(e.db.relation_of(heap).map_or_else(
            || format!("heap {heap}"),
            |(rel, ctor)| {
                let schema = e.schema();
                let r = schema.relation(rel);
                let name = &schema.ty(r.elem_def).ctors()[ctor as usize].name;
                format!("{}::{}.{name}", schema.module(r.module).name, r.name)
            },
        )),
        Awaited::Gate(gate) => Wait::Gate(gate),
        Awaited::SafeSnapshot => Wait::SafeSnapshot,
        Awaited::Vacuum => Wait::Vacuum,
        Awaited::BundleWriter => Wait::BundleWriter,
    }
}

fn is_denied(err: &Error) -> bool {
    matches!(
        err,
        Error::Rejected {
            reason: RejectReason::Denied { .. }
        }
    )
}

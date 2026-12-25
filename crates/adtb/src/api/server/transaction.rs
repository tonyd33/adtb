//! The interactive transactions of role sessions: a registry keyed by role and binding, whose
//! transactions outlive the sessions that began them, each running its requests one at a time.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::task::Waker;
use std::time::{Duration, SystemTime};

use adtb_lang::check::Compiled;
use adtb_lang::types::Ty;
use adtb_sys::lock::Lock;

use crate::api::entered::{Enters, Handle, RETRY, WeakHandle};
use crate::exec::{self, Entry, Priority, Refused, Resumable, Step, Stopped, Val};
use crate::runtime::{FatalIo, Instant, Runtime};
use crate::write::{Txn, either};

use super::super::admitted::{CALL_BYTES, Queued};
use super::super::carried::{Carried, Carrying, RunsAt};
use super::super::command::outside_transaction;
use super::super::expiry::{Expiry, Lent, Slot, Took};
use super::super::stop::Stops;
use super::super::text::Prepared;
use super::super::txn::{TxnOptions, expired};
use super::super::{Durability, Entered, Error, Position, RejectReason, TxnId};
use super::binding::RoleBinding;
use super::call::Submission;
use super::deferring::Deferring;
use super::gate::AdmittedAs;
use super::requests::{self, Admission, RequestId, Resent, Runs, call_hash};
use super::result::Completion;
use super::session::{RoleSession, text_hash};
use super::tables::{CallOrigin, CommitBy, RoleId, service};
use super::task::{Shared, State, Task, TaskOptions, refusal, served, stopped, submit};
use super::unchecked;

/// The registration and versions a session is bound to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct BoundTo {
    name: String,
    pins: Option<u64>,
    hash: Option<u64>,
}

/// Whose a transaction is: the role that began it, and the registration and versions it was
/// bound to, none for an ad hoc session.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    role: RoleId,
    binding: Option<BoundTo>,
}

/// The interactive transactions of the database's role sessions, by id.
pub(in crate::api) struct Registry<R: Runtime> {
    rt: R,
    open: Lock<BTreeMap<TxnId, Arc<Open<R>>>>,
}

impl<R: Runtime> Registry<R> {
    pub(in crate::api) fn new(rt: R) -> Registry<R> {
        Registry {
            rt,
            open: Lock::new(BTreeMap::new()),
        }
    }

    /// Returns transaction `id` of `key` for request `r`. A Rollback has it also once the
    /// engine has ended it.
    ///
    /// Errors:
    /// - `UnknownTransaction` for a transaction that is not in the registry or not of `key`.
    /// - What the engine ended it with, as [`disclosed`] answers it, for a call or a Commit,
    ///   the registry then forgetting it for a Commit.
    fn find(&self, id: TxnId, key: &Key, r: Naming) -> Result<Arc<Open<R>>, Error> {
        let open = self.open.lock(&self.rt).get(&id).cloned();
        let open = open.filter(|o| o.key == *key).ok_or_else(unknown)?;
        match (open.slot.outcome(), r) {
            (None, _) | (Some(_), Naming::Rollback) => Ok(open),
            (Some(cause), r) => {
                if r == Naming::Commit {
                    self.forget(id);
                }
                Err(disclosed(cause))
            }
        }
    }

    fn forget(&self, id: TxnId) {
        let gone = self.open.lock(&self.rt).remove(&id);
        drop(gone);
    }
}

/// What a request naming a transaction does with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Naming {
    Call,
    Commit,
    Rollback,
}

/// An interactive transaction of the registry.
pub(super) struct Open<R: Runtime> {
    rt: R,
    id: TxnId,
    key: Key,
    slot: Arc<Slot<R>>,
    began: Instant,
    read_only: bool,
    /// The principal its Begin asserted, which each of its calls asserts.
    assertion: Option<Val>,
    deadline: Option<SystemTime>,
    limit: Option<Duration>,
    class: Priority,
    rank: Option<u8>,
    claims: Lock<Claims>,
    carried: Lock<Carried>,
    by: By,
}

/// The role and caller a transaction's `Commit` row names.
type By = (String, Val);

/// The requests holding a transaction's claim, in the order they were received.
#[derive(Default)]
struct Claims {
    /// The session whose requests are queued, running or draining.
    owner: Option<u64>,
    /// Each request's number and the waker of the one waiting to run.
    queue: VecDeque<(u64, Option<Waker>)>,
    next: u64,
    /// Set once a Commit, and once a Rollback, was admitted past the admission bounds.
    committing: bool,
    rolling_back: bool,
}

impl<R: Runtime> Open<R> {
    pub(super) fn id(&self) -> TxnId {
        self.id
    }

    pub(super) fn began(&self) -> Instant {
        self.began
    }

    /// Queue a request of session `session`.
    ///
    /// Errors:
    /// - `TransactionBusy` while another session's requests hold the claim.
    fn claim(self: &Arc<Self>, session: u64) -> Result<Claim<R>, Error> {
        let mut c = self.claims.lock(&self.rt);
        if c.owner.is_some_and(|o| o != session) && !c.queue.is_empty() {
            return Err(Error::rejected(RejectReason::TransactionBusy));
        }
        c.owner = Some(session);
        let seq = c.next;
        c.next += 1;
        c.queue.push_back((seq, None));
        Ok(Claim(Place {
            open: self.clone(),
            seq,
        }))
    }

    /// Returns whether to admit a Commit when `commit`, else a Rollback, of the transaction past
    /// the admission bounds: once for each. The requests past the bounds so number at most two
    /// for each transaction of the registry, which its Begin passed the bounds to enter.
    fn admits_past(&self, commit: bool) -> bool {
        let mut c = self.claims.lock(&self.rt);
        let admitted = if commit {
            &mut c.committing
        } else {
            &mut c.rolling_back
        };
        !std::mem::replace(admitted, true)
    }

    /// Returns the options of a call of the transaction: its principal, and the earlier of the
    /// call's and the transaction's deadlines and statement limits.
    ///
    /// Errors:
    /// - `Invalid` for an assertion, a position to read after or a rerun count, which only a
    ///   call outside a transaction states.
    fn options(&self, mut opts: TaskOptions) -> Result<TaskOptions, Error> {
        let stated = [
            (opts.call.assert.is_some(), "an assertion"),
            (opts.call.after.is_some(), "a position to read after"),
            (opts.call.retry.is_some(), "a rerun count"),
        ];
        if let Some((_, what)) = stated.iter().find(|(given, _)| *given) {
            return Err(Error::invalid(format!(
                "a call in an interactive transaction states no {what}"
            )));
        }
        opts.call.assert = self.assertion.clone();
        opts.call.deadline = earliest(opts.call.deadline, self.deadline);
        opts.call.limit = earliest(opts.call.limit, self.limit);
        Ok(opts)
    }

    /// Refuse a call `p` the transaction cannot run, with `Invalid`: a command, a deferrable
    /// block, or a write of a read-only transaction.
    pub(super) fn admits(&self, p: &Prepared) -> Result<(), Error> {
        for c in p.commands() {
            outside_transaction(&c.command)?;
        }
        if p.deferrable {
            return Err(Error::invalid(
                "a read_only deferrable block does not run inside an interactive transaction",
            ));
        }
        if self.read_only && p.writes {
            return Err(Error::invalid("a read-only transaction does not write"));
        }
        Ok(())
    }

    /// Take the transaction for a call, ending it when it is past a limit.
    ///
    /// Errors:
    /// - `TransactionExpired` for a transaction past a limit.
    /// - `UnknownTransaction` for one that has ended otherwise.
    pub(super) fn take(&self, e: &Entered<'_, R>) -> Result<Lent<R>, Error> {
        match self.slot.take(e.rt.now()) {
            Took::Open(tx) => Ok(Lent::new(&self.slot, tx)),
            Took::Expired(tx, cause) => Err(either(e.abandon(self.id, *tx, || cause))),
            Took::Ended(cause) => Err(disclosed(cause)),
            Took::Closed => Err(unknown()),
        }
    }

    /// Returns what a call of `p` running at `at` starts from, as [`Carried::admit`] does.
    pub(super) fn carries(&self, at: RunsAt, p: &Prepared) -> Result<Carrying, Error> {
        self.carried.lock(&self.rt).admit(at, p)
    }

    /// Keep what `call`, answered with `reply`, leaves the transaction, as [`Carried::leave`] does.
    pub(super) fn leave(&self, call: Carrying, reply: Result<(), &Error>) {
        self.carried.lock(&self.rt).leave(call, reply);
    }

    /// Returns when the transaction passes its transaction limit, and the failure there.
    pub(super) fn expires(&self) -> Option<exec::Deadline> {
        self.slot.ends().map(|(at, limit)| exec::Deadline {
            at,
            error: exec::Error::TransactionExpired(limit),
        })
    }

    /// Start the idle limit again, as a request ends.
    fn rest(&self) {
        self.slot.rest(self.rt.now());
    }

    /// End the transaction lent for a call that failed with `cause`, which ends it. Returns the
    /// call's reply. The transaction stays in the registry to answer later requests until its
    /// Commit or Rollback.
    pub(super) fn end(&self, e: &Entered<'_, R>, lent: Lent<R>, cause: Error) -> Error {
        let tx = lent.consume();
        self.slot.ended(cause.clone());
        either(e.abandon(self.id, *tx, || cause))
    }
}

/// A request's place in its transaction's claim, released when dropped.
pub(super) struct Claim<R: Runtime>(Place<R>);

/// Where a request stands in its transaction's claim, which it does not hold.
#[derive(Clone)]
pub(super) struct Place<R: Runtime> {
    open: Arc<Open<R>>,
    seq: u64,
}

/// The turn of the request holding a claim: every request received before it has let go, and
/// none after it runs while the claim is held.
pub(super) struct Turn<'c, R: Runtime>(&'c Claim<R>);

impl<R: Runtime> Turn<'_, R> {
    /// Returns the schema holding the temp relations the transaction's calls declared, `None`
    /// before a text call ends without failing.
    pub(super) fn temps(&self) -> Option<Compiled> {
        let open = self.0.open();
        open.carried.lock(&open.rt).temps().cloned()
    }
}

impl<R: Runtime> Claim<R> {
    pub(super) fn open(&self) -> &Arc<Open<R>> {
        &self.0.open
    }

    pub(super) fn place(&self) -> &Place<R> {
        &self.0
    }

    /// Returns the request's turn once every request received before it has let go of the claim;
    /// else register `waker` to be woken once they have.
    pub(super) fn turn(&self, waker: &Waker) -> Option<Turn<'_, R>> {
        self.0.first(waker).then_some(Turn(self))
    }
}

impl<R: Runtime> Place<R> {
    /// Returns whether it is the request's turn; else register `waker` as [`Claim::turn`] does,
    /// unless the claim was released.
    pub(super) fn first(&self, waker: &Waker) -> bool {
        let mut c = self.open.claims.lock(&self.open.rt);
        let mut queue = c.queue.iter_mut();
        if queue.next().is_some_and(|(seq, _)| *seq == self.seq) {
            return true;
        }
        if let Some((_, w)) = queue.find(|(seq, _)| *seq == self.seq) {
            *w = Some(waker.clone());
        }
        false
    }
}

impl<R: Runtime> Drop for Claim<R> {
    fn drop(&mut self) {
        let Place { open, seq: own } = &self.0;
        let next = {
            let mut c = open.claims.lock(&open.rt);
            c.queue.retain(|(seq, _)| seq != own);
            if c.queue.is_empty() {
                c.owner = None;
            }
            c.queue.front_mut().and_then(|(_, w)| w.take())
        };
        open.rest();
        if let Some(w) = next {
            w.wake();
        }
    }
}

/// What a Begin, Commit or Rollback does.
enum Act<R: Runtime> {
    Begin(Box<Begin>),
    End {
        claim: Claim<R>,
        commit: bool,
        request: Option<Runs<R>>,
    },
    /// A Commit resending a request that committed or still runs.
    Resent(Resent<R>),
}

/// A Begin, and the deferrable read it waits on once begun.
struct Begin {
    key: Key,
    session: u64,
    /// The role and caller its `Commit` row names.
    by: By,
    opts: TxnOptions,
    class: Priority,
    deferring: Option<Deferring>,
}

/// A Begin, Commit or Rollback run as a task, which no request of its owner stops.
struct Control<R: Runtime> {
    engine: WeakHandle<R>,
    shared: Arc<Shared<R>>,
    act: Act<R>,
}

impl<R: Runtime> Control<R> {
    /// Returns the completion once the act has one, `None` while it waits with `waker`
    /// registered.
    fn step(&mut self, e: &Entered<'_, R>, waker: &Waker) -> Result<Option<Completion>, Error> {
        match &mut self.act {
            Act::Begin(b) => begin(e, b, waker),
            Act::End {
                claim,
                commit,
                request,
            } => {
                if claim.turn(waker).is_none() {
                    return Ok(None);
                }
                let ended = end(e, claim.open(), *commit, request.as_mut());
                if let (Err(err), Some(r)) = (&ended, request) {
                    r.failed(err);
                }
                ended.map(Some)
            }
            Act::Resent(resent) => {
                let Some(row) = resent.outcome(waker) else {
                    return Ok(None);
                };
                let (position, attempts) = row?.completion();
                Ok(Some(Completion::Committed {
                    position,
                    attempts,
                    incomplete: false,
                }))
            }
        }
    }

    fn settle(&self, c: Completion) {
        self.shared.with(|s| {
            s.produced = true;
            s.settle(c);
            ((), [s.observer.take(), None])
        });
    }

    /// Withdraw the waker of a deferrable read's Begin and abort the read.
    fn release(&mut self) {
        let Act::Begin(b) = &mut self.act else {
            return;
        };
        let (Some(d), Some(handle)) = (b.deferring.take(), self.engine.upgrade()) else {
            return;
        };
        let e = handle.enter();
        let (id, tx) = d.withdrawn(&e);
        if let Some(e) = handle.try_serve() {
            #[expect(
                clippy::disallowed_methods,
                reason = "permanent: a Begin stopped before it answered leaves no transaction"
            )]
            let aborted = e.abort(id, tx);
            if let Err(err) = aborted {
                self.settle(Completion::Failed(err));
            }
        }
    }
}

impl<R: Runtime> Resumable for Control<R> {
    fn run(&mut self, waker: &Waker) -> Step {
        let done = match self.engine.upgrade() {
            Some(handle) => match handle.step() {
                Ok(Some(e)) => self.step(&e, waker),
                Ok(None) => return Step::WaitUntil(self.shared.rt.now() + RETRY),
                Err(err) => Err(err),
            },
            None => Err(Error::closed()),
        };
        let completion = match done {
            Ok(None) => return Step::Wait,
            Ok(Some(c)) => c,
            Err(err) => Completion::Failed(err),
        };
        self.settle(completion);
        Step::Done
    }

    fn stop(mut self: Box<Self>, why: Stopped) {
        self.release();
        self.settle(Completion::Failed(stopped(why)));
    }

    fn fatal(mut self: Box<Self>, failure: FatalIo) {
        self.release();
        let err = Error::stopped(&failure);
        self.settle(Completion::Failed(err));
    }
}

/// Begin the transaction of `b`, waiting without the worker for a deferrable read's snapshot to
/// be safe, and add it to the registry. Returns its completion naming it, `None` while it waits.
fn begin<R: Runtime>(
    e: &Entered<'_, R>,
    b: &mut Begin,
    waker: &Waker,
) -> Result<Option<Completion>, Error> {
    let d = match b.deferring.take() {
        Some(d) => d,
        None => {
            let id = e.txn_id();
            e.db.admit_database()
                .map_err(|err| e.write_error(id, err))?;
            let txn = Stops {
                cancel: None,
                deadline: b.opts.deadline,
                limit: None,
            };
            txn.check(&e.rt)?;
            e.reads_after(b.opts.after)?;
            if !b.opts.deferrable {
                let tx = match b.opts.read_only {
                    true => e.begin_read(id)?,
                    false => e.begin(id)?,
                };
                return Ok(Some(opened(e, b, id, tx)));
            }
            Deferring::begin(e, id)?
        }
    };
    let d = d.poll(e, waker)?;
    if d.safe {
        return Ok(Some(opened(e, b, d.id, d.tx)));
    }
    b.deferring = Some(d);
    Ok(None)
}

/// Add `tx`, the transaction `id` that `b` began, to the registry under the file's transaction
/// and idle limits. Returns the Begin's completion.
fn opened<R: Runtime>(e: &Entered<'_, R>, b: &Begin, id: TxnId, tx: Txn) -> Completion {
    e.db.tag(&tx, id.get(), b.session, true);
    let began = tx.began();
    let expiry = Expiry::new(e.rt.now(), &e.settings.lock(&e.rt));
    let open = Arc::new(Open {
        rt: e.rt.clone(),
        id,
        key: b.key.clone(),
        slot: Slot::new(e.rt.clone(), id, tx, expiry, &e.reaper),
        began,
        read_only: b.opts.read_only,
        assertion: b.opts.assert.clone(),
        deadline: b.opts.deadline,
        limit: b.opts.limit,
        class: b.class,
        rank: b.opts.priority,
        claims: Lock::new(Claims::default()),
        carried: Lock::new(Carried::default()),
        by: b.by.clone(),
    });
    let registry = &e.activity.registry;
    registry.open.lock(&registry.rt).insert(id, open);
    Completion::Begun { txn: id }
}

/// A transaction the registry forgets once this drops, as a fatal I/O failure unwinds too.
struct Forgotten<'a, R: Runtime>(&'a Registry<R>, TxnId);

impl<R: Runtime> Drop for Forgotten<'_, R> {
    fn drop(&mut self) {
        self.0.forget(self.1);
    }
}

/// Commit or roll back `open`, then forget it: while either runs, the registry finds the
/// transaction and answers another session `TransactionBusy`.
fn end<R: Runtime>(
    e: &Entered<'_, R>,
    open: &Open<R>,
    commit: bool,
    request: Option<&mut Runs<R>>,
) -> Result<Completion, Error> {
    let _forgotten = Forgotten(&e.activity.registry, open.id);
    if commit {
        commit_open(e, open, request)
    } else {
        roll_back(e, open)
    }
}

/// Commit `open`, recording `request` in its transaction. Fail with what ended it when the
/// engine has ended it, and with `UnknownTransaction` once a Commit or Rollback has.
fn commit_open<R: Runtime>(
    e: &Entered<'_, R>,
    open: &Open<R>,
    mut request: Option<&mut Runs<R>>,
) -> Result<Completion, Error> {
    let tx = open.take(e)?.consume();
    let (role, caller) = &open.by;
    let by = CommitBy {
        role,
        caller,
        origin: &CallOrigin::Interactive,
    };
    let recorded = match &mut request {
        Some(r) => r.record(e, open.id, &tx, requests::no_rows(), 1, None),
        None => Ok(()),
    };
    if let Err(err) = recorded {
        return Err(either(e.abandon(open.id, *tx, || err)));
    }
    let at = e.commit_by(open.id, *tx, &by, None).map_err(either)?;
    if let Some(r) = request {
        r.committed(Position::from(at));
    }
    Ok(Completion::Committed {
        position: Position::from(at),
        attempts: 1,
        incomplete: false,
    })
}

/// Roll back `open`, which succeeds when the engine has ended it, failing only with the failure
/// of the record of the engine's abort of it, and fails with `UnknownTransaction` once a Commit
/// or Rollback has.
fn roll_back<R: Runtime>(e: &Entered<'_, R>, open: &Open<R>) -> Result<Completion, Error> {
    let (tx, unrecorded) = open.slot.close_open().ok_or_else(unknown)?;
    if let Some(failed) = unrecorded {
        return Err(failed);
    }
    if let Some(tx) = tx {
        #[expect(
            clippy::disallowed_methods,
            reason = "permanent: a rollback ends the transaction with no failure"
        )]
        e.abort(open.id, *tx)?;
    }
    Ok(Completion::RolledBack)
}

/// The session and, on a bound connection, the binding a request of a transaction comes through.
struct Through<'a, R: Runtime> {
    session: &'a RoleSession<R>,
    binding: Option<&'a RoleBinding<R>>,
}

impl<R: Runtime> Through<'_, R> {
    fn key(&self) -> Key {
        Key {
            role: self.session.id,
            binding: self.binding.map(|b| {
                let b = b.binding();
                BoundTo {
                    name: b.bundle.clone(),
                    pins: b.pins,
                    hash: b.catalog,
                }
            }),
        }
    }

    fn engine(&self) -> Result<Handle<R>, Error> {
        self.session.engine.upgrade().ok_or_else(Error::closed)
    }

    /// Returns a claim on transaction `txn` for request `r` of the session.
    fn claimed(&self, e: &Handle<R>, txn: TxnId, r: Naming) -> Result<Claim<R>, Error> {
        let e = e.enter();
        let open = e.activity.registry.find(txn, &self.key(), r)?;
        open.claim(self.session.live.id())
    }

    fn begin(&self, opts: &TxnOptions) -> Result<Task<R>, Error> {
        if opts.deferrable && !opts.read_only {
            return Err(Error::invalid("only a read-only transaction is deferrable"));
        }
        let handle = self.engine()?;
        let from = self.session.live.caller();
        let (origin, queued) = match self.binding {
            Some(b) => (
                CallOrigin::Registered {
                    bundle: b.registered().name().to_owned(),
                    query: 0,
                },
                b.registered()
                    .queued(from, &[], opts.priority, opts.deadline),
            ),
            None => (
                CallOrigin::AdHoc(text_hash("")),
                Queued::new(
                    from,
                    Priority::AdHoc,
                    opts.priority,
                    opts.deadline,
                    CALL_BYTES,
                ),
            ),
        };
        let caller = service(handle.enter().schema(), &self.session.name);
        let authority = self.session.authority();
        authority.admit_principal(self.session, &caller, &origin, opts.assert.as_ref())?;
        let entry = queued.entry(&handle.enter().rt);
        let begin = Begin {
            key: self.key(),
            session: self.session.live.id(),
            by: (self.session.name.clone(), caller),
            opts: opts.clone(),
            class: entry.priority,
            deferring: None,
        };
        control(&handle, entry, false, Act::Begin(Box::new(begin)))
    }

    fn end(&self, txn: TxnId, commit: bool, request: Option<RequestId>) -> Result<Task<R>, Error> {
        let handle = self.engine()?;
        self.session.authority().principal(self.session, None)?;
        let r = if commit {
            Naming::Commit
        } else {
            Naming::Rollback
        };
        let request = match request {
            Some(id) => {
                let args = *blake3::hash(&txn.get().to_le_bytes()).as_bytes();
                let hash = call_hash(&self.session.name, &CallOrigin::Interactive, &args);
                let admission = handle.call()?.admit_request(id, hash)?;
                match admission {
                    Admission::Runs(runs) => Some(runs),
                    Admission::Resent(resent) => {
                        let from = self.session.live.caller();
                        let queued = Queued::new(from, Priority::AdHoc, None, None, CALL_BYTES);
                        let entry = queued.entry(&handle.enter().rt);
                        return control(&handle, entry, false, Act::Resent(resent));
                    }
                }
            }
            None => None,
        };
        let claim = self.claimed(&handle, txn, r)?;
        let open = claim.open().clone();
        let entry = Entry {
            caller: self.session.live.caller(),
            priority: open.class,
            rank: open.rank.unwrap_or(u8::MAX),
            start: open.began,
            bytes: CALL_BYTES,
            deadline: None,
        };
        let past = open.admits_past(commit);
        let act = Act::End {
            claim,
            commit,
            request,
        };
        control(&handle, entry, past, act)
    }

    fn submit_text(
        &self,
        txn: TxnId,
        text: &str,
        params: &[(&str, Ty, Val)],
        opts: TaskOptions,
    ) -> Result<Task<R>, Error> {
        let e = self.engine()?;
        let claim = self.claimed(&e, txn, Naming::Call)?;
        let opts = claim.open().options(opts)?;
        if opts.request.is_some() {
            return Err(requests::numbered_in_txn());
        }
        unchecked::submit(&e, self.session, claim, text, params, opts)
    }
}

/// Admit `act` to the scheduler as a task queued at `entry`, past the admission bounds when `past`.
fn control<R: Runtime>(
    handle: &Handle<R>,
    entry: Entry,
    past: bool,
    act: Act<R>,
) -> Result<Task<R>, Error> {
    let e = handle.call()?;
    let sched = e.scheduler();
    let shared = Arc::new(Shared {
        rt: e.rt.clone(),
        state: Lock::new(State::control()),
    });
    let control = Box::new(Control {
        engine: handle.downgrade(),
        shared: shared.clone(),
        act,
    });
    let queued = if past {
        sched.admit_past(entry, control)
    } else {
        sched.admit(entry, control)
    };
    match queued {
        Ok(admitted) => Ok(Task::owned(shared, admitted)),
        Err(Refused { reason, .. }) => Err(refusal(reason)),
    }
}

impl<R: Runtime> RoleSession<R> {
    fn through(&self) -> Through<'_, R> {
        Through {
            session: self,
            binding: None,
        }
    }

    /// Begin an interactive transaction of the session's role, unbound, as a task whose
    /// completion names it. Its later requests may come through any ad hoc session of the role.
    ///
    /// Postconditions:
    /// - The transaction runs for the principal `opts` asserts, else the role's, under the
    ///   file's transaction and idle limits as they are when it begins, and ends at either.
    /// - Neither cancelling nor dropping the task stops it.
    pub fn begin(&self, opts: &TxnOptions) -> Result<Task<R>, Error> {
        self.through().begin(opts).map_err(served)
    }

    /// Submit ad hoc `text` as a call of transaction `txn`, as
    /// [`submit_text`](RoleSession::submit_text) submits it outside one.
    ///
    /// The call is checked and runs once every request of the transaction received before it has
    /// let go of the transaction: text the check refuses completes the task as failed. A call that
    /// fails, or is cancelled or dropped before its statements end, takes back its effects and
    /// leaves the transaction open, except that a failure ending the transaction, such as a
    /// serialization failure, aborts it. One cancelled or dropped after its statements end keeps
    /// its effects and abandons its remaining output.
    ///
    /// Errors:
    /// - `UnknownTransaction` for a transaction that does not exist, has ended other than at a
    ///   limit, or is of another role or binding.
    /// - `TransactionExpired` for one a limit ended.
    /// - `TransactionBusy` while requests of another session hold it.
    /// - `Invalid` for options stating an assertion, a position to read after or a rerun count.
    pub fn submit_text_in(
        &self,
        txn: TxnId,
        text: &str,
        params: &[(&str, Ty, Val)],
        opts: TaskOptions,
    ) -> Result<Task<R>, Error> {
        (self.through().submit_text(txn, text, params, opts)).map_err(served)
    }

    /// Commit transaction `txn` as a task, refused as
    /// [`submit_text_in`](RoleSession::submit_text_in) is refused, deduplicated by `request` as
    /// [`TaskOptions::request`] states. Neither cancelling nor dropping the task stops it. The
    /// commit is `local` whatever level `_durability` names.
    pub fn commit(
        &self,
        txn: TxnId,
        _durability: Option<Durability>,
        request: Option<RequestId>,
    ) -> Result<Task<R>, Error> {
        self.through().end(txn, true, request).map_err(served)
    }

    /// Roll back transaction `txn` as a task, as [`commit`](RoleSession::commit) commits it.
    pub fn rollback(&self, txn: TxnId) -> Result<Task<R>, Error> {
        self.through().end(txn, false, None).map_err(served)
    }
}

impl<R: Runtime> RoleBinding<R> {
    fn through(&self) -> Through<'_, R> {
        Through {
            session: self.session(),
            binding: Some(self),
        }
    }

    /// Begin an interactive transaction as [`RoleSession::begin`] does, bound to the binding's
    /// registration. Its later requests may come through any binding of the role to the same
    /// registration and versions.
    pub fn begin(&self, opts: &TxnOptions) -> Result<Task<R>, Error> {
        self.through().begin(opts).map_err(served)
    }

    /// Submit the call of `ordinal` with `args` as a call of transaction `txn`, as
    /// [`submit`](RoleBinding::submit) submits it outside one and refused as
    /// [`RoleSession::submit_text_in`] is.
    pub fn submit_in(
        &self,
        txn: TxnId,
        ordinal: u32,
        args: Vec<Val>,
        opts: TaskOptions,
    ) -> Result<Task<R>, Error> {
        let submitted = || {
            let t = self.through();
            let e = t.engine()?;
            let claim = t.claimed(&e, txn, Naming::Call)?;
            let opts = claim.open().options(opts)?;
            let read_only = Some(claim.open().read_only);
            let AdmittedAs {
                admitted,
                work,
                call,
                entered: _open,
            } = self.admit_registered(&e, ordinal, &args, &opts, read_only)?;
            submit(
                &e,
                Submission {
                    admitted,
                    work,
                    role_call: Some(call),
                },
                opts,
                Some(claim),
            )
        };
        submitted().map_err(served)
    }

    /// Submit ad hoc `text` as a call of transaction `txn`, as
    /// [`RoleSession::submit_text_in`] does.
    pub fn submit_text_in(
        &self,
        txn: TxnId,
        text: &str,
        params: &[(&str, Ty, Val)],
        opts: TaskOptions,
    ) -> Result<Task<R>, Error> {
        (self.through().submit_text(txn, text, params, opts)).map_err(served)
    }

    /// Commit transaction `txn` as [`RoleSession::commit`] does.
    pub fn commit(
        &self,
        txn: TxnId,
        _durability: Option<Durability>,
        request: Option<RequestId>,
    ) -> Result<Task<R>, Error> {
        self.through().end(txn, true, request).map_err(served)
    }

    /// Roll back transaction `txn` as [`RoleSession::rollback`] does.
    pub fn rollback(&self, txn: TxnId) -> Result<Task<R>, Error> {
        self.through().end(txn, false, None).map_err(served)
    }
}

fn unknown() -> Error {
    Error::rejected(RejectReason::UnknownTransaction)
}

/// Returns how a request of a transaction that ended with `cause` is answered: a limit and a
/// storage failure as themselves, anything else as an unknown transaction.
fn disclosed(cause: Error) -> Error {
    if expired(&cause) || matches!(cause, Error::Fatal { .. }) {
        return cause;
    }
    unknown()
}

fn earliest<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
    a.into_iter().chain(b).min()
}

//! The calls the server submits: each an owned task that the engine's workers run in steps, whose
//! results the transport observes in batches under the capacity it supplies.

use crate::api::entered::{Enters, Handle};
use adtb_sys::gated::Gated;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, OnceLock, Weak};
use std::task::{Wake, Waker};
use std::time::Duration;

use adtb_lang::schema::Schema;
use adtb_lang::textual::{Form, print};
use adtb_lang::types::Ty;
use adtb_sys::lock::Lock;

use crate::catalog::saturated;
use crate::exec::{self, Entry, Grant, Refusal, Refused, Resumable, Stopped, Val};
use crate::runtime::Runtime;

use super::super::{
    CallOptions, CancelToken, Closes, Entered, Error, Limit, RejectReason, RetryReason,
};
use super::RoleSession;
use super::activity::{Facts, Wait};
use super::call::{Call, Submission};
use super::gate::AdmittedAs;
use super::requests::RequestId;
use super::result::{Completion, Format, Layout, ResultBatch};
use super::transaction::{Claim, Place};

/// The options of a submitted call.
#[derive(Clone, Debug, Default)]
pub struct TaskOptions {
    pub call: CallOptions,
    pub format: Format,
    /// The id of a request the client may resend, deduplicated as it states. A call of ad hoc
    /// text that only reads ignores it.
    pub request: Option<RequestId>,
}

/// What [`Task::observe`] found.
#[derive(Debug)]
pub enum Observation {
    /// The layout of the batches that follow, before each result's first batch.
    Layout(Arc<Layout>),
    Batch(ResultBatch),
    /// Every batch has been observed; [`Task::drained`] completes the task.
    End,
    Done(Completion),
    /// Nothing yet; the waker passed is woken once an observation may make progress.
    Pending,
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
    pub(super) settled: Option<Completion>,
    pub(super) request: Option<Request>,
    /// Set once the call starts; a request before then settles the task at once.
    pub(super) started: bool,
    /// Set while the call commits; a request then waits for the commit's outcome.
    pub(super) committing: bool,
    pub(super) committed: bool,
    /// Set once a call of an interactive transaction has run its statements: a request then
    /// abandons its output and leaves its effects.
    pub(super) provisional: bool,
    /// Set once the output of a committed or provisional call is abandoned, which marks its
    /// completion incomplete whenever it settles.
    abandoned: bool,
    /// The transport's waker, which wakes with the waking thread unmarked.
    pub(super) observer: Option<Waker>,
    /// The call's waker while it waits for capacity or the drain acknowledgement.
    pub(super) producer: Option<Waker>,
    grant: Weak<Grant>,
    /// Set while the call holds its grant, from its start until it is dropped.
    granted: bool,
    /// Wakers a step of the call notifies once it has left the engine.
    pub(super) deferred: Vec<Waker>,
    /// What the call waits for, `None` while it runs a step or has returned.
    waiting: Option<Wait>,
    /// Set for a Begin, Commit or Rollback, which no request of the owner stops.
    control: bool,
}

impl State {
    /// Returns the state of a Begin, Commit or Rollback.
    pub(super) fn control() -> State {
        State {
            control: true,
            ..State::default()
        }
    }

    /// Record `grant` as the call's, held until [`State::released`].
    pub(super) fn granted(&mut self, grant: &Arc<Grant>) {
        self.grant = Arc::downgrade(grant);
        self.granted = true;
        self.waiting = None;
    }

    /// Record that the call no longer holds its grant.
    pub(super) fn released(&mut self) {
        self.granted = false;
    }

    /// Settle the task with `c` unless it has settled, discarding unobserved batches of a
    /// failure. A failure is settled as [`served`] answers it.
    pub(super) fn settle(&mut self, c: Completion) {
        if self.settled.is_some() {
            return;
        }
        let c = match c {
            Completion::Failed(e) => {
                self.discard();
                self.produced = true;
                Completion::Failed(served(e))
            }
            c => c,
        };
        self.settled = Some(c);
        self.mark_abandoned();
    }

    /// Abandon the output of a committed or provisional call: discard unobserved batches and,
    /// when a batch is discarded or still to come, mark its completion incomplete, now or when it
    /// settles. A no-op once the output has been produced and drained.
    pub(super) fn abandon(&mut self) {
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
    fn observed(&mut self) -> Option<Observation> {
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
            let grant = if s.granted { s.grant.upgrade() } else { None };
            (s.started, s.waiting.clone(), grant)
        };
        Observed {
            started,
            waiting,
            grant: grant.map_or(0, |g| g.limit()),
        }
    }

    /// Fail with what the call's owner asked, once it has asked the call to stop.
    pub(super) fn requested(&self) -> Result<(), Error> {
        let requested = self.state.lock(&self.rt).request;
        requested.map_or(Ok(()), |r| Err(r.error()))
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
    pub(super) fn resumed(&self) {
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
    pub(super) fn notify(&self) {
        for w in self.deferred() {
            w.wake();
        }
    }

    /// Returns the wakers [`defer`](Shared::defer) kept, keeping none.
    pub(super) fn deferred(&self) -> Vec<Waker> {
        std::mem::take(&mut self.state.lock(&self.rt).deferred)
    }

    /// Record the owner's request `r`, and stop the call unless it has committed, settled, or
    /// produced and drained its output: cancel its running statement through `token` and
    /// withdraw it from the scheduler. A call that committed keeps its output on a cancel.
    fn request(&self, admitted: &exec::Admitted<R>, r: Request, token: &CancelToken) {
        let stop = self.with(|s| {
            let decided = s.committed || s.provisional;
            if s.control || (s.drained && s.produced) || (s.settled.is_some() && !decided) {
                return (false, [None, None]);
            }
            if decided {
                if r != Request::Cancel || s.provisional {
                    s.abandon();
                    return (true, s.wakers());
                }
                return (false, [None, None]);
            }
            let r = *s.request.get_or_insert(r);
            if !s.started {
                s.settle(Completion::Failed(r.error()));
                return (true, s.wakers());
            }
            (!s.committing, [None, None])
        });
        if stop {
            if !self.state.lock(&self.rt).committed {
                token.cancel();
            }
            admitted.cancel();
        }
    }
}

/// A waker of the embedder's, woken and dropped with the calling thread unmarked so a panic in
/// it unwinds.
struct Unmarked(Option<Waker>);

impl Unmarked {
    /// Returns a waker that wakes `waker`, cloned with the calling thread unmarked.
    fn of(waker: &Waker) -> Waker {
        let _outside = adtb_sys::outside::outside();
        Waker::from(Arc::new(Unmarked(Some(waker.clone()))))
    }
}

impl Wake for Unmarked {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let _outside = adtb_sys::outside::outside();
        if let Some(w) = &self.0 {
            w.wake_by_ref();
        }
    }
}

impl Drop for Unmarked {
    fn drop(&mut self) {
        let _outside = adtb_sys::outside::outside();
        drop(self.0.take());
    }
}

/// The waker that cancels a call once its caller's token is cancelled, only the token of the
/// call's own statements until the call is admitted.
pub(super) struct Stopper<R: Runtime> {
    shared: Weak<Shared<R>>,
    /// The call's admission, set once the scheduler admits the call.
    admitted: OnceLock<exec::Admitted<R>>,
    /// The token of the call's own statements.
    cancel: CancelToken,
}

impl<R: Runtime> Wake for Stopper<R> {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.stop(Request::Cancel);
    }
}

impl<R: Runtime> Stopper<R> {
    /// Stop the call as its owner's request `r` does, cancelling only its statements' token until
    /// it is admitted.
    fn stop(&self, r: Request) {
        let _inside = adtb_sys::panics::inside();
        match (self.shared.upgrade(), self.admitted.get()) {
            (Some(shared), Some(admitted)) => shared.request(admitted, r, &self.cancel),
            (Some(shared), None) if r == Request::Terminate => {
                shared.with(|s| {
                    s.request.get_or_insert(r);
                    ((), [None, None])
                });
                self.cancel.cancel();
            }
            _ => self.cancel.cancel(),
        }
    }
}

/// A submitted call, owned by its submitter. Dropping it cancels a call that has not committed
/// and abandons its output.
pub struct Task<R: Runtime = adtb_sys::os::OsRuntime> {
    parts: Gated<Parts<R>>,
    /// The token of the call's own statements, cancelled with the caller's.
    cancel: CancelToken,
    /// The caller's token, and the registration on it that stops the call.
    caller: Option<(CancelToken, u64)>,
    call: Option<i64>,
}

/// What a task's owner reaches of its call.
struct Parts<R: Runtime> {
    shared: Arc<Shared<R>>,
    admitted: exec::Admitted<R>,
}

impl<R: Runtime> std::fmt::Debug for Task<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Task")
            .field("admitted", &self.parts.enter().admitted)
            .finish_non_exhaustive()
    }
}

/// The calls of role sessions that have not ended.
pub(in super::super) struct Running<R: Runtime> {
    next: i64,
    calls: BTreeMap<i64, (Weak<Facts>, Arc<Stopper<R>>)>,
}

impl<R: Runtime> Clone for Running<R> {
    fn clone(&self) -> Self {
        Running {
            next: self.next,
            calls: self.calls.clone(),
        }
    }
}

impl<R: Runtime> Default for Running<R> {
    fn default() -> Self {
        Running {
            next: 1,
            calls: BTreeMap::new(),
        }
    }
}

/// A call that has not ended, with its key and what it shares with its handle.
pub(super) struct LiveCall<R: Runtime> {
    pub(super) key: i64,
    pub(super) facts: Arc<Facts>,
    pub(super) shared: Arc<Shared<R>>,
}

impl<R: Runtime> Running<R> {
    /// Returns the key of a new call `facts` describe, forgetting those that have ended.
    pub(super) fn add(&mut self, facts: &Arc<Facts>, stopper: Arc<Stopper<R>>) -> i64 {
        self.calls.retain(|_, (f, _)| f.strong_count() > 0);
        let id = self.next;
        self.next += 1;
        self.calls.insert(id, (Arc::downgrade(facts), stopper));
        id
    }

    /// Returns the session of call `id`, unless the call has ended.
    pub(in super::super) fn session(&self, id: i64) -> Option<u64> {
        let (facts, _) = self.calls.get(&id)?;
        facts.upgrade().map(|f| f.session().id())
    }

    /// Stop call `id` as its owner's request `r` does, unless the call has ended.
    pub(super) fn stop(&self, id: i64, r: Request) {
        if let Some((_, s)) = self.calls.get(&id) {
            s.stop(r);
        }
    }

    /// Cancel call `id` unless the call has ended.
    pub(in super::super) fn cancel(&self, id: i64) {
        self.stop(id, Request::Cancel);
    }

    /// Returns the keys of the calls of session `session` that have not ended.
    pub(super) fn of(&self, session: u64) -> Vec<i64> {
        self.live()
            .filter(|l| l.facts.session().id() == session)
            .map(|LiveCall { key: id, .. }| id)
            .collect()
    }

    /// Returns each call that has not ended, with its key and what it shares with its handle.
    pub(super) fn live(&self) -> impl Iterator<Item = LiveCall<R>> + '_ {
        self.calls.iter().filter_map(|(id, (f, s))| {
            Some(LiveCall {
                key: *id,
                facts: f.upgrade()?,
                shared: s.shared.upgrade()?,
            })
        })
    }
}

impl<R: Runtime> Task<R> {
    /// Returns the task of `admitted`, which shares `shared` and has no caller's token.
    pub(super) fn owned(shared: Arc<Shared<R>>, admitted: exec::Admitted<R>) -> Task<R> {
        Task {
            parts: Gated::new(Parts { shared, admitted }),
            cancel: CancelToken::new(),
            caller: None,
            call: None,
        }
    }

    /// Returns the key of the call's row of `sys::calls`, for a role session's call.
    pub fn call(&self) -> Option<i64> {
        self.call
    }

    /// Returns the next layout or batch, the end of the batches, the completion, or pending
    /// with `waker` registered. Never runs a statement.
    pub fn observe(&self, waker: &Waker) -> Observation {
        let parts = self.parts.enter();
        let seen = parts.shared.state.lock(&parts.shared.rt).observed();
        if let Some(seen) = seen {
            return seen;
        }
        let observer = Unmarked::of(waker);
        let mut s = parts.shared.state.lock(&parts.shared.rt);
        if let Some(seen) = s.observed() {
            drop(s);
            return seen;
        }
        let replaced = s.observer.replace(observer);
        drop(s);
        drop(replaced);
        Observation::Pending
    }

    /// Allow the call to form `bytes` more of batches.
    pub fn supply(&self, bytes: usize) {
        self.parts.enter().shared.with(|s| {
            s.room = s.room.saturating_add(bytes);
            ((), [None, s.producer.take()])
        });
    }

    /// Acknowledge that the last batch's encoded bytes have been sent.
    pub fn drained(&self) {
        self.parts.enter().shared.with(|s| {
            s.drained = true;
            ((), [s.observer.take(), s.producer.take()])
        });
    }

    /// Cancel the call unless it has committed or finished. Does not wait for a worker.
    pub fn cancel(&self) {
        self.request(Request::Cancel);
    }

    /// Abandon the output of a stream idle past `limit`: an uncommitted call fails with
    /// `StreamIdle`, a committed one keeps its commit and marks its output incomplete.
    pub fn expire_idle(&self, limit: Duration) {
        self.request(Request::Idle(limit));
    }

    /// Returns the bytes the call's grant has out, batches handed out included.
    pub fn held(&self) -> usize {
        let parts = self.parts.enter();
        let grant = parts.shared.state.lock(&parts.shared.rt).grant.upgrade();
        grant.map_or(0, |g| g.used())
    }

    fn request(&self, r: Request) {
        let parts = self.parts.enter();
        parts.shared.request(&parts.admitted, r, &self.cancel);
    }
}

impl<R: Runtime> Drop for Task<R> {
    fn drop(&mut self) {
        let parts = self.parts.enter();
        if let Some((token, id)) = &self.caller {
            token.forget(*id);
        }
        self.request(Request::Drop);
        let out = std::mem::take(&mut parts.shared.state.lock(&parts.shared.rt).out);
        drop(out);
    }
}

impl<R: Runtime> RoleSession<R> {
    /// Submit ad hoc `text` as a task, each free name typed and bound by `params`.
    ///
    /// A role but the embedded owner holds `adhoc`, and its text needs what each command requires
    /// and the grants for all it reads and writes, checked at submit and again when the task leaves
    /// the queue. Refuse other text with `Denied`, recorded in the audit, and a call the admission
    /// queue has no room for, without running it. A call refused or stopped as the database closes
    /// fails with `Retry { Shutdown }`.
    pub fn submit_text(
        &self,
        text: &str,
        params: &[(&str, Ty, Val)],
        opts: TaskOptions,
    ) -> Result<Task<R>, Error> {
        let submitted = || {
            let e = self.engine.upgrade().ok_or_else(Error::closed)?;
            let AdmittedAs {
                admitted,
                work,
                call,
                entered: _open,
            } = self.admit_text(&e, text, None, true, params, &opts)?;
            submit(
                &e,
                Submission {
                    admitted,
                    work,
                    role_call: Some(call),
                },
                opts,
                None,
            )
        };
        submitted().map_err(served)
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

/// Returns the BLAKE3-256 hash of the canonical text of `params`, by name.
pub(super) fn args_hash(schema: &Schema, params: &[(&str, &Ty, &Val)]) -> Result<[u8; 32], Error> {
    let mut sorted: Vec<_> = params.iter().collect();
    sorted.sort_by_key(|(name, ..)| *name);
    let mut hasher = blake3::Hasher::new();
    for (name, ty, value) in sorted {
        let shown = print(*value, &Form::of(schema, ty)).map_err(|_| {
            Error::invalid(format!("parameter `{name}` does not print as its type"))
        })?;
        hasher.update(name.as_bytes());
        hasher.update(b"=");
        hasher.update(shown.as_bytes());
        hasher.update(b"\n");
    }
    Ok(*hasher.finalize().as_bytes())
}

pub(super) fn submit<R: Runtime>(
    handle: &Handle<R>,
    submission: Submission<R>,
    opts: TaskOptions,
    txn: Option<Claim<R>>,
) -> Result<Task<R>, Error> {
    let Submission {
        admitted,
        work,
        role_call,
    } = &submission;
    let request =
        (handle.call()?).admit_call(admitted.prepared(), work, role_call.as_ref(), &opts, &txn)?;
    let entry = admitted.entry();
    let facts = role_call.as_ref().map(|c| {
        let (query, fingerprint) = admitted.prepared().fingerprint();
        let clock = handle.enter().clock();
        let deadline = opts.call.deadline.map(super::super::micros);
        let facts = Facts::new(c.session.clone(), query, clock, entry.priority, deadline);
        facts.checked(fingerprint);
        Arc::new(facts)
    });
    launch(handle, entry, None, facts.clone(), opts, |shared, opts| {
        Box::new(Call::new(
            handle, shared, submission, facts, opts, txn, request,
        ))
    })
}

/// Admit the call `make` makes of its shared state and its options to the scheduler as a task
/// queued at `entry`, not to start before the turn of the place given comes. `facts` describe a
/// role's call.
pub(super) fn launch<R: Runtime>(
    handle: &Handle<R>,
    entry: Entry,
    place: Option<Place<R>>,
    facts: Option<Arc<Facts>>,
    mut opts: TaskOptions,
    make: impl FnOnce(Arc<Shared<R>>, TaskOptions) -> Box<dyn Resumable>,
) -> Result<Task<R>, Error> {
    let e = handle.enter();
    let sched = e.scheduler();
    let rt = &e.rt;
    let shared = Arc::new(Shared {
        rt: rt.clone(),
        state: Lock::new(State::default()),
    });
    let cancel = CancelToken::new();
    let stopper = Arc::new(Stopper {
        shared: Arc::downgrade(&shared),
        admitted: OnceLock::new(),
        cancel: cancel.clone(),
    });
    let call_id = match &facts {
        Some(f) => {
            e.sample_waits();
            Some(e.activity.add_call(f, stopper.clone())?)
        }
        None => None,
    };
    let caller = opts.call.cancel.replace(cancel.clone()).map(|t| {
        let id = t.on_cancel(Waker::from(stopper.clone()));
        (t, id)
    });
    let call = make(shared.clone(), opts);
    let queued = match &place {
        Some(_) => sched.admit_held(entry, call),
        None => sched.admit(entry, call),
    };
    match queued {
        Ok(admitted) => {
            if stopper.admitted.set(admitted.clone()).is_err() {
                panic!("a call is admitted once");
            }
            if caller.as_ref().is_some_and(|(t, _)| t.is_cancelled()) {
                stopper.wake_by_ref();
            }
            if let Some(place) = place {
                let waker = admitted.waker();
                if place.first(&waker) {
                    waker.wake();
                }
            }
            Ok(Task {
                parts: Gated::new(Parts { shared, admitted }),
                cancel,
                caller,
                call: call_id,
            })
        }
        Err(Refused { reason, .. }) => {
            if let Some((t, id)) = &caller {
                t.forget(*id);
            }
            Err(refusal(reason))
        }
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

/// A call that settles as failed, its audit row written first.
pub(super) trait Ending<R: Runtime>: Resumable + Sized {
    fn engine(&self) -> Option<Handle<R>>;

    fn close(&self) -> &Closes;

    fn shared(&self) -> &Arc<Shared<R>>;

    /// Take what stopped the call, given to [`Ending::give_back`] while its audit row waits.
    fn stopping(&mut self) -> Option<Error>;

    /// Returns whether its audit row is still to be written.
    fn unrecorded(&self) -> bool;

    /// Record the failure `err`, or the owner's request that replaces it. Returns the error to
    /// settle with.
    fn audited(&mut self, e: &Entered<'_, R>, err: Error) -> Error;

    /// Let go of what the call holds of its transaction and the budget, `err` its answer once its
    /// audit row is written.
    fn give_back(&mut self, err: Error);

    /// Settle the call as failed with `err`, keeping the wakers to wake for [`Shared::notify`].
    fn fail(&mut self, err: Error);
}

/// Settle `call` as stopped, in a later step while its audit row waits for the engine.
pub(super) fn stop<R: Runtime, C: Ending<R>>(mut call: Box<C>, why: Stopped) {
    let mut err = call.stopping().unwrap_or_else(|| stopped(why));
    if let Some(handle) = call.engine() {
        let entered = handle.step();
        if let Some(failed) = handle.enter().failed_storage() {
            err = failed;
        } else if let Ok(Some(e)) = &entered {
            err = call.audited(e, err);
        } else if let (Ok(None), true) = (&entered, call.unrecorded())
            && why != Stopped::ShutDown
        {
            call.give_back(err);
            return handle.enter().scheduler().resume(call);
        }
    }
    wake_ended(&mut *call, err);
}

/// Settle `call` as failed with `err`. While the engine closes, its observer is woken once the
/// close has ended.
pub(super) fn wake_ended<R: Runtime>(call: &mut impl Ending<R>, err: Error) {
    call.fail(err);
    let shared = call.shared();
    let wakers = shared.deferred();
    let now = match call.close().lock(&shared.rt).as_mut() {
        Some(c) => {
            c.kept.extend(wakers);
            Vec::new()
        }
        None => wakers,
    };
    now.into_iter().for_each(Waker::wake);
}

/// Returns the error of a call the scheduler stopped for `why`.
pub(super) fn stopped(why: Stopped) -> Error {
    match why {
        Stopped::Cancelled => Error::rejected(RejectReason::Cancelled),
        Stopped::DeadlineExceeded => Error::rejected(RejectReason::DeadlineExceeded),
        Stopped::ShutDown => Error::Retry {
            reason: RetryReason::Shutdown,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;

    use adtb_sys::os::{Backend, OsRuntime};

    use crate::exec::{Caller, Priority};
    use crate::runtime::Threads;

    use super::super::super::admitted::{Authority, Queued};
    use super::super::super::text::Prepared;
    use super::super::super::{CreateOptions, Database, Log, OWNER_ROLE, OpenOptions};
    use super::super::call::{RoleCall, Work};
    use super::super::gate::Readmission;
    use super::super::tables::{CallOrigin, RoleId};
    use super::*;

    /// A waker counting the wakes a worker runs while the engine is held open for a call.
    struct Probe {
        db: Database,
        main: std::thread::Thread,
        under: AtomicUsize,
    }

    impl Wake for Probe {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            if std::thread::current().id() != self.main.id()
                && self.db.tested().open.try_write().is_none()
            {
                self.under.fetch_add(1, Ordering::AcqRel);
            }
            self.main.unpark();
        }
    }

    /// Returns a new directory `name` under the target directory, a relative one taken from the
    /// workspace root, else under the temporary one, and a database in it run on one worker.
    fn opened(name: &str) -> (std::path::PathBuf, Database) {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = std::env::var_os("CARGO_TARGET_DIR")
            .map_or_else(std::env::temp_dir, |d| root.join(d))
            .join(format!("{name}-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        let rt = OsRuntime::new(&dir, Backend::Pool { threads: 1 });
        let schema = "module m\nadd module m\nadd type Item = { id: Key items, n: I64 }\nadd relation items : Item key id generate sequence\n";
        let db = Database::open_in(
            rt,
            "wakes.adt",
            &Log::new([schema]),
            &OpenOptions {
                create: Some(CreateOptions::default()),
                workers: Some(1),
                ..OpenOptions::default()
            },
        )
        .unwrap();
        (dir, db)
    }

    #[test]
    fn a_close_reentered_on_the_closing_thread_returns_at_once() {
        let (dir, db) = opened("task-reentry");
        let e = db.tested();
        *e.close.lock(&e.rt) = Some(super::super::super::Close {
            by: e.rt.current(),
            kept: Vec::new(),
        });
        db.clone().close().unwrap();
        let open = db
            .query_text("count(i for i in items)", &[], &CallOptions::default())
            .unwrap();
        let counts: Vec<_> = open
            .items
            .into_iter()
            .map(crate::test_world::api::printed)
            .collect();
        assert_eq!(vec![vec!["0"]], counts);
        *e.close.lock(&e.rt) = None;
        db.close().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_observer_wake_runs_under_the_open_guard() {
        let (dir, db) = opened("task-wakes");
        db.query_text(
            "insert items from (from a in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9], b in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9] select { n: a * 10 + b })",
            &[],
            &CallOptions::default(),
        )
        .unwrap();
        let owner = db.role_authority().session(OWNER_ROLE).unwrap();
        let probe = Arc::new(Probe {
            db: db.clone(),
            main: std::thread::current(),
            under: AtomicUsize::new(0),
        });
        let waker = Waker::from(probe.clone());
        let task = owner
            .submit_text("from i in items select i.n", &[], TaskOptions::default())
            .unwrap();
        let mut rows = 0;
        loop {
            task.supply(64);
            match task.observe(&waker) {
                Observation::Pending => std::thread::park(),
                Observation::Batch(b) => rows += b.len(),
                Observation::End => task.drained(),
                Observation::Done(_) => break,
                Observation::Layout(_) => {}
            }
        }
        assert_eq!(100, rows);
        assert_eq!(0, probe.under.load(Ordering::Acquire));
        drop(task);
        db.close().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_readmission_failing_but_for_denied_records_a_failed_call() {
        let scratch = adtb_testkit::scratch::Scratch::new("readmit-fixtures", "readmit");
        let rt = OsRuntime::new(scratch.path(), Backend::Pool { threads: 1 });
        let log = Log::new(["module example\nadd module example\n"]);
        let options = OpenOptions {
            create: Some(CreateOptions::default()),
            workers: Some(1),
            pool_bytes: Some(4 * 1024 * 1024),
            ..OpenOptions::default()
        };
        let db = Database::open_in(rt, "readmit.adt", &log, &options).expect("open");
        let e = db.tested();
        let caller = e.principal(None).expect("principal");
        let parsed = Prepared::parsed("verify").expect("parses");
        let p = Prepared::of_items(&e.over(&e.compiled), &e.explained(), &parsed, &[], caller)
            .expect("checks");
        let call = RoleCall {
            role: "w".to_owned(),
            session: super::super::activity::Live::detached("w"),
            origin: CallOrigin::AdHoc([0; 32]),
            args: [0; 32],
            readmission: Some(Readmission::Text {
                session: RoleSession {
                    live: super::super::activity::Live::detached("w"),
                    engine: crate::api::entered::WeakHandle::new(),
                    id: RoleId(1),
                    name: "w".to_owned(),
                },
                text: [0; 32],
                items: Vec::new(),
                params: Vec::new(),
                assertion: None,
            }),
        };
        let queued = Queued::new(Caller::Process, Priority::AdHoc, None, None, 0);
        let admitted = e
            .enter()
            .expect("it is open")
            .admit_program(p, &queued, Authority::Owner)
            .expect("it is admitted");
        let task = submit(
            &db.engine,
            Submission {
                admitted,
                work: Work::Text,
                role_call: Some(call),
            },
            TaskOptions::default(),
            None,
        )
        .expect("the queue has room");
        let got = loop {
            match task.observe(Waker::noop()) {
                Observation::Done(done) => break done,
                _ => std::thread::yield_now(),
            }
        };
        assert!(
            matches!(
                &got,
                Completion::Failed(Error::Retry {
                    reason: RetryReason::Shutdown
                })
            ),
            "{got:?}"
        );
        let mut rows = db
            .query_text(
                "from a in catalog::audit.Call where a.role == \"w\" select a.seq",
                &[],
                &CallOptions::default(),
            )
            .expect("the audit reads");
        assert_eq!(1, rows.items.remove(0).count());
    }

    #[test]
    fn refusals_map_to_client_errors() {
        assert_eq!(
            Error::Retry {
                reason: RetryReason::Overloaded {
                    retry_after: Duration::ZERO
                }
            },
            refusal(Refusal::Overloaded)
        );
        assert_eq!(
            Error::rejected(RejectReason::StatementLimit {
                limit: Limit::Memory { bytes: 64 }
            }),
            refusal(Refusal::TooLarge { most: 64 })
        );
        let shutdown = Error::Retry {
            reason: RetryReason::Shutdown,
        };
        assert_eq!(shutdown, refusal(Refusal::ShutDown));
        assert_eq!(shutdown, stopped(Stopped::ShutDown));
        assert_eq!(
            Error::rejected(RejectReason::DeadlineExceeded),
            stopped(Stopped::DeadlineExceeded)
        );
    }
}

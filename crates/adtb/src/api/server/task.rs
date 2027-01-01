//! The calls the server submits: each an owned task that the engine's workers run in steps, whose
//! results the transport observes in batches under the capacity it supplies.

use crate::api::entered::{Enters, Handle};
use adtb_sys::gated::{Gated, Last};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock, Weak};
use std::task::{Wake, Waker};
use std::time::Duration;

use adtb_lang::schema::Schema;
use adtb_lang::textual::{Form, print};
use adtb_lang::types::Ty;

use crate::exec::{self, Entry, Val};
use crate::runtime::Runtime;

use super::super::{CallOptions, CancelToken, Error};
use super::RoleSession;
use super::activity::Facts;
use super::call::{Call, RoleCall, Submission};
use super::ending::{CallRow, Doing, GateRefusal, Owed, Request, Serving, Shared, refuse, served};
use super::gate::{AdmittedAs, Coming, request_args};
use super::requests::{Admission, RequestId, Sent};
use super::result::{Completion, Format, Kept, Layout, ResultBatch};
use super::session::text_hash;
use super::tables::CallOrigin;
use super::transaction::{Claim, Place};

/// The options of a submitted call.
#[derive(Clone, Debug, Default)]
pub struct TaskOptions {
    pub call: CallOptions,
    pub format: Format,
    /// The id of a request the client may resend, deduplicated as it states. A call of ad hoc
    /// text that only reads ignores the number, but like any numbered call first reads what is
    /// recorded of it, and fails when that cannot be read.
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

impl<R: Runtime> Last for Parts<R> {}

impl<R: Runtime> std::fmt::Debug for Task<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Task")
            .field("admitted", &self.parts.enter().admitted)
            .finish_non_exhaustive()
    }
}

/// The calls of role sessions that have not ended or whose report holds their grant.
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

/// A call of a role session, with its key and what it shares with its handle.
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
        let call = self.live().find(|l| l.key == id && !l.shared.reports())?;
        Some(call.facts.session().id())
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
            .filter(|l| l.facts.session().id() == session && !l.shared.reports())
            .map(|LiveCall { key: id, .. }| id)
            .collect()
    }

    /// Returns each call, with its key and what it shares with its handle.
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
        self.observe_keeping(waker, &mut None)
    }

    /// Observe as `observe` does, leaving in `kept` the grant of a call that completes with a
    /// violation, which counts the bytes of its report.
    pub fn observe_keeping(&self, waker: &Waker, kept: &mut Option<Kept>) -> Observation {
        let seen = self.seen(waker);
        if let Observation::Done(_) = seen {
            let parts = self.parts.enter();
            let reply = parts.shared.state.lock(&parts.shared.rt).reply.take();
            *kept = reply;
        }
        seen
    }

    fn seen(&self, waker: &Waker) -> Observation {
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
            let _open = e.call_until(&opts.call.stops())?;
            let mut row = CallRow::new(self, CallOrigin::AdHoc(text_hash(text)))?;
            let args = |schema: &Schema| request_args(schema, params);
            let sent = (self.sent(&e, opts.request, &row.origin, args))
                .map_err(|err| row.refuse(&e, GateRefusal::checked(err)))?;
            let coming = Coming {
                temps: None,
                own: true,
                args: sent.as_ref().and_then(|s| s.args.clone().ok()),
            };
            let admitted = (self.admit_text(&e, text, coming, params, &opts, &mut row))
                .or_else(|refused| self.refused_sent(&e, &row, refused, sent.as_ref()));
            submit_admitted(&e, self, row, admitted, opts, None, sent)
        };
        submitted().map_err(served)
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

/// Submit what the gate made of a call of `session`, whose audit row is `row`: the call it
/// `admitted`, or its refusal.
pub(super) fn submit_admitted<R: Runtime>(
    handle: &Handle<R>,
    session: &RoleSession<R>,
    row: CallRow,
    admitted: Result<AdmittedAs<'_, R>, GateRefusal>,
    opts: TaskOptions,
    txn: Option<Claim<R>>,
    sent: Option<Sent<R>>,
) -> Result<Task<R>, Error> {
    let AdmittedAs {
        admitted,
        work,
        readmission,
        entered: _open,
    } = admitted.map_err(|refused| row.refuse(handle, refused))?;
    let call = RoleCall {
        row,
        session: session.live.clone(),
        readmission,
    };
    submit(handle, Submission { admitted, work }, call, opts, txn, sent)
}

fn submit<R: Runtime>(
    handle: &Handle<R>,
    submission: Submission,
    call: RoleCall<R>,
    opts: TaskOptions,
    txn: Option<Claim<R>>,
    sent: Option<Sent<R>>,
) -> Result<Task<R>, Error> {
    let Submission { admitted, work } = &submission;
    let RoleCall {
        row,
        session,
        readmission,
    } = call;
    let request = match sent {
        Some(sent) => (handle.call()?)
            .admit_call(admitted.prepared(), work, sent)
            .map_err(|err| row.refuse(handle, GateRefusal::checked(err)))?,
        None => None,
    };
    let (runs, resent) = match request {
        Some(Admission::Runs(runs)) => (Some(runs), None),
        Some(Admission::Resent(resent)) => (None, Some(resent)),
        None => (None, None),
    };
    let entry = admitted.entry();
    let (query, fingerprint) = admitted.prepared().fingerprint();
    let clock = handle.enter().clock();
    let deadline = opts.call.deadline.map(super::super::micros);
    let mut facts = Facts::new(session, query, clock, entry.priority, deadline);
    facts.checked(fingerprint);
    facts.stops(admitted.prepared().only_stops());
    let facts = Arc::new(facts);
    launch(handle, entry, None, facts.clone(), opts, |shared, opts| {
        let owed = Owed::new(handle, shared, Some(row), runs, txn);
        let facts = Some(facts);
        Serving(Call::new(
            handle,
            owed,
            submission,
            readmission,
            facts,
            opts,
            resent,
        ))
    })
}

/// Admit the call `make` makes of its shared state and its options to the scheduler as a task
/// queued at `entry`, not to start before the turn of the place given comes. `facts` describe the
/// call.
pub(super) fn launch<R: Runtime, D: Doing<R = R>>(
    handle: &Handle<R>,
    entry: Entry,
    place: Option<Place<R>>,
    facts: Arc<Facts>,
    mut opts: TaskOptions,
    make: impl FnOnce(Arc<Shared<R>>, TaskOptions) -> Serving<D>,
) -> Result<Task<R>, Error> {
    let e = handle.enter();
    let sched = e.scheduler();
    let rt = &e.rt;
    let shared = Shared::new(rt.clone(), false);
    let cancel = CancelToken::new();
    let stopper = Arc::new(Stopper {
        shared: Arc::downgrade(&shared),
        admitted: OnceLock::new(),
        cancel: cancel.clone(),
    });
    e.sample_waits();
    let caller = opts.call.cancel.replace(cancel.clone()).map(|t| {
        let id = t.on_cancel(Waker::from(stopper.clone()));
        (t, id)
    });
    shared.state.lock(rt).facts = Arc::downgrade(&facts);
    let call = make(shared.clone(), opts);
    let queued = match e.activity.add_call(&facts, stopper.clone()) {
        Ok(id) => match &place {
            Some(_) => sched.admit_held(entry, Box::new(call)),
            None if facts.past => sched.admit_past(entry, Box::new(call)),
            None => sched.admit(entry, Box::new(call)),
        }
        .map(|admitted| (admitted, id))
        .map_err(refuse),
        Err(err) => Err(call.refuse(handle, err)),
    };
    match queued {
        Ok((admitted, id)) => {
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
                call: Some(id),
            })
        }
        Err(err) => {
            if let Some((t, id)) = &caller {
                t.forget(*id);
            }
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;

    use adtb_sys::os::{Backend, OsRuntime};

    use crate::exec::{Caller, Priority, Refusal, Stopped};
    use crate::runtime::Threads;

    use super::super::super::admitted::{Authority, Queued};
    use super::super::super::text::Prepared;
    use super::super::super::{
        CreateOptions, Database, Limit, Log, OWNER_ROLE, OpenOptions, RejectReason, RetryReason,
    };
    use super::super::call::{RoleCall, Work};
    use super::super::ending::{refusal, stopped};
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
            row: CallRow {
                role: "w".to_owned(),
                caller: p.caller().clone(),
                origin: CallOrigin::AdHoc([0; 32]),
                args: Some([0; 32]),
            },
            session: super::super::activity::Live::detached("w"),
            readmission: Readmission::Text {
                session: RoleSession {
                    live: super::super::activity::Live::detached("w"),
                    engine: crate::api::entered::WeakHandle::new(),
                    id: RoleId(1),
                    name: "w".to_owned(),
                    entrance: super::super::super::door::OwnEntrance::beginning(),
                },
                items: Vec::new(),
                params: Vec::new(),
                assertion: None,
            },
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
            },
            call,
            TaskOptions::default(),
            None,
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

//! The sessions and the calls of role sessions, as `sys::sessions`, `sys::calls` and the wait
//! relations show them, and `terminate session`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::task::Waker;
use std::time::Duration;

use adtb_lang::ids::{CatCtorId, CatRelId, engine_ctor as k, engine_field as f, engine_rel};
use adtb_lang::schema::Schema;
use adtb_sys::lock::Lock;

use crate::api::server::ending::Observed;
use crate::api::server::task::LiveCall;
use crate::catalog::{OWNER_ROLE, saturated};
use crate::exec::{Caller, Priority, Val};
use crate::mvcc::Gate;
use crate::runtime::Runtime;
use crate::steps::{Step, Steps};
use crate::write::{self, EngineRow, engine_value};

use super::super::{Error, RejectReason};
use super::ending::{Request, Shared};
use super::requests::Requests;
use super::task::{Running, Stopper};
use super::transaction::Registry;
use super::waits::{Sampled, Waits};

/// The sessions issued and the calls of each.
pub(in crate::api) struct Activity<R: Runtime> {
    rt: R,
    /// Each issued session, by its key, until it ends.
    sessions: Lock<BTreeMap<u64, Weak<Live>>>,
    next: AtomicU64,
    /// The calls, replaced whole by each change, so a reader holds the lock only to take the
    /// current map.
    calls: Lock<Arc<Running<R>>>,
    /// The session the engine's own work runs under.
    _engine: Arc<Live>,
    waits: Waits<R>,
    steps: Arc<Steps>,
    pub(super) registry: Registry<R>,
    pub(super) requests: Requests<R>,
}

/// Whose a session is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Whose {
    /// A role's, issued over the server's authority.
    Role,
    /// The program's, of its calls in process.
    Process,
    /// The engine's, of its own work.
    Engine,
}

/// A session, alive while a handle on it or a call it made is held.
#[derive(Debug)]
pub(in crate::api) struct Live {
    id: u64,
    principal: String,
    /// The wall instant it was issued, in microseconds.
    started: i64,
    /// The row of `catalog::bundles` of the bundle it last bound.
    bundle: OnceLock<i64>,
    terminated: AtomicBool,
    /// Wakes the connection it serves once it is terminated.
    waker: OnceLock<Waker>,
    /// Whether a call of it was admitted past the admission bounds and has not ended.
    stopping: AtomicBool,
    whose: Whose,
}

impl Live {
    fn new(id: u64, principal: &str, started: i64, whose: Whose) -> Live {
        Live {
            id,
            principal: principal.to_owned(),
            started,
            bundle: OnceLock::new(),
            terminated: AtomicBool::new(false),
            waker: OnceLock::new(),
            stopping: AtomicBool::new(false),
            whose,
        }
    }

    pub(in crate::api) fn id(&self) -> u64 {
        self.id
    }

    /// Returns whose the session's calls are, in the queues they wait in.
    pub(super) fn caller(&self) -> Caller {
        match self.whose {
            Whose::Role => Caller::Session(self.id),
            Whose::Process => Caller::Process,
            Whose::Engine => Caller::Engine,
        }
    }

    /// Fail with `Terminated` once the session is terminated.
    pub(super) fn open(&self) -> Result<(), Error> {
        if self.terminated.load(Ordering::Acquire) {
            return Err(Error::rejected(RejectReason::Terminated));
        }
        Ok(())
    }

    /// Record that the session bound the bundle of row `bundle`, unless it bound one before.
    pub(super) fn bound(&self, bundle: i64) {
        let _first = self.bundle.set(bundle);
    }

    #[cfg(test)]
    pub(super) fn detached(principal: &str) -> Arc<Live> {
        Arc::new(Live::new(0, principal, 0, Whose::Role))
    }
}

/// What a role session's call is, as its row of `sys::calls` shows it, held while the call is.
#[derive(Debug)]
pub(super) struct Facts {
    session: Arc<Live>,
    query: Option<i64>,
    /// Unset for a text not yet checked.
    fingerprint: OnceLock<[u8; 8]>,
    started: i64,
    priority: Priority,
    deadline: Option<i64>,
    /// Whether it is admitted past the admission bounds.
    pub(super) past: bool,
}

impl Drop for Facts {
    fn drop(&mut self) {
        if self.past {
            self.session.stopping.store(false, Ordering::Release);
        }
    }
}

impl Facts {
    pub(super) fn new(
        session: Arc<Live>,
        query: Option<i64>,
        started: i64,
        priority: Priority,
        deadline: Option<i64>,
    ) -> Facts {
        Facts {
            session,
            query,
            fingerprint: OnceLock::new(),
            started,
            priority,
            deadline,
            past: false,
        }
    }

    /// Admit the call past the admission bounds when it `only` stops others, unless an earlier one
    /// of its session so admitted has not ended.
    pub(super) fn stops(&mut self, only: bool) {
        self.past = only && !self.session.stopping.swap(true, Ordering::AcqRel);
    }

    /// Record the fingerprint of the call, once it is checked.
    pub(super) fn checked(&self, fingerprint: [u8; 8]) {
        self.fingerprint.get_or_init(|| fingerprint);
    }

    /// Returns the call's fingerprint, eight zero bytes while its text is not yet checked.
    fn fingerprint(&self) -> [u8; 8] {
        self.fingerprint.get().copied().unwrap_or_default()
    }

    pub(super) fn session(&self) -> &Live {
        &self.session
    }

    pub(super) fn query(&self) -> Option<i64> {
        self.query
    }
}

/// What a call that has not returned waits for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Wait {
    /// Its grant, queued since the wall instant, in microseconds.
    Admission {
        since: i64,
    },
    SafeSnapshot,
    /// The end of a transaction writing a version it writes, of the constructor relation this
    /// names.
    Writer(String),
    Gate(Gate),
    /// A migration or a compaction, before it begins a transaction.
    Switch,
    /// The vacuum it asked for.
    Vacuum,
    /// Another write of the deployed bundles, or an offline rebuild.
    BundleWriter,
    /// Capacity for its next batch.
    Capacity,
    /// The acknowledgement of its output's drain.
    Drain,
    /// The end of the requests of its interactive transaction received before it.
    Claim,
    /// Nothing more of the engine's: it has ended, and its report holds its grant.
    Report,
}

/// The reason a call waits, as `sys::WaitReason` names it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Reason {
    Admission,
    SafeSnapshot,
    Internal(String),
}

impl Wait {
    fn reason(&self) -> Reason {
        let internal = |what: &str| Reason::Internal(what.to_owned());
        match self {
            Wait::Admission { .. } => Reason::Admission,
            Wait::SafeSnapshot => Reason::SafeSnapshot,
            Wait::Writer(of) => Reason::Internal(format!("a concurrent writer of {of}")),
            Wait::Gate(Gate::VacuumHolder) => internal("the vacuum lock"),
            Wait::Gate(Gate::Offline) => internal("an offline rebuild of a relation it writes"),
            Wait::Switch => internal("a migration or a compaction of the database"),
            Wait::Vacuum => internal("the vacuum it asked for"),
            Wait::BundleWriter => internal("the lock of the deployed bundles' writers"),
            Wait::Capacity => internal("capacity for its next batch"),
            Wait::Drain => internal("the acknowledgement of its output's drain"),
            Wait::Claim => internal("the earlier requests of its transaction"),
            Wait::Report => internal("its client to take its report"),
        }
    }
}

impl Reason {
    /// Returns its value of `sys::WaitReason`.
    pub(super) fn value(&self, schema: &Schema) -> Result<Val, write::Error> {
        match self {
            Reason::Admission => engine_value(schema, k::WAIT_ADMISSION, Vec::new()),
            Reason::SafeSnapshot => engine_value(schema, k::WAIT_SAFE_SNAPSHOT, Vec::new()),
            Reason::Internal(what) => engine_value(schema, k::WAIT_INTERNAL, vec![Val::text(what)]),
        }
    }
}

impl<R: Runtime> Activity<R> {
    /// Returns the activity of an engine opened at wall instant `started`, in microseconds, with
    /// the session of its own work.
    pub(in crate::api) fn new(rt: R, started: i64, steps: Arc<Steps>) -> Activity<R> {
        let engine = Arc::new(Live::new(1, OWNER_ROLE, started, Whose::Engine));
        let sessions = BTreeMap::from([(engine.id, Arc::downgrade(&engine))]);
        Activity {
            waits: Waits::new(rt.clone()),
            registry: Registry::new(rt.clone()),
            requests: Requests::new(rt.clone()),
            rt,
            sessions: Lock::new(sessions),
            next: AtomicU64::new(2),
            calls: Lock::new(Arc::new(Running::default())),
            _engine: engine,
            steps,
        }
    }

    /// Returns the calls of role sessions that have not returned, as of now.
    pub(in crate::api) fn calls(&self) -> Arc<Running<R>> {
        self.calls.lock(&self.rt).clone()
    }

    /// Returns the key of the new call `facts` describe, stopped by `stopper`.
    ///
    /// Errors:
    /// - `Terminated` once its session is terminated.
    pub(super) fn add_call(
        &self,
        facts: &Arc<Facts>,
        stopper: Arc<Stopper<R>>,
    ) -> Result<i64, Error> {
        let mut calls = self.calls.lock(&self.rt);
        facts.session.open()?;
        Ok(Arc::make_mut(&mut calls).add(facts, stopper))
    }

    pub(in crate::api) fn waits(&self) -> &Waits<R> {
        &self.waits
    }

    /// Returns a new session of role `principal`, issued at wall instant `started`.
    pub(super) fn issue(&self, principal: &str, started: i64) -> Arc<Live> {
        self.issued(principal, started, Whose::Role)
    }

    /// Returns the session of the program's calls in process, issued at wall instant `started`.
    pub(in crate::api) fn issue_process(&self, started: i64) -> Arc<Live> {
        self.issued(OWNER_ROLE, started, Whose::Process)
    }

    fn issued(&self, principal: &str, started: i64, whose: Whose) -> Arc<Live> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let live = Arc::new(Live::new(id, principal, started, whose));
        let mut sessions = self.sessions.lock(&self.rt);
        sessions.retain(|_, s| s.strong_count() > 0);
        sessions.insert(live.id, Arc::downgrade(&live));
        live
    }

    /// End session `id` without stopping anything.
    pub(in crate::api) fn end(&self, id: u64) {
        self.sessions.lock(&self.rt).remove(&id);
    }

    /// Have `waker` woken once `live` is terminated, unless it was given one before.
    pub(super) fn wake_when_terminated(&self, live: &Live, waker: &Waker) {
        let _calls = self.calls.lock(&self.rt);
        live.waker.get_or_init(|| waker.clone());
    }

    /// End role session `id`: refuse its later calls with `Terminated`, stop each call of it
    /// that has not returned with `Terminated`, end the transactions it began and wake its
    /// connection. Returns the keys of the calls stopped, none for a session that has ended.
    ///
    /// Errors:
    /// - `Invalid` when `id` is the engine's session or the program's in process, which end only
    ///   with the database.
    pub(in crate::api) fn terminate(&self, id: i64) -> Result<Vec<i64>, write::Error> {
        let live = {
            let mut sessions = self.sessions.lock(&self.rt);
            let live = (u64::try_from(id).ok())
                .and_then(|id| sessions.get(&id))
                .and_then(Weak::upgrade);
            let Some(live) = live else {
                return Ok(Vec::new());
            };
            let whose = match live.whose {
                Whose::Role => None,
                Whose::Process => Some("the program's calls in process"),
                Whose::Engine => Some("the engine's own work"),
            };
            if let Some(whose) = whose {
                return Err(write::Error::Rejected(write::Rejection::Invalid {
                    detail: format!(
                        "session {id} is that of {whose}, which ends with the database"
                    ),
                }));
            }
            sessions.remove(&live.id);
            live
        };
        let calls = {
            let calls = self.calls.lock(&self.rt);
            live.terminated.store(true, Ordering::Release);
            calls.clone()
        };
        let stopped = calls.of(live.id);
        for &call in &stopped {
            calls.stop(call, Request::Terminate);
        }
        self.registry.terminate(live.id);
        if let Some(waker) = live.waker.get() {
            waker.wake_by_ref();
        }
        Ok(stopped)
    }

    /// Record what each call that waits waits for, as a sample taken at wall instant `at`, in
    /// microseconds, standing for the `every` since the last.
    pub(in crate::api) fn sample(&self, at: i64, every: Duration) {
        let sampled: Vec<Sampled> = {
            let calls = self.calls();
            (calls.live())
                .filter_map(
                    |LiveCall {
                         key: id,
                         facts,
                         shared,
                     }| {
                        let Observed {
                            started, waiting, ..
                        } = shared.observed();
                        let on = match waiting {
                            _ if !started => Reason::Admission,
                            None => return None,
                            Some(w) => w.reason(),
                        };
                        Some(Sampled {
                            call: id,
                            session: facts.session.id,
                            query: facts.query,
                            fingerprint: facts.fingerprint(),
                            reason: on,
                        })
                    },
                )
                .collect()
        };
        self.waits.sample(at, every, sampled);
    }

    fn session_rows(
        &self,
        schema: &Schema,
        open: &BTreeMap<u64, i64>,
    ) -> Result<BTreeSet<Val>, write::Error> {
        let layout = EngineRow::new(
            schema,
            k::SESSION,
            [
                f::SESSION_ID,
                f::SESSION_PRINCIPAL,
                f::SESSION_BUNDLE,
                f::SESSION_STARTED,
                f::SESSION_STATE,
            ],
        )?;
        let sessions: Vec<Arc<Live>> = (self.sessions.lock(&self.rt).values())
            .filter_map(Weak::upgrade)
            .collect();
        let calls = self.calls();
        self.steps.at(Step::ActivityRead);
        let calling: BTreeSet<u64> = (calls.live()).map(|l| l.facts.session.id).collect();
        (sessions.iter())
            .map(|s| {
                let state = match open.get(&s.id) {
                    Some(txn) => {
                        engine_value(schema, k::SESSION_IN_TRANSACTION, vec![Val::Int(*txn)])?
                    }
                    None if calling.contains(&s.id) => {
                        engine_value(schema, k::SESSION_BUSY, Vec::new())?
                    }
                    None => engine_value(schema, k::SESSION_IDLE, Vec::new())?,
                };
                Ok(layout.row([
                    Val::Int(saturated(s.id)),
                    Val::text(&s.principal),
                    (s.bundle.get()).map_or_else(Val::none, |b| Val::some(Val::Int(*b))),
                    Val::Instant(s.started),
                    state,
                ]))
            })
            .collect()
    }

    fn call_rows(&self, schema: &Schema) -> Result<BTreeSet<Val>, write::Error> {
        let layout = EngineRow::new(
            schema,
            k::CALL,
            [
                f::CALL_ID,
                f::CALL_SESSION,
                f::CALL_QUERY,
                f::CALL_FINGERPRINT,
                f::CALL_STARTED,
                f::CALL_STATE,
                f::CALL_PRIORITY,
                f::CALL_GRANT,
                f::CALL_DEADLINE,
            ],
        )?;
        let calls = self.calls();
        self.steps.at(Step::ActivityRead);
        let mut rows = BTreeSet::new();
        for LiveCall {
            key: id,
            facts,
            shared,
        } in calls.live()
        {
            let (state, grant) = call_state(schema, &facts, &shared)?;
            rows.insert(layout.row([
                Val::Int(id),
                Val::Int(saturated(facts.session.id)),
                (facts.query).map_or_else(Val::none, |q| Val::some(Val::Int(q))),
                Val::Bytes(facts.fingerprint().as_slice().into()),
                Val::Instant(facts.started),
                state,
                engine_value(schema, priority(facts.priority), Vec::new())?,
                Val::Int(grant),
                (facts.deadline).map_or_else(Val::none, |d| Val::some(Val::Instant(d))),
            ]));
        }
        Ok(rows)
    }
}

impl<R: Runtime> write::Activity for Activity<R> {
    fn rows(
        &self,
        schema: &Schema,
        rel: CatRelId,
        open: &dyn Fn() -> BTreeMap<u64, i64>,
    ) -> Option<Result<BTreeSet<Val>, write::Error>> {
        if rel == engine_rel::SESSIONS.id() {
            Some(self.session_rows(schema, &open()))
        } else if rel == engine_rel::CALLS.id() {
            Some(self.call_rows(schema))
        } else if rel == engine_rel::WAIT_SAMPLES.id() {
            Some(self.waits.sample_rows(schema))
        } else if rel == engine_rel::WAIT_TOTALS.id() {
            Some(self.waits.total_rows(schema))
        } else {
            None
        }
    }
}

/// Returns the value of the state of the call `facts` and `shared` describe, and the bytes of the
/// grant it holds.
fn call_state<R: Runtime>(
    schema: &Schema,
    facts: &Facts,
    shared: &Shared<R>,
) -> Result<(Val, i64), write::Error> {
    let Observed {
        started,
        waiting,
        grant,
    } = shared.observed();
    let state = match waiting {
        _ if !started => engine_value(schema, k::CALL_QUEUED, vec![Val::Instant(facts.started)])?,
        None => engine_value(schema, k::CALL_RUNNING, Vec::new())?,
        Some(Wait::Admission { since }) => {
            engine_value(schema, k::CALL_QUEUED, vec![Val::Instant(since)])?
        }
        Some(w) => engine_value(schema, k::CALL_WAITING, vec![w.reason().value(schema)?])?,
    };
    Ok((state, saturated(grant)))
}

/// Returns the constructor of `catalog::Priority` of class `p`.
fn priority(p: Priority) -> CatCtorId {
    match p {
        Priority::AdHoc => k::PRIORITY_AD_HOC,
        Priority::Background => k::PRIORITY_BACKGROUND,
        Priority::Regular => k::PRIORITY_REGULAR,
    }
}

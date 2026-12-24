//! A role's binding of a bundle and its registered calls: call grants, ownership, the checks at
//! submit and on leaving the queue, definer rights, audit rows and lease renewal.

use adtb_simkit::api;
use adtb_simkit::open;
use adtb_testkit::process::once;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Wake, Waker};
use std::time::Duration;

use adtb::batch::{self, Batch, BatchBuilder, Type};
use adtb::key::Scalar;
use adtb::runtime::{Clock, Done, Io, Op, Runtime, ThreadId, Threads};
use adtb::{
    CallDescriptor, CallKind, CallOptions, Capability, Completion, Database, Determinism, Error,
    HostFns, Log, Observation, OpenOptions, Pins, Registration, RejectReason, RoleBinding,
    RoleSession, Task, TaskOptions, TxnCallOptions, TxnOptions, Value,
};
use adtb_lang::types::{Base, Ty};
use adtb_sim::{Config, Outcome, Sim, SimRuntime};
use adtb_testkit::profile::sweep;

use adtb_simkit::open::options;
use api::{query, sorted};

const SHOP: &str = r#"module shop
add module shop
add type Customer = { id: Key customers, name: Text }
add relation customers : Customer key id generate sequence
add type Counter = { id: Key counters, value: I64 }
add relation counters : Counter key id generate sequence
define fn names () -> Set Text = from c in customers select c.name
define fn gate (n: I64) -> I64 = host "gate" version "1.0" deterministic
define fn whose () -> Text = match caller
  | EndUser u -> u.name
  | Service s -> s.name
  | Anonymous -> "nobody"
"#;

const GRANTS: &str = "module shop
grant read customers, insert customers, read counters, update counters to ann with grant option
grant call fn names to fns
";

const LATER: &str = "module shop\nadd type Note = { id: Key notes, text: Text }\nadd relation notes : Note key id generate sequence\n";

const LOG: &[&str] = &[SHOP, GRANTS];

const APP: &str = r#"import shop
import fn names
query q () -> Set Text = from c in customers select c.name
query other () -> Set Text = from c in customers select c.name
query me () -> Text = whose()
query named (n: Text) -> Set Text = from c in customers
  where c.name == n and match caller
    | EndUser u -> c.name == u.name
    | Service s -> s.name == c.name
    | Anonymous -> false
  select c.name
query held () -> I64 = gate(1)
txn add (n: Text) -> Key customers =
  transact
    let c = insert customers { name: n }
    return key c
txn bump () -> Key customers =
  transact
    update c in counters set { c with value: c.value + 1 }
    let c = insert customers { name: "bumped" }
    return key c
"#;

/// The callables of `APP`, in ordinal order.
const APP_CALLS: &[&str] = &["names", "q", "other", "me", "named", "held", "add", "bump"];

const UPDATE: &str = "update c in counters set { c with value: c.value + 1 }";

const ONE_Q: &str = "import shop\nquery q () -> Set Text = from c in customers select c.name\n";

const BY_TEXT: &str = "import shop\nquery q (n: Text) -> Set Text = from c in customers where c.name == n select c.name\n";

const BY_INT: &str =
    "import shop\nquery q (n: I64) -> Set Text = from c in customers select c.name\n";

/// Holds every call of the host function `gate` until released.
#[derive(Default)]
pub(super) struct Gate {
    open: AtomicBool,
    entered: AtomicBool,
}

impl Gate {
    fn pass(&self, rt: &SimRuntime) {
        self.entered.store(true, Ordering::Release);
        while !self.open.load(Ordering::Acquire) {
            rt.yield_now();
        }
    }

    pub(super) fn lift(&self) {
        self.open.store(true, Ordering::Release);
    }

    pub(super) fn wait(&self, rt: &SimRuntime) {
        while !self.entered.load(Ordering::Acquire) {
            rt.yield_now();
        }
    }
}

pub(super) fn gated(rt: &SimRuntime, gate: &Arc<Gate>) -> OpenOptions {
    let mut host = HostFns::new();
    let (grt, g) = (rt.clone(), gate.clone());
    host.register(
        "gate",
        "1.0",
        Determinism::Deterministic,
        move |b: &Batch| {
            g.pass(&grt);
            let mut out = BatchBuilder::new(batch::Schema::new(vec![Type::Scalar(Scalar::I64)]));
            for i in 0..b.len() {
                out.push_row(&[b.value(0, i)])?;
            }
            Ok(out.finish())
        },
    );
    OpenOptions {
        workers: Some(1),
        host_fns: host,
        ..options(2)
    }
}

struct Fixture {
    db: Database<SimRuntime>,
    rt: SimRuntime,
    gate: Arc<Gate>,
}

fn version_hash(log: &[&str]) -> String {
    let mut source = adtb_lang::evolve::Source::default();
    for text in log {
        let file = adtb_lang::parse::parse_migration(text, adtb_lang::parse::Options::default())
            .ok()
            .expect("the migration parses");
        source = source.migrate(&file, text).expect("the migration applies");
    }
    adtb::version_hash(&source)
        .expect("the log resolves")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn bundle(name: &str, log: &[&str], body: &str) -> Registration {
    let text = format!(
        "bundle {name} pins {} ({}) edition \"2026-10\" lease 8d\n{body}",
        log.len(),
        version_hash(log)
    );
    Registration::bundle(text).expect("the bundle parses")
}

/// Returns the database at `log` with the roles `ann`, `web`, `fns` and `bob`.
fn at(rt: &SimRuntime, log: &[&str]) -> Fixture {
    let gate = Arc::new(Gate::default());
    let binding_at = |log: &[&str]| {
        open::open(
            rt,
            "binding.adt",
            &Log::new(log.iter().copied()),
            &gated(rt, &gate),
        )
        .expect("the database opens")
    };
    let db = binding_at(&log[..1]);
    for role in ["ann", "web", "fns", "bob"] {
        db.role_authority().create_role(role).expect("the role");
    }
    db.close().expect("close");
    let db = binding_at(log);
    Fixture {
        db,
        rt: rt.clone(),
        gate,
    }
}

struct Unpark {
    rt: SimRuntime,
    thread: ThreadId,
}

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.rt.unpark(self.thread);
    }
}

pub(super) fn sleep(rt: &SimRuntime, d: Duration) {
    let mut io = rt.io();
    let ticket = io.submit(Op::Timer { at: rt.now() + d });
    loop {
        if let Some(c) = io.poll() {
            assert_eq!(ticket, c.ticket);
            assert_eq!(Ok(Done::Fired), c.result);
            return;
        }
        rt.park();
    }
}

const DAY: Duration = Duration::from_secs(24 * 3600);

/// Returns the rows of `task` as printed values, or its failure, and how it completed.
fn finish(rt: &SimRuntime, task: &Task<SimRuntime>) -> Result<(Vec<String>, Completion), Error> {
    let waker = Waker::from(Arc::new(Unpark {
        rt: rt.clone(),
        thread: rt.current(),
    }));
    task.supply(usize::MAX);
    let mut rows = Vec::new();
    loop {
        match task.observe(&waker) {
            Observation::Pending => rt.park(),
            Observation::Layout(_) => {}
            Observation::Batch(b) => {
                rows.extend(
                    b.rows()
                        .expect("a task of values")
                        .iter()
                        .map(|v| format!("{v:?}")),
                );
            }
            Observation::End => task.drained(),
            Observation::Done(Completion::Failed(e)) => return Err(e),
            Observation::Done(done) => return Ok((rows, done)),
        }
    }
}

impl Fixture {
    fn session(&self, role: &str) -> RoleSession<SimRuntime> {
        self.db.role_authority().session(role).expect("a session")
    }

    fn register(&self, role: &str, reg: &Registration) {
        self.db
            .role_authority()
            .register(&self.session(role), reg)
            .expect("it registers");
    }

    fn grant(&self, role: &str, text: &str) {
        self.db
            .role_authority()
            .grant(&self.session(role), text)
            .expect("it grants");
    }

    fn revoke(&self, role: &str, text: &str) {
        self.db
            .role_authority()
            .revoke(&self.session(role), text)
            .expect("it revokes");
    }

    fn bind(&self, role: &str, name: &str) -> Result<RoleBinding<SimRuntime>, Error> {
        self.db
            .role_authority()
            .bind(&self.session(role), name, &Pins::default())
    }

    fn call(
        &self,
        binding: &RoleBinding<SimRuntime>,
        name: &str,
        args: Vec<Value>,
    ) -> Result<Vec<String>, Error> {
        let task = binding.submit(ordinal(binding, name), args, TaskOptions::default())?;
        finish(&self.rt, &task).map(|(rows, _)| rows)
    }

    fn renewed(&self) -> Vec<String> {
        query(&self.db, "from b in catalog::bundles select b.renewed")
    }

    fn denials(&self, role: &str) -> Vec<String> {
        sorted(api::result(
            &self.db,
            &format!("from a in catalog::audit.Denied where a.role == \"{role}\" select a.origin"),
        ))
    }

    fn calls(&self, role: &str) -> Vec<String> {
        sorted(api::result(
            &self.db,
            &format!(
                "from a in catalog::audit.Call where a.role == \"{role}\" select {{ origin: a.origin, outcome: a.outcome }}"
            ),
        ))
    }

    /// Hold the one worker on the gate until `release`.
    fn hold(&self) -> Task<SimRuntime> {
        let hold = self
            .session("owner")
            .submit_text(
                "from n in [1, 2] select gate(n)",
                &[],
                TaskOptions::default(),
            )
            .expect("the holding text is admitted");
        hold.supply(usize::MAX);
        self.gate.wait(&self.rt);
        hold
    }

    fn release(&self, hold: &Task<SimRuntime>) {
        self.gate.open.store(true, Ordering::Release);
        finish(&self.rt, hold).expect("the holding text ends");
    }
}

fn anonymous(db: &Database<SimRuntime>) -> Value {
    let schema = db.schema();
    let ctor = schema
        .ty(schema.principal)
        .ctor_index("Anonymous")
        .expect("the prelude declares it");
    Value::ctor(ctor, Vec::new())
}

fn write(db: &Database<SimRuntime>, text: &str) {
    db.query_text(text, &[], &CallOptions::default())
        .unwrap_or_else(|e| panic!("`{text}` runs: {e:?}"));
}

fn descriptor<'b>(binding: &'b RoleBinding<SimRuntime>, name: &str) -> Option<&'b CallDescriptor> {
    binding.binding().calls.iter().find(|c| c.name == name)
}

fn described(binding: &RoleBinding<SimRuntime>) -> Vec<(u32, &str)> {
    let calls = &binding.binding().calls;
    calls.iter().map(|c| (c.ordinal, c.name.as_str())).collect()
}

/// Returns the ordinal of `name`: as described, or in `APP` for a callable the role was not told.
fn ordinal(binding: &RoleBinding<SimRuntime>, name: &str) -> u32 {
    descriptor(binding, name).map_or_else(
        || {
            let i = APP_CALLS
                .iter()
                .position(|c| *c == name)
                .unwrap_or_else(|| panic!("no callable {name}"));
            u32::try_from(i + 1).expect("a small ordinal")
        },
        |c| c.ordinal,
    )
}

fn reason<T: std::fmt::Debug>(got: Result<T, Error>) -> RejectReason {
    match got {
        Err(Error::Rejected { reason }) => reason,
        other => panic!("a rejection: {other:?}"),
    }
}

fn denied<T: std::fmt::Debug>(got: Result<T, Error>) -> String {
    match reason(got) {
        RejectReason::Denied { detail } => detail,
        other => panic!("`Denied`: {other:?}"),
    }
}

#[test]
fn a_bundle_grant_runs_every_query_and_an_imported_function_needs_its_row() {
    once(304, |rt| {
        let f = at(&rt, LOG);
        f.register("owner", &bundle("web-1.0", LOG, APP));
        f.grant("owner", "grant call web-1.0 to web");
        let web = f.bind("web", "web-1.0").expect("web binds");
        f.call(&web, "q", Vec::new()).expect("q");
        f.call(&web, "other", Vec::new()).expect("other");
        f.call(&web, "add", vec![Value::text("a")]).expect("add");
        denied(f.call(&web, "names", Vec::new()));
        let rows = f.denials("web");
        assert!(
            rows.len() == 1 && rows[0].contains("Function") && rows[0].contains("shop::names"),
            "{rows:?}"
        );

        let fns = f
            .bind("fns", "web-1.0")
            .expect("an imported function binds");
        assert_eq!(
            CallKind::Function,
            descriptor(&fns, "names").expect("described").kind
        );
        let got = f.call(&fns, "names", Vec::new()).expect("names runs");
        assert_eq!(1, got.len(), "{got:?}");
        denied(f.call(&fns, "q", Vec::new()));
    });
}

#[test]
fn a_revoke_while_queued_refuses_with_no_renewal() {
    once(308, |rt| {
        let f = at(&rt, LOG);
        f.register("owner", &bundle("web-1.0", LOG, APP));
        f.grant("owner", "grant call web-1.0::q to web");
        let web = f.bind("web", "web-1.0").expect("binds");
        sleep(&rt, 2 * DAY);
        let before = f.renewed();
        let hold = f.hold();
        let task = web
            .submit(ordinal(&web, "q"), Vec::new(), TaskOptions::default())
            .expect("admitted");
        f.revoke("owner", "revoke call web-1.0::q from web");
        f.release(&hold);
        denied(finish(&rt, &task));
        assert_eq!(before, f.renewed());
        assert_eq!(1, f.denials("web").len());
        assert!(f.calls("web").is_empty());
    });
}

#[test]
fn a_grant_kept_while_queued_runs_and_renews() {
    once(309, |rt| {
        let f = at(&rt, LOG);
        f.register("owner", &bundle("web-1.0", LOG, APP));
        f.grant("owner", "grant call web-1.0::q to web");
        let web = f.bind("web", "web-1.0").expect("binds");
        sleep(&rt, 2 * DAY);
        let before = f.renewed();
        let hold = f.hold();
        let task = web
            .submit(ordinal(&web, "q"), Vec::new(), TaskOptions::default())
            .expect("admitted");
        f.release(&hold);
        finish(&rt, &task).expect("it runs");
        assert_ne!(before, f.renewed());
    });
}

#[test]
fn a_revoke_after_start_lets_the_call_finish_and_the_next_is_refused() {
    once(310, |rt| {
        let f = at(&rt, LOG);
        f.register("owner", &bundle("web-1.0", LOG, APP));
        f.grant("owner", "grant call web-1.0 to web");
        let web = f.bind("web", "web-1.0").expect("binds");
        let task = web
            .submit(ordinal(&web, "held"), Vec::new(), TaskOptions::default())
            .expect("admitted");
        task.supply(usize::MAX);
        f.gate.wait(&rt);
        f.revoke("owner", "revoke call web-1.0 from web");
        f.gate.open.store(true, Ordering::Release);
        finish(&rt, &task).expect("a started call finishes");
        assert!(f.denials("web").is_empty());
        denied(f.call(&web, "q", Vec::new()));
    });
}

#[test]
fn a_retried_transaction_is_not_checked_again() {
    once(311, |rt| {
        let f = at(&rt, LOG);
        f.register("owner", &bundle("web-1.0", LOG, APP));
        f.grant("owner", "grant call web-1.0 to web");
        write(&f.db, "insert counters { value: 0 }");
        let web = f.bind("web", "web-1.0").expect("binds");
        let mut txn = f.db.begin(&TxnOptions::default()).expect("begins");
        txn.query_text(UPDATE, &[], &TxnCallOptions::default())
            .expect("updates");
        let task = web
            .submit(ordinal(&web, "bump"), Vec::new(), TaskOptions::default())
            .expect("admitted");
        task.supply(usize::MAX);
        sleep(&rt, Duration::from_millis(10));
        f.revoke("owner", "revoke call web-1.0 from web");
        txn.commit(None).expect("commits");
        let (_, done) = finish(&rt, &task).expect("the retry commits");
        let Completion::Committed { attempts, .. } = done else {
            panic!("a commit: {done:?}");
        };
        assert_eq!(2, attempts);
        assert!(f.denials("web").is_empty());
        let calls = f.calls("web");
        assert_eq!(1, calls.len(), "{calls:?}");
        assert!(calls[0].contains("Succeeded"), "{calls:?}");
    });
}

#[test]
fn a_bundle_retired_while_queued_refuses_the_call() {
    once(313, |rt| {
        let f = at(&rt, LOG);
        f.register("owner", &bundle("web-1.0", LOG, APP));
        f.grant("owner", "grant call web-1.0 to web");
        let web = f.bind("web", "web-1.0").expect("binds");
        let hold = f.hold();
        let task = web
            .submit(ordinal(&web, "q"), Vec::new(), TaskOptions::default())
            .expect("admitted");
        f.db.query_text("retire bundle web-1.0", &[], &CallOptions::default())
            .expect("retires");
        f.release(&hold);
        assert!(matches!(
            reason(finish(&rt, &task)),
            RejectReason::Retired { .. }
        ));
        let calls = f.calls("web");
        assert_eq!(1, calls.len(), "{calls:?}");
        assert!(calls[0].contains("Failed"), "{calls:?}");
        assert!(f.denials("web").is_empty());
    });
}

#[test]
fn an_assert_revoked_while_queued_refuses_with_no_call_row() {
    once(322, |rt| {
        let f = at(&rt, LOG);
        f.register("owner", &bundle("web-1.0", LOG, APP));
        f.grant("owner", "grant call web-1.0 to web");
        let authority = f.db.role_authority();
        authority
            .grant_capability("web", Capability::Assert, false)
            .expect("grant");
        let web = f.bind("web", "web-1.0").expect("binds");
        let hold = f.hold();
        let opts = TaskOptions {
            call: CallOptions {
                assert: Some(anonymous(&f.db)),
                ..CallOptions::default()
            },
            ..TaskOptions::default()
        };
        let task = web
            .submit(ordinal(&web, "me"), Vec::new(), opts)
            .expect("admitted");
        authority
            .revoke_capability("web", Capability::Assert)
            .expect("revoke");
        f.release(&hold);
        denied(finish(&rt, &task));
        assert_eq!(1, f.denials("web").len());
        assert!(f.calls("web").is_empty());
    });
}

#[test]
fn a_dropped_roles_binding_and_session_refuse() {
    once(314, |rt| {
        let f = at(&rt, LOG);
        f.register("owner", &bundle("web-1.0", LOG, ONE_Q));
        f.grant("owner", "grant call web-1.0 to bob");
        let bob = f.session("bob");
        let bound = f.bind("bob", "web-1.0").expect("binds");
        f.revoke("owner", "revoke call web-1.0 from bob");
        f.db.role_authority().drop_role("bob").expect("drops");
        denied(
            f.db.role_authority()
                .bind(&bob, "web-1.0", &Pins::default()),
        );
        denied(f.call(&bound, "q", Vec::new()));
        assert_eq!(2, f.denials("bob").len());
    });
}

#[test]
fn a_session_of_a_recreated_role_is_refused_and_a_fresh_one_binds() {
    once(324, |rt| {
        let f = at(&rt, LOG);
        f.register("owner", &bundle("web-1.0", LOG, ONE_Q));
        f.grant("owner", "grant call web-1.0 to bob");
        let bob = f.session("bob");
        let bound = f.bind("bob", "web-1.0").expect("binds");
        f.db.role_authority().drop_role("bob").expect("drops");
        f.db.role_authority().create_role("bob").expect("recreates");
        f.grant("owner", "grant call web-1.0 to bob");
        denied(
            f.db.role_authority()
                .bind(&bob, "web-1.0", &Pins::default()),
        );
        denied(f.call(&bound, "q", Vec::new()));
        let fresh = f.bind("bob", "web-1.0").expect("a fresh session binds");
        f.call(&fresh, "q", Vec::new()).expect("and calls");
    });
}

#[test]
fn another_databases_owner_session_does_not_bind() {
    once(325, |rt| {
        let f = at(&rt, LOG);
        f.register("owner", &bundle("web-1.0", LOG, ONE_Q));
        let other = Database::open_in(rt, "other.adt", &Log::new([SHOP]), &options(1))
            .expect("the database opens");
        let foreign = other.role_authority().session("owner").expect("a session");
        denied(
            f.db.role_authority()
                .bind(&foreign, "web-1.0", &Pins::default()),
        );
        other.close().expect("close");
    });
}

#[test]
fn a_binding_describes_only_what_the_role_may_call_when_it_binds() {
    once(327, |rt| {
        let f = at(&rt, LOG);
        f.register("owner", &bundle("web-1.0", LOG, APP));
        f.grant("owner", "grant call web-1.0::other to web");
        let web = f.bind("web", "web-1.0").expect("web binds");
        assert_eq!(vec![(3, "other")], described(&web));
        let fns = f.bind("fns", "web-1.0").expect("fns binds");
        assert_eq!(vec![(1, "names")], described(&fns));
        let owner = f.bind("owner", "web-1.0").expect("the owner binds");
        let all: Vec<_> = (1..).zip(APP_CALLS.iter().copied()).collect();
        assert_eq!(all, described(&owner));

        f.grant("owner", "grant call web-1.0::q to web");
        assert_eq!(vec![(3, "other")], described(&web));
        f.call(&web, "q", Vec::new())
            .expect("a later grant calls by ordinal with no rebind");
        let again = f.bind("web", "web-1.0").expect("rebinds");
        assert_eq!(vec![(2, "q"), (3, "other")], described(&again));
    });
}

#[test]
fn a_binding_describes_a_family_grant_only_on_equal_ids() {
    once(328, |rt| {
        let f = at(&rt, LOG);
        let text = format!("{BY_TEXT}query other () -> I64 = 1\n");
        let int = format!("{BY_INT}query other () -> I64 = 1\n");
        f.register("owner", &bundle("web-1.0", LOG, &text));
        f.grant("owner", "grant call web::q to web");
        f.grant("owner", "grant call web::other to web");
        f.register("owner", &bundle("web-1.1", LOG, &text));
        f.register("owner", &bundle("web-2.0", LOG, &int));
        let same = f.bind("web", "web-1.1").expect("equal ids bind");
        assert_eq!(vec![(1, "q"), (2, "other")], described(&same));
        let differs = f.bind("web", "web-2.0").expect("other's ids are equal");
        assert_eq!(vec![(2, "other")], described(&differs));
    });
}

#[test]
fn an_owners_queued_call_is_readmitted() {
    once(340, |rt| {
        let f = at(&rt, LOG);
        f.register("owner", &bundle("web-1.0", LOG, ONE_Q));
        let owner = f.bind("owner", "web-1.0").expect("binds");
        f.call(&owner, "q", Vec::new()).expect("the owner calls");
        let held = f.hold();
        let task = owner
            .submit(1, Vec::new(), TaskOptions::default())
            .expect("admitted");
        f.release(&held);
        finish(&rt, &task).expect("the owner's queued call is readmitted");
    });
}

#[test]
fn a_call_at_an_older_pin_compares_the_grant_at_that_pin() {
    once(317, |rt| {
        let log: &[&str] = &[
            SHOP,
            "module shop\nadd type Pick = A | B\n",
            "module shop\nadd constructor Pick.C\n",
        ];
        let f = at(&rt, log);
        let body =
            "import shop\nquery q (p: Pick) -> Set Text = from c in customers select c.name\n";
        f.register("owner", &bundle("web-1.0", &log[..2], body));
        f.grant("owner", "grant call web::q to web");
        f.register("owner", &bundle("web-2.0", log, body));
        let old = f.bind("web", "web-1.0").expect("equal ids at the pin bind");
        assert_eq!(Some(2), old.binding().pins);
        denied(f.bind("web", "web-2.0"));
    });
}

#[test]
fn a_bind_compares_the_pins_only_for_a_role_that_holds_a_call() {
    once(318, |rt| {
        let f = at(&rt, LOG);
        f.register("owner", &bundle("web-1.0", LOG, ONE_Q));
        f.grant("owner", "grant call web-1.0 to web");
        sleep(&rt, 2 * DAY);
        let before = f.renewed();
        let authority = f.db.role_authority();
        let bind =
            |role: &str, pins: Pins| authority.bind(&f.session(role), "web-1.0", &pins).map(drop);
        let hash = version_hash(LOG);
        assert!(matches!(
            reason(bind(
                "web",
                Pins {
                    version: Some((1, hash.clone())),
                    catalog: None,
                    ..Pins::default()
                }
            )),
            RejectReason::VersionMismatch { version: 2, .. }
        ));
        assert!(matches!(
            reason(bind(
                "web",
                Pins {
                    version: Some((2, "0".repeat(64))),
                    catalog: None,
                    ..Pins::default()
                }
            )),
            RejectReason::VersionMismatch { .. }
        ));
        assert!(matches!(
            reason(bind(
                "web",
                Pins {
                    version: None,
                    catalog: Some(4),
                    ..Pins::default()
                }
            )),
            RejectReason::CatalogMismatch { .. }
        ));
        denied(bind(
            "bob",
            Pins {
                version: Some((1, hash.clone())),
                catalog: None,
                ..Pins::default()
            },
        ));
        assert_eq!(before, f.renewed());
        bind(
            "web",
            Pins {
                version: Some((2, hash)),
                catalog: None,
                ..Pins::default()
            },
        )
        .expect("the pins agree");
        assert_ne!(before, f.renewed());
    });
}

#[test]
fn the_descriptors_are_those_of_the_pin() {
    once(319, |rt| {
        let f = at(&rt, &[SHOP, GRANTS, LATER]);
        f.register("owner", &bundle("web-1.0", LOG, APP));
        let b = f.bind("owner", "web-1.0").expect("binds");
        let got = b.binding();
        assert_eq!("web-1.0", got.bundle);
        assert_eq!("2026-10", got.edition);
        assert_eq!(Some(2), got.pins);
        assert!(got.lease_until.is_some());
        let add = descriptor(&b, "add").expect("described");
        assert_eq!(CallKind::Transaction, add.kind);
        assert_eq!("n", add.params[0].0);
        assert_eq!(Ty::Base(Base::Text), add.params[0].1);
    });
}

#[test]
fn a_registered_commit_writes_its_commit_row() {
    once(321, |rt| {
        let f = at(&rt, LOG);
        f.register("owner", &bundle("web-1.0", LOG, APP));
        f.grant("owner", "grant call web-1.0 to web");
        let web = f.bind("web", "web-1.0").expect("binds");
        let add = ordinal(&web, "add");
        let task = web
            .submit(add, vec![Value::text("a")], TaskOptions::default())
            .expect("submits");
        let (_, done) = finish(&rt, &task).expect("add");
        let Completion::Committed { position: at, .. } = done else {
            panic!("add commits: {done:?}");
        };
        let rows = query(
            &f.db,
            "from a in catalog::audit.Commit where a.role == \"web\" select { origin: a.origin, position: a.position }",
        );
        let origin = format!("Registered {{ bundle: \"web-1.0\", query: {add} }}");
        let position = format!("Position {{ epoch: {}, lsn: {} }}", at.epoch, at.lsn);
        assert_eq!(
            vec![format!("{{ origin: {origin}, position: {position} }}")],
            rows
        );
    });
}

#[test]
fn concurrent_bind_revoke_and_retire_keep_the_audit_and_renewal_facts() {
    for seed in sweep(330..334) {
        let mut sim = Sim::new(
            seed,
            Config {
                switch_rate: 0.3,
                ..Config::default()
            },
        );
        let got = sim.run(|rt| {
            let f = at(&rt, LOG);
            f.register("owner", &bundle("web-1.0", LOG, ONE_Q));
            f.grant("owner", "grant call web-1.0 to web");
            sleep(&rt, 2 * DAY);
            let before = f.renewed();
            let outcomes = Arc::new(Mutex::new(Vec::new()));
            let session = f.session("web");
            let threads: Vec<_> = (0..3)
                .map(|actor| {
                    let (db, session) = (f.db.clone(), session.clone());
                    let outcomes = outcomes.clone();
                    rt.spawn("actor", move || {
                        let authority = db.role_authority();
                        let owner = authority.session("owner").expect("a session");
                        match actor {
                            0 => authority
                                .revoke(&owner, "revoke call web-1.0 from web")
                                .expect("revokes"),
                            1 => {
                                db.query_text(
                                    "retire bundle web-1.0",
                                    &[],
                                    &CallOptions::default(),
                                )
                                .expect("retires");
                            }
                            _ => outcomes.lock().unwrap().push(
                                authority
                                    .bind(&session, "web-1.0", &Pins::default())
                                    .map(drop),
                            ),
                        }
                    })
                })
                .collect();
            for t in threads {
                rt.join(t);
            }
            let outcomes = outcomes.lock().unwrap();
            let refused_denied = outcomes
                .iter()
                .filter(|o| {
                    matches!(
                        o,
                        Err(Error::Rejected {
                            reason: RejectReason::Denied { .. }
                        })
                    )
                })
                .count();
            assert_eq!(
                refused_denied,
                f.denials("web").len(),
                "seed={seed}: {outcomes:?}"
            );
            if outcomes.iter().all(Result::is_err) {
                assert_eq!(before, f.renewed(), "seed={seed}: {outcomes:?}");
            }
            denied(f.bind("web", "web-1.0"));
        });
        assert_eq!(Outcome::Finished, got, "seed={seed}");
    }
}

const CTORS: &str = "query ctors () -> Set Text = from c in catalog::constructors where c.name == \"Customer\" select c.name\n";

const READ_CTORS: &str = "grant read catalog::constructors to ann with grant option";

const REVOKE_CTORS: &str = "revoke read catalog::constructors from ann";

fn grant_rows(f: &Fixture, grantee: &str) -> Vec<String> {
    sorted(api::result(
        &f.db,
        &format!(
            "from g in catalog::grants where g.grantee == \"{grantee}\" select {{ privilege: g.privilege, target: g.target, option: g.grant_option }}"
        ),
    ))
}

#[test]
fn registering_and_revoking_at_once_never_leave_a_live_bundle_lacking() {
    const FIRST: u64 = 300;
    const CAP: u64 = 64;
    let (mut registered, mut refused) = (0, 0);
    for seed in FIRST.. {
        if registered > 0 && refused > 0 {
            break;
        }
        let missing = if registered == 0 { "won" } else { "lost" };
        assert!(
            seed < FIRST + CAP,
            "no registration {missing} in {CAP} seeds from {FIRST}"
        );
        let mut sim = Sim::new(
            seed,
            Config {
                switch_rate: 0.3,
                ..Config::default()
            },
        );
        let got = sim.run(|rt| {
            let f = at(&rt, LOG);
            f.grant("owner", READ_CTORS);
            let reg = bundle("cat-1.0", LOG, CTORS);
            let threads: Vec<_> = (0..2)
                .map(|actor| {
                    let (db, reg) = (f.db.clone(), reg.clone());
                    rt.spawn("actor", move || {
                        let a = db.role_authority();
                        if actor == 0 {
                            let s = a.session("owner").expect("a session");
                            drop(a.revoke(&s, REVOKE_CTORS));
                        } else {
                            let s = a.session("ann").expect("a session");
                            drop(a.register(&s, &reg));
                        }
                    })
                })
                .collect();
            for t in threads {
                rt.join(t);
            }
            let live = query(&f.db, "from b in catalog::bundles select b.name");
            let held = grant_rows(&f, "ann")
                .iter()
                .any(|r| r.contains("constructors"));
            assert!(live.is_empty() || held, "seed={seed}: {live:?}");
            if live.is_empty() {
                refused += 1;
            } else {
                registered += 1;
            }
        });
        assert_eq!(Outcome::Finished, got, "seed={seed}");
    }
}

use adtb_simkit::api;
use adtb_simkit::open;
use adtb_testkit::process::{once, run};

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use adtb::runtime::Threads;
use adtb::{Capability, Database, Error, Log, Registration, RejectReason, Value};
use adtb_lang::types::{Base, Ty};
use adtb_sim::{Config, Outcome, Sim, SimRuntime};
use adtb_testkit::Rng;
use adtb_testkit::profile::{count, sweep};

use adtb_simkit::open::options;
use api::{result, sorted};

fn roles_db(rt: &SimRuntime) -> Database<SimRuntime> {
    open::open(rt, "roles.adt", &Log::default(), &options(2)).expect("database opens")
}

/// Assert that `got` is a refusal as denied, with `detail`.
#[track_caller]
fn denied<T: std::fmt::Debug>(got: Result<T, Error>, detail: &str) {
    let denied = Error::Rejected {
        reason: RejectReason::Denied {
            detail: detail.to_owned(),
        },
    };
    adtb_testkit::refused_as(got, &denied, &format!("denied: {detail}"));
}

/// Assert that `got` is a refusal as invalid, with `detail`.
#[track_caller]
fn invalid<T: std::fmt::Debug>(got: Result<T, Error>, detail: &str) {
    let invalid = Error::Rejected {
        reason: RejectReason::Invalid {
            detail: detail.to_owned(),
        },
    };
    adtb_testkit::refused_as(got, &invalid, detail);
}

fn ids(db: &Database<SimRuntime>) -> Vec<Value> {
    result(
        db,
        "from r in catalog::roles where r.name == \"web\" select key r",
    )
    .collect::<Result<_, _>>()
    .expect("role ids read")
}

#[test]
fn the_embedded_owner_is_bootstrapped_once_and_has_every_capability() {
    let mut sim = Sim::new(101, Config::default());
    let before = run(&mut sim, |rt| {
        let db = roles_db(&rt);
        let authority = db.role_authority();
        let owner = authority.session("owner").expect("owner session");
        for capability in [
            Capability::Adhoc,
            Capability::Assert,
            Capability::Schema,
            Capability::Monitor,
            Capability::Cancel,
            Capability::Maintain,
            Capability::Configure,
            Capability::ReadFiles,
            Capability::WriteFiles,
        ] {
            authority
                .require(&owner, capability, true)
                .expect("owner is authorized");
        }
        let role = sorted(result(&db, "from r in catalog::roles select r"));
        assert_eq!(role.len(), 1);
        db.close().expect("close");
        role
    });
    run(&mut sim, |rt| {
        let db = roles_db(&rt);
        assert_eq!(
            before,
            sorted(result(&db, "from r in catalog::roles select r"))
        );
    });
}

#[test]
fn stale_and_foreign_sessions_cannot_gain_recreated_role_authority() {
    let mut sim = Sim::new(103, Config::default());
    let old_id = run(&mut sim, |rt| {
        let db = roles_db(&rt);
        let authority = db.role_authority();
        authority.create_role("web").expect("create web");
        authority
            .grant_capability("web", Capability::Assert, false)
            .expect("grant assert");
        let session = authority.session("web").expect("web session");
        let old = ids(&db);
        let other = Database::open_in(rt, "other.adt", &Log::default(), &options(2))
            .expect("other database");
        denied(
            other
                .role_authority()
                .require(&session, Capability::Assert, false),
            "the role session belongs to another database",
        );
        authority.drop_role("web").expect("drop web");
        denied(
            authority.require(&session, Capability::Assert, false),
            "the authenticated role no longer exists",
        );
        authority.create_role("web").expect("recreate web");
        authority
            .grant_capability("web", Capability::Assert, false)
            .expect("grant new web");
        denied(
            authority.require(&session, Capability::Assert, false),
            "the role session no longer names its authenticated role",
        );
        assert!(ids(&db) > old, "new role id exceeds old identity");
        let old = ids_value(&ids(&db));
        authority.drop_role("web").expect("drop recreated web");
        db.close().expect("close");
        assert_eq!(
            Err(Error::Rejected {
                reason: RejectReason::Closed
            }),
            authority.require(&session, Capability::Assert, false)
        );
        old
    });
    run(&mut sim, |rt| {
        let db = roles_db(&rt);
        let authority = db.role_authority();
        authority.create_role("web").expect("create after restart");
        assert!(
            ids_value(&ids(&db)) > old_id,
            "restart does not reuse role identity"
        );
        assert_eq!(
            vec!["0"],
            sorted(result(&db, "count(g for g in catalog::grants)"))
        );
    });
}

fn ids_value(ids: &[Value]) -> i64 {
    match ids {
        [Value::Int(id)] => *id,
        _ => panic!("one role id: {ids:?}"),
    }
}

#[test]
fn refused_mutations_leave_roles_grants_and_audit_unchanged() {
    once(105, |rt| {
        let db = roles_db(&rt);
        let authority = db.role_authority();
        authority.create_role("web").expect("create web");
        let before = sorted(result(&db, "from a in catalog::audit select a"));
        denied(
            authority.drop_role("owner"),
            "the role is required by the schema log",
        );
        let got = refused(authority.grant_capability("absent", Capability::Schema, true));
        assert!(got.contains("`absent`"), "{got}");
        invalid(authority.create_role("web"), "role `web` already exists");
        for name in [
            "",
            "two words",
            "web\ncreate role intruder",
            "schema",
            "Owner",
        ] {
            invalid(
                authority.create_role(name),
                "a role name is one lowercase identifier",
            );
        }
        assert_eq!(
            before,
            sorted(result(&db, "from a in catalog::audit select a"))
        );
        assert_eq!(
            vec!["0"],
            sorted(result(&db, "count(g for g in catalog::grants)"))
        );
        assert_eq!(
            vec!["\"owner\"", "\"web\""],
            sorted(result(&db, "from r in catalog::roles select r.name"))
        );
    });
}

#[test]
fn concurrent_capability_mutations_and_role_replacement_cannot_leave_authority_behind() {
    for seed in sweep(107..109) {
        let mut sim = Sim::new(
            seed,
            Config {
                switch_rate: 0.3,
                ..Config::default()
            },
        );
        let result = sim.run(|rt| {
            let db = roles_db(&rt);
            let authority = db.role_authority();
            authority.create_role("web").expect("create web");
            let session = authority.session("web").expect("web session");
            let outcomes = Arc::new(Mutex::new(Vec::new()));
            let gate = Arc::new(AtomicUsize::new(0));
            let grant_authority = authority.clone();
            let done = outcomes.clone();
            let ready = gate.clone();
            let runtime = rt.clone();
            let a = rt.spawn("grant", move || {
                arrive(&runtime, &ready);
                let outcome = grant_authority.grant_capability("web", Capability::Schema, false);
                done.lock().unwrap().push(("grant", outcome));
            });
            let drop_authority = authority.clone();
            let done = outcomes.clone();
            let ready = gate.clone();
            let runtime = rt.clone();
            let b = rt.spawn("drop", move || {
                arrive(&runtime, &ready);
                let outcome = drop_authority.drop_role("web");
                done.lock().unwrap().push(("drop", outcome));
            });
            rt.join(a);
            rt.join(b);
            let outcomes = outcomes.lock().unwrap().clone();
            assert_eq!(2, outcomes.len(), "seed={seed}");
            let drop = &outcomes
                .iter()
                .find(|(actor, _)| *actor == "drop")
                .unwrap()
                .1;
            assert_eq!(&Ok(()), drop, "seed={seed}: {outcomes:?}");
            let grant = &outcomes
                .iter()
                .find(|(actor, _)| *actor == "grant")
                .unwrap()
                .1;
            match grant {
                Ok(()) => {}
                Err(Error::Rejected {
                    reason: RejectReason::Invalid { detail },
                }) => {
                    assert_eq!("the grantee `web` is not a role", detail, "seed={seed}");
                }
                other => panic!("seed={seed}: unexpected grant outcome {other:?}"),
            }
            assert_eq!(
                2,
                gate.load(Ordering::SeqCst),
                "seed={seed}: actors both reached the gate"
            );
            denied(
                authority.require(&session, Capability::Schema, false),
                "the authenticated role no longer exists",
            );
            assert_eq!(
                vec!["0"],
                sorted(result(&db, "count(g for g in catalog::grants)")),
                "seed={seed}"
            );
        });
        assert_eq!(Outcome::Finished, result, "seed={seed}");
    }
}

fn arrive(rt: &SimRuntime, gate: &AtomicUsize) {
    gate.fetch_add(1, Ordering::SeqCst);
    while gate.load(Ordering::SeqCst) < 2 {
        rt.yield_now();
    }
}

#[test]
fn a_crash_cannot_separate_a_capability_mutation_from_its_audit_record() {
    let seed = 109;
    let mut sim = Sim::new(seed, Config::default());
    sim.record();
    run(&mut sim, |rt| {
        let db = roles_db(&rt);
        db.role_authority().create_role("web").expect("create web");
    });
    let population = sim.files();
    let mut sim = Sim::with_files(seed, Config::default(), population);
    sim.record();
    let start = sim.recording().len();
    run(&mut sim, |rt| {
        let db = roles_db(&rt);
        db.role_authority()
            .grant_capability("web", Capability::Assert, true)
            .expect("grant assert");
    });
    let recording = sim.recording();
    let end = recording.len();
    let mut committed = false;
    let mut absent = false;
    let samples = usize::try_from(count(10)).expect("the crash sample count fits usize");
    let mut events: Vec<_> = (start..=end)
        .step_by((end - start).div_ceil(samples).max(1))
        .collect();
    if events.last() != Some(&end) {
        events.push(end);
    }
    for event in events {
        let files = recording
            .images(event, 1, seed + event as u64)
            .swap_remove(0);
        let mut recovered = Sim::with_files(seed + event as u64, Config::default(), files);
        run(&mut recovered, |rt| {
            let db = roles_db(&rt);
            let grants = sorted(result(&db, "count(g for g in catalog::grants)"));
            let audit = sorted(result(&db, "count(a for a in catalog::audit)"));
            assert!(
                grants == ["0"] || grants == ["1"],
                "seed={seed} event={event}: {grants:?}"
            );
            assert_eq!(
                if grants == ["0"] {
                    vec!["1"]
                } else {
                    vec!["2"]
                },
                audit,
                "seed={seed} event={event}"
            );
            committed |= grants == ["1"];
            absent |= grants == ["0"];
        });
    }
    assert!(
        committed,
        "seed={seed}: crash images include a committed grant"
    );
    assert!(
        absent,
        "seed={seed}: crash images include an uncommitted grant"
    );
}

#[test]
fn asserted_principals_use_the_shared_value_domain_validation() {
    once(109, |rt| {
        let log = Log::new([
            "module example\nadd module example\nadd type Principal = EndUser { level: I8 } | Service { name: Text } | Anonymous\n",
        ]);
        let db = Database::open_in(rt, "roles.adt", &log, &options(2)).unwrap();
        let authority = db.role_authority();
        authority.create_role("web").unwrap();
        authority
            .grant_capability("web", Capability::Assert, false)
            .unwrap();
        let session = authority.session("web").unwrap();
        let ctor = db
            .schema()
            .ty(db.schema().principal)
            .ctor_index("EndUser")
            .unwrap();
        let valid = Value::ctor(ctor, vec![Value::Int(127)]);
        assert_eq!(valid, authority.principal(&session, Some(&valid)).unwrap());
        for fields in [
            vec![Value::Int(256)],
            vec![Value::Int(1), Value::Int(2)],
            vec![Value::text("x")],
            Vec::new(),
        ] {
            let principal = Value::ctor(ctor, fields);
            invalid(
                authority.principal(&session, Some(&principal)),
                "an asserted principal is a value of the schema's `Principal`",
            );
        }
    });
}

fn refused<T: std::fmt::Debug>(got: Result<T, Error>) -> String {
    match got {
        Err(Error::Rejected {
            reason: RejectReason::Invalid { detail },
        }) => detail,
        other => panic!("not Invalid: {other:?}"),
    }
}

/// Returns `grantee grantor grant_option` of each grant row of `monitor`.
fn monitors(db: &Database<SimRuntime>) -> Vec<String> {
    sorted(result(
        db,
        "from g in catalog::grants where g.privilege == \"monitor\"
         select g.grantee ++ \" \" ++ g.grantor ++ \" \" ++ print(g.grant_option)",
    ))
}

#[test]
fn a_stale_session_neither_grants_nor_revokes() {
    once(209, |rt| {
        let db = roles_db(&rt);
        let authority = db.role_authority();
        authority.create_role("web").expect("create");
        authority.create_role("bob").expect("create");
        let stale = authority.session("web").expect("session");
        authority.drop_role("web").expect("drop");
        authority.create_role("web").expect("recreate");
        authority
            .grant_capability("web", Capability::Schema, false)
            .expect("schema");
        let web = authority.session("web").expect("session");
        denied(
            authority.grant_capability_as(&stale, "bob", Capability::Monitor, false),
            "the role session no longer names its authenticated role",
        );
        authority
            .grant_capability_as(&web, "bob", Capability::Monitor, false)
            .expect("the new role gives");
        denied(
            authority.revoke(&stale, "revoke monitor from bob"),
            "the role session no longer names its authenticated role",
        );
        assert_eq!(vec![r#""bob web False""#], monitors(&db));
    });
}

#[test]
fn a_session_of_another_database_neither_grants_nor_revokes() {
    once(210, |rt| {
        let db = roles_db(&rt);
        let other = Database::open_in(rt, "other.adt", &Log::default(), &options(2))
            .expect("the other database opens");
        let authority = db.role_authority();
        let foreign = other.role_authority().session("owner").expect("session");
        authority.create_role("bob").expect("create");
        denied(
            authority.grant_capability_as(&foreign, "bob", Capability::Monitor, false),
            "the role session belongs to another database",
        );
        authority
            .grant_capability("bob", Capability::Monitor, false)
            .expect("grant");
        denied(
            authority.revoke(&foreign, "revoke monitor from bob"),
            "the role session belongs to another database",
        );
        assert_eq!(vec![r#""bob owner False""#], monitors(&db));
    });
}

const SHOP: &str = "module shop
add module shop
add type Customer = { id: Key customers, name: Text }
add relation customers : Customer key id generate sequence
define fn names () -> Set Text = from c in customers select c.name
";

const OPTIONS: &str = "module shop
grant read customers to ann with grant option
grant read customers to bob with grant option
";

const BY_TEXT: &str = "import shop\nquery q (n: Text) -> Set Text = from c in customers where c.name == n select c.name\nquery r () -> Set Text = from c in customers select c.name\n";

const BY_INT: &str =
    "import shop\nquery q (n: I64) -> Set Text = from c in customers select c.name\n";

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

pub(super) fn bundle(name: &str, log: &[&str], body: &str) -> Registration {
    let text = format!(
        "bundle {name} pins {} ({}) edition \"2026-10\"\n{body}",
        log.len(),
        version_hash(log)
    );
    Registration::bundle(text).expect("the bundle parses")
}

fn at_log(rt: &SimRuntime, log: &[&str]) -> Database<SimRuntime> {
    open::open(rt, "shop.adt", &Log::new(log.iter().copied()), &options(2))
        .expect("the database opens")
}

/// Returns the database at `[SHOP, OPTIONS]` with the roles `ann`, `bob` and `cid`.
fn shop(rt: &SimRuntime) -> Database<SimRuntime> {
    let db = at_log(rt, &[SHOP]);
    for role in ["ann", "bob", "cid"] {
        db.role_authority().create_role(role).expect("the role");
    }
    db.close().expect("close");
    at_log(rt, &[SHOP, OPTIONS])
}

const AT_2: &[&str] = &[SHOP, OPTIONS];

fn register(db: &Database<SimRuntime>, role: &str, reg: &Registration) {
    let authority = db.role_authority();
    let session = authority.session(role).expect("the session");
    authority.register(&session, reg).expect("it registers");
}

fn grant(db: &Database<SimRuntime>, role: &str, text: &str) -> Result<(), Error> {
    let authority = db.role_authority();
    let session = authority.session(role).expect("the session");
    authority.grant(&session, text)
}

/// Returns each call row as `id grantor>grantee option target`.
fn call_rows(db: &Database<SimRuntime>) -> Vec<String> {
    sorted(result(
        db,
        "from g in catalog::grants where g.privilege == \"call\" select { grantor: g.grantor, grantee: g.grantee, option: g.grant_option, target: g.target }",
    ))
}

/// Returns the id and target of the one call row of `grantee`.
fn one_row(db: &Database<SimRuntime>, grantee: &str) -> (String, String) {
    let got = sorted(result(
        db,
        &format!(
            "from g in catalog::grants where g.privilege == \"call\" and g.grantee == \"{grantee}\" select {{ id: g.id, target: g.target }}"
        ),
    ));
    assert_eq!(1, got.len(), "{got:?}");
    let row = &got[0];
    let (id, target) = row.split_once(", target: ").expect("a printed row");
    (id.to_owned(), target.to_owned())
}

fn audits(db: &Database<SimRuntime>) -> usize {
    api::query(db, "from a in catalog::audit select a.seq").len()
}

#[test]
fn a_crash_cannot_separate_a_call_grant_from_its_audit_record() {
    let seed = 215;
    let mut sim = Sim::new(seed, Config::default());
    run(&mut sim, |rt| {
        let db = shop(&rt);
        register(&db, "ann", &bundle("web-1.0", AT_2, BY_TEXT));
    });
    let population = sim.files();
    let mut sim = Sim::with_files(seed, Config::default(), population);
    sim.record();
    let start = sim.recording().len();
    let audited = run(&mut sim, |rt| {
        let db = at_log(&rt, AT_2);
        let audited = audits(&db);
        grant(&db, "ann", "grant call web::q to bob").expect("the grant");
        audited
    });
    let recording = sim.recording();
    let end = recording.len();
    let (mut committed, mut absent) = (false, false);
    let samples = usize::try_from(count(10)).expect("the crash sample count fits usize");
    let mut events: Vec<_> = (start..=end)
        .step_by((end - start).div_ceil(samples).max(1))
        .collect();
    if events.last() != Some(&end) {
        events.push(end);
    }
    for event in events {
        let files = recording
            .images(event, 1, seed + event as u64)
            .swap_remove(0);
        let mut recovered = Sim::with_files(seed + event as u64, Config::default(), files);
        run(&mut recovered, |rt| {
            let db = at_log(&rt, AT_2);
            let granted = call_rows(&db).len();
            assert_eq!(
                audited + granted,
                audits(&db),
                "seed={seed} event={event}: the row and its audit go together"
            );
            committed |= granted == 1;
            absent |= granted == 0;
        });
    }
    assert!(committed && absent, "seed={seed}: {committed} {absent}");
}

#[test]
fn a_family_grant_beside_a_registration_records_the_signature_it_saw_or_names_both() {
    for seed in sweep(216..218) {
        let mut sim = Sim::new(
            seed,
            Config {
                switch_rate: 0.3,
                ..Config::default()
            },
        );
        let finished = sim.run(|rt| {
            let db = shop(&rt);
            register(&db, "ann", &bundle("web-1.0", AT_2, BY_TEXT));
            let gate = Arc::new(AtomicUsize::new(0));
            let authority = db.role_authority();
            let ann = authority.session("ann").expect("ann");

            let (a, ready, runtime) = (authority.clone(), gate.clone(), rt.clone());
            let session = ann.clone();
            let reg = bundle("web-2.0", AT_2, BY_INT);
            let registered = Arc::new(Mutex::new(None));
            let out = registered.clone();
            let registering = rt.spawn("register", move || {
                arrive(&runtime, &ready);
                *out.lock().unwrap() = Some(a.register(&session, &reg).map(|_| ()));
            });

            let (a, ready, runtime) = (authority, gate, rt.clone());
            let granted = Arc::new(Mutex::new(None));
            let out = granted.clone();
            let granting = rt.spawn("grant", move || {
                arrive(&runtime, &ready);
                *out.lock().unwrap() = Some(a.grant(&ann, "grant call web::q to bob"));
            });
            rt.join(registering);
            rt.join(granting);

            assert_eq!(Some(Ok(())), *registered.lock().unwrap(), "seed={seed}");
            let granted = granted.lock().unwrap().take().expect("the grant ran");
            match granted {
                Ok(()) => {
                    let (_, target) = one_row(&db, "bob");
                    assert!(target.contains("(n: Text)"), "seed={seed}: {target}");
                }
                Err(e) => {
                    let raced = Error::Rejected {
                        reason: RejectReason::Invalid {
                            detail: "the live bundles of family web declare `q` with different signatures: web-1.0, web-2.0".to_owned(),
                        },
                    };
                    adtb_testkit::refused_as(Err::<(), _>(e), &raced, "the live bundles of family web declare `q` with different signatures: web-1.0, web-2.0");
                    assert_eq!(Vec::<String>::new(), call_rows(&db), "seed={seed}");
                }
            }
        });
        assert_eq!(Outcome::Finished, finished, "seed={seed}");
    }
}

/// Each privilege the search grants, as a grant writes it and as a refusal prints it.
const ITEMS: [(&str, &str); 6] = [
    ("adhoc", "`adhoc`"),
    ("schema", "`schema`"),
    ("monitor", "`monitor`"),
    ("maintain", "`maintain`"),
    (
        "read catalog::functions",
        "`read` on `catalog::functions frozen (id, module, name, signature, deterministic, hash, dropped, Language.body, Wasm.code, Wasm.export, Host.symbol, Host.version, Aggregate.body)`",
    ),
    (
        "read catalog::functions.Host",
        "`read` on `catalog::functions.Host frozen (id, module, name, signature, deterministic, hash, dropped, Host.symbol, Host.version)`",
    ),
];

/// Returns whether a grant of item `by` gives what a grant of item `item` gives: the same item,
/// or read on the whole relation over read on one of its constructors.
fn covers(by: usize, item: usize) -> bool {
    by == item || (by, item) == (4, 5)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Statement {
    Create,
    Drop,
    Password,
    Map,
    Unmap,
}

const STATEMENTS: [Statement; 5] = [
    Statement::Create,
    Statement::Drop,
    Statement::Password,
    Statement::Map,
    Statement::Unmap,
];

/// The items a role holds, each with whether it holds the grant option.
type Held = Vec<(usize, bool)>;

/// What a drawn role owns: nothing, or a family of its own whose one bundle is live or retired.
/// A draw is nothing at even odds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owns {
    Nothing,
    Live,
    Retired,
}

impl Owns {
    fn draw(rng: &mut Rng) -> Owns {
        [Owns::Nothing, Owns::Nothing, Owns::Live, Owns::Retired][rng.below(4) as usize]
    }
}

/// Returns `adhoc` and `schema`, which a role statement over a session needs, and each other item
/// at even odds, each option at even odds.
fn issuer_holds(rng: &mut Rng) -> Held {
    let mut held = Held::new();
    for i in 0..ITEMS.len() {
        if i < 2 || rng.below(2) == 0 {
            held.push((i, rng.below(2) == 0));
        }
    }
    held
}

/// Returns items `of` covers when `within`, else items drawn at one in three, each option at even
/// odds.
fn target_holds(rng: &mut Rng, of: &Held, within: bool) -> Held {
    let mut held = Held::new();
    if within {
        for &(i, option) in of {
            let item = if i == 4 && rng.below(2) == 0 { 5 } else { i };
            if rng.below(2) == 0 {
                held.push((item, option && rng.below(2) == 0));
            }
        }
    } else {
        for i in 0..ITEMS.len() {
            if rng.below(3) == 0 {
                held.push((i, rng.below(2) == 0));
            }
        }
    }
    held.sort_unstable();
    held.dedup_by_key(|(i, _)| *i);
    held
}

/// Create `role` holding `held`, owning family `f{role}` as `owns` states.
fn give(db: &Database<SimRuntime>, role: &str, held: &Held, owns: Owns) {
    let authority = db.role_authority();
    authority.create_role(role).expect("the role is created");
    let owner = authority.session("owner").expect("the owner's session");
    for &(i, option) in held {
        let with = if option { " with grant option" } else { "" };
        let text = format!("grant {} to {role}{with}", ITEMS[i].0);
        authority.grant(&owner, &text).expect(&text);
    }
    if owns != Owns::Nothing {
        register(
            db,
            role,
            &bundle(&format!("f{role}-0.1"), &[SHOP], "import shop"),
        );
    }
    if owns == Owns::Retired {
        api::query(db, &format!("retire bundle f{role}-0.1"));
    }
}

/// The rows a role statement can write, and the counts of the `Denied` and `Grant` audit rows of
/// `role`.
fn written(db: &Database<SimRuntime>, role: &str) -> (Vec<Vec<String>>, usize, usize) {
    let rows = [
        "from r in catalog::roles select r",
        "from g in catalog::grants select g",
        "from c in catalog::credentials select c",
        "from m in catalog::peer_mappings select m",
    ]
    .map(|q| sorted(result(db, q)));
    let count = |ctor: &str| {
        let q = format!("count(a for a in catalog::audit.{ctor} where a.role == \"{role}\")");
        api::query(db, &q)[0].parse().expect("a count")
    };
    (rows.to_vec(), count("Denied"), count("Grant"))
}

fn denied_as(detail: &str) -> Error {
    Error::Rejected {
        reason: RejectReason::Denied {
            detail: detail.to_owned(),
        },
    }
}

/// One drawn role statement: who issues it, what it names, and what each holds.
struct Case {
    statement: Statement,
    issuer: String,
    target: String,
    mine: Held,
    theirs: Held,
    my_family: Owns,
    their_family: Owns,
    /// The target is a role that does not exist.
    fresh: bool,
    listener: String,
}

impl Case {
    fn draw(rng: &mut Rng, case: usize) -> Case {
        let statement = STATEMENTS[case % STATEMENTS.len()];
        let issuer_owner = rng.below(8) == 0;
        let target_owner = rng.below(6) == 0;
        let fresh = statement == Statement::Create && !target_owner && rng.below(4) == 0;
        let mine = if issuer_owner {
            Held::new()
        } else {
            issuer_holds(rng)
        };
        let within = (case / STATEMENTS.len()).is_multiple_of(2);
        let theirs = if target_owner || fresh {
            Held::new()
        } else {
            target_holds(rng, &mine, within)
        };
        let my_family = if issuer_owner {
            Owns::Nothing
        } else {
            Owns::draw(rng)
        };
        let their_family = if target_owner || fresh {
            Owns::Nothing
        } else {
            Owns::draw(rng)
        };
        let name = |owner: bool, prefix: &str| {
            if owner {
                "owner".to_owned()
            } else {
                format!("{prefix}{case}")
            }
        };
        Case {
            statement,
            issuer: name(issuer_owner, "a"),
            target: name(target_owner, "t"),
            mine,
            theirs,
            my_family,
            their_family,
            fresh,
            listener: format!("l{case}"),
        }
    }

    fn text(&self) -> String {
        let (target, listener) = (&self.target, &self.listener);
        match self.statement {
            Statement::Create => format!("create role {target}"),
            Statement::Drop => format!("drop role {target}"),
            Statement::Password => format!("alter role {target} password p"),
            Statement::Map => format!("map peer \"x\" on {listener} to {target}"),
            Statement::Unmap => format!("unmap peer 1 on {listener}"),
        }
    }

    /// Returns the detail of the refusal the sets call for: naming the owner as a role but the
    /// owner, naming a role holding the first item, in grant order, no item of the issuer covers
    /// with its option, or else naming a role owning a family, its bundle live or retired.
    fn refusal(&self) -> Option<String> {
        let (issuer, target) = (&self.issuer, &self.target);
        if issuer == "owner" {
            return None;
        }
        if target == "owner" {
            return Some(format!("role `{issuer}` may not name the schema owner"));
        }
        let lacked = self.theirs.iter().find(|&&(item, option)| {
            !(self.mine.iter()).any(|&(by, held)| covers(by, item) && (held || !option))
        });
        let lacks = format!("role `{issuer}` lacks what role `{target}` holds:");
        match lacked {
            Some(&(item, option)) => {
                let with = if option { " with grant option" } else { "" };
                Some(format!(
                    "{lacks} {} given by `owner` to `{target}`{with}",
                    ITEMS[item].1
                ))
            }
            None if self.their_family != Owns::Nothing => {
                Some(format!("{lacks} ownership of family f{target}"))
            }
            None => None,
        }
    }

    /// Returns the outcome of the statement: the refusal the sets call for, or the statement's
    /// own.
    fn expected(&self) -> Option<Error> {
        if let Some(detail) = self.refusal() {
            return Some(denied_as(&detail));
        }
        match self.statement {
            Statement::Create if !self.fresh => Some(Error::Rejected {
                reason: RejectReason::Invalid {
                    detail: format!("role `{}` already exists", self.target),
                },
            }),
            Statement::Drop if self.target == "owner" => {
                Some(denied_as("the role is required by the schema log"))
            }
            Statement::Drop if self.their_family != Owns::Nothing => {
                Some(denied_as(&format!("the role owns family f{}", self.target)))
            }
            _ => None,
        }
    }
}

/// The cases drawn over one database: each reads every role, grant, credential and mapping the
/// ones before it left.
const PER_DATABASE: usize = 15;

/// Run `case` over a session of its issuer, asserting its outcome, that a refusal writes no row
/// but a `Denied` row when it is a denial, and that a statement that runs writes its `Grant` row.
fn run_case(rt: &SimRuntime, db: &Database<SimRuntime>, case: &Case, what: &str) {
    let authority = db.role_authority();
    if case.issuer != "owner" {
        give(db, &case.issuer, &case.mine, case.my_family);
    }
    if case.target != "owner" && !case.fresh {
        give(db, &case.target, &case.theirs, case.their_family);
    }
    if case.statement == Statement::Unmap {
        (authority.map_peer("x", &case.listener, &case.target)).expect("the rule is mapped");
    }
    let before = written(db, &case.issuer);
    let session = authority
        .session(&case.issuer)
        .expect("the issuer's session");
    let password = [("p", Ty::Base(Base::Text), Value::text("p"))];
    let got = api::task_bound(rt, &session, &case.text(), &password).map(drop);
    let after = written(db, &case.issuer);
    match case.expected() {
        Some(e) => {
            let denial = matches!(
                &e,
                Error::Rejected {
                    reason: RejectReason::Denied { .. }
                }
            );
            assert_eq!(Some(&e), got.as_ref().err(), "{what}");
            assert_eq!(
                before.0, after.0,
                "{what}: a refused statement writes no row"
            );
            assert_eq!(
                before.1 + usize::from(denial),
                after.1,
                "{what}: Denied rows"
            );
            assert_eq!(before.2, after.2, "{what}: Grant rows");
        }
        None => {
            assert_eq!(Ok(()), got, "{what}");
            assert_eq!(before.1, after.1, "{what}: Denied rows");
            assert_eq!(before.2 + 1, after.2, "{what}: Grant rows");
        }
    }
}

#[test]
fn a_role_statement_of_a_role_but_the_owner_names_no_role_holding_more_than_it() {
    let seed = 219;
    let floor = 3;
    let base = count(4) as usize * STATEMENTS.len();
    let mut rng = Rng::new(seed);
    let mut reached = [[0; 3]; STATEMENTS.len()];
    let mut case = 0;
    while case < base || reached.iter().flatten().any(|&n| n < floor) {
        assert!(case < 400, "seed={seed}: {reached:?} after {case} cases");
        once(seed + case as u64, |rt| {
            let db = at_log(&rt, &[SHOP]);
            for case in case..case + PER_DATABASE {
                let drawn = Case::draw(&mut rng, case);
                let what = format!(
                    "seed={seed} case={case}: {} {:?} {:?}, {}, {:?} {:?}",
                    drawn.issuer,
                    drawn.mine,
                    drawn.my_family,
                    drawn.text(),
                    drawn.theirs,
                    drawn.their_family
                );
                run_case(&rt, &db, &drawn, &what);
                let refusal = drawn.refusal();
                let class = match refusal.as_deref() {
                    None => 0,
                    Some(r) if r.contains(": ownership of family ") => 2,
                    Some(_) => 1,
                };
                reached[case % STATEMENTS.len()][class] += 1;
            }
            db.close().expect("close");
        });
        case += PER_DATABASE;
    }
}

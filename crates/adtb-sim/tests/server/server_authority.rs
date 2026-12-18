use adtb_simkit::api;
use adtb_testkit::process::{once, run};

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use adtb::runtime::Threads;
use adtb::{Capability, Database, Error, Log, Registration, RejectReason, Value};
use adtb_sim::{Config, Outcome, Sim, SimRuntime};
use adtb_testkit::profile::{count, sweep};

use adtb_simkit::open::options;
use api::{result, sorted};

fn opened(rt: &SimRuntime) -> Database<SimRuntime> {
    Database::open_in(rt.clone(), "roles.adt", &Log::default(), &options(2))
        .expect("database opens")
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
        let db = opened(&rt);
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
        let db = opened(&rt);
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
        let db = opened(&rt);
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
        let db = opened(&rt);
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
        let db = opened(&rt);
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
            let db = opened(&rt);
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
        let db = opened(&rt);
        db.role_authority().create_role("web").expect("create web");
    });
    let population = sim.files();
    let mut sim = Sim::with_files(seed, Config::default(), population);
    sim.record();
    let start = sim.recording().len();
    run(&mut sim, |rt| {
        let db = opened(&rt);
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
            let db = opened(&rt);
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
        let db = opened(&rt);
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
        let db = opened(&rt);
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

fn bundle(name: &str, log: &[&str], body: &str) -> Registration {
    let text = format!(
        "bundle {name} pins {} ({}) edition \"2026-10\"\n{body}",
        log.len(),
        version_hash(log)
    );
    Registration::bundle(text).expect("the bundle parses")
}

fn at_log(rt: &SimRuntime, log: &[&str]) -> Database<SimRuntime> {
    Database::open_in(
        rt.clone(),
        "shop.adt",
        &Log::new(log.iter().copied()),
        &options(2),
    )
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

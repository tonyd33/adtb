//! Registration through a role session: the registering role's grants with grant option, the
//! family it comes to own, the recheck of its bundles at each migration, and their persistence
//! across reopen and crash.

use adtb_simkit::api;
use adtb_simkit::open;
use adtb_testkit::process::run;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use adtb::runtime::Threads;
use adtb::{CallOptions, Database, Error, Log, OpenError, OpenOptions, Registration, RejectReason};
use adtb_lang::evolve::Source;
use adtb_lang::parse::{Options, parse_migration};
use adtb_sim::{Config, Outcome, Sim, SimRuntime};
use adtb_testkit::profile::sweep;

use adtb_simkit::open::options;
use api::query;

const SHOP: &str = r"module shop
add module shop
add type Customer = { id: Key customers, name: Text, email: Text }
add relation customers : Customer key id generate sequence
";

const GRANTS: &str = "module shop
grant read customers to web with grant option
grant read customers to ops with grant option
grant read customers to app
";

const NAMES: &str = "import shop
query names () -> Set Text = from c in customers select c.name
";

const EMAILS: &str = "import shop
query emails () -> Set Text = from c in customers select c.email
";

const ROLES: [&str; 4] = ["web", "ops", "app", "idle"];

fn shop_at(rt: &SimRuntime, log: &[&str]) -> Database<SimRuntime> {
    open::open(
        rt,
        "shop.adt",
        &Log::new(log.iter().copied()),
        &OpenOptions {
            registrations: Vec::new(),
            ..options(2)
        },
    )
    .unwrap_or_else(|e| panic!("the database opens: {e:?}"))
}

/// Returns the database at the shop schema with every role of `ROLES` and the grants of
/// `GRANTS`.
fn shop(rt: &SimRuntime) -> Database<SimRuntime> {
    let db = shop_at(rt, &[SHOP]);
    for role in ROLES {
        db.role_authority().create_role(role).expect("the role");
    }
    db.close().expect("close");
    shop_at(rt, &[SHOP, GRANTS])
}

static SHOP_FILES: OnceLock<BTreeMap<String, Vec<u8>>> = OnceLock::new();

/// Returns a simulation seeded `seed` over the closed files of [`shop`].
fn shop_sim(seed: u64) -> Sim {
    let files = SHOP_FILES.get_or_init(|| {
        let mut sim = Sim::new(0, Config::default());
        run(&mut sim, |rt| shop(&rt).close().expect("close"));
        sim.files()
    });
    Sim::with_files(seed, Config::default(), files.clone())
}

/// Returns the version hash of `migrations` as 64 hex digits.
fn hash(migrations: &[&str]) -> String {
    let mut source = Source::default();
    for text in migrations {
        let file = parse_migration(text, Options::default())
            .ok()
            .unwrap_or_else(|ds| panic!("`{text}` parses: {ds:?}"));
        source = source
            .migrate(&file, text)
            .unwrap_or_else(|r| panic!("`{text}` applies: {r:?}"));
    }
    adtb::version_hash(&source)
        .expect("the log resolves")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Returns the text of bundle `name` pinned at the last version of `pins`, with `clauses` after
/// its edition, holding `body`.
fn file(name: &str, pins: &[&str], clauses: &str, body: &str) -> String {
    format!(
        "bundle {name} pins {} ({}) edition \"2026-10\"{clauses}\n{body}",
        pins.len(),
        hash(pins)
    )
}

fn bundle(name: &str, pins: &[&str], body: &str) -> Registration {
    leased(name, pins, "", body)
}

fn leased(name: &str, pins: &[&str], clauses: &str, body: &str) -> Registration {
    Registration::bundle(file(name, pins, clauses, body)).expect("the bundle file parses")
}

/// Register `reg` as `role`.
fn register(db: &Database<SimRuntime>, role: &str, reg: &Registration) -> Result<(), Error> {
    let authority = db.role_authority();
    let session = authority.session(role).expect("the session");
    authority.register(&session, reg).map(|_| ())
}

fn denied(got: Result<(), Error>) -> String {
    match got {
        Err(Error::Rejected {
            reason: RejectReason::Denied { detail },
        }) => detail,
        other => panic!("{other:?}"),
    }
}

/// Returns the owner of each bundle, by name.
fn owners(db: &Database<SimRuntime>) -> BTreeMap<String, String> {
    query(
        db,
        "from b in catalog::bundles select { name: b.name, owner: b.owner }",
    )
    .into_iter()
    .map(|row| {
        let parts: Vec<&str> = row.split('"').collect();
        (parts[1].to_owned(), parts[3].to_owned())
    })
    .collect()
}

fn calls(db: &Database<SimRuntime>, name: &str) -> Vec<String> {
    let reg = db
        .registered(name)
        .unwrap_or_else(|e| panic!("{name} is served: {e:?}"));
    let rows = reg
        .call(1, &[], &CallOptions::default())
        .unwrap_or_else(|e| panic!("{name} calls: {e:?}"));
    match rows {
        adtb::Called::Rows(rows) => api::sorted(rows.value),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_name_taken_by_other_content_is_refused() {
    let mut sim = Sim::new(304, Config::default());
    run(&mut sim, |rt| {
        let db = shop(&rt);
        let pins = &[SHOP, GRANTS];
        register(&db, "web", &bundle("shop-1.0", pins, NAMES)).expect("web registers");
        register(&db, "web", &bundle("shop-1.0", pins, NAMES)).expect("the same content again");
        adtb_testkit::refused_as(
            register(&db, "web", &bundle("shop-1.0", pins, EMAILS)),
            &Error::Rejected {
                reason: RejectReason::Invalid {
                    detail: "bundle shop-1.0 is registered with different content; a new release is a bundle of a new name".to_owned(),
                },
            },
            "bundle shop-1.0 is registered with different content; a new release is a bundle of a new name",
        );
        adtb_testkit::refused_as(
            register(&db, "web", &Registration::new("loose", NAMES)),
            &Error::Rejected {
                reason: RejectReason::Invalid {
                    detail:
                        "`loose` is no bundle file; only a bundle registers through a role session"
                            .to_owned(),
                },
            },
            "`loose` is no bundle file; only a bundle registers through a role session",
        );
    });
}

#[test]
fn a_header_an_open_recorded_and_failed_claims_nothing() {
    let mut sim = Sim::new(305, Config::default());
    run(&mut sim, |rt| {
        let db = shop_at(&rt, &[SHOP]);
        for role in ROLES {
            db.role_authority().create_role(role).expect("the role");
        }
        db.close().expect("close");
        let early = bundle("shop-1.0", &[SHOP, GRANTS], NAMES);
        let refused = open::open(
            &rt,
            "shop.adt",
            &Log::new([SHOP].iter().copied()),
            &OpenOptions {
                registrations: vec![early.clone()],
                ..options(2)
            },
        );
        let (refused_bundle, reason) = match refused {
            Err(OpenError::RegistrationRefused { bundle, reason }) => (bundle, reason),
            other => panic!("not a refused registration: {:?}", other.map(drop)),
        };
        assert_eq!("shop-1.0", refused_bundle);
        adtb_testkit::refused_as(
            Err::<(), _>(reason),
            &Error::Rejected {
                reason: RejectReason::Invalid {
                    detail: "1:22: bundle shop-1.0 pins version 2, which the log does not hold: it is at version 1".to_owned(),
                },
            },
            "1:22: bundle shop-1.0 pins version 2, which the log does not hold: it is at version 1",
        );
        let db = shop_at(&rt, &[SHOP, GRANTS]);
        assert_eq!(Some(&"owner".to_owned()), owners(&db).get("shop-1.0"));
        register(&db, "web", &early).expect("web claims the failed header");
        assert_eq!(Some(&"web".to_owned()), owners(&db).get("shop-1.0"));
        db.close().expect("close");
        let db = shop_at(&rt, &[SHOP, GRANTS]);
        assert_eq!(
            "family shop is owned by role web",
            denied(register(
                &db,
                "ops",
                &bundle("shop-1.1", &[SHOP, GRANTS], NAMES)
            ))
        );
    });
}

fn arrive(rt: &SimRuntime, gate: &AtomicUsize) {
    gate.fetch_add(1, Ordering::SeqCst);
    while gate.load(Ordering::SeqCst) < 2 {
        rt.yield_now();
    }
}

#[test]
fn two_roles_racing_for_one_family_leave_exactly_one_owner() {
    for seed in sweep(310..314) {
        let mut sim = Sim::new(
            seed,
            Config {
                switch_rate: 0.3,
                ..Config::default()
            },
        );
        let got = sim.run(|rt| {
            let db = shop(&rt);
            let outcomes = Arc::new(Mutex::new(Vec::new()));
            let gate = Arc::new(AtomicUsize::new(0));
            let mut joins = Vec::new();
            for (role, name) in [("web", "shop-1.0"), ("ops", "shop-2.0")] {
                let db = db.clone();
                let done = outcomes.clone();
                let ready = gate.clone();
                let runtime = rt.clone();
                let reg = bundle(name, &[SHOP, GRANTS], NAMES);
                joins.push(rt.spawn(role, move || {
                    arrive(&runtime, &ready);
                    let outcome = register(&db, role, &reg);
                    done.lock().unwrap().push((role, outcome));
                }));
            }
            for j in joins {
                rt.join(j);
            }
            let outcomes = outcomes.lock().unwrap().clone();
            let won: Vec<&str> = outcomes
                .iter()
                .filter(|(_, o)| o.is_ok())
                .map(|(r, _)| *r)
                .collect();
            assert_eq!(1, won.len(), "seed={seed}: {outcomes:?}");
            let lost = outcomes.iter().find(|(_, o)| o.is_err()).unwrap();
            assert_eq!(
                format!("family shop is owned by role {}", won[0]),
                denied(lost.1.clone()),
                "seed={seed}"
            );
            assert_eq!(1, owners(&db).len(), "seed={seed}");
        });
        assert_eq!(Outcome::Finished, got, "seed={seed}");
    }
}

#[test]
fn a_crash_at_every_flush_of_a_registration_keeps_all_of_it_or_none() {
    let seed = 320;
    let mut sim = Sim::new(seed, Config::default());
    sim.record();
    let mut start = 0;
    run(&mut sim, |rt| {
        let db = shop(&rt);
        start = rt.recorded();
        register(&db, "web", &bundle("shop-1.0", &[SHOP, GRANTS], NAMES)).expect("web registers");
    });
    let recording = sim.recording();
    let flushes: Vec<usize> = recording
        .flushes()
        .into_iter()
        .filter(|&f| f >= start)
        .collect();
    assert!(!flushes.is_empty(), "seed {seed}: the registration flushes");
    let mut kept = false;
    for at in flushes {
        let at_seed = seed + at as u64;
        let files = recording.images(at, 1, at_seed).swap_remove(0);
        let mut sim = Sim::with_files(at_seed, Config::default(), files);
        run(&mut sim, |rt| {
            let db = shop_at(&rt, &[SHOP, GRANTS]);
            let ops = register(&db, "ops", &bundle("shop-1.1", &[SHOP, GRANTS], NAMES));
            match owners(&db).get("shop-1.0") {
                Some(owner) => {
                    kept = true;
                    assert_eq!("web", owner, "seed {at_seed}");
                    assert_eq!(
                        Vec::<String>::new(),
                        calls(&db, "shop-1.0"),
                        "seed {at_seed}"
                    );
                    assert_eq!(
                        "family shop is owned by role web",
                        denied(ops),
                        "seed {at_seed}"
                    );
                }
                None => {
                    adtb_testkit::refused_as(
                        db.registered("shop-1.0").map(drop),
                        &Error::Rejected {
                            reason: RejectReason::UnknownBundle {
                                bundle: "shop-1.0".to_owned(),
                            },
                        },
                        "no bundle `shop-1.0`",
                    );
                    ops.unwrap_or_else(|e| {
                        panic!("seed {at_seed}: the family is unclaimed: {e:?}")
                    });
                }
            }
        });
    }
    assert!(kept, "seed {seed}: the last flush keeps the registration");
}

/// The refusal `why` of a text past this build's limits, the function `name` its first
/// diagnostic names.
fn past_limits(name: &str, why: &str) -> String {
    let detail = format!("fn `{name}`: {why}");
    format!("Rejected {{ reason: Invalid {{ detail: {detail:?} }} }}")
}

const PAST_LIMITS: &str = "the text expands past this build's limits";

/// The refusal of a migration whose definitions expand past this build's limits.
fn migration_past_limits(operator: &str) -> String {
    format!(
        "Rejected {{ reason: SchemaRefused {{ operator: {operator:?}, detail: {PAST_LIMITS:?} }} }}"
    )
}

/// Returns the first line of the operator of `body` whose text calls `f`.
fn calling<'a>(body: &'a str, f: &str) -> &'a str {
    let mut op = "";
    for line in body.lines() {
        if !line.starts_with(' ') {
            op = line;
        }
        if line.contains(&format!("{f}(")) {
            return op;
        }
    }
    op
}

/// Assert that a bundle importing function `last`, pinned at `pins`, is refused past this build's
/// limits when it registers in `sim` and when an open registers it.
fn import_is_refused(mut sim: Sim, pins: &[&str], last: &str, why: &str) {
    run(&mut sim, |rt| {
        let db = shop_at(&rt, pins);
        let reg = bundle(
            "deep-1.0",
            pins,
            &format!("import shop\nimport fn {last}\n"),
        );
        let got = register(&db, "owner", &reg).map_err(|e| format!("{e:?}"));
        assert_eq!(Err(past_limits(last, why)), got);
        db.close().expect("close");
        let got = open::open(
            &rt,
            "shop.adt",
            &Log::new(pins.iter().copied()),
            &OpenOptions {
                registrations: vec![reg],
                ..options(2)
            },
        )
        .map(drop)
        .map_err(|e| format!("{e:?}"));
        let refused = format!(
            "RegistrationRefused {{ bundle: \"deep-1.0\", reason: {} }}",
            past_limits(last, why)
        );
        assert_eq!(Err(refused), got);
    });
}

const SPENT_CHECKING: &str = "the text spends past this build's limits checking it";
const SPENT_NORMALISING: &str = "the text spends past this build's limits normalising it";

#[test]
fn a_query_and_a_migration_past_their_spend_are_refused_naming_the_pass() {
    // The type of a function of n parameters is checked at each: n squared over two nodes.
    let many = if adtb_testkit::profile::every_case() {
        2048
    } else {
        768
    };
    let params = |n| {
        (0..n)
            .map(|i| format!("x{i}: I64"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let _base = adtb_simkit::limits::base_spend();
    let query = |n| format!("import shop\nquery big ({}) -> I64 = x0\n", params(n));
    let wide = format!("define fn wide ({}) -> I64 = x0", params(many));
    let mut sim = shop_sim(390);
    run(&mut sim, |rt| {
        let pins = &[SHOP, GRANTS];
        let db = shop_at(&rt, pins);
        let past = register(&db, "web", &bundle("big-1.0", pins, &query(many)));
        let past = past.map_err(|e| format!("{e:?}"));
        let detail = format!("query `big`: {SPENT_CHECKING}");
        let refused = format!("Rejected {{ reason: Invalid {{ detail: {detail:?} }} }}");
        assert_eq!(Err(refused), past, "a query of many parameters");
        let at = register(&db, "web", &bundle("fits-1.0", pins, &query(2)));
        assert_eq!(
            Ok(()),
            at.map_err(|e| format!("{e:?}")),
            "a query of 2 parameters"
        );
        db.close().expect("close");
        let migration = format!("module shop\n{wide}\n");
        let got = open::open(
            &rt,
            "shop.adt",
            &Log::new([SHOP, GRANTS, migration.as_str()]),
            &OpenOptions {
                registrations: Vec::new(),
                ..options(2)
            },
        )
        .map(drop)
        .map_err(|e| format!("{e:?}"));
        let refused = format!(
            "MigrationRefused {{ version: 3, reason: Rejected {{ reason: SchemaRefused {{ operator: {wide:?}, detail: {SPENT_CHECKING:?} }} }} }}"
        );
        assert_eq!(Err(refused), got, "a function of many parameters");
    });
}

/// Returns a module defining `d0` to `d{last}`, each two operators above the one before.
fn deepening_fns(last: usize) -> String {
    let mut fns = String::from("module shop\ndefine fn d0 (x: I64) -> I64 = x + 1\n");
    fns.push_str(&deepened(1, last));
    fns
}

/// Returns the definitions of `d{first}` to `d{last}`, each two operators above the one before.
fn deepened(first: usize, last: usize) -> String {
    (first..=last)
        .map(|n| {
            let p = n - 1;
            format!("define fn d{n} (x: I64) -> I64 = (d{p}(x) + 1) + 1\n")
        })
        .collect()
}

/// The last function of `CHAIN_FNS`.
const CHAIN: usize = 29;

static CHAIN_FNS: LazyLock<String> = LazyLock::new(|| deepening_fns(CHAIN));

static CHAIN_FILES: OnceLock<BTreeMap<String, Vec<u8>>> = OnceLock::new();

/// Returns a simulation seeded `seed` over the closed files of [`shop`] after `CHAIN_FNS`.
fn chain_sim(seed: u64) -> Sim {
    let files = CHAIN_FILES.get_or_init(|| {
        let mut sim = shop_sim(0);
        run(&mut sim, |rt| {
            shop_at(&rt, &[SHOP, GRANTS, CHAIN_FNS.as_str()])
                .close()
                .expect("close");
        });
        sim.files()
    });
    Sim::with_files(seed, Config::default(), files.clone())
}

/// Returns a module defining `d{CHAIN + 1}` to `d{last}` over `CHAIN_FNS`.
fn past_chain(last: usize) -> String {
    format!("module shop\n{}", deepened(CHAIN + 1, last))
}

#[test]
fn a_function_too_deep_to_run_is_refused_at_its_definition() {
    let mut sim = shop_sim(380);
    run(&mut sim, |rt| {
        let fns = deepening_fns(42);
        shop_at(&rt, &[SHOP, GRANTS, fns.as_str()])
            .close()
            .expect("the deepest that is defined");
    });
    let mut sim = shop_sim(381);
    run(&mut sim, |rt| {
        let fns = deepening_fns(43);
        match open::open(
            &rt,
            "shop.adt",
            &Log::new([SHOP, GRANTS, fns.as_str()].iter().copied()),
            &OpenOptions {
                registrations: Vec::new(),
                ..options(2)
            },
        ) {
            Err(OpenError::MigrationRefused { version: 3, reason }) => {
                assert_eq!(
                    migration_past_limits("define fn d43 (x: I64) -> I64 = (d42(x) + 1) + 1"),
                    format!("{reason:?}")
                );
            }
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("d43 is defined"),
        }
    });
}

#[test]
fn an_imported_function_past_the_run_bound_is_refused() {
    let mut sim = chain_sim(382);
    run(&mut sim, |rt| {
        let fns = past_chain(31);
        let pins = &[SHOP, GRANTS, CHAIN_FNS.as_str(), fns.as_str()];
        let db = shop_at(&rt, pins);
        let body = "import shop\nimport fn d31\n";
        register(&db, "owner", &bundle("deep-1.0", pins, body)).expect("the deepest that runs");
    });
    for (seed, last) in [(383, 32), (384, 42)] {
        let fns = past_chain(last);
        let pins = [SHOP, GRANTS, CHAIN_FNS.as_str(), fns.as_str()];
        import_is_refused(chain_sim(seed), &pins, &format!("d{last}"), PAST_LIMITS);
    }
}

#[test]
fn an_imported_function_that_doubles_is_refused() {
    let mut fns = String::from("module shop\ndefine fn d0 (x: I64) -> Set I64 = [x]\n");
    for n in 1..=40 {
        let p = n - 1;
        fns.push_str(&format!(
            "define fn d{n} (x: I64) -> Set I64 = d{p}(x) union d{p}(x)\n"
        ));
    }
    import_is_refused(
        shop_sim(385),
        &[SHOP, GRANTS, &fns],
        "d40",
        SPENT_NORMALISING,
    );
}

/// Returns the migration that adds `body`, calling `d{k}`, over the function chain from
/// `CHAIN_FNS` to `d{k}`.
fn planned_body(k: usize, body: &str) -> String {
    let fns = past_chain(k);
    let body = body.replace("DEEP", &format!("d{k}"));
    format!("{fns}{body}\n")
}

/// Each kind of body the engine plans, calling `DEEP`, with the deepest `d{k}` it may call.
const PLANNED_BODIES: [(&str, usize); 5] = [
    (
        "add constraint deep = from c in customers where DEEP(1) == 0 select c.id",
        30,
    ),
    (
        "add type T = { id: Key ts, n: I64 }\nadd relation ts : T key id generate sequence\n  default n = DEEP(1)",
        31,
    ),
    (
        "add type T = { id: Key ts, n: I64 }\nadd relation ts : T key id generate sequence\nadd computed ts.c: I64 = DEEP(self.n)",
        31,
    ),
    (
        "add type T = { id: Key ts, n: I64 }\nadd relation ts : T key id generate sequence\n  index (DEEP(n))",
        31,
    ),
    (
        "define aggregate deep (x: I64) -> I64 = state { n: I64 } init { n: 0 } step (s, x) -> { n: DEEP(x) } merge (a, b) -> { n: a.n + b.n } finish s -> s.n",
        31,
    ),
];

#[test]
fn a_planned_body_past_the_run_bound_is_refused_at_its_definition() {
    for (body, deepest) in PLANNED_BODIES {
        for (k, passes) in [(deepest, true), (deepest + 1, false)] {
            let mut sim = chain_sim(386);
            run(&mut sim, |rt| {
                let migration = planned_body(k, body);
                match open::open(
                    &rt,
                    "shop.adt",
                    &Log::new(
                        [SHOP, GRANTS, CHAIN_FNS.as_str(), migration.as_str()]
                            .iter()
                            .copied(),
                    ),
                    &OpenOptions {
                        registrations: Vec::new(),
                        ..options(2)
                    },
                ) {
                    Ok(_) => assert!(passes, "{body} at d{k} is defined"),
                    Err(OpenError::MigrationRefused { reason, .. }) => {
                        let got = format!("{reason:?}");
                        assert!(!passes, "{body} at d{k}: {got}");
                        let body = body.replace("DEEP", &format!("d{k}"));
                        let want = migration_past_limits(calling(&body, &format!("d{k}")));
                        assert_eq!(want, got, "{body} at d{k}");
                    }
                    Err(other) => panic!("{other:?}"),
                }
            });
        }
    }
}

#[test]
fn a_registered_transaction_of_a_thousand_inserts_registers_and_runs() {
    let mut body = String::from("import shop\ntxn many () -> I64 =\n  transact\n");
    for i in 0..1000 {
        body.push_str(&format!(
            "    insert customers {{ name: \"n{i}\", email: \"e{i}\" }}\n"
        ));
    }
    body.push_str("    return 1\n");
    let mut sim = shop_sim(387);
    run(&mut sim, |rt| {
        let pins = &[SHOP, GRANTS];
        let db = shop_at(&rt, pins);
        register(&db, "owner", &bundle("many-1.0", pins, &body)).expect("it registers");
        let served = db.registered("many-1.0").expect("it is served");
        let called = served.call(1, &[], &CallOptions::default());
        assert!(
            matches!(called, Ok(adtb::Called::Committed(_))),
            "{:?}",
            called.map(drop)
        );
        assert_eq!(1000, query(&db, "from c in customers select c.id").len());
    });
}

#[test]
fn a_tall_function_chain_is_defined_up_to_its_limit() {
    let chain = |last: usize| {
        let mut fns = String::from("module shop\ndefine fn d0 (x: I64) -> I64 = x + 1\n");
        for n in 1..=last {
            let p = n - 1;
            fns.push_str(&format!(
                "define fn d{n} (x: I64) -> I64 = d{p}(x) + 1 + 1 + 1\n"
            ));
        }
        fns
    };
    let with_fns = |seed: u64, fns: String| {
        let mut sim = shop_sim(seed);
        run(&mut sim, |rt| {
            open::open(
                &rt,
                "shop.adt",
                &Log::new([SHOP, GRANTS, fns.as_str()].iter().copied()),
                &OpenOptions {
                    registrations: Vec::new(),
                    ..options(2)
                },
            )
            .map(drop)
        })
    };
    with_fns(388, chain(31)).expect("the tallest chain");
    let refused = format!(
        "Err(MigrationRefused {{ version: 3, reason: {} }})",
        migration_past_limits("define fn d32 (x: I64) -> I64 = d31(x) + 1 + 1 + 1")
    );
    assert_eq!(refused, format!("{:?}", with_fns(389, chain(32))));
}

//! A file an earlier build locked: a live bundle pinned before drops that took effect.

use adtb_lang::evolve::Source;
use adtb_lang::parse::{Options, parse_migration};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_store::storage::{self, Pager, Quarantine};
use adtb_testkit::process;

use super::super::bundle::record;
use super::super::settings::deployed_state;
use super::super::{OWNER_ID, micros};
use crate::catalog::{Catalog, Fact, Mark, Origin, version_hash};
use crate::test_world::{api, open};
use crate::{CallOptions, Database, Error, Log, Registration, RejectReason};

const FILE: &str = "app.adt";
const APP: &str = "module app
add module app
add type X = { id: I64, h: I64, k: I64 }
add relation xs : X key id
  unique (h)
add constraint low = from x in xs where x.k > 100 select x.id
";
const DROPS: &str = "module app
drop constraint low
drop unique (h) in xs
rekey relation xs key (id, k)
";

fn bundle() -> Registration {
    let file = parse_migration(APP, Options::default()).ok().unwrap();
    let source = Source::default().migrate(&file, APP).unwrap();
    let hash = version_hash(&source).unwrap();
    let hash: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    let head = format!("bundle api-1.0 pins 1 ({hash}) edition \"2026-10\"");
    Registration::bundle(format!("{head}\nquery q () -> I64 = 1\n")).unwrap()
}

fn log() -> Log {
    Log::new([APP, DROPS])
}

fn run(db: &Database<SimRuntime>, text: &str) -> Result<(), Error> {
    let done = db.query_text(text, &[], &CallOptions::default());
    done.map(drop)
}

/// Returns the constraint the refusal of `text` names.
fn breaks(db: &Database<SimRuntime>, text: &str) -> String {
    match run(db, text) {
        Err(Error::Rejected {
            reason: RejectReason::Violated { constraint, .. },
        }) => constraint,
        got => panic!("{text}: {got:?}"),
    }
}

fn pending(db: &Database<SimRuntime>) -> Vec<String> {
    api::query(db, "from d in sys::pending_drops select d.object")
}

/// Write to the device of `rt` the file as a build left it that let the drops of [`DROPS`] take
/// effect while `api-1.0`, pinned before them, was live: with the row of `id` 1, `h` 1 and `k` 1, and
/// `more`. Mark the database quarantined when `marked`.
fn locked(rt: &SimRuntime, more: Option<[i64; 3]>, marked: bool) {
    open::opened(rt, FILE, &Log::new([APP]), &open::options(2))
        .close()
        .unwrap();
    let db = open::opened(rt, FILE, &log(), &open::options(2));
    for [id, h, k] in [[1, 1, 1]].into_iter().chain(more) {
        run(&db, &format!("insert xs {{ id: {id}, h: {h}, k: {k} }}")).unwrap();
    }
    db.close().unwrap();
    let options = storage::Options::new(FILE);
    let (pager, opening) = Pager::open(rt.clone(), &options).unwrap();
    let (catalog, txns, mut reading) = Catalog::open(rt.clone(), &pager).unwrap();
    let (mut stored, _) = deployed_state(&catalog, &mut reading, &pager, &txns).unwrap();
    let api = bundle();
    let now = micros(pager.wall());
    record(
        &catalog,
        &pager,
        &txns,
        &mut stored,
        &[api.header().unwrap()],
        now,
    )
    .unwrap();
    let mark = Mark {
        role: OWNER_ID,
        origin: Origin::Command,
        text: api.text().to_owned(),
    };
    let fact = Fact::Registered(stored.bundles["api-1.0"].id, mark);
    catalog.deploy_with(&pager, &txns, &[], &[fact]).unwrap();
    if marked {
        pager.plant_mark(Quarantine::Database, &opening).unwrap();
    }
    drop((catalog, txns));
    pager.close();
}

fn on_locked(more: Option<[i64; 3]>, marked: bool, body: impl FnOnce(&SimRuntime)) {
    let mut sim = Sim::new(3, Config::default());
    process::run(&mut sim, |rt| {
        locked(&rt, more, marked);
        body(&rt);
    });
}

/// Contract: a file so locked opens and holds again each object the live bundle relies on, its rows
/// checked by it from then on.
#[test]
fn a_locked_file_opens_and_holds_what_its_live_bundle_relies_on() {
    on_locked(None, false, |rt| {
        for _ in 0..2 {
            let db = open::opened(rt, FILE, &log(), &open::options(2));
            let held = ["app::low", "app::xs key id", "app::xs unique (h)"];
            let held = held.map(|o| format!("{o:?}"));
            let mut got = pending(&db);
            got.sort();
            assert_eq!(held.to_vec(), got);
            for (row, constraint) in [
                ("id: 2, h: 2, k: 101", "app::low"),
                ("id: 2, h: 1, k: 1", "app::xs.unique(h)"),
                ("id: 1, h: 2, k: 2", "app::xs.key id"),
            ] {
                assert_eq!(constraint, breaks(&db, &format!("insert xs {{ {row} }}")));
            }
            assert_eq!(Vec::<String>::new(), api::query(&db, "verify"));
            db.close().unwrap();
        }
        let db = open::opened(rt, FILE, &log(), &open::options(2));
        run(&db, "retire bundle api-1.0").unwrap();
        db.close().unwrap();
        assert_eq!(
            Vec::<String>::new(),
            pending(&open::opened(rt, FILE, &log(), &open::options(2)))
        );
    });
}

/// Contract: a file so locked whose rows break an object the live bundle relies on opens, says so and
/// names the bundle, which binds no more and can be retired; the file dumps, quarantined whole too.
#[test]
fn a_locked_file_whose_rows_break_what_its_bundle_relies_on_opens_and_names_the_bundle() {
    for (row, object) in [
        ([2, 2, 101], "app::low"),
        ([2, 1, 1], "app::xs unique (h)"),
        ([1, 2, 2], "app::xs key id"),
    ] {
        on_locked(Some(row), false, |rt| {
            let db = open::opened(rt, FILE, &log(), &open::options(2));
            assert_eq!(Vec::<String>::new(), pending(&db), "{object}");
            let found = "from f in sys::verify_findings.Structure select f.where";
            let found = api::query(&db, found);
            let named = format!("\"bundle api-1.0 is expired: {object} is not held again: ");
            assert!(found[0].starts_with(&named), "{found:?}");
            assert!(
                found[0].ends_with("`retire bundle api-1.0` ends it\""),
                "{found:?}"
            );
            assert_eq!(1, found.len());
            let expired = RejectReason::BundleExpired {
                bundle: "api-1.0".to_owned(),
                query: String::new(),
            };
            let owner = db.role_authority().session("owner").unwrap();
            let again = db.role_authority().register(&owner, &bundle());
            assert_eq!(Err(Error::Rejected { reason: expired }), again.map(drop));
            run(&db, "dump to \"d\"").unwrap();
            run(&db, "retire bundle api-1.0").unwrap();
            db.close().unwrap();
            open::opened(rt, FILE, &log(), &open::options(2))
                .close()
                .unwrap();
        });
    }
    on_locked(None, true, |rt| {
        let db = open::opened(rt, FILE, &log(), &open::options(2));
        run(&db, "dump to \"d\"").unwrap();
        db.close().unwrap();
    });
}

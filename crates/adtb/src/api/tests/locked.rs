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
use crate::{
    ArchiveTarget, CallOptions, Database, Error, Log, Registration, RejectReason, RestorePoint,
    restore_in,
};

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

fn bundle(first: &str) -> Registration {
    let file = parse_migration(first, Options::default()).ok().unwrap();
    let source = Source::default().migrate(&file, first).unwrap();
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

/// Make `api-1.0`, pinned at 1, live in the file on `rt`, as a build that let drops after its pin take
/// effect left it. Mark `mark` quarantined.
fn registered_late(
    rt: &SimRuntime,
    api: &Registration,
    mark: impl FnOnce(&Catalog) -> Option<Quarantine>,
) {
    let options = storage::Options::new(FILE);
    let (pager, opening) = Pager::open(rt.clone(), &options).unwrap();
    let (catalog, txns, mut reading) = Catalog::open(rt.clone(), &pager).unwrap();
    let (mut stored, _) = deployed_state(&catalog, &mut reading, &pager, &txns).unwrap();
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
    let row = Fact::Registered(
        stored.bundles["api-1.0"].id,
        Mark {
            role: OWNER_ID,
            origin: Origin::Command,
            text: api.text().to_owned(),
        },
    );
    catalog.deploy_with(&pager, &txns, &[], &[row]).unwrap();
    if let Some(mark) = mark(&catalog) {
        pager.plant_mark(mark, &opening).unwrap();
    }
    drop((catalog, txns));
    pager.close();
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
    registered_late(rt, &bundle(APP), |_| marked.then_some(Quarantine::Database));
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

/// Contract: an object held again is judged by itself: a constraint over the catalog that the file
/// breaks already, as no open judges the rows it writes there, expires no bundle. A restore judges
/// each, and names it rather than a damaged part.
#[test]
fn a_locked_file_that_breaks_another_constraint_holds_again_what_its_bundle_relies_on() {
    const OTHER: &str = "module app
add constraint unnamed = from b in catalog::bundles where b.name == \"api-1.0\" select b.name
";
    let log = Log::new([APP, DROPS, OTHER]);
    let mut sim = Sim::new(4, Config::default());
    process::run(&mut sim, |rt| {
        for log in [&Log::new([APP]), &log] {
            open::opened(&rt, FILE, log, &open::options(2))
                .close()
                .unwrap();
        }
        registered_late(&rt, &bundle(APP), |_| None);
        let db = open::opened(&rt, FILE, &log, &open::options(2));
        let mut got = pending(&db);
        got.sort();
        let held = ["app::low", "app::xs key id", "app::xs unique (h)"];
        assert_eq!(held.map(|o| format!("{o:?}")).to_vec(), got);
        assert_eq!("app::low", breaks(&db, "insert xs { id: 2, h: 2, k: 101 }"));
        run(&db, "dump to \"d\"").unwrap();
        db.close().unwrap();
        let archive = ArchiveTarget::path("d").unwrap();
        let options = open::options(2);
        let restored = restore_in(rt, &archive, "copy.adt", RestorePoint::Latest, &options);
        let broken = match restored.map(drop) {
            Err(Error::Rejected {
                reason: RejectReason::Violated { constraint, .. },
            }) => constraint,
            got => panic!("the restore ends in {got:?}"),
        };
        assert_eq!("app::unnamed", broken);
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
            let again = db.role_authority().register(&owner, &bundle(APP));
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

/// Contract: a file so locked opens where the relation of what the live bundle relies on is quarantined:
/// the bundle expires, named with why, and the file dumps the rest and retires it.
#[test]
fn a_locked_file_with_a_quarantined_relation_opens_and_names_the_bundle() {
    let mut sim = Sim::new(3, Config::default());
    process::run(&mut sim, |rt| {
        locked(&rt, None, false);
        registered_late(&rt, &bundle(APP), |catalog| {
            let schema = catalog.compiled().committed().clone();
            let xs = schema.ids().relation_ids().map(|(r, _)| r);
            let xs = xs
                .into_iter()
                .find(|r| schema.relation(*r).name == "xs")
                .unwrap();
            Some(Quarantine::Heap(catalog.heap(xs, 0).id().get()))
        });
        for _ in 0..2 {
            let db = open::opened(&rt, FILE, &log(), &open::options(2));
            assert_eq!(Vec::<String>::new(), pending(&db));
            let found = "from f in sys::verify_findings.Structure select f.where";
            let found = api::query(&db, found);
            let named = found
                .iter()
                .filter(|f| f.contains("bundle api-1.0 is expired: app::"));
            assert_eq!(1, named.count(), "{found:?}");
            db.close().unwrap();
        }
        let db = open::opened(&rt, FILE, &log(), &open::options(2));
        run(&db, "retire bundle api-1.0").unwrap();
        db.close().unwrap();
    });
}

/// Contract: a file whose live bundle holds a unique that a split since gave another id opens, holds it
/// over an open, and lets it go once the bundle is retired.
#[test]
fn a_file_locked_by_a_split_of_a_held_unique_opens_and_holds_it() {
    const SUM: &str = "module app
add module app
add type S { id: I64 } = A { m: I64 } | B
add relation ss : S key id
  unique (m) in A
";
    const SPLIT: &str = "module app
split constructor S.A into A1 { m: I64 }
  by match
    | A { m } -> A1 { m: m }
";
    let mut sim = Sim::new(4, Config::default());
    process::run(&mut sim, |rt| {
        let log = || Log::new([SUM, "module app\ndrop unique (m) in ss.A\n", SPLIT]);
        let db = open::opened(&rt, FILE, &Log::new([SUM]), &open::options(2));
        db.close().unwrap();
        let db = open::opened(&rt, FILE, &log(), &open::options(2));
        run(&db, "insert ss.A1 { id: 1, m: 1 }").unwrap();
        db.close().unwrap();
        registered_late(&rt, &bundle(SUM), |_| None);
        for _ in 0..3 {
            let db = open::opened(&rt, FILE, &log(), &open::options(2));
            assert_eq!(["\"app::ss unique (m) in A\""], *pending(&db));
            assert_eq!(
                "app::ss.unique(m) in A1",
                breaks(&db, "insert ss.A1 { id: 2, m: 1 }")
            );
            assert_eq!(Vec::<String>::new(), api::query(&db, "verify"));
            db.close().unwrap();
        }
        let db = open::opened(&rt, FILE, &log(), &open::options(2));
        run(&db, "retire bundle api-1.0").unwrap();
        db.close().unwrap();
        let db = open::opened(&rt, FILE, &log(), &open::options(2));
        run(&db, "insert ss.A1 { id: 2, m: 1 }").unwrap();
    });
}

/// Contract: a file that an earlier build locked by a second drop of a unique, whose first a live
/// bundle holds and a `revert` took back, opens and holds the unique, its index built anew. The first
/// drop is named once, and nothing is left of it once the bundle is retired.
#[test]
fn a_file_whose_held_unique_lost_its_index_to_a_second_drop_opens_and_holds_it() {
    const FIRST: &str = "module app
add module app
add type X = { id: I64, h: I64 }
add relation xs : X key id
  unique (h)
";
    const DROP: &str = "module app\ndrop unique (h) in xs\n";
    let mut sim = Sim::new(5, Config::default());
    process::run(&mut sim, |rt| {
        let log = || Log::new([FIRST, DROP, "module app\nrevert 0002\n", DROP]);
        let db = open::opened(&rt, FILE, &Log::new([FIRST]), &open::options(2));
        let owner = db.role_authority().session("owner").unwrap();
        db.role_authority()
            .register(&owner, &bundle(FIRST))
            .unwrap();
        run(&db, "insert xs { id: 1, h: 1 }").unwrap();
        db.close().unwrap();
        open::opened(&rt, FILE, &log(), &open::options(2))
            .close()
            .unwrap();
        let options = storage::Options::new(FILE);
        let (pager, _) = Pager::open(rt.clone(), &options).unwrap();
        let (catalog, txns, _) = Catalog::open(rt.clone(), &pager).unwrap();
        catalog.unroot(&pager, &txns).unwrap();
        drop((catalog, txns));
        pager.close();
        for _ in 0..2 {
            let db = open::opened(&rt, FILE, &log(), &open::options(2));
            assert_eq!(["\"app::xs unique (h)\""], *pending(&db));
            assert_eq!(
                "app::xs.unique(h)",
                breaks(&db, "insert xs { id: 2, h: 1 }")
            );
            assert_eq!(Vec::<String>::new(), api::query(&db, "verify"));
            db.close().unwrap();
        }
        let db = open::opened(&rt, FILE, &log(), &open::options(2));
        run(&db, "retire bundle api-1.0").unwrap();
        db.close().unwrap();
        let db = open::opened(&rt, FILE, &log(), &open::options(2));
        assert_eq!(Vec::<String>::new(), pending(&db));
        run(&db, "insert xs { id: 2, h: 1 }").unwrap();
    });
}

//! Offline compaction of a closed database into a new file: what the new file holds, the
//! refusals of a taken target, and a crash at any point of the copy.

mod online;

use crate::test_world::open;
use crate::{
    CallOptions, CompactError, Database, Error, Log, OpenOptions, RejectReason, compact_in,
};
use adtb_sim::{Config, Match, Sim, SimRuntime};
use adtb_testkit::process;
use adtb_testkit::search::{self, Files};

const FILE: &str = "app.adt";
const COPY: &str = "copy.adt";
const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Shape { name: Text } = Circle { r: I64 } | Square { side: I64 }
add relation shapes : Shape key name
";
const LATER: &str = "module app\nadd constructor Shape.Dot { at: I64 }\nenable shapes.Dot\n";
const ROWS: &str = r#"transact
  insert users { name: "ann" }
  insert users { name: "bo" }
  insert users { name: "cy" }
  insert shapes.Circle { name: "c", r: 2 }
  insert shapes.Square { name: "s", side: 3 }"#;
/// The writes that leave dead versions: a user deleted, a circle rewritten twice, a dot inserted
/// and deleted.
const CHURN: [&str; 5] = [
    r#"delete u in users where u.name == "cy""#,
    r#"update c in shapes.Circle where c.name == "c" set Circle { c with r: 4 }"#,
    r#"update c in shapes.Circle where c.name == "c" set Circle { c with r: 5 }"#,
    r#"insert shapes.Dot { name: "d", at: 1 }"#,
    r#"delete d in shapes.Dot where d.name == "d""#,
];

/// The rows the source holds after [`ROWS`] and [`CHURN`], as the textual syntax prints them.
const USERS: [&str; 2] = [
    r#"User { id: users.key(1), name: "ann" }"#,
    r#"User { id: users.key(2), name: "bo" }"#,
];
const SHAPES: [&str; 2] = [
    r#"Circle { name: "c", r: 5 }"#,
    r#"Square { name: "s", side: 3 }"#,
];

fn log() -> Log {
    Log::new([APP, LATER])
}

fn no_create() -> OpenOptions {
    OpenOptions {
        create: None,
        ..open::options(2)
    }
}

/// Returns the rows `text` answers on `db`, printed and sorted.
fn rows(db: &Database<SimRuntime>, text: &str) -> Vec<String> {
    let mut results = db
        .query_text(text, &[], &CallOptions::default())
        .unwrap_or_else(|e| panic!("`{text}`: {e:?}"));
    let rows = results.items.pop().expect("a query has a result");
    let form = rows.form().clone();
    let mut out: Vec<String> = rows
        .map(|r| adtb_lang::textual::print(&r.unwrap(), &form).unwrap())
        .collect();
    out.sort();
    out
}

/// Returns a device holding `FILE` after [`ROWS`] and [`CHURN`], closed.
fn churned() -> Files {
    let mut sim = Sim::new(1, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &log(), &open::options(2));
        for text in [ROWS].iter().chain(&CHURN) {
            db.query_text(text, &[], &CallOptions::default())
                .unwrap_or_else(|e| panic!("`{text}`: {e:?}"));
        }
        db.close().unwrap();
    });
    sim.files()
}

fn compact(rt: &SimRuntime) -> Result<(), CompactError> {
    compact_in(rt.clone(), FILE, COPY, &no_create())
}

/// Assert `file` holds the rows of [`USERS`] and [`SHAPES`].
fn assert_rows(db: &Database<SimRuntime>, label: &str) {
    assert_eq!(USERS.to_vec(), rows(db, "app::users"), "{label}: users");
    assert_eq!(SHAPES.to_vec(), rows(db, "app::shapes"), "{label}: shapes");
}

/// Assert `files` holds the source whole and, at `COPY`, nothing or its compaction: the same
/// rows and the same rows of each catalog relation of `catalog`.
fn assert_compacted_or_absent(files: &Files, seed: u64, catalog: &[&str], label: &str) {
    let copied = files.contains_key(COPY);
    if copied {
        let has_log = files.keys().any(|p| p.starts_with(&format!("{COPY}-log/")));
        assert!(has_log, "{label}: a file without its log");
    }
    let mut sim = Sim::with_files(seed, Config::default(), files.clone());
    process::run(&mut sim, |rt| {
        let src = open::opened(&rt, FILE, &Log::default(), &no_create());
        assert_rows(&src, &format!("{label}: the source"));
        if copied {
            let copy = open::opened(&rt, COPY, &Log::default(), &no_create());
            assert_rows(&copy, &format!("{label}: the copy"));
            for r in catalog {
                let text = format!("catalog::{r}");
                assert_eq!(rows(&src, &text), rows(&copy, &text), "{label}: `{text}`");
            }
            copy.close().unwrap();
        }
        src.close().unwrap();
    });
}

#[test]
fn a_compacted_file_holds_the_rows_and_generators_of_its_source() {
    let mut sim = Sim::with_files(2, Config::default(), churned());
    process::run(&mut sim, |rt| compact(&rt).unwrap());
    let files = sim.files();
    assert_compacted_or_absent(&files, 3, &EVERY, "compacted");
    assert!(files.contains_key(COPY), "nothing was compacted");
    let mut sim = Sim::with_files(4, Config::default(), files);
    let next = process::run(&mut sim, |rt| {
        [FILE, COPY].map(|file| {
            let db = open::opened(&rt, file, &Log::default(), &no_create());
            let text = r#"insert users { name: "dee" }"#;
            db.query_text(text, &[], &CallOptions::default()).unwrap();
            let got = rows(&db, r#"from u in users where u.name == "dee" select u.id"#);
            db.close().unwrap();
            got
        })
    });
    let [source, copy] = next;
    assert_eq!(
        source, copy,
        "the generator resumes where the source's does"
    );
    let issued = ["users.key(1)", "users.key(2)", "users.key(3)"];
    assert!(
        copy.iter().all(|k| !issued.contains(&k.as_str())),
        "a key issued before is issued again: {copy:?}"
    );
}

#[test]
fn a_taken_target_is_refused_before_anything_is_read_or_written() {
    for taken in [COPY.to_owned(), format!("{COPY}-log/0")] {
        let mut files = churned();
        files.insert(taken.clone(), b"mine".to_vec());
        let mut sim = Sim::with_files(5, Config::default(), files.clone());
        let got = process::run(&mut sim, |rt| {
            compact(&rt).map_err(|e| match e {
                CompactError::Run(e) => e,
                CompactError::Open(e) => panic!("{taken}: the source opened as {e:?}"),
            })
        });
        let name = taken.trim_end_matches("/0");
        let reason = format!("the compaction target `{name}` exists");
        let invalid = Error::Rejected {
            reason: RejectReason::Invalid {
                detail: reason.clone(),
            },
        };
        adtb_testkit::refused_as(got, &invalid, &reason);
        assert_eq!(files, sim.files(), "{taken}");
    }
}

#[test]
fn a_compaction_crashed_anywhere_leaves_the_source_and_nothing_or_the_whole_copy() {
    search::each_crash(
        &churned(),
        6,
        4,
        2,
        Box::new(|rt| {
            rt.arm(Match::any());
            compact(rt).unwrap();
            rt.disarm();
        }),
        &|image| image.contains_key(COPY),
        &mut |at, image| {
            let catalog = ["constructors", "migrations"];
            assert_compacted_or_absent(&image, at as u64, &catalog, &format!("event {at}"));
        },
    );
}

/// Every catalog relation the engine keeps in the file.
const EVERY: [&str; 28] = [
    "types",
    "constructors",
    "ctor_states",
    "value_states",
    "fields",
    "relations",
    "named_sets",
    "set_members",
    "indexes",
    "index_ctors",
    "constraints",
    "functions",
    "defaults",
    "computed",
    "plans",
    "settings",
    "roles",
    "bundles",
    "registered",
    "feeds",
    "feed_members",
    "grants",
    "credentials",
    "peer_mappings",
    "audit",
    "migrations",
    "migration_ops",
    "migration_clauses",
];

#[test]
fn a_compacted_file_holds_every_catalog_row_findings_and_counters_of_its_source() {
    let mut sim = Sim::with_files(7, Config::default(), crate::api::tests::dump::undumped());
    process::run(&mut sim, |rt| {
        let read = |file: &str| {
            let db = open::opened(&rt, file, &Log::default(), &no_create());
            let got: Vec<Vec<String>> = EVERY
                .iter()
                .map(|r| rows(&db, &format!("catalog::{r}")))
                .collect();
            db.close().unwrap();
            got
        };
        let job = |file: &str| {
            let db = open::opened(&rt, file, &Log::default(), &no_create());
            let key = rows(&db, r#"compact into "stopped.adt""#);
            db.close().unwrap();
            key
        };
        assert_eq!(vec!["{ job: jobs.key(1) }"], job(FILE));
        assert_eq!(vec!["{ job: jobs.key(2) }"], job(FILE));
        let findings = |file: &str| {
            let db = open::opened(&rt, file, &Log::default(), &no_create());
            let got = rows(&db, "sys::verify_findings");
            db.close().unwrap();
            got
        };
        let found = findings(FILE);
        assert_eq!(
            1,
            found.len(),
            "the last stopped compaction left a finding: {found:?}"
        );
        let held = read(FILE);
        compact(&rt).unwrap();
        let copied = read(COPY);
        for (i, r) in EVERY.iter().enumerate() {
            assert_eq!(held[i], copied[i], "catalog::{r}");
        }
        assert_eq!(found, findings(COPY), "sys::verify_findings");
        assert_eq!(vec!["{ job: jobs.key(3) }"], job(COPY));
        for r in [
            "plans",
            "migrations",
            "bundles",
            "feeds",
            "roles",
            "settings",
        ] {
            let at = EVERY.iter().position(|e| *e == r).unwrap();
            assert!(
                !held[at].is_empty(),
                "the source holds no row of catalog::{r}"
            );
        }
    });
}

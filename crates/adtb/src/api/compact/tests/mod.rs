//! Offline compaction of a closed database into a new file: the catalog rows, findings and counters
//! the new file holds.

mod online;

use crate::test_world::open;
use crate::{CallOptions, CompactError, Database, Log, OpenOptions, compact_in};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::process;

const FILE: &str = "app.adt";
const COPY: &str = "copy.adt";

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

fn compact(rt: &SimRuntime) -> Result<(), CompactError> {
    compact_in(rt.clone(), FILE, COPY, &no_create())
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

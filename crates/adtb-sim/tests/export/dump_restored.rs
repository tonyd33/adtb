//! The round trip of a dump: a file restored from it answers every relation and query as its source.

use std::path::Path;

use adtb::{
    ArchiveTarget, CallOptions, Database, Error, Log, OpenOptions, RestorePoint, restore_in,
};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::open;
use adtb_testkit::corpus;
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, every_case};

const FILE: &str = "app.adt";
const DUMP: &str = "d";
const COPY: &str = "copy.adt";

fn no_create() -> OpenOptions {
    OpenOptions {
        create: None,
        ..open::options(2)
    }
}

fn run<R: adtb::runtime::Runtime>(db: &Database<R>, text: &str) -> Result<(), Error> {
    db.query_text(text, &[], &CallOptions::default()).map(drop)
}

/// Returns what `text` answers on `db`: its rows printed and sorted, or its error.
fn answer(db: &Database<SimRuntime>, text: &str) -> String {
    match rows(db, text) {
        Ok(Some(rows)) => rows.join("\n"),
        Ok(None) => "no result".to_owned(),
        Err(e) => format!("error {e:?}"),
    }
}

/// Returns the rows of the last result `text` answers on `db`, printed and sorted.
fn rows(db: &Database<SimRuntime>, text: &str) -> Result<Option<Vec<String>>, Error> {
    let mut results = db.query_text(text, &[], &CallOptions::default())?;
    Ok(results.items.pop().map(|rows| {
        let form = rows.form().clone();
        let mut out: Vec<String> = rows
            .map(|r| adtb_lang::textual::print(&r.unwrap(), &form).unwrap())
            .collect();
        out.sort();
        out
    }))
}

/// Returns the texts reading every stored relation of `db`, the catalog's included.
/// The catalog relations the log alone fills, which a restore of the log reproduces.
const LOGGED: [&str; 14] = [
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
];

/// The catalog relations of deployment state a dump carries.
const DEPLOYED: [&str; 10] = [
    "bundles",
    "registered",
    "feeds",
    "feed_members",
    "roles",
    "credentials",
    "grants",
    "peer_mappings",
    "settings",
    "audit",
];

/// Returns the texts reading every relation of a user module of `db`, of [`LOGGED`] and of
/// [`DEPLOYED`].
fn every_relation(db: &Database<SimRuntime>) -> Vec<String> {
    let s = db.schema();
    let user = s
        .relations
        .iter()
        .filter(|r| !r.volatile && !s.module(r.module).engine);
    let user = user.map(|r| format!("{}::{}", s.module(r.module).name, r.name));
    let catalog = LOGGED.iter().chain(&DEPLOYED);
    user.chain(catalog.map(|r| format!("catalog::{r}")))
        .collect()
}

fn dump<R: adtb::runtime::Runtime>(db: &Database<R>) -> Result<(), Error> {
    run(db, &format!("dump to \"{DUMP}\""))
}

fn restore(rt: &SimRuntime, to: RestorePoint, options: &OpenOptions) -> Result<(), Error> {
    let archive = ArchiveTarget::path(DUMP).unwrap();
    restore_in(rt.clone(), &archive, COPY, to, options).map(drop)
}

/// Assert the restored `COPY` answers every relation and `queries` as `FILE` does. Returns how
/// many of `queries` `FILE` answers with a row.
fn assert_same(rt: &SimRuntime, log: &[String], queries: &[String], label: &str) -> usize {
    let (src, copy) = (
        open::opened(rt, FILE, &Log::new(log), &open::options(2)),
        open::opened(rt, COPY, &Log::new(log), &open::options(2)),
    );
    for text in every_relation(&src).iter().chain(queries) {
        assert_eq!(answer(&src, text), answer(&copy, text), "{label}: `{text}`");
    }
    let held = queries
        .iter()
        .filter(|text| rows(&src, text).is_ok_and(|rows| rows.is_some_and(|r| !r.is_empty())))
        .count();
    src.close().unwrap();
    copy.close().unwrap();
    held
}

/// The conformance scripts the round trip restores by default; the profile `deep` restores all.
const SCRIPTS: usize = 3;

#[test]
fn a_restored_dump_answers_every_relation_and_query_as_its_source() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance");
    let scripts = corpus::scripts(&dir);
    let n = if every_case() { scripts.len() } else { SCRIPTS };
    let mut answered = 0;
    for (seed, script) in (0u64..).zip((0..n).map(|i| &scripts[i * scripts.len() / n])) {
        let case = script.case(seed, 8);
        let log = vec![case.migration.clone()];
        let queries: Vec<String> = case
            .queries
            .iter()
            .map(adtb_testkit::cases::Query::text)
            .collect();
        let mut sim = Sim::new(seed, Config::default());
        let held = process::run(&mut sim, |rt| {
            let db = open::opened(&rt, FILE, &Log::new(&log), &open::options(2));
            for w in &case.load {
                run(&db, w).unwrap_or_else(|e| panic!("{}: `{w}`: {e:?}", script.name));
            }
            dump(&db).unwrap_or_else(|e| panic!("{}: {e:?}", script.name));
            db.close().unwrap();
            restore(&rt, RestorePoint::Latest, &no_create())
                .unwrap_or_else(|e| panic!("{}: {e:?}", script.name));
            assert_same(&rt, &log, &queries, &script.name)
        });
        answered += held;
    }
    assert_reached("a query of a restored script answering a row", answered, 8);
}

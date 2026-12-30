//! The round trip of a dump: a file restored from it answers every relation and query as its source.

use std::path::Path;
use std::time::Duration;

use adtb::{
    ArchiveTarget, CallOptions, Database, Error, Log, OpenOptions, RejectReason, RestorePoint,
    compact_in, restore_in,
};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::open;
use adtb_store::storage::file_id_at;
use adtb_testkit::Rng;
use adtb_testkit::catalog::{DEPLOYED, LOGGED};
use adtb_testkit::common::sleep;
use adtb_testkit::corpus::Corpus;
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, every_case};

use super::dump_live::{bundle, register, version_hash};

const FILE: &str = "app.adt";
const DUMP: &str = "d";
const COPY: &str = "copy.adt";
const SMALL: &str = "small.adt";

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

/// The relations a drawn constraint reads of the catalog, each with its key. A commit adds to the
/// first.
const KEYED: [(&str, &str); 6] = [
    ("catalog::audit", "seq"),
    ("catalog::migrations", "version"),
    ("catalog::roles", "id"),
    ("catalog::relations", "id"),
    ("catalog::constraints", "id"),
    ("catalog::bundles", "id"),
];

/// How many rows past the last a migration or two may add to one of [`KEYED`].
const NEXT: u64 = 40;

/// A constraint between a relation of the catalog and a user relation of its own, `n` and its
/// number.
struct Beside {
    of: usize,
    /// Whether each key the catalog holds is to have a row, not each row a key.
    covers: bool,
    /// The migration past the relation's that adds it.
    at: u64,
}

impl Beside {
    /// Returns a constraint drawn over relation `of` of [`KEYED`].
    fn draw(rng: &mut Rng, of: usize) -> Beside {
        Beside {
            of,
            covers: of > 0 && rng.below(3) > 0,
            at: rng.below(2),
        }
    }

    fn text(&self, i: usize) -> String {
        let (from, key) = KEYED[self.of];
        let same = format!("s.k == value(r.{key}) and {from}.key(s.k) == r.{key}");
        match self.covers {
            true => {
                format!("from r in {from} where not exists s in n{i} where {same} select r.{key}")
            }
            false => format!("from s in n{i} where not exists r in {from} where {same} select s.k"),
        }
    }
}

/// Returns the migrations that add the relations and constraints of `drawn`, then one more.
fn migrations(drawn: &[Beside]) -> Vec<String> {
    let each = |line: &dyn Fn(usize, &Beside) -> String| -> String {
        (drawn.iter().enumerate())
            .map(|(i, b)| line(i, b))
            .collect()
    };
    let relations =
        each(&|i, _| format!("add type N{i} = {{ k: I64 }}\nadd relation n{i} : N{i} key k\n"));
    let added = |at| {
        each(&|i, b| match b.at == at {
            true => format!("add constraint beside{i} = {}\n", b.text(i)),
            false => String::new(),
        })
    };
    let last = "add type Last = { id: I64 }\nadd relation last : Last key id\n";
    vec![
        format!("module drawn\nadd module drawn\n{relations}"),
        format!("module drawn\nadd type Then = {{ id: I64 }}\n{}", added(0)),
        format!("module drawn\n{}{last}", added(1)),
    ]
}

/// Insert in `db`, for each constraint of `drawn`, the keys its relation of the catalog holds, and
/// where it covers them the [`NEXT`] ones.
fn fill(db: &Database<SimRuntime>, drawn: &[Beside]) {
    for (i, b) in drawn.iter().enumerate() {
        let (from, key) = KEYED[b.of];
        let held = rows(db, &format!("from r in {from} select value(r.{key})"));
        let held = held.expect("the catalog is read").expect("one result");
        let mut held: Vec<u64> = held.iter().map(|k| k.parse().expect("a number")).collect();
        let last = *held.iter().max().expect("the catalog holds a row");
        if b.covers {
            held.extend(last + 1..=last + NEXT);
        }
        let new: Vec<String> = held
            .iter()
            .map(|k| format!("drawn::N{i} {{ k: {k} }}"))
            .collect();
        run(db, &format!("insert drawn::n{i} from [{}]", new.join(", ")))
            .expect("the keys are new");
    }
}

/// Assert that `db` still refuses what breaks each constraint of `drawn` that covers the catalog.
fn assert_enforced(db: &Database<SimRuntime>, drawn: &[Beside], label: &str) {
    for (i, _) in drawn.iter().enumerate().filter(|(_, b)| b.covers) {
        let broken = match run(db, &format!("delete s in drawn::n{i} where true")) {
            Err(Error::Rejected {
                reason: RejectReason::Violated { constraint, .. },
            }) => constraint,
            got => panic!("{label}: the delete of n{i} ends in {got:?}"),
        };
        assert_eq!(format!("drawn::beside{i}"), broken, "{label}");
    }
}

/// The conformance scripts the round trip restores by default; the profile `deep` restores all.
const SCRIPTS: [&str; 3] = [
    // A constructor with no row beside one with a row.
    "conformance/example",
    // A record.
    "model/02-named-fields",
    // Rows of three constructors, references, uniques, a composite key, both constructors of an
    // Option and a sum within a sum.
    "queries/05-union-of-arms",
];

/// Contract: a restore and a compaction, online too, of a sound file give it back as clients
/// see it, one with constraints between the catalog and user relations too.
#[test]
fn a_restored_dump_answers_every_relation_and_query_as_its_source() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance");
    let corpus = Corpus::of(&dir);
    let scripts: Vec<_> = match every_case() {
        true => corpus.scripts(),
        false => SCRIPTS.map(|name| corpus.named(name)).into(),
    };
    let (mut answered, mut covering) = (0, 0);
    for (seed, script) in (0u64..).zip(&scripts) {
        let case = script.case(seed, 8);
        let mut rng = Rng::new(seed);
        let turn = (0..3).map(|i| (seed as usize * 3 + i) % KEYED.len());
        let drawn: Vec<Beside> = turn.map(|of| Beside::draw(&mut rng, of)).collect();
        covering += drawn.iter().filter(|b| b.covers).count();
        let mut log = vec![case.migration.clone()];
        log.extend(migrations(&drawn));
        let queries: Vec<String> = case
            .queries
            .iter()
            .map(adtb_testkit::cases::Query::text)
            .collect();
        let mut sim = Sim::new(seed, Config::default());
        let held = process::run(&mut sim, |rt| {
            let db = open::opened(&rt, FILE, &Log::new(&log[..2]), &open::options(2));
            for w in &case.load {
                run(&db, w).unwrap_or_else(|e| panic!("{}: `{w}`: {e:?}", script.name));
            }
            register(&db, &bundle("w-1.0", 2, &version_hash(&log[..2]), "")).unwrap();
            fill(&db, &drawn);
            db.close().unwrap();
            let db = open::opened(&rt, FILE, &Log::new(&log), &open::options(2));
            db.role_authority().create_role("later").unwrap();
            dump(&db).unwrap_or_else(|e| panic!("{}: {e:?}", script.name));
            db.close().unwrap();
            restore(&rt, RestorePoint::Latest, &no_create())
                .unwrap_or_else(|e| panic!("{}: {e:?}", script.name));
            let held = assert_same(&rt, &log, &queries, &script.name);
            let compacted = if seed % 2 == 0 {
                compact_in(rt.clone(), FILE, SMALL, &no_create())
                    .unwrap_or_else(|e| panic!("{}: {e:?}", script.name));
                SMALL
            } else {
                let old = file_id_at(&rt, FILE).unwrap();
                let db = open::opened(&rt, FILE, &Log::new(&log), &open::options(2));
                run(&db, "compact into \"online.adt\"").unwrap();
                while rows(&db, "from j in sys::jobs select j.id").unwrap() != Some(Vec::new()) {
                    sleep(&rt, Duration::from_millis(1));
                }
                assert_eq!("", answer(&db, "sys::verify_findings"), "{}", script.name);
                assert_ne!(old, file_id_at(&rt, FILE).unwrap(), "{}", script.name);
                db.close().unwrap();
                FILE
            };
            for file in [COPY, compacted] {
                let db = open::opened(&rt, file, &Log::new(&log), &open::options(2));
                assert_enforced(&db, &drawn, &format!("{}: {file}", script.name));
                db.close().unwrap();
            }
            held
        });
        answered += held;
    }
    assert_reached("a query of a restored script answering a row", answered, 8);
    assert_reached(
        "a constraint asking a row of what the catalog holds",
        covering,
        3,
    );
}

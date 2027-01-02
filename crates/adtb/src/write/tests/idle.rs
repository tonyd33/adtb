//! The incremental checks a statement skips because the change that would run them is empty.
//!
//! A database checking no constraint takes the statements the corpora hold, so that its rows break
//! the constraints of its schema. Each check then runs over them with every input holding
//! the rows of its constructors, which reports what is broken, and with its trigger empty.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use adtb_lang::check::{Compiled, check_adhoc, schema_migration};
use adtb_lang::kernel::Var;
use adtb_lang::norm;
use adtb_lang::parse::{Options, parse_adhoc, parse_schema};
use adtb_lang::types::DenialIdx;
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_store::storage::Pager;
use adtb_sys::worker::OwnThread;
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, every_case, spread};
use adtb_testkit::script::{Entry, Rows, blocks, walk};

use crate::catalog::{Catalog, Error as CatalogError};
use crate::exec::Priority;
use crate::test_world;
use crate::test_world::write_path::WritePath;
use crate::write::eval::Stmt;
use crate::write::{Database, Recorded, Stop};

/// A log of migrations and the texts the corpora run over the schema it ends in.
type Cases = BTreeMap<Vec<String>, BTreeSet<String>>;

/// Returns the migrations or module files of `body`, each starting at a `module` line.
fn modules(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in body.lines() {
        if line.starts_with("module ") || out.is_empty() {
            out.push(String::new());
        }
        let text = out.last_mut().expect("a module");
        text.push_str(line);
        text.push('\n');
    }
    out
}

/// Returns the migrations adding the modules `body` declares, or `None` when they do not check.
fn declared(body: &str) -> Option<Vec<String>> {
    let texts = modules(body);
    let parse = |t: &String| parse_schema(t, Options::default()).ok().ok();
    let files = texts.iter().map(parse).collect::<Option<Vec<_>>>()?;
    let add = |(i, text): (usize, &String)| {
        let mut others = files.clone();
        let file = others.remove(i);
        schema_migration(text, &file, &others).ok()
    };
    texts.iter().enumerate().map(add).collect()
}

/// What the directives of a script read so far leave: its log and the texts it runs.
#[derive(Default)]
struct Script {
    log: Vec<String>,
    texts: BTreeSet<String>,
}

impl Script {
    /// Read the script at `path`, whose fixtures `fixtures` holds, and what it uses.
    fn read(&mut self, fixtures: &Path, path: &Path) {
        let read =
            |p: &Path| fs::read_to_string(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        let blocks = blocks(&read(path), &|_| false, &|_| Rows::Optional)
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        for b in blocks {
            let words: Vec<&str> = b.head().split(' ').collect();
            match words[..] {
                ["use", name] => self.read(fixtures, &fixtures.join(format!("{name}.fixture"))),
                [_, "refused", ..] | [_, "use", _, "refused", ..] => {}
                ["schema", "use", name, ..] => {
                    let shared = read(&fixtures.join(format!("{name}.schema")));
                    self.log = declared(&(shared + b.body())).unwrap_or_default();
                }
                ["schema", ..] => self.log = declared(b.body()).unwrap_or_default(),
                ["migrate", "at", v] => {
                    let v: usize = v.parse().expect("a version");
                    self.log.truncate(v - 1);
                    self.log.extend(modules(b.body()));
                }
                ["migrate" | "log"] | ["migrate", "stored"] => self.log.extend(modules(b.body())),
                ["run" | "error", ..] => {
                    self.texts.insert(b.body().to_owned());
                }
                _ => {}
            }
        }
    }
}

/// Returns the texts of the conformance files and the engine scripts by the log they run over, of
/// each log declaring a constraint or a check that a text runs over.
fn cases() -> Cases {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let scripts = root.join("crates/adtb-sim/scripts");
    let fixtures = scripts.join("fixtures");
    let mut files: Vec<PathBuf> = Vec::new();
    let skip = |p: &Path| p.ends_with("scripts/probes") || p.ends_with("scripts/fixtures");
    for dir in [&root.join("conformance"), &scripts] {
        walk(dir, &skip, &mut |entry| match entry {
            Entry::Case(path) => files.push(path),
            Entry::Other(_) => {}
            Entry::Unread(path, e) => panic!("{}: {e}", path.display()),
        });
    }
    let mut out = Cases::new();
    for path in files {
        let mut script = Script::default();
        script.read(&fixtures, &path);
        let declares = |m: &String| m.contains("constraint ") || m.contains("check ");
        if !script.texts.is_empty() && script.log.iter().any(declares) {
            out.entry(script.log).or_default().extend(script.texts);
        }
    }
    out
}

/// Returns the write path over a new file whose catalog holds the migrations of `log` but those it
/// refuses, such as one granting to a role the file lacks.
fn migrated(rt: &SimRuntime, log: &[String]) -> WritePath<SimRuntime> {
    let pager = Pager::create(rt.clone(), &test_world::options(256)).expect("the file is created");
    let (mut catalog, txns) = Catalog::create(rt.clone(), &pager).expect("the catalog");
    for m in log {
        match catalog.migrate(&pager, &txns, m) {
            Ok(()) | Err(CatalogError::Refused(_) | CatalogError::RefusedBy { .. }) => {}
            Err(e) => panic!("{e:?}\n{m}"),
        }
    }
    catalog.counters(&pager).expect("the page of counters");
    pager.close();
    WritePath::reopen(rt, None).expect("the migrated file opens")
}

/// Run each item of `text` that checks as a transaction of its own, taking back one that fails.
fn run(db: &Database<SimRuntime>, compiled: &Compiled, text: &str) {
    let Ok(items) = parse_adhoc(text, Options::default()).ok() else {
        return;
    };
    let Ok(adhoc) = check_adhoc(compiled, &items, &BTreeMap::new()) else {
        return;
    };
    let normal = norm::adhoc(compiled, &adhoc).expect("a checked text has a normal form");
    let items = normal.items().to_vec();
    let terms = normal.into_parts().terms;
    for item in items {
        let tx = db.begin().expect("a transaction begins");
        match db.statement(&tx, &terms, item, &[], 0) {
            Ok(_) => drop(db.commit(tx, Recorded::Planted).expect("the item commits")),
            Err(_) => db.abort(tx).expect("the item is taken back"),
        }
    }
}

/// How many incremental checks ran with their trigger empty, and how many of them reported a row
/// with every input full.
#[derive(Default)]
struct Ran {
    idle: usize,
    reporting: usize,
}

/// Run each incremental check of `log`'s schema over the rows `texts` leave, counting it in
/// `constraints` or `checks`. Panic when one with its trigger empty reports a row or fails.
fn check_idle(
    rt: &SimRuntime,
    log: &[String],
    texts: &BTreeSet<String>,
    constraints: &mut Ran,
    checks: &mut Ran,
) {
    let path = migrated(rt, log);
    let compiled = path.compiled().clone();
    let mut db = path.into_db();
    let denials = std::mem::take(&mut db.denials);
    for text in texts {
        run(&db, &compiled, text);
    }
    let tx = db.begin_read().expect("a reader begins");
    let rows = db.rows(&tx).expect("the rows are read");
    let stop = Stop::parking(OwnThread::current());
    let grant = db.admit_grant(Priority::AdHoc, tx.began(), None, &stop);
    let stmt = Stmt::reader(&db, &tx, grant.expect("a grant"));
    for d in &denials {
        let ran = match d.of() {
            DenialIdx::Constraint(_) => &mut *constraints,
            DenialIdx::Check(_) => &mut *checks,
        };
        for (delta, program) in &d.deltas {
            let Some(trigger) = delta.trigger else {
                continue;
            };
            let report = |empty: &dyn Fn(Var) -> bool| {
                let bound = delta.inputs.iter().map(|i| {
                    let held = i.ctors.iter().filter(|_| !empty(i.var));
                    let held = held.filter_map(|c| rows.get(&(i.rel, *c))).flatten();
                    let shared = stmt.rows_in().share(held.cloned());
                    (i.var, shared.expect("the rows are held"))
                });
                let bound: Vec<_> = bound.collect();
                stmt.report(program, &bound)
            };
            if report(&|_| false).is_ok_and(|found| !found.is_empty()) {
                ran.reporting += 1;
            }
            for (others, empty) in [("full", false), ("empty", true)] {
                let at = || {
                    format!(
                        "{}, its other inputs {others}, over\n{}",
                        d.name,
                        log.join("\n")
                    )
                };
                let found = report(&|v| empty || v == trigger)
                    .unwrap_or_else(|e| panic!("{e:?} from {}", at()));
                assert!(found.is_empty(), "{found:?} from {}", at());
            }
            ran.idle += 1;
        }
    }
    drop(stmt);
    db.abort(tx).expect("the reader ends");
}

/// The logs a run outside the deep profile takes, evenly spread over those of the corpora.
const SAMPLE: u64 = 24;

/// A check whose trigger is empty reports nothing, whatever its other inputs and the relations
/// hold, so a statement that skips it refuses what one that runs it refuses.
#[test]
fn a_check_whose_trigger_is_empty_reports_nothing_over_the_corpus_schemas() {
    let (mut constraints, mut checks) = (Ran::default(), Ran::default());
    let cases = cases();
    let most = if every_case() { u64::MAX } else { SAMPLE };
    for (log, texts) in spread(&cases.iter().collect::<Vec<_>>(), most) {
        let mut sim = Sim::new(0, Config::default());
        process::run(&mut sim, |rt| {
            check_idle(&rt, log, texts, &mut constraints, &mut checks);
        });
    }
    assert_reached(
        "a constraint run with its trigger empty",
        constraints.idle,
        1,
    );
    assert_reached("a constraint the rows break", constraints.reporting, 1);
    assert_reached("a check run with its trigger empty", checks.idle, 1);
    assert_reached("a check the rows break", checks.reporting, 1);
}

//! `apply migrations` on a database serving calls: calls that arrive while it switches the engine
//! wait and run at the new version, an open transaction holds it off until it gives up naming the
//! transaction, a set it refuses for its numbers waits for nothing, a second one presented
//! meanwhile is refused, and one waiting while a compaction switches is refused naming it.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, count};
use adtb_testkit::scratch::Scratch;

use super::entered::MOVED_TO_SUCCESSOR;
use crate::runtime::{Clock, Io, Op, Runtime, Threads};
use crate::test_world::open;
use crate::{CallOptions, Database, Error, Log, OpenOptions, RejectReason, TxnOptions, Value};

const APP: &str = "module app\nadd module app\nadd type Entry = { id: I64 }\nadd relation entries : Entry key id\n";
const NOTES: &str = "module app\nadd type Note = { id: I64 }\nadd relation notes : Note key id\n";
const APPLY: &str = r#"apply migrations "0002-notes.adt""#;
const GAP: &str = r#"apply migrations "0002-notes.adt" "0004-tags.adt""#;
const READERS: usize = 1;
/// The reads each reader makes once the migration has applied.
const READS_AFTER: usize = 3;

/// Returns a directory holding the migration files `0002-notes.adt` and `0004-tags.adt` and the
/// options opening a database that reads files from it.
fn migrations(label: &str) -> (Scratch, OpenOptions) {
    let dir = Scratch::new("apply", label);
    std::fs::write(dir.join("0002-notes.adt"), NOTES).unwrap();
    let tags = "module app\nadd type Tag = { id: I64 }\nadd relation tags : Tag key id\n";
    std::fs::write(dir.join("0004-tags.adt"), tags).unwrap();
    let options = OpenOptions {
        file_root: Some(dir.path().to_owned()),
        ..open::options(2)
    };
    (dir, options)
}

fn nap(rt: &SimRuntime, d: Duration) {
    let mut io = rt.io();
    io.submit(Op::Timer { at: rt.now() + d });
    while io.poll().is_none() {
        rt.park();
    }
}

/// Returns the number of versions the log of `db` holds, as a call reads it.
fn versions(db: &Database<SimRuntime>) -> i64 {
    let text = "count(m for m in catalog::migrations)";
    let mut results = db
        .query_text(text, &[], &CallOptions::default())
        .unwrap_or_else(|e| panic!("`{text}`: {e:?}"));
    let mut rows = results.pop().expect("a query has a result");
    match rows.next().expect("a count has a row").unwrap() {
        Value::Int(n) => n,
        other => panic!("a count is an integer, not {other:?}"),
    }
}

fn apply(db: &Database<SimRuntime>) -> Result<usize, Error> {
    applied(db, APPLY)
}

fn applied(db: &Database<SimRuntime>, text: &str) -> Result<usize, Error> {
    let mut results = db.query_text(text, &[], &CallOptions::default())?;
    Ok(results.pop().expect("the command has a result").count())
}

/// Returns whether the schema `db` gives declares the type `Note` of module `app`.
fn has_notes(db: &Database<SimRuntime>) -> bool {
    let schema = db.schema();
    let app = schema.module_named("app").expect("module app");
    schema.module(app).types.contains_key("Note")
}

fn invalid(detail: &str) -> Error {
    Error::Rejected {
        reason: RejectReason::Invalid {
            detail: detail.to_owned(),
        },
    }
}

#[derive(Default)]
struct Seen {
    ended: bool,
    before: usize,
    after: usize,
}

#[test]
fn calls_arriving_while_migrations_apply_wait_and_run_at_the_new_version() {
    for seed in 0..count(3) {
        let (_dir, options) = migrations(&format!("calls-{seed}"));
        let seen = Arc::new(Mutex::new(Seen::default()));
        let moved_before = MOVED_TO_SUCCESSOR.load(Ordering::Relaxed);
        let mut sim = Sim::new(seed, Config::default());
        process::run(&mut sim, |rt| {
            let db = open::opened(&rt, open::FILE, &Log::new([APP]), &options);
            let mut threads = Vec::new();
            for r in 0..READERS {
                let (db, seen, rt2) = (db.clone(), seen.clone(), rt.clone());
                threads.push(rt.spawn(&format!("reader {r}"), move || {
                    let (mut least, mut past) = (1, 0);
                    while past < READS_AFTER {
                        let ended = seen.lock().unwrap().ended;
                        let got = versions(&db);
                        assert!(got >= least, "seed {seed}: version {got} after {least}");
                        least = got;
                        let mut s = seen.lock().unwrap();
                        match got {
                            1 => s.before += 1,
                            2 => s.after += 1,
                            other => panic!("seed {seed}: version {other}"),
                        }
                        drop(s);
                        if ended {
                            assert_eq!(2, got, "seed {seed}: a call after the apply");
                            past += 1;
                        }
                        nap(&rt2, Duration::from_millis(5));
                    }
                }));
            }
            nap(&rt, Duration::from_millis(5));
            assert_eq!(Ok(1), apply(&db), "seed {seed}: one version produced");
            seen.lock().unwrap().ended = true;
            for t in threads {
                rt.join(t);
            }
            db.query_text("insert notes { id: 1 }", &[], &CallOptions::default())
                .unwrap_or_else(|e| panic!("seed {seed}: the new relation: {e:?}"));
            db.close().unwrap();
        });
        let s = seen.lock().unwrap();
        assert_reached(&format!("seed {seed}: a read at version 1"), s.before, 1);
        assert_reached(&format!("seed {seed}: a read at version 2"), s.after, 1);
        assert_reached(
            &format!("seed {seed}: a call that waited for the switch and ran after it"),
            MOVED_TO_SUCCESSOR.load(Ordering::Relaxed) - moved_before,
            1,
        );
    }
}

#[test]
fn an_open_transaction_holds_off_an_apply_that_gives_up_naming_it_and_another_meanwhile_is_refused()
{
    let (_dir, options) = migrations("held");
    let mut sim = Sim::new(7, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, open::FILE, &Log::new([APP]), &options);
        let mut tx = db.begin_unlimited(&TxnOptions::default()).unwrap();
        tx.query_text("insert entries { id: 1 }", &[], &Default::default())
            .unwrap();
        let id = tx.id().0;
        assert_eq!(
            Err(invalid("the migration set has a gap: 4 follows 2")),
            applied(&db, GAP),
            "a set refused for its numbers, with a transaction open"
        );
        let got: Arc<Mutex<Option<Result<usize, Error>>>> = Arc::default();
        let waiting = {
            let (db, got) = (db.clone(), got.clone());
            rt.spawn("applier", move || *got.lock().unwrap() = Some(apply(&db)))
        };
        nap(&rt, Duration::from_millis(100));
        assert_eq!(
            Err(Error::Rejected {
                reason: RejectReason::MigrationInProgress
            }),
            apply(&db),
            "a second apply while the first waits"
        );
        rt.join(waiting);
        let refused = got.lock().unwrap().take().expect("the apply returned");
        assert_eq!(
            Err(Error::Rejected {
                reason: RejectReason::Invalid {
                    detail: format!(
                        "transactions {id} stayed open; `apply migrations` applied nothing"
                    )
                }
            }),
            refused
        );
        tx.commit(None).unwrap();
        assert_eq!(1, versions(&db), "a refused apply changes nothing");
        assert!(!has_notes(&db), "the schema before the apply");
        assert_eq!(Ok(1), apply(&db), "once the transaction ends");
        assert_eq!(2, versions(&db));
        assert!(
            has_notes(&db),
            "the schema after the apply, through the same handle"
        );
        db.close().unwrap();
    });
}

/// Wait until `sys::jobs` of `db` shows a job in phase `want`.
fn await_phase(rt: &SimRuntime, db: &Database<SimRuntime>, want: &str) {
    let text = format!("count(j for j in sys::jobs where j.phase == \"{want}\")");
    loop {
        let mut results = db.query_text(&text, &[], &CallOptions::default()).unwrap();
        let seen = results.pop().unwrap().next().unwrap().unwrap();
        if seen == Value::Int(1) {
            return;
        }
        nap(rt, Duration::from_millis(1));
    }
}

/// Wait until `sys::jobs` of `db` shows no job.
fn await_no_job(rt: &SimRuntime, db: &Database<SimRuntime>) {
    loop {
        let mut results =
            (db.query_text("count(j for j in sys::jobs)", &[], &CallOptions::default())).unwrap();
        if results.pop().unwrap().next().unwrap().unwrap() == Value::Int(0) {
            return;
        }
        nap(rt, Duration::from_millis(1));
    }
}

#[test]
fn an_apply_waiting_while_a_compaction_switches_is_refused_naming_the_compaction() {
    let mut outcomes = Vec::new();
    for seed in 0..count(5) {
        let (dir, options) = migrations(&format!("compaction-{seed}"));
        let options = OpenOptions {
            file_root: None,
            ..options
        };
        let text = format!(
            r#"apply migrations "{}""#,
            dir.join("0002-notes.adt").display()
        );
        let got: Arc<Mutex<Option<Result<usize, Error>>>> = Arc::default();
        let mut sim = Sim::new(seed, Config::default());
        process::run(&mut sim, |rt| {
            let db = open::opened(&rt, open::FILE, &Log::new([APP]), &options);
            applied(&db, r#"compact into "copy.adt""#).unwrap();
            let reader = TxnOptions {
                read_only: true,
                ..TxnOptions::default()
            };
            let mut tx = db.begin_unlimited(&reader).unwrap();
            tx.query_text("count(e for e in entries)", &[], &Default::default())
                .unwrap();
            await_phase(&rt, &db, "waiting for calls");
            nap(&rt, Duration::from_millis(seed));
            let waiting = {
                let (db, got, text) = (db.clone(), got.clone(), text.clone());
                rt.spawn("applier", move || {
                    *got.lock().unwrap() = Some(applied(&db, &text));
                })
            };
            nap(&rt, Duration::from_millis(101));
            tx.commit(None).unwrap();
            rt.join(waiting);
            await_no_job(&rt, &db);
            assert_eq!(
                Ok(1),
                applied(&db, &text),
                "seed {seed}: on the compacted file"
            );
            db.close().unwrap();
        });
        outcomes.push(got.lock().unwrap().take().expect("the apply returned"));
    }
    let compacted = invalid(
        "a compaction switched the database to its compacted file while `apply migrations` \
         waited; it applied nothing",
    );
    let job = invalid("a compaction or reindex job runs; `apply migrations` applied nothing");
    for (seed, got) in outcomes.iter().enumerate() {
        assert!(
            *got == Err(compacted.clone()) || *got == Err(job.clone()),
            "seed {seed}: {got:?}"
        );
    }
    let named = outcomes
        .iter()
        .filter(|o| **o == Err(compacted.clone()))
        .count();
    assert_reached("an apply refused naming the compaction", named, 1);
}

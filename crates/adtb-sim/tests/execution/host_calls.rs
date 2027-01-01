//! The calls the program's code makes on the database that runs it. A host function's body makes
//! each under each statement and job that runs one: it ends, or is refused at once naming the work
//! that holds what it needs. A metrics callback makes each beside what waits for the callback: it
//! ends as it does on another thread.

use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use adtb::batch::{self, Batch, BatchBuilder, Type};
use adtb::key::{Scalar, Value as Stored};
use adtb::runtime::{Clock, Instant, ThreadId, Threads};
use adtb::test_world::open;
use adtb::testing::Knobs;
use adtb::{
    AdHocTransaction, CallOptions, Database, Determinism, Error, HostError, HostFns, Log,
    MetricsCallback, OpenOptions, QueryMemory, RejectReason, RetryReason, TxnCallOptions,
    TxnOptions,
};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::api;
use adtb_testkit::common::sleep;
use adtb_testkit::process::{once, run as simulate};
use adtb_testkit::profile::{assert_reached, count};
use adtb_testkit::scratch::Scratch;

const NOTES: &str = r#"module shop
add module shop
add type Note = { id: Key notes, body: Text }
add relation notes : Note key id generate sequence
add type Mark = { id: Key marks }
add relation marks : Mark key id generate sequence
define fn slugify (t: Text) -> Text = host "slugify" version "1.0" deterministic
"#;
const KEYED: &str = "module shop\nadd index (slugify(body)) in notes\n";
const CHECKED: &str = "module shop
add constraint slugged = from n in notes where slugify(n.body) == \"never\" select n
";
const MORE: &str = "module shop
add type More = { id: Key mores }
add relation mores : More key id generate sequence
";
const LABELS: &str = "module shop
add type Label = { id: Key labels }
add relation labels : Label key id generate sequence
";
const UPDATE: &str = r#"update n in notes where value(key n) == 1 set Note { n with body: "new" }"#;
const SLUGS: &str = "from n in notes select slugify(n.body)";

/// How long a statement and the calls within it may take in all.
const SOON: Duration = Duration::from_secs(30);

/// How long a refusal may take: less than the shortest pause of a wait.
const AT_ONCE: Duration = Duration::from_millis(5);

type Ran = Result<(), Error>;

fn run(db: &Database<SimRuntime>, text: &str) -> Ran {
    db.query_text(text, &[], &CallOptions::default()).map(drop)
}

fn within(db: &Database<SimRuntime>, opts: &TxnOptions, texts: &[&str]) -> Ran {
    let mut t = db.begin(opts)?;
    for text in texts {
        t.query_text(text, &[], &TxnCallOptions::default())?;
    }
    t.commit(None).map(drop)
}

/// Run `command`, then wait for the job it starts to end.
fn job(rt: &SimRuntime, db: &Database<SimRuntime>, command: &str) -> Ran {
    run(db, command)?;
    while !api::query(db, "from j in sys::jobs select j.id").is_empty() {
        sleep(rt, Duration::from_millis(50));
    }
    Ok(())
}

/// A call a body makes, over the database and the directory of the migration files.
type Inner = (&'static str, fn(&Database<SimRuntime>, &str) -> Ran);

/// The calls one body makes, in an order that leaves each what it needs.
const CALLS: &[Inner] = &[
    ("read", |db, _| run(db, "count(n for n in notes)")),
    ("write", |db, _| run(db, "insert marks { }")),
    ("write its relation", |db, _| {
        run(db, r#"insert notes { body: "z" }"#)
    }),
    ("write its row", |db, _| {
        run(
            db,
            r#"update n in notes where value(key n) == 1 set Note { n with body: "z" }"#,
        )
    }),
    ("transaction", |db, _| {
        within(db, &TxnOptions::default(), &["insert marks { }"])
    }),
    ("deferrable", |db, _| {
        let opts = TxnOptions {
            read_only: true,
            deferrable: true,
            ..TxnOptions::default()
        };
        within(db, &opts, &["count(n for n in notes)"])
    }),
    ("vacuum", |db, _| run(db, "vacuum notes")),
    ("setting", |db, _| {
        run(db, "set setting RetentionWindow = { length: 2h }")
    }),
    ("verify", |db, _| run(db, "verify")),
    ("dump", |db, _| run(db, r#"dump to "inner-dump""#)),
    ("backup", |db, _| run(db, r#"backup to "inner-backup""#)),
    ("apply", |db, dir| {
        run(db, &format!("apply migrations \"{dir}/0003-more.adt\""))
    }),
    ("close", |db, _| db.clone().close()),
    ("reindex", |db, _| run(db, "reindex notes online")),
    COMPACT[0],
];

/// The call a job of an earlier one refuses, for a body that makes no other.
const COMPACT: &[Inner] = &[("compact", |db, _| run(db, r#"compact into "inner.adt""#))];

/// What a body holds up, by the name of the work that runs it.
struct Holds {
    by: &'static str,
    /// The calls refused, each with what the work holds.
    refused: &'static [(&'static str, &'static str)],
}

const OPEN: &str = "the database open";
const WRITING: &str = "a read-write transaction";
const VACUUM: &str = "the vacuum lock";
const ROW: &str = "a row or key this call writes";
const RELATION: &str = "writes to the relation";
const ALONE: &str = "the database alone";

const READS: &[(&str, &str)] = &[("apply", OPEN), ("close", OPEN)];
const WRITES: &[(&str, &str)] = &[
    ("deferrable", WRITING),
    ("verify", WRITING),
    ("apply", OPEN),
    ("close", OPEN),
];
const WROTE: &[(&str, &str)] = &[
    ("write its row", ROW),
    ("deferrable", WRITING),
    ("verify", WRITING),
    ("apply", OPEN),
    ("close", OPEN),
];
const HOLDS_VACUUM: &[(&str, &str)] = &[
    ("vacuum", VACUUM),
    ("setting", VACUUM),
    ("verify", VACUUM),
    ("apply", OPEN),
    ("close", OPEN),
];
const OFFLINE: &[(&str, &str)] = &[
    ("write its relation", RELATION),
    ("write its row", RELATION),
    ("vacuum", VACUUM),
    ("setting", VACUUM),
    ("verify", VACUUM),
    ("apply", OPEN),
    ("close", OPEN),
];
const APPLIES: &[(&str, &str)] = &[
    ("read", ALONE),
    ("write", ALONE),
    ("write its relation", ALONE),
    ("write its row", ALONE),
    ("transaction", ALONE),
    ("deferrable", ALONE),
    ("vacuum", ALONE),
    ("setting", ALONE),
    ("verify", ALONE),
    ("dump", ALONE),
    ("backup", ALONE),
    ("apply", OPEN),
    ("close", OPEN),
    ("reindex", ALONE),
    ("compact", ALONE),
];

struct Outer {
    name: &'static str,
    log: [&'static str; 2],
    run: fn(&SimRuntime, &Database<SimRuntime>, &str) -> Ran,
    /// What its bodies are refused, `None` when it runs none.
    holds: Option<Holds>,
    /// Whether its scan is split and a body that a thread other than its own runs makes the calls.
    split: bool,
}

const ONE_THREAD: Outer = Outer {
    name: "",
    log: [NOTES, KEYED],
    run: |_, _, _| Ok(()),
    holds: None,
    split: false,
};

const fn holds(
    by: &'static str,
    refused: &'static [(&'static str, &'static str)],
) -> Option<Holds> {
    Some(Holds { by, refused })
}

const OUTERS: &[Outer] = &[
    Outer {
        name: "insert",
        run: |_, db, _| run(db, r#"insert notes { body: "new" }"#),
        holds: holds("statement", WRITES),
        ..ONE_THREAD
    },
    Outer {
        name: "update checked",
        log: [NOTES, CHECKED],
        run: |_, db, _| run(db, UPDATE),
        holds: holds("statement", WROTE),
        ..ONE_THREAD
    },
    Outer {
        name: "explain analyze",
        log: [NOTES, CHECKED],
        run: |_, db, _| run(db, &format!("explain analyze {UPDATE}")),
        holds: holds("explain", WROTE),
        ..ONE_THREAD
    },
    Outer {
        name: "select",
        run: |_, db, _| run(db, SLUGS),
        holds: holds("statement", READS),
        ..ONE_THREAD
    },
    Outer {
        name: "transaction",
        log: [NOTES, LABELS],
        run: |_, db, _| within(db, &TxnOptions::default(), &[UPDATE, SLUGS]),
        holds: holds("statement", WROTE),
        ..ONE_THREAD
    },
    Outer {
        name: "served select",
        run: |rt, db, _| api::task(rt, &db.role_authority().session("owner")?, SLUGS),
        holds: holds("call", READS),
        ..ONE_THREAD
    },
    Outer {
        name: "verify",
        run: |_, db, _| run(db, "verify"),
        holds: holds("verify", HOLDS_VACUUM),
        ..ONE_THREAD
    },
    Outer {
        name: "verify checked",
        log: [NOTES, CHECKED],
        run: |_, db, _| run(db, "verify notes"),
        holds: holds("verify", READS),
        ..ONE_THREAD
    },
    Outer {
        name: "setting",
        run: |_, db, _| {
            let length = r#"if slugify("a") == "a" then 1h else 2h"#;
            run(
                db,
                &format!("set setting RetentionWindow = {{ length: {length} }}"),
            )
        },
        holds: holds("set setting", HOLDS_VACUUM),
        ..ONE_THREAD
    },
    Outer {
        name: "reindex online",
        run: |rt, db, _| job(rt, db, "reindex notes online"),
        holds: holds("reindex", HOLDS_VACUUM),
        ..ONE_THREAD
    },
    Outer {
        name: "reindex offline",
        run: |rt, db, _| job(rt, db, "reindex notes offline"),
        holds: holds("reindex", OFFLINE),
        ..ONE_THREAD
    },
    Outer {
        name: "compact",
        run: |rt, db, _| job(rt, db, r#"compact into "outer.adt""#),
        holds: holds("compact", READS),
        ..ONE_THREAD
    },
    Outer {
        name: "apply a constraint",
        run: |_, db, dir| run(db, &format!("apply migrations \"{dir}/0003-checked.adt\"")),
        holds: holds("apply migrations", APPLIES),
        ..ONE_THREAD
    },
    Outer {
        name: "apply an index",
        log: [NOTES, CHECKED],
        run: |_, db, dir| run(db, &format!("apply migrations \"{dir}/0003-keyed.adt\"")),
        holds: holds("apply migrations", APPLIES),
        ..ONE_THREAD
    },
    Outer {
        name: "vacuum",
        run: |_, db, _| run(db, "vacuum notes"),
        holds: None,
        ..ONE_THREAD
    },
    Outer {
        name: "dump",
        run: |_, db, _| run(db, r#"dump to "outer-dump""#),
        holds: None,
        ..ONE_THREAD
    },
    Outer {
        name: "split select",
        run: |_, db, _| run(db, SLUGS),
        holds: holds("statement", READS),
        split: true,
        ..ONE_THREAD
    },
    Outer {
        name: "split transaction",
        run: |_, db, _| within(db, &TxnOptions::default(), &[UPDATE, SLUGS]),
        holds: holds("statement", WROTE),
        split: true,
        log: [NOTES, LABELS],
    },
    Outer {
        name: "split insert",
        run: |_, db, _| {
            run(
                db,
                "insert notes from (from n in notes select { body: slugify(n.body) })",
            )
        },
        holds: holds("statement", WRITES),
        split: true,
        log: [NOTES, LABELS],
    },
    Outer {
        name: "split setting",
        run: |_, db, _| run(db, SECOND),
        holds: holds("set setting", HOLDS_VACUUM),
        split: true,
        ..ONE_THREAD
    },
];

fn refusal(by: &str, held: &str) -> Error {
    invalid(format!(
        "this call runs within the {by} under way, which holds {held} until it ends"
    ))
}

fn invalid(detail: impl Into<String>) -> Error {
    Error::Rejected {
        reason: RejectReason::Invalid {
            detail: detail.into(),
        },
    }
}

fn slugs(b: &Batch) -> Batch {
    let mut out = BatchBuilder::new(batch::Schema::new(vec![Type::Scalar(Scalar::Text)]));
    for i in 0..b.len() {
        let Stored::Text(t) = b.value(0, i) else {
            panic!("a text argument");
        };
        out.push_row(&[Stored::Text(t.to_lowercase())])
            .expect("a test row fits a batch");
    }
    out.finish()
}

/// The database a body calls, which has no handle until the open returns.
type Handle = Arc<Mutex<Option<Database<SimRuntime>>>>;

/// Returns the options whose `slugify` calls `f` with the open database, but where a call `f`
/// makes runs it again.
fn calling(
    f: impl Fn(&Database<SimRuntime>, &Batch) + Send + Sync + 'static,
) -> (Handle, OpenOptions) {
    let handle: Handle = Arc::default();
    let (own, busy) = (handle.clone(), Mutex::new(HashSet::new()));
    let options = options(move |b| {
        let db = own.lock().unwrap().clone();
        if let Some(db) = db
            && busy.lock().unwrap().insert(std::thread::current().id())
        {
            f(&db, b);
            busy.lock().unwrap().remove(&std::thread::current().id());
        }
        Ok(slugs(b))
    });
    (handle, options)
}

fn options(
    body: impl Fn(&Batch) -> Result<Batch, HostError> + Send + Sync + 'static,
) -> OpenOptions {
    let mut fns = HostFns::new();
    fns.register("slugify", "1.0", Determinism::Deterministic, body);
    OpenOptions {
        host_fns: fns,
        ..open::options(4)
    }
}

/// Make three notes in `db` and delete one of them.
fn note(db: &Database<SimRuntime>) {
    for text in [
        r#"insert notes from (from b in ["A", "B", "gone"] select { body: b })"#,
        r#"delete n in notes where n.body == "gone""#,
    ] {
        run(db, text).expect("the notes are written");
    }
}

/// Run `body` on a thread of its own. Panic with `at` when it takes longer than [`SOON`].
fn soon<T: Send + 'static>(
    rt: &SimRuntime,
    at: impl Fn() -> String,
    body: impl FnOnce() -> T + Send + 'static,
) -> T {
    let done = Arc::new(Mutex::new(None));
    let out = done.clone();
    let thread = rt.spawn("the statement", move || {
        let got = body();
        *out.lock().unwrap() = Some(got);
    });
    let until = rt.now() + SOON;
    loop {
        let ended = done.lock().unwrap().take();
        if let Some(got) = ended {
            rt.join(thread);
            return got;
        }
        assert!(rt.now() < until, "{} never ends", at());
        sleep(rt, Duration::from_millis(50));
    }
}

/// A call a body made, with what it returned and how long that took once it did.
type Made = (&'static str, Option<(Ran, Duration)>);

/// Run `outer` with its first body making `calls` in turn, and check what each returned.
fn check(outer: &'static Outer, calls: &'static [Inner]) {
    let dir = Scratch::new("host-calls", &format!("{}-{}", outer.name, calls[0].0));
    for (name, text) in [("checked", CHECKED), ("keyed", KEYED), ("more", MORE)] {
        std::fs::write(dir.join(format!("0003-{name}.adt")), text).expect("the file is written");
    }
    let (dir, kept) = (dir.path().display().to_string(), dir);
    let made: Arc<Mutex<Vec<Made>>> = Arc::default();
    let seen = made.clone();
    once(5, move |rt| {
        rt.take_in(&kept, &|_| true);
        let (armed, clock, files) = (AtomicBool::new(true), rt.clone(), dir.clone());
        let caller: Arc<OnceLock<ThreadId>> = Arc::default();
        let runs = caller.clone();
        let (own, options) = calling(move |db, _| {
            if outer.split {
                sleep(&clock, Duration::from_millis(1));
                if runs.get() == Some(&clock.current()) {
                    return;
                }
            }
            if !armed.swap(false, Ordering::SeqCst) {
                return;
            }
            for (name, call) in calls {
                made.lock().unwrap().push((name, None));
                let began = clock.now();
                let got = call(db, &files);
                let took = clock.now().saturating_since(began);
                made.lock().unwrap().last_mut().expect("just made").1 = Some((got, took));
            }
        });
        let options = if outer.split {
            split(options, 2)
        } else {
            options
        };
        let db = open::opened(&rt, open::FILE, &Log::new(outer.log), &options);
        note(&db);
        if outer.split {
            run(&db, &notes_of_many_pages()).expect("the notes are written");
        }
        *own.lock().unwrap() = Some(db.clone());
        let at = || format!("{} calling {:?}", outer.name, seen.lock().unwrap());
        let (on, dir) = (rt.clone(), dir.clone());
        let ran = soon(&rt, at, move || {
            caller.set(on.current()).expect("one caller");
            (outer.run)(&on, &db, &dir)
        });
        // A write of a body may conflict with its caller, which then runs again or says so.
        assert!(
            ran.as_ref().map_or_else(Error::is_serialization, |()| true),
            "{ran:?}: {}",
            at()
        );
        let own = own.lock().unwrap().take();
        own.expect("a handle").close().expect("the database closes");
        let made = seen.lock().unwrap();
        let Some(Holds { by, refused }) = &outer.holds else {
            assert!(made.is_empty(), "{} runs no body: {made:?}", outer.name);
            return;
        };
        assert_eq!(calls.len(), made.len(), "{} runs a body", outer.name);
        for (name, got) in made.iter() {
            let (got, took) = got.as_ref().expect("each call returned");
            let want = refused.iter().find(|(call, _)| call == name);
            let refused = match (want, *by, *name) {
                (Some((_, held)), ..) => Some(refusal(by, held)),
                (None, "compact", "reindex") => Some(invalid("a compaction of the database runs")),
                (None, "compact", "compact") => {
                    Some(invalid("a compaction of the database runs already"))
                }
                (None, _, "compact") if calls.len() > 1 => {
                    Some(invalid("a reindex of the database runs"))
                }
                (None, ..) => None,
            };
            let most = refused.as_ref().map_or(SOON, |_| AT_ONCE);
            assert!(*took < most, "{} calling {name}: {took:?}", outer.name);
            let want = refused.map_or(Ok(()), Err);
            assert_eq!(&want, got, "{} calling {name}", outer.name);
        }
    });
}

#[test]
fn a_body_of_a_read_and_of_a_write_starts_a_compaction() {
    for outer in ["select", "update checked"] {
        let outer = OUTERS.iter().find(|o| o.name == outer);
        check(outer.expect("a statement"), COMPACT);
    }
}

fn check_each(outers: &'static [Outer]) {
    assert_reached("a statement", outers.len(), 1);
    for outer in outers {
        check(outer, CALLS);
    }
}

#[test]
fn a_call_a_statement_s_body_makes_ends_or_is_refused_at_once() {
    check_each(&OUTERS[..6]);
}

#[test]
fn a_call_a_command_s_or_a_job_s_body_makes_ends_or_is_refused_at_once() {
    check_each(&OUTERS[6..12]);
}

#[test]
fn a_call_a_migration_s_body_makes_is_refused_and_a_vacuum_and_a_dump_run_none() {
    check_each(&OUTERS[12..16]);
}

#[test]
fn a_call_a_body_makes_on_another_thread_of_its_statement_is_refused_alike() {
    check_each(&OUTERS[16..]);
}

/// A body that writes to the relation of the index a job rebuilds changes the pages the job has
/// just read each time it reads them, until the job holds off its writes.
#[test]
fn a_reindex_ends_though_each_body_writes_to_its_relation() {
    once(6, |rt| {
        let made: Arc<Mutex<Vec<Ran>>> = Arc::default();
        let seen = made.clone();
        let (own, options) = calling(move |db, _| {
            let got = run(db, r#"insert notes { body: "z" }"#);
            made.lock().unwrap().push(got);
        });
        let db = open::opened(&rt, open::FILE, &Log::new([NOTES, KEYED]), &options);
        note(&db);
        *own.lock().unwrap() = Some(db.clone());
        let on = rt.clone();
        let calls = || format!("{} calls", seen.lock().unwrap().len());
        soon(&rt, calls, move || job(&on, &db, "reindex notes online")).expect("the job starts");
        let db = own.lock().unwrap().take().expect("a handle");
        let made = seen.lock().unwrap();
        let wrote = made.iter().filter(|r| r.is_ok()).count();
        assert_reached("a write the job let through", wrote, 1);
        assert_eq!(Some(&Err(refusal("reindex", RELATION))), made.last());
        let notes = format!("{}", 2 + wrote);
        assert_eq!(vec![notes], api::query(&db, "count(n for n in notes)"));
        assert_eq!(
            Vec::<String>::new(),
            api::sorted(db.verify(None).expect("a run"))
        );
    });
}

/// The last rows a compaction copies are copied as it holds the database alone.
#[test]
fn a_call_of_a_body_that_runs_as_a_compaction_switches_is_refused() {
    once(7, |rt| {
        let made: Arc<Mutex<Vec<Ran>>> = Arc::default();
        let seen = made.clone();
        let (own, options) = calling(move |db, _| {
            let got = run(db, r#"insert notes { body: "z" }"#);
            made.lock().unwrap().push(got);
        });
        let db = open::opened(&rt, open::FILE, &Log::new([NOTES, KEYED]), &options);
        note(&db);
        *own.lock().unwrap() = Some(db.clone());
        let on = rt.clone();
        let calls = || format!("{:?}", seen.lock().unwrap());
        let compact = r#"compact into "outer.adt""#;
        soon(&rt, calls, move || job(&on, &db, compact)).expect("the job starts");
        drop(own.lock().unwrap().take());
        let made = seen.lock().unwrap();
        assert_eq!(Some(&Err(refusal("compact", ALONE))), made.last());
    });
}

#[test]
fn a_call_a_body_makes_is_refused_the_query_memory_its_caller_took_the_last_of() {
    once(8, |rt| {
        let made: Arc<OnceLock<Ran>> = Arc::default();
        let seen = made.clone();
        let (own, options) = calling(move |db, _| {
            made.get_or_init(|| run(db, "count(n for n in notes)"));
        });
        let one = Some(4 << 20);
        let options = OpenOptions {
            query_memory: QueryMemory::default().with_budget(one).with_per_query(one),
            ..options
        };
        let db = open::opened(&rt, open::FILE, &Log::new([NOTES]), &options);
        note(&db);
        *own.lock().unwrap() = Some(db.clone());
        let ran = soon(&rt, || "the select".to_owned(), move || run(&db, SLUGS));
        assert_eq!(Ok(()), ran);
        let want = refusal("statement", "query memory, of which none is free,");
        assert_eq!(Some(&Err(want)), seen.get());
        drop(own.lock().unwrap().take());
    });
}

/// The body writes a row of a transaction that waits, on another thread, for the transaction
/// whose statement runs the body.
#[test]
fn a_write_a_body_makes_ends_though_its_writer_waits_for_the_caller() {
    once(9, |rt| {
        let made: Arc<OnceLock<Ran>> = Arc::default();
        let (seen, on) = (made.clone(), rt.clone());
        let write = |n: i64, body: &str| {
            format!(
                r#"update n in notes where value(key n) == {n} set Note {{ n with body: "{body}" }}"#
            )
        };
        let second = write(2, "body");
        let (own, options) = calling(move |db, _| {
            made.get_or_init(|| {
                sleep(&on, Duration::from_millis(100));
                run(db, &second)
            });
        });
        let db = open::opened(&rt, open::FILE, &Log::new([NOTES]), &options);
        note(&db);
        let (other, texts) = (db.clone(), [write(2, "other"), write(1, "other")]);
        *own.lock().unwrap() = Some(db.clone());
        let on = rt.clone();
        let ran = soon(
            &rt,
            || "the transaction".to_owned(),
            move || {
                let mut t = db.begin(&TxnOptions::default())?;
                t.query_text(UPDATE, &[], &TxnCallOptions::default())?;
                let waits = on.spawn("other", move || {
                    let ran = within(&other, &TxnOptions::default(), &[&texts[0], &texts[1]]);
                    assert_ne!(Ok(()), ran, "the row it waits for changed");
                });
                sleep(&on, Duration::from_millis(50));
                t.query_text(SLUGS, &[], &TxnCallOptions::default())?;
                t.commit(None)?;
                on.join(waits);
                Ok::<(), Error>(())
            },
        );
        assert_eq!(Ok(()), ran);
        assert_ne!(None, seen.get(), "the body ran");
        let db = own.lock().unwrap().take().expect("a handle");
        let first = "from n in notes where value(key n) == 1 select n.body";
        assert_eq!(vec![r#""new""#], api::query(&db, first));
    });
}

/// A value of the program's that panics as it drops.
struct Panics(Arc<AtomicUsize>);

impl Drop for Panics {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("a value of the program's panics as it drops");
    }
}

/// A panic in engine code ends the process, in the simulation too.
#[test]
fn a_body_and_a_metrics_callback_that_panic_as_they_drop_end_no_process() {
    let dropped = Arc::new(AtomicUsize::new(0));
    let (body, callback) = (Panics(dropped.clone()), Panics(dropped.clone()));
    once(10, move |rt| {
        let options = options(move |b| {
            let _held = &body;
            Ok(slugs(b))
        });
        let options = OpenOptions {
            on_metrics: Some(MetricsCallback::new(Duration::from_secs(1), move |_| {
                let _held = &callback;
            })),
            ..options
        };
        let db = open::opened(&rt, open::FILE, &Log::new([NOTES]), &options);
        note(&db);
        drop(options);
        assert_eq!(0, dropped.load(Ordering::SeqCst));
        db.close().expect("the database closes");
        assert_eq!(2, dropped.load(Ordering::SeqCst));
    });
}

/// Returns the text of notes enough that a scan of them is split among several tasks.
fn notes_of_many_pages() -> String {
    let bodies: Vec<String> = (0..160).map(|n| format!("\"{n:0400}\"")).collect();
    format!(
        "insert notes from (from b in [{}] select {{ body: b }})",
        bodies.join(", ")
    )
}

fn split(options: OpenOptions, workers: usize) -> OpenOptions {
    OpenOptions {
        testing: Knobs::default().with_tasks(Some(1), workers),
        query_memory: QueryMemory::default()
            .with_budget(Some(1 << 30))
            .with_per_query(Some(4 << 20)),
        ..options
    }
}

/// The notes of one call's text: a call of `slugify` in the first begins with `a`, in the second
/// with `b`.
const FIRST: &str = r#"from n in notes select slugify("a" ++ n.body)"#;
const SECOND: &str = r#"set setting RetentionWindow = {
  length: if count(n for n in notes where slugify("b" ++ n.body) == "b") == 0 then 1h else 2h }"#;

/// Whether the first of two calls ran the body that made a call, the call and what it returned.
type Called = (bool, &'static str, Ran);

/// How many bodies of each of two calls make calls.
const CALLING: usize = 6;

/// A transaction that wrote a note and a `set setting` run at once, their scans split among the
/// same workers.
#[test]
fn a_call_of_a_body_in_a_task_is_refused_for_the_work_the_task_is_of() {
    let shared = AtomicUsize::new(0);
    for seed in 0..count(4) {
        once(seed, |rt| {
            let ran: Arc<Mutex<BTreeSet<(bool, ThreadId)>>> = Arc::default();
            let made: Arc<Mutex<Vec<Called>>> = Arc::default();
            let (threads, seen, clock) = (ran.clone(), made.clone(), rt.clone());
            let calls = [AtomicUsize::new(0), AtomicUsize::new(0)];
            let (own, options) = calling(move |db, b| {
                let Stored::Text(t) = b.value(0, 0) else {
                    panic!("a text argument");
                };
                let first = t.starts_with('a');
                if !first && !t.starts_with('b') {
                    return;
                }
                ran.lock().unwrap().insert((first, clock.current()));
                sleep(&clock, Duration::from_millis(1));
                if calls[usize::from(first)].fetch_add(1, Ordering::SeqCst) >= CALLING {
                    return;
                }
                let texts: &[&str] = if first {
                    &[UPDATE, "vacuum notes"]
                } else {
                    &["vacuum notes"]
                };
                for &text in texts {
                    let got = run(db, text);
                    made.lock().unwrap().push((first, text, got));
                }
                let got = db.clone().close();
                made.lock().unwrap().push((first, "close", got));
            });
            let options = split(options, 2);
            let db = open::opened(&rt, open::FILE, &Log::new([NOTES]), &options);
            note(&db);
            run(&db, &notes_of_many_pages()).expect("the notes are written");
            *own.lock().unwrap() = Some(db.clone());
            let callers: Arc<Mutex<Vec<ThreadId>>> = Arc::default();
            let (on, both) = (rt.clone(), callers.clone());
            let at = || format!("seed {seed}: {:?}", seen.lock().unwrap());
            soon(&rt, at, move || {
                both.lock().unwrap().push(on.current());
                let (other, on2, both) = (db.clone(), on.clone(), both.clone());
                let second = on.spawn("the setting", move || {
                    both.lock().unwrap().push(on2.current());
                    run(&other, SECOND).expect("the setting");
                });
                let texts = [UPDATE, FIRST];
                within(&db, &TxnOptions::default(), &texts).expect("the transaction");
                on.join(second);
            });
            let made = std::mem::take(&mut *seen.lock().unwrap());
            for first in [true, false] {
                assert_reached(
                    "a call a body made",
                    made.iter().filter(|m| m.0 == first).count(),
                    1,
                );
            }
            for (first, call, got) in made {
                let want = match (first, call) {
                    (true, UPDATE) => Err(refusal("statement", ROW)),
                    (true, "close") => Err(refusal("statement", OPEN)),
                    (false, "close") => Err(refusal("set setting", OPEN)),
                    (false, _) => Err(refusal("set setting", VACUUM)),
                    (true, _) => Ok(()),
                };
                assert_eq!(want, got, "seed {seed}: {call} of {first}");
            }
            let (ran, callers) = (threads.lock().unwrap(), callers.lock().unwrap());
            let both = ran
                .iter()
                .filter(|(first, t)| !first && ran.contains(&(true, *t)));
            shared.fetch_add(both.count(), Ordering::SeqCst);
            assert!(!ran.contains(&(false, callers[0])), "seed {seed}");
            assert!(!ran.contains(&(true, callers[1])), "seed {seed}");
            drop(own.lock().unwrap().take());
        });
    }
    let shared = shared.load(Ordering::SeqCst);
    assert_reached("a worker that ran tasks of both calls", shared, 1);
}

/// What another thread runs from the start of a callback on, waiting for the callback or not.
struct Beside {
    name: &'static str,
    run: fn(&SimRuntime, &Database<SimRuntime>, &str) -> Ran,
    /// Whether it waits until the callback returns, whatever the callback calls first.
    waits: bool,
    /// Returns whether a call of this name may return `got`.
    answers: fn(&str, &Ran) -> bool,
}

const JOB_RUNS: &str = "a compaction or reindex job runs; `apply migrations` applied nothing";

fn ended_by(reason: RejectReason) -> Error {
    Error::Rejected { reason }
}

static BESIDE: [Beside; 5] = [
    Beside {
        name: "nothing",
        run: |_, _, _| Ok(()),
        waits: false,
        answers: |_, got| *got == Ok(()),
    },
    Beside {
        name: "close",
        run: |_, db, _| db.clone().close(),
        waits: true,
        answers: |call, got| {
            let ended = [RejectReason::Closed, RejectReason::Cancelled];
            *got == Ok(()) || call != "close" && ended.map(|r| Err(ended_by(r))).contains(got)
        },
    },
    Beside {
        name: "compact",
        run: |rt, db, _| {
            run(db, r#"compact into "outer.adt""#)?;
            let jobs = "from j in sys::jobs select j.id";
            // A close the callback makes ends the job and refuses the read.
            while let Ok(mut got) = db.query_text(jobs, &[], &CallOptions::default())
                && got.items.pop().expect("one item").next().is_some()
            {
                sleep(rt, Duration::from_millis(50));
            }
            Ok(())
        },
        waits: true,
        answers: |call, got| {
            let refused = match call {
                "reindex" => Err(invalid("a compaction of the database runs")),
                "compact" => Err(invalid("a compaction of the database runs already")),
                "apply" => Err(invalid(JOB_RUNS)),
                _ => Ok(()),
            };
            *got == refused
        },
    },
    Beside {
        name: "apply",
        run: |_, db, dir| run(db, &format!("apply migrations \"{dir}/0003-more.adt\"")),
        waits: true,
        answers: |call, got| {
            let in_progress = Err(ended_by(RejectReason::MigrationInProgress));
            *got == if call == "apply" { in_progress } else { Ok(()) }
        },
    },
    Beside {
        name: "apply within a transaction",
        run: |_, db, dir| {
            run(db, "set setting TransactionLimit = { limit: None }")?;
            let mut t = db.begin(&TxnOptions::default())?;
            t.query_text(UPDATE, &[], &TxnCallOptions::default())?;
            let got = run(db, &format!("apply migrations \"{dir}/0003-more.adt\""));
            // Not the write that waits for it, which began a second later.
            let open = format!("transactions {} stayed open", t.id().get());
            let want = format!("{open}; `apply migrations` applied nothing");
            assert_eq!(Err(invalid(want)), got);
            t.commit(None).map(drop)
        },
        waits: true,
        answers: |_, got| *got == Ok(()),
    },
];

/// Returns the options whose metrics callback runs `f` once, with the handle set after the open
/// taken, and how often it was invoked.
fn reporting(
    f: impl Fn(Database<SimRuntime>) + Send + Sync + 'static,
) -> (Handle, Arc<AtomicUsize>, OpenOptions) {
    let (handle, invoked): (Handle, Arc<AtomicUsize>) = Default::default();
    let (own, counted) = (handle.clone(), invoked.clone());
    let options = OpenOptions {
        on_metrics: Some(MetricsCallback::new(Duration::from_secs(1), move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            let db = own.lock().unwrap().take();
            if let Some(db) = db {
                f(db);
            }
        })),
        ..options(|b| Ok(slugs(b)))
    };
    (handle, invoked, options)
}

/// Run `beside` from the start of a callback on, the callback making `calls` in turn a second
/// later, and check what each returned.
fn check_callback(beside: &'static Beside, calls: &'static [Inner]) {
    let dir = Scratch::new("callback-calls", &format!("{}-{}", beside.name, calls[0].0));
    std::fs::write(dir.join("0003-more.adt"), MORE).expect("the file is written");
    let (dir, kept) = (dir.path().display().to_string(), dir);
    once(11, move |rt| {
        rt.take_in(&kept, &|_| true);
        let made: Arc<Mutex<Vec<Made>>> = Arc::default();
        let [began, ended, returned]: [Arc<AtomicBool>; 3] = Default::default();
        let (seen, clock, files) = (made.clone(), rt.clone(), dir.clone());
        let (began_in, ended_in, returned_in) = (began.clone(), ended.clone(), returned.clone());
        let (own, invoked, options) = reporting(move |db| {
            began_in.store(true, Ordering::SeqCst);
            sleep(&clock, Duration::from_secs(1));
            assert_eq!(
                !beside.waits,
                ended_in.load(Ordering::SeqCst),
                "{}",
                beside.name
            );
            for (name, call) in calls {
                made.lock().unwrap().push((name, None));
                let start = clock.now();
                let got = call(&db, &files);
                let took = clock.now().saturating_since(start);
                made.lock().unwrap().last_mut().expect("just made").1 = Some((got, took));
            }
            returned_in.store(true, Ordering::SeqCst);
        });
        let db = open::opened(&rt, open::FILE, &Log::new([NOTES, KEYED]), &options);
        note(&db);
        *own.lock().unwrap() = Some(db.clone());
        let at = || {
            format!(
                "a callback beside {} calling {:?}",
                beside.name,
                seen.lock().unwrap()
            )
        };
        let on = rt.clone();
        soon(&rt, at, move || {
            while !began.load(Ordering::SeqCst) {
                sleep(&on, Duration::from_millis(10));
            }
            let ran = (beside.run)(&on, &db, &dir);
            ended.store(true, Ordering::SeqCst);
            let want = match (beside.name, calls[0].0) {
                ("apply", "close") => Err(ended_by(RejectReason::Cancelled)),
                ("apply", "compact") => Err(invalid(JOB_RUNS)),
                _ => Ok(()),
            };
            // The reindex the callback starts may still run as the migration's wait ends.
            let job =
                ("apply", "reindex") == (beside.name, calls[0].0) && ran == Err(invalid(JOB_RUNS));
            assert!(
                want == ran || job,
                "{} beside {}: {ran:?}",
                beside.name,
                calls[0].0
            );
            while !returned.load(Ordering::SeqCst) {
                sleep(&on, Duration::from_millis(10));
            }
            let open = beside.name != "close" && calls[0].0 != "close";
            let want = open
                .then_some(())
                .ok_or_else(|| ended_by(RejectReason::Closed));
            assert_eq!(want, run(&db, "count(n for n in notes)"));
            if open {
                let before = invoked.load(Ordering::SeqCst);
                sleep(&on, Duration::from_secs(3));
                let after = invoked.load(Ordering::SeqCst);
                assert_reached("a callback after the calls", after - before, 1);
            }
            db.close().expect("the database closes");
        });
        let made = seen.lock().unwrap();
        for (name, _) in calls {
            let times = made.iter().filter(|(call, _)| call == name).count();
            assert_reached(name, times, 1);
        }
        for (name, got) in made.iter() {
            let (got, _) = got.as_ref().expect("each call returned");
            assert!(
                (beside.answers)(name, got),
                "{} calling {name}: {got:?}",
                beside.name
            );
        }
    });
}

/// Check each call beside `BESIDE[at]`, in a run of its own each that keeps another from running.
fn check_callback_beside(at: usize) {
    let alone = ["apply", "close", "reindex", "compact"];
    let shared = CALLS.len() - alone.len();
    check_callback(&BESIDE[at], &CALLS[..shared]);
    for (i, name) in alone.into_iter().enumerate() {
        assert_eq!(name, CALLS[shared + i].0);
        check_callback(&BESIDE[at], &CALLS[shared + i..=shared + i]);
    }
}

#[test]
fn a_call_a_metrics_callback_makes_returns() {
    check_callback_beside(0);
}

#[test]
fn a_call_a_metrics_callback_makes_returns_as_a_close_waits_for_the_callback() {
    check_callback_beside(1);
}

#[test]
fn a_call_a_metrics_callback_makes_returns_as_a_compaction_waits_for_the_callback() {
    check_callback_beside(2);
}

#[test]
fn a_call_a_metrics_callback_makes_returns_as_a_migration_waits_for_the_callback() {
    check_callback_beside(3);
}

/// The callback waits for the transaction, whose thread waits for the callback.
#[test]
fn a_migration_is_refused_for_the_transaction_a_metrics_callback_waits_for() {
    let row = CALLS.iter().position(|(name, _)| *name == "write its row");
    let row = row.expect("a write of the row the transaction wrote");
    check_callback(&BESIDE[4], &CALLS[row..=row]);
}

/// The last handle drops within a callback, or on another thread while one runs.
#[test]
fn a_drop_of_the_last_handle_within_or_beside_a_metrics_callback_closes_the_database() {
    for within in [true, false] {
        once(12, |rt| {
            let (began, returned) = (
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            );
            let (clock, began_in, returned_in) = (rt.clone(), began.clone(), returned.clone());
            let (own, _, options) = reporting(move |db| {
                let held = within.then_some(db);
                began_in.store(true, Ordering::SeqCst);
                sleep(&clock, Duration::from_secs(1));
                drop(held);
                returned_in.store(true, Ordering::SeqCst);
            });
            let db = open::opened(&rt, open::FILE, &Log::new([NOTES]), &options);
            note(&db);
            *own.lock().unwrap() = Some(db.clone());
            let on = rt.clone();
            soon(
                &rt,
                || format!("the drop within: {within}"),
                move || {
                    while !began.load(Ordering::SeqCst) {
                        sleep(&on, Duration::from_millis(10));
                    }
                    drop(db);
                    assert_eq!(!within, returned.load(Ordering::SeqCst));
                    while !returned.load(Ordering::SeqCst) {
                        sleep(&on, Duration::from_millis(10));
                    }
                },
            );
            let options = self::options(|b| Ok(slugs(b)));
            let db = open::opened(&rt, open::FILE, &Log::new([NOTES]), &options);
            assert_eq!(vec!["2"], api::query(&db, "count(n for n in notes)"));
            db.close().expect("the database closes");
        });
    }
}

/// The last handle drops within a body that a submitted call of its database runs. The drop returns,
/// the call is answered as beside any close, and the database closes once the body has returned.
#[test]
fn a_drop_of_the_last_handle_within_a_body_closes_the_database_once_its_work_ends() {
    once(12, |rt| {
        let handle: Handle = Arc::default();
        let returned = Arc::new(AtomicBool::new(false));
        let (last, returned_in, clock) = (handle.clone(), returned.clone(), rt.clone());
        let options = options(move |b| {
            let db = last.lock().unwrap().take();
            if let Some(db) = db {
                drop(db);
                returned_in.store(true, Ordering::SeqCst);
                sleep(&clock, Duration::from_millis(1));
            }
            Ok(slugs(b))
        });
        let log = Log::new([NOTES, KEYED]);
        let db = open::opened(&rt, open::FILE, &log, &options);
        note(&db);
        let owner = db.role_authority().session("owner").expect("a session");
        *handle.lock().unwrap() = Some(db);
        let on = rt.clone();
        let reopened = soon(
            &rt,
            || "the drop within a body".to_owned(),
            move || {
                let stopped = Err(Error::Retry {
                    reason: RetryReason::Shutdown,
                });
                assert_eq!(stopped, api::task(&on, &owner, SLUGS));
                assert!(returned.load(Ordering::SeqCst));
                loop {
                    if let Ok(db) = open::open(&on, open::FILE, &log, &options) {
                        return db;
                    }
                    sleep(&on, Duration::from_millis(100));
                }
            },
        );
        assert_eq!(vec!["2"], api::query(&reopened, "count(n for n in notes)"));
        reopened.close().expect("the database closes");
    });
}

/// How long the callback of a busy database runs: longer than a transaction may stay open while
/// a migration or a compaction waits for the callback.
const LONG: Duration = Duration::from_secs(9);

/// Run a callback for [`LONG`], threads of short transactions of which some is open at every
/// moment until it returns, and `waits` beside them.
fn check_busy(waits: fn(&SimRuntime, &Database<SimRuntime>, &str) -> Ran) {
    let dir = Scratch::new("callback-busy", "0003");
    std::fs::write(dir.join("0003-more.adt"), MORE).expect("the file is written");
    let (dir, kept) = (dir.path().display().to_string(), dir);
    once(13, move |rt| {
        rt.take_in(&kept, &|_| true);
        let [began, returned]: [Arc<AtomicBool>; 2] = Default::default();
        let (clock, began_in, returned_in) = (rt.clone(), began.clone(), returned.clone());
        let (own, _, options) = reporting(move |db| {
            drop(db);
            began_in.store(true, Ordering::SeqCst);
            sleep(&clock, LONG);
            returned_in.store(true, Ordering::SeqCst);
        });
        let clock = rt.clone();
        let slow = self::options(move |b| {
            sleep(&clock, Duration::from_millis(300));
            Ok(slugs(b))
        });
        let options = OpenOptions {
            host_fns: slow.host_fns,
            ..options
        };
        let db = open::opened(&rt, open::FILE, &Log::new([NOTES, LABELS]), &options);
        note(&db);
        *own.lock().unwrap() = Some(db.clone());
        let on = rt.clone();
        soon(
            &rt,
            || "the busy database".to_owned(),
            move || {
                while !began.load(Ordering::SeqCst) {
                    sleep(&on, Duration::from_millis(10));
                }
                let [open, alone, ended]: [Arc<AtomicUsize>; 3] = Default::default();
                let threads: Vec<ThreadId> = (0..3)
                    .map(|_| {
                        let (db, returned) = (db.clone(), returned.clone());
                        let (open, alone, ended) = (open.clone(), alone.clone(), ended.clone());
                        sleep(&on, Duration::from_millis(100));
                        on.spawn("short transactions", move || {
                            while !returned.load(Ordering::SeqCst) {
                                open.fetch_add(1, Ordering::SeqCst);
                                run(&db, SLUGS).expect("a read");
                                ended.fetch_add(1, Ordering::SeqCst);
                                let last = open.fetch_sub(1, Ordering::SeqCst) == 1;
                                if last && !returned.load(Ordering::SeqCst) {
                                    alone.fetch_add(1, Ordering::SeqCst);
                                }
                            }
                        })
                    })
                    .collect();
                let ran = waits(&on, &db, &dir);
                assert_eq!(Ok(()), ran);
                assert!(returned.load(Ordering::SeqCst), "it waits for the callback");
                assert_eq!(0, alone.load(Ordering::SeqCst), "some transaction is open");
                assert_reached("a short transaction", ended.load(Ordering::SeqCst), 60);
                threads.into_iter().for_each(|t| on.join(t));
                assert_eq!(
                    Vec::<String>::new(),
                    api::query(&db, "from f in sys::verify_findings select f")
                );
                db.close().expect("the database closes");
            },
        );
    });
}

#[test]
fn a_migration_waits_for_a_long_metrics_callback_beside_short_transactions() {
    check_busy(|_, db, dir| run(db, &format!("apply migrations \"{dir}/0003-more.adt\"")));
}

#[test]
fn a_compaction_waits_for_a_long_metrics_callback_beside_short_transactions() {
    check_busy(|rt, db, _| job(rt, db, r#"compact into "outer.adt""#));
}

/// Run a callback for `runs` and, from its start on, `beside` on another thread.
fn check_long(runs: Duration, beside: fn(&SimRuntime, &Database<SimRuntime>, &str, &AtomicBool)) {
    let dir = Scratch::new("callback-long", &format!("{runs:?}"));
    std::fs::write(dir.join("0003-more.adt"), MORE).expect("the file is written");
    let (dir, kept) = (dir.path().display().to_string(), dir);
    once(15, move |rt| {
        rt.take_in(&kept, &|_| true);
        let [began, returned]: [Arc<AtomicBool>; 2] = Default::default();
        let (clock, began_in, returned_in) = (rt.clone(), began.clone(), returned.clone());
        let (own, _, options) = reporting(move |db| {
            drop(db);
            began_in.store(true, Ordering::SeqCst);
            sleep(&clock, runs);
            returned_in.store(true, Ordering::SeqCst);
        });
        let db = open::opened(&rt, open::FILE, &Log::new([NOTES, LABELS]), &options);
        note(&db);
        run(&db, "set setting TransactionLimit = { limit: None }").expect("the setting");
        *own.lock().unwrap() = Some(db.clone());
        let on = rt.clone();
        soon(
            &rt,
            || format!("beside a callback of {runs:?}"),
            move || {
                while !began.load(Ordering::SeqCst) {
                    sleep(&on, Duration::from_millis(10));
                }
                beside(&on, &db, &dir, &returned);
                db.close().expect("the database closes");
            },
        );
    });
}

/// Begin a read-only transaction that holds its snapshot from here on.
fn reading(db: &Database<SimRuntime>) -> AdHocTransaction<'_, SimRuntime> {
    let opts = TxnOptions {
        read_only: true,
        ..TxnOptions::default()
    };
    let mut t = db.begin(&opts).expect("a transaction");
    t.query_text("count(n for n in notes)", &[], &TxnCallOptions::default())
        .expect("a read");
    t
}

/// A reader writes nothing, so only its snapshot shows that it stays open.
#[test]
fn a_reader_that_stays_open_ends_the_wait_for_a_long_metrics_callback_and_is_named() {
    check_long(Duration::from_secs(20), |rt, db, dir, returned| {
        let t = reading(db);
        let open = format!("transactions {} stayed open", t.id().get());
        let got = run(db, &format!("apply migrations \"{dir}/0003-more.adt\""));
        let want = format!("{open}; `apply migrations` applied nothing");
        assert_eq!(Err(invalid(want)), got);
        assert!(!returned.load(Ordering::SeqCst), "the callback runs on");
        drop(t);
        // The compaction first waits for each transaction open before it.
        run(db, r#"compact into "outer.adt""#).expect("the job starts");
        sleep(rt, Duration::from_millis(5));
        let t = reading(db);
        while !api::query(db, "from j in sys::jobs select j.id").is_empty() {
            sleep(rt, Duration::from_millis(50));
        }
        assert!(!returned.load(Ordering::SeqCst), "the callback runs on");
        let found = api::query(db, "from f in sys::verify_findings select f");
        let open = format!("transactions {} stayed open", t.id().get());
        let want = format!(
            "where: \"compact into outer.adt: no moment came with no call running: {open}; \
             the database stays the old file\""
        );
        assert!(found.len() == 1 && found[0].contains(&want), "{found:?}");
    });
}

/// Each is open for under 8 seconds, and one of them is open for longer than that.
#[test]
fn a_migration_waits_for_a_long_metrics_callback_beside_one_long_transaction_after_another() {
    check_long(Duration::from_secs(11), |rt, db, dir, returned| {
        let (other, on) = (db.clone(), rt.clone());
        let first = reading(db);
        let applied = {
            let (db, dir) = (db.clone(), dir.to_owned());
            rt.spawn("the migration", move || {
                run(&db, &format!("apply migrations \"{dir}/0003-more.adt\"")).expect("it applies");
            })
        };
        let second = rt.spawn("the second transaction", move || {
            sleep(&on, Duration::from_secs(4));
            let t = reading(&other);
            sleep(&on, Duration::from_secs(6));
            drop(t);
        });
        sleep(rt, Duration::from_secs(5));
        drop(first);
        rt.join(second);
        rt.join(applied);
        assert!(returned.load(Ordering::SeqCst), "it waits for the callback");
    });
}

type Closing = (&'static str, fn(&SimRuntime, Database<SimRuntime>));

/// The calls that close the database on another thread than the callback's.
const CLOSES: [Closing; 3] = [
    ("close", |_, db| db.close().expect("the database closes")),
    ("drop", |_, db| drop(db)),
    ("two closes", |rt, db| {
        let other = db.clone();
        let second = rt.spawn("the second close", move || {
            other.close().expect("the database closes");
        });
        db.close().expect("the database closes");
        rt.join(second);
    }),
];

/// The callback closes the database or migrates it, then another thread closes it.
#[test]
fn a_close_waits_for_the_metrics_callback_that_closed_or_migrated_the_database() {
    let firsts: Vec<&Inner> = (CALLS.iter())
        .filter(|(name, _)| ["close", "apply"].contains(name))
        .collect();
    assert_reached("a first call", firsts.len(), 2);
    let dir = Scratch::new("callback-first", "0003");
    std::fs::write(dir.join("0003-more.adt"), MORE).expect("the file is written");
    let (dir, kept) = (dir.path().display().to_string(), dir);
    for (first, call) in firsts {
        for (then, close) in CLOSES {
            let files = dir.clone();
            let kept = &kept;
            once(14, move |rt| {
                rt.take_in(kept, &|_| true);
                let [called, returned]: [Arc<AtomicBool>; 2] = Default::default();
                let (clock, called_in, returned_in) =
                    (rt.clone(), called.clone(), returned.clone());
                let (own, _, options) = reporting(move |db| {
                    let got = call(&db, &files);
                    assert_eq!(Ok(()), got, "{first}");
                    drop(db);
                    called_in.store(true, Ordering::SeqCst);
                    sleep(&clock, Duration::from_millis(100));
                    returned_in.store(true, Ordering::SeqCst);
                });
                let log = Log::new([NOTES, KEYED]);
                let db = open::opened(&rt, open::FILE, &log, &options);
                note(&db);
                *own.lock().unwrap() = Some(db.clone());
                let on = rt.clone();
                soon(
                    &rt,
                    || format!("{first}, then {then}"),
                    move || {
                        while !called.load(Ordering::SeqCst) {
                            sleep(&on, Duration::from_millis(10));
                        }
                        close(&on, db);
                        assert!(
                            returned.load(Ordering::SeqCst),
                            "{first}, then {then}: the callback still runs"
                        );
                    },
                );
            });
        }
    }
}

/// The calls two callbacks that run at once make beside each other.
const PAIRED: [&str; 3] = ["close", "apply", "compact"];

/// Make the call `name` of [`PAIRED`], which takes the handle.
fn paired(db: Database<SimRuntime>, name: &str, files: &str) -> Ran {
    match name {
        "close" => db.close(),
        "apply" => run(
            &db,
            &format!("apply migrations \"{files}/0004-labels.adt\""),
        ),
        "compact" => run(&db, r#"compact into "outer.adt""#),
        _ => panic!("no call {name}"),
    }
}

/// Returns whether `name` may return `got` beside a close, a migration and a compaction.
fn may_return(name: &str, got: &Ran) -> bool {
    let closed = [RejectReason::Closed, RejectReason::Cancelled].map(|r| Err(ended_by(r)));
    let refused = match name {
        "apply" => vec![
            Err(ended_by(RejectReason::MigrationInProgress)),
            Err(invalid(JOB_RUNS)),
        ],
        "compact" => vec![Err(invalid("a compaction of the database runs already"))],
        _ => return *got == Ok(()),
    };
    *got == Ok(()) || closed.contains(got) || refused.contains(got)
}

/// What two callbacks that run at once and a third thread share.
#[derive(Default)]
struct Pair {
    /// The handle of each callback, which its first run takes.
    handles: Mutex<Vec<Database<SimRuntime>>>,
    /// When the calls begin, once both callbacks run.
    start: OnceLock<Instant>,
    calling: AtomicUsize,
    /// Set while the first callback's migration runs.
    applying: AtomicBool,
    /// Whether the callback of the new version began while it did.
    early: AtomicBool,
    /// Whether one callback began its call while the other's ran.
    overlapped: AtomicBool,
    /// Whether the close of the first callback came before the second ran.
    unmet: AtomicBool,
    returned: AtomicUsize,
    made: Mutex<Vec<(&'static str, Ran)>>,
}

impl Pair {
    /// Wait until `after` the start.
    fn wait(&self, rt: &SimRuntime, after: Duration) {
        while self.start.get().is_none() {
            sleep(rt, Duration::from_millis(5));
        }
        let at = *self.start.get().expect("just set") + after;
        sleep(rt, at.saturating_since(rt.now()));
    }

    /// Run a callback: the first applies a migration, whose version runs the second. Each makes
    /// its call of `calls` and runs on for a while. The first waits for the second when `after`
    /// says how long past the start the second makes its call, else each calls at once.
    fn call(
        &self,
        rt: &SimRuntime,
        calls: [&'static str; 2],
        files: &str,
        after: Option<Duration>,
    ) {
        let mut handles = self.handles.lock().unwrap();
        let Some(db) = handles.pop() else {
            return;
        };
        let first = !handles.is_empty();
        drop(handles);
        let call = if first {
            self.applying.store(true, Ordering::SeqCst);
            let ran = run(&db, &format!("apply migrations \"{files}/0003-more.adt\""));
            self.applying.store(false, Ordering::SeqCst);
            if after.is_some() {
                assert_eq!(Ok(()), ran);
                self.wait(rt, Duration::ZERO);
            } else {
                assert!(may_return("apply", &ran), "{ran:?}");
            }
            calls[0]
        } else {
            let applying = self.applying.load(Ordering::SeqCst);
            self.early.store(applying, Ordering::SeqCst);
            let start = after.map_or(Duration::ZERO, |_| Duration::from_millis(10));
            self.start.set(rt.now() + start).expect("two callbacks run");
            if let Some(after) = after {
                self.wait(rt, after);
            }
            calls[1]
        };
        if self.calling.fetch_add(1, Ordering::SeqCst) > 0 {
            self.overlapped.store(true, Ordering::SeqCst);
        }
        let got = paired(db, call, files);
        self.calling.fetch_sub(1, Ordering::SeqCst);
        self.made.lock().unwrap().push((call, got));
        // A close may stop the callback of the new version before its first run.
        let unmet = if first && call == "close" {
            self.handles.lock().unwrap().pop()
        } else {
            None
        };
        if unmet.is_some() {
            self.unmet.store(true, Ordering::SeqCst);
            self.start.set(rt.now()).expect("one callback ran");
            self.returned.fetch_add(1, Ordering::SeqCst);
        }
        sleep(rt, Duration::from_millis(20));
        self.returned.fetch_add(1, Ordering::SeqCst);
    }
}

/// Run [`Pair::call`] on `cases` cases, each pair of [`PAIRED`] in turn, first with a third
/// thread that closes the database, then with one that drops its handle. The callback runs each
/// `interval`, and its two calls start together when `together`. Returns what each case saw.
fn check_pairs(cases: u64, interval: Duration, together: bool) -> Vec<Arc<Pair>> {
    let dir = Scratch::new(
        "callback-pairs",
        if together { "together" } else { "early" },
    );
    for (name, text) in [("0003-more", MORE), ("0004-labels", LABELS)] {
        std::fs::write(dir.join(format!("{name}.adt")), text).expect("the file is written");
    }
    let (dir, kept) = (dir.path().display().to_string(), dir);
    let mut pairs = Vec::new();
    for seed in 0..count(cases) {
        let case = usize::try_from(seed).expect("a small seed");
        let calls = [PAIRED[case % 3], PAIRED[case / 3 % 3]];
        let closes = (case / 9).is_multiple_of(2);
        let files = dir.clone();
        // A thread that waits for a lock steps the clock by the jitter.
        let config = Config {
            jitter: Duration::from_micros(20),
            switch_rate: if together { 0.0 } else { 0.3 },
            ..Config::default()
        };
        let mut sim = Sim::new(seed, config);
        let kept = &kept;
        pairs.push(simulate(&mut sim, move |rt| {
            rt.take_in(kept, &|_| true);
            let pair: Arc<Pair> = Arc::default();
            let (own, clock) = (pair.clone(), rt.clone());
            let after = together.then(|| Duration::from_micros(seed * 97 % 1500));
            let on_metrics = MetricsCallback::new(interval, move |_| {
                own.call(&clock, calls, &files, after);
            });
            let options = OpenOptions {
                on_metrics: Some(on_metrics),
                ..options(|b| Ok(slugs(b)))
            };
            let db = open::opened(&rt, open::FILE, &Log::new([NOTES, KEYED]), &options);
            note(&db);
            (pair.handles.lock().unwrap()).extend([db.clone(), db.clone()]);
            let (on, seen) = (rt.clone(), pair.clone());
            let at = || format!("seed {seed}: {calls:?}: {:?}", pair.made.lock().unwrap());
            soon(&rt, at, move || {
                seen.wait(&on, Duration::from_micros(seed * 211 % 3000));
                if closes {
                    db.close().expect("the database closes");
                    let returned = seen.returned.load(Ordering::SeqCst);
                    assert_eq!(2, returned, "seed {seed}: a close waits for both callbacks");
                } else {
                    drop(db);
                }
                while seen.returned.load(Ordering::SeqCst) < 2 {
                    sleep(&on, Duration::from_millis(5));
                }
            });
            for (name, got) in pair.made.lock().unwrap().iter() {
                assert!(may_return(name, got), "seed {seed}: {name}: {got:?}");
            }
            let options = self::options(|b| Ok(slugs(b)));
            let log = Log::new([NOTES, KEYED, MORE, LABELS]);
            let db = open::opened(&rt, open::FILE, &log, &options);
            assert_eq!(vec!["2"], api::query(&db, "count(n for n in notes)"));
            db.close().expect("the database closes");
            pair
        }));
    }
    pairs
}

/// Returns how many of `pairs` `saw`.
fn seen(pairs: &[Arc<Pair>], saw: fn(&Pair) -> &AtomicBool) -> usize {
    let saw = |p: &&Arc<Pair>| saw(p).load(Ordering::SeqCst);
    pairs.iter().filter(saw).count()
}

/// A callback migrates the database and runs on, so that the callback of the new version runs
/// beside it.
#[test]
fn two_callbacks_that_close_migrate_or_compact_at_once_each_end_and_a_close_waits_for_both() {
    let pairs = check_pairs(18, Duration::from_secs(1), true);
    let overlapped = seen(&pairs, |p| &p.overlapped);
    assert_reached("a call beside the other callback's", overlapped, 1);
}

/// The callback of the new version runs as soon as it can.
#[test]
fn a_callback_of_the_new_version_beside_one_whose_migration_has_not_returned_ends() {
    let pairs = check_pairs(9, Duration::from_micros(1), false);
    let early = seen(&pairs, |p| &p.early);
    println!("early {early}, unmet {}", seen(&pairs, |p| &p.unmet));
    assert_reached("a callback beside the migration that opened it", early, 1);
}

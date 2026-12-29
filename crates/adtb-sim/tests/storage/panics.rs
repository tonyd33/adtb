use std::panic::{self, AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Waker;
use std::time::Duration;

use adtb::runtime::Threads;
use adtb::testing::Step;
use adtb::{
    ArchiveTarget, CallOptions, Log, Observation, OpenOptions, RestorePoint, TaskOptions,
    TxnCallOptions, TxnOptions, restore_in,
};
use adtb_sim::{Action, Config, Match, Outcome, Plan, Sim, SimRuntime};
use adtb_simkit::{api, open};
use adtb_sys::lock::Lock;
use adtb_sys::pages::PageMemory;
use adtb_sys::runtime::{FatalIo, IoError, OpKind};
use adtb_testkit::common;
use adtb_testkit::crash::silence_fatal_panics;
use adtb_testkit::profile::sweep;

const PAGE: usize = 4096;
const APP: &str = r"module app
add module app
add type User = { id: Key users }
add relation users : User key id generate sequence
";

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "goes if the test takes its latch through a pager"
)]
fn a_panic_under_a_page_latch_crashes_the_run_before_another_thread_takes_the_latch() {
    let mut sim = Sim::new(7, Config::default());
    let taken = Arc::new(AtomicBool::new(false));
    let t = taken.clone();
    let run = catch_unwind(AssertUnwindSafe(|| {
        sim.run(move |rt| {
            let mem = Arc::new(PageMemory::reserve(PAGE, 1, rt.clone()));
            let (holder_rt, holder_mem) = (rt.clone(), mem.clone());
            let holder = rt.spawn("holder", move || {
                let latch = holder_mem.lock_exclusive(0, &holder_rt);
                holder_rt.yield_now();
                // The catch stands for any frame that would stop the unwind.
                let caught = catch_unwind(|| panic!("an engine invariant"));
                drop(caught);
                drop(latch);
                holder_rt.yield_now();
            });
            let waiter_rt = rt.clone();
            let waiter = rt.spawn("waiter", move || {
                let _latch = mem.lock_exclusive(0, &waiter_rt);
                t.store(true, Ordering::SeqCst);
            });
            rt.join(holder);
            rt.join(waiter);
        })
    }));
    let payload = run.expect_err("the panic ends the run");
    assert_eq!(
        Some("an engine invariant".to_owned()),
        adtb_store::panic_text(&*payload)
    );
    assert!(
        !taken.load(Ordering::SeqCst),
        "a thread took the latch after the panic"
    );
}

#[test]
fn the_engines_hook_runs_the_hook_it_replaced_and_ends_only_a_panic_on_an_engine_thread() {
    let reports = Arc::new(Mutex::new(Vec::new()));
    let r = reports.clone();
    panic::set_hook(Box::new(move |info| {
        let text = adtb_store::panic_text(info.payload()).unwrap_or_default();
        r.lock().unwrap().push(text);
    }));
    let mut sim = Sim::new(3, Config::default());
    let outcome = sim.run(|rt| {
        let db = open::opened(&rt, open::FILE, &Log::new([APP]), &open::options(1));
        let caught = catch_unwind(|| panic!("the embedder's own"));
        assert_eq!(
            Some("the embedder's own".to_owned()),
            caught.err().and_then(|p| adtb_store::panic_text(&*p))
        );
        db.query_text("from u in users select u.id", &[], &CallOptions::default())
            .expect("the engine answers after the embedder's panic");
        db.close().expect("the database closes");
    });
    assert_eq!(Outcome::Finished, outcome);
    let run = catch_unwind(AssertUnwindSafe(|| {
        sim.run(|rt| {
            let engine = rt.spawn("engine", || {
                drop(catch_unwind(|| panic!("an engine thread's")));
            });
            rt.join(engine);
        })
    }));
    drop(panic::take_hook());
    let payload = run.expect_err("the engine thread's panic ends the run");
    assert_eq!(
        Some("an engine thread's".to_owned()),
        adtb_store::panic_text(&*payload)
    );
    assert_eq!(
        vec![
            "the embedder's own".to_owned(),
            "an engine thread's".to_owned()
        ],
        *reports.lock().unwrap()
    );
}

#[test]
fn a_panic_in_an_engine_call_on_the_callers_thread_ends_the_run_though_the_caller_catches_it() {
    let mut sim = Sim::new(5, Config::default());
    let after = Arc::new(AtomicBool::new(false));
    let seen = after.clone();
    let run = catch_unwind(AssertUnwindSafe(|| {
        sim.run(move |rt| {
            let db = open::opened(&rt, open::FILE, &Log::new([APP]), &open::options(1));
            let (caller, hook_rt) = (rt.current(), rt);
            let fired = AtomicBool::new(false);
            db.testing().on_step(move |_| {
                if hook_rt.current() == caller && !fired.swap(true, Ordering::SeqCst) {
                    panic!("an engine invariant");
                }
            });
            let caught = catch_unwind(AssertUnwindSafe(|| {
                db.query_text(
                    "insert users { id: users.key(1) }",
                    &[],
                    &CallOptions::default(),
                )
            }));
            drop(caught);
            drop(db.query_text(
                "insert users { id: users.key(2) }",
                &[],
                &CallOptions::default(),
            ));
            seen.store(true, Ordering::SeqCst);
        })
    }));
    let payload = run.expect_err("the panic ends the run");
    assert_eq!(
        Some("an engine invariant".to_owned()),
        adtb_store::panic_text(&*payload)
    );
    assert!(
        !after.load(Ordering::SeqCst),
        "the caller's next write returned after the panic"
    );
}

/// Returns the text of the fatal I/O failure `run` raised, or what it returned or raised instead.
fn raised<T: std::fmt::Debug>(run: impl FnOnce() -> T) -> String {
    match catch_unwind(AssertUnwindSafe(run)) {
        Ok(got) => format!("returned {got:?}"),
        Err(p) => p
            .downcast_ref::<FatalIo>()
            .map_or_else(|| "another panic".to_owned(), ToString::to_string),
    }
}

/// Returns the completion of `task`, yielding until it has one.
fn completion(rt: &SimRuntime, task: &adtb::Task<SimRuntime>) -> String {
    for _ in 0..10_000 {
        match task.observe(Waker::noop()) {
            Observation::Done(done) => return format!("{done:?}"),
            Observation::End => task.drained(),
            Observation::Pending => rt.yield_now(),
            other => return format!("observed {other:?}"),
        }
    }
    "no completion".to_owned()
}

#[test]
fn nine_calls_after_a_caught_fatal_io_failure_raise_it_again() {
    let mut sim = Sim::new(5, Config::default());
    let mut after = Vec::new();
    let mut task = String::new();
    let outcome = sim.run(|rt| {
        let db = open::opened(&rt, open::FILE, &Log::new([APP]), &open::options(1));
        let options = CallOptions::default();
        let mut txn = db
            .begin(&TxnOptions::default())
            .expect("a transaction begins");
        txn.query_text(
            "insert users { id: users.key(5) }",
            &[],
            &TxnCallOptions::default(),
        )
        .expect("the transaction inserts");
        let session = db
            .role_authority()
            .session("owner")
            .expect("the owner's session");
        let queued = session
            .submit_text(
                "insert users { id: users.key(5) }",
                &[],
                TaskOptions::default(),
            )
            .expect("the task is queued");
        rt.arm(Match::kinds([OpKind::Write, OpKind::Sync]).containing("-log/"));
        rt.plan(Plan::new().at(0, Action::Fail(IoError::Failed)));
        let insert = |k: u32| {
            let text = format!("insert users {{ id: users.key({k}) }}");
            raised(|| {
                db.query_text(&text, &[], &options)
                    .map(|rows| rows.items.len())
            })
        };
        let read = |db: &adtb::Database<_>| {
            raised(|| {
                db.query_text("from u in users select u.id", &[], &options)
                    .map(|rows| rows.items.len())
            })
        };
        after.push(insert(1));
        after.push(read(&db));
        after.push(insert(2));
        after.push(read(&db.clone()));
        after.push(raised(|| db.begin(&TxnOptions::default()).map(drop)));
        after.push(raised(|| {
            txn.query_text(
                "from u in users select u.id",
                &[],
                &TxnCallOptions::default(),
            )
            .map(|rows| rows.len())
        }));
        after.push(raised(move || drop(txn)));
        after.push(raised(|| db.clone().close()));
        after.push(raised(move || drop(db)));
        task = completion(&rt, &queued);
    });
    assert_eq!(Outcome::Finished, outcome);
    assert_eq!(vec!["fatal I/O error: write: Failed".to_owned(); 9], after);
    assert_eq!(
        "Failed(Fatal { reason: Storage { detail: \"fatal I/O error: write: Failed\" } })",
        task
    );
}

#[test]
fn a_commit_whose_record_a_failed_log_batch_took_is_not_acknowledged() {
    let mut sim = Sim::new(5, Config::default());
    let logged = Arc::new(Mutex::new(Vec::new()));
    let held = Arc::new(Mutex::new(Vec::new()));
    let mut ids = Vec::new();
    let mut got = Vec::new();
    let outcome = sim.run(|rt| {
        let db = open::opened(&rt, open::FILE, &Log::new([APP]), &open::options(1));
        let (hook_rt, seen) = (rt.clone(), logged.clone());
        db.testing().on_step(move |step| {
            if step == Step::Logged {
                seen.lock().unwrap().push(hook_rt.current());
            }
        });
        db.query_text(
            "insert users { id: users.key(100) }",
            &[],
            &CallOptions::default(),
        )
        .expect("the insert reserving the keys below commits");
        let go = Arc::new(AtomicBool::new(false));
        let (hold_rt, seen, kept, set) = (rt.clone(), logged.clone(), held.clone(), go.clone());
        let holds = Action::Run(Box::new(move || {
            set.store(true, Ordering::SeqCst);
            let me = hold_rt.current();
            let others = || {
                let mut t: Vec<_> = seen
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|t| **t != me)
                    .map(|t| format!("{t:?}"))
                    .collect();
                t.sort();
                t.dedup();
                t
            };
            for _ in 0..2000 {
                if others().len() >= 2 {
                    break;
                }
                hold_rt.yield_now();
            }
            *kept.lock().unwrap() = others();
        }));
        rt.arm(Match::kinds([OpKind::Write, OpKind::Sync]).containing("-log/"));
        rt.plan(
            Plan::new()
                .at(0, holds)
                .at(2, Action::Fail(IoError::Failed)),
        );
        let insert = |db: &adtb::Database<SimRuntime>, k: u32| {
            let text = format!("insert users {{ id: users.key({k}) }}");
            raised(|| {
                db.query_text(&text, &[], &CallOptions::default())
                    .map(|rows| rows.items.len())
            })
        };
        let committers: Vec<_> = [2, 3]
            .into_iter()
            .map(|k| {
                let (db, wait_rt, go) = (db.clone(), rt.clone(), go.clone());
                let out = Arc::new(Mutex::new(String::new()));
                let put = out.clone();
                let t = rt.spawn("committer", move || {
                    while !go.load(Ordering::SeqCst) {
                        wait_rt.yield_now();
                    }
                    *put.lock().unwrap() = insert(&db, k);
                });
                (t, out)
            })
            .collect();
        ids = committers.iter().map(|(t, _)| format!("{t:?}")).collect();
        ids.sort();
        got.push(insert(&db, 1));
        for (t, out) in committers {
            rt.join(t);
            got.push(out.lock().unwrap().clone());
        }
        drop(raised(move || drop(db)));
    });
    assert_eq!(Outcome::Finished, outcome);
    assert_eq!(
        ids,
        *held.lock().unwrap(),
        "both committers logged their records into the next batch while the first was written"
    );
    let failed = "fatal I/O error: write: Failed".to_owned();
    assert_eq!(
        vec!["returned Ok(0)".to_owned(), failed.clone(), failed],
        got
    );
}

#[test]
fn a_failed_write_of_the_file_a_dump_restore_builds_fails_it_alone_and_leaves_nothing() {
    let mut sim = Sim::new(5, Config::default());
    let mut seen = None;
    let outcome = sim.run(|rt| {
        let db = open::opened(&rt, open::FILE, &Log::new([APP]), &open::options(1));
        let options = CallOptions::default();
        let text = |t: &str| {
            db.query_text(t, &[], &options)
                .map(|rows| rows.items.into_iter().map(api::sorted).collect::<Vec<_>>())
                .map_err(|e| format!("{e:?}"))
        };
        text("insert users { id: users.key(1) }").expect("the insert commits");
        text("dump to \"dm\"").expect("the dump is written");
        rt.arm(Match::kinds([OpKind::Write, OpKind::Sync]).containing("copy"));
        rt.plan(Plan::new().at(0, Action::Fail(IoError::Failed)));
        let archive = ArchiveTarget::path("dm").expect("a target path");
        let no_create = OpenOptions {
            create: None,
            ..open::options(1)
        };
        let restore = raised(|| {
            restore_in(
                rt.clone(),
                &archive,
                "copy",
                RestorePoint::Latest,
                &no_create,
            )
        });
        let insert = text("insert users { id: users.key(2) }");
        let read = text("from u in users select u.id");
        let close = db.close().map_err(|e| format!("{e:?}"));
        seen = Some((restore, insert, read, close));
    });
    assert_eq!(Outcome::Finished, outcome);
    let users = vec!["users.key(1)".to_owned(), "users.key(2)".to_owned()];
    let left = sim.files_where(&|path| path.starts_with("copy"));
    assert_eq!(0, left.len(), "{:?}", left.keys());
    let failed = r#"Fatal { reason: Storage { detail: "fatal I/O error: write: Failed" } }"#;
    assert_eq!(
        Some((
            format!("returned Err({failed})"),
            Ok(vec![]),
            Ok(vec![users]),
            Ok(())
        )),
        seen
    );
}

#[test]
fn a_panic_other_than_a_fatal_io_failure_ending_a_runtime_thread_ends_the_run() {
    let mut sim = Sim::new(7, Config::default());
    let after = Arc::new(AtomicBool::new(false));
    let a = after.clone();
    let run = catch_unwind(AssertUnwindSafe(|| {
        sim.run(move |rt| {
            let t = rt.spawn("panicking", || panic!("an engine invariant"));
            rt.join(t);
            a.store(true, Ordering::SeqCst);
        })
    }));
    let payload = run.expect_err("the panic ends the run");
    assert_eq!(
        Some("an engine invariant".to_owned()),
        adtb_store::panic_text(&*payload)
    );
    assert!(
        !after.load(Ordering::SeqCst),
        "the thread joining the panicked one ran on"
    );
}

#[test]
fn a_task_meeting_a_fatal_io_failure_on_a_worker_settles_as_it_and_another_database_serves_on() {
    let mut sim = Sim::new(5, Config::default());
    let mut seen = None;
    let outcome = sim.run(|rt| {
        let db = open::opened(&rt, open::FILE, &Log::new([APP]), &open::options(1));
        let other = open::opened(&rt, "other.adt", &Log::new([APP]), &open::options(1));
        let session = db
            .role_authority()
            .session("owner")
            .expect("the owner's session");
        let (hook_rt, workers) = (rt.clone(), Arc::new(Mutex::new(Vec::new())));
        let seen_by = workers.clone();
        db.testing().on_step(move |step| {
            if step == Step::Recording {
                seen_by.lock().unwrap().push(hook_rt.current());
            }
        });
        rt.arm(
            Match::kinds([OpKind::Write, OpKind::Sync])
                .prefixed("app.adt")
                .containing("-log/"),
        );
        rt.plan(Plan::new().at(0, Action::Fail(IoError::Failed)));
        let queued = session
            .submit_text(
                "insert users { id: users.key(1) }",
                &[],
                TaskOptions::default(),
            )
            .expect("the task is queued");
        let task = completion(&rt, &queued);
        let recorded_on = workers.lock().unwrap().clone();
        let options = CallOptions::default();
        let text = |t: &str| {
            other
                .query_text(t, &[], &options)
                .map(|rows| rows.items.into_iter().map(api::sorted).collect::<Vec<_>>())
                .map_err(|e| format!("{e:?}"))
        };
        let insert = text("insert users { id: users.key(2) }");
        let read = text("from u in users select u.id");
        let close = other.close().map_err(|e| format!("{e:?}"));
        let caller = raised(|| {
            db.query_text("from u in users select u.id", &[], &options)
                .map(|r| r.items.len())
        });
        let dropped = raised(move || drop(db));
        seen = Some((
            !recorded_on.is_empty() && recorded_on.iter().all(|t| *t != rt.current()),
            task,
            insert,
            read,
            close,
            caller,
            dropped,
        ));
    });
    assert_eq!(Outcome::Finished, outcome);
    assert_eq!(
        Some((
            true,
            "Failed(Fatal { reason: Storage { detail: \"fatal I/O error: write: Failed\" } })"
                .to_owned(),
            Ok(vec![]),
            Ok(vec![vec!["users.key(2)".to_owned()]]),
            Ok(()),
            "fatal I/O error: write: Failed".to_owned(),
            "fatal I/O error: write: Failed".to_owned(),
        )),
        seen
    );
}

#[test]
fn a_task_waiting_on_one_running_when_a_fatal_io_failure_lands_wakes_and_settles_as_it() {
    let mut sim = Sim::new(5, Config::default());
    let mut seen = None;
    let outcome = sim.run(|rt| {
        let db = open::opened(&rt, open::FILE, &Log::new([APP]), &open::options(2));
        let session = db
            .role_authority()
            .session("owner")
            .expect("the owner's session");
        let (held, go) = (Arc::new(Mutex::new(None)), Arc::new(AtomicBool::new(false)));
        let (hook_rt, h, g) = (rt.clone(), held.clone(), go.clone());
        let (caller, inserted) = (rt.current(), Arc::new(AtomicUsize::new(0)));
        db.testing().on_step(move |step| {
            let me = hook_rt.current();
            if step == Step::WriteInserted
                && me != caller
                && inserted.fetch_add(1, Ordering::SeqCst) == 1
            {
                *h.lock().unwrap() = Some(me);
                while !g.load(Ordering::SeqCst) {
                    hook_rt.yield_now();
                }
            }
        });
        let submit = |text: &str| {
            session
                .submit_text(text, &[], TaskOptions::default())
                .expect("the task is queued")
        };
        let first = submit("insert users { id: users.key(1) }\ninsert users { id: users.key(2) }");
        let mut holder = None;
        for _ in 0..10_000 {
            holder = *held.lock().unwrap();
            if holder.is_some() {
                break;
            }
            rt.yield_now();
        }
        let holder = holder.expect("the first task inserts its second row on a worker");
        let second = submit("insert users { id: users.key(1) }");
        let mut waited = false;
        for _ in 0..10_000 {
            waited = db.testing().waits_on(holder);
            if waited {
                break;
            }
            rt.yield_now();
        }
        rt.arm(
            Match::kinds([OpKind::Write, OpKind::Sync])
                .prefixed(open::FILE)
                .containing("-log/"),
        );
        rt.plan(Plan::new().at(0, Action::Fail(IoError::Failed)));
        let fatal = raised(|| {
            db.query_text(
                "insert users { id: users.key(3) }",
                &[],
                &CallOptions::default(),
            )
            .map(|rows| rows.items.len())
        });
        go.store(true, Ordering::SeqCst);
        let settled = [completion(&rt, &first), completion(&rt, &second)];
        let dropped = raised(move || drop(db));
        seen = Some((waited, fatal, settled, dropped));
    });
    assert_eq!(Outcome::Finished, outcome);
    let task = "Failed(Fatal { reason: Storage { detail: \"fatal I/O error: write: Failed\" } })";
    assert_eq!(
        Some((
            true,
            "fatal I/O error: write: Failed".to_owned(),
            [task.to_owned(), task.to_owned()],
            "fatal I/O error: write: Failed".to_owned(),
        )),
        seen
    );
}

#[test]
fn a_fatal_io_failure_ending_a_thread_the_program_spawned_ends_the_run() {
    let mut sim = Sim::new(5, Config::default());
    let run = catch_unwind(AssertUnwindSafe(|| {
        sim.run(|rt| {
            let db = open::opened(&rt, open::FILE, &Log::new([APP]), &open::options(1));
            rt.arm(Match::kinds([OpKind::Write, OpKind::Sync]).containing("-log/"));
            rt.plan(Plan::new().at(0, Action::Fail(IoError::Failed)));
            let program = rt.spawn("program", move || {
                let got = db
                    .query_text(
                        "insert users { id: users.key(1) }",
                        &[],
                        &CallOptions::default(),
                    )
                    .map(|rows| rows.items.len());
                panic!("the insert returned {got:?}");
            });
            rt.join(program);
        })
    }));
    let payload = run.expect_err("the failure ends the run");
    assert_eq!(
        Some("fatal I/O error: write: Failed".to_owned()),
        payload.downcast_ref::<FatalIo>().map(ToString::to_string)
    );
}

const CHURNED: &str = r"module app
add module app
add type User = { id: Key users, n: I64, t: Text }
add relation users : User key id generate sequence
";

/// The inserts a run makes at most before a failure stops its database.
const STEPS: u32 = 60;

/// What a run whose maintenance thread met a fatal I/O failure left.
struct Halted {
    /// The keys whose inserts returned.
    acked: Vec<u32>,
    /// The key of the insert that raised the failure instead, if one did.
    refused: Option<u32>,
    /// What each call after the stop raised or returned.
    after: Vec<String>,
    /// The keys a reopen reads.
    reopened: Vec<u32>,
    /// The failure struck an op of the thread.
    struck: bool,
}

/// Insert a row and rewrite every row each step, with the scrub, the background vacuum and the
/// checkpointer running, until a write or force of the thread named `thread` fails, then call
/// the database again, drop it and reopen it.
fn halt_on(seed: u64, thread: &str) -> Halted {
    let mut sim = Sim::new(seed, Config::default());
    let mut halted = None;
    let outcome = sim.run(|rt| {
        let options = OpenOptions {
            pool_bytes: Some(32 * 8192),
            testing: adtb::testing::Knobs::default()
                .with_segment_size(64 * 1024)
                .with_checkpoint_every(16 * 1024)
                .with_sweep_lag(4),
            ..open::options(1)
        };
        let log = Log::new([CHURNED]);
        let db = open::opened(&rt, open::FILE, &log, &options);
        api::results(
            &db,
            "set setting ScrubInterval = { every: Some { value: 1ms } }",
        );
        api::results(&db, "set setting VacuumBudget = { io: 1.0, cpu: 1.0 }");
        let session = db
            .role_authority()
            .session("owner")
            .expect("the owner's session");
        rt.arm(Match::kinds([OpKind::Write, OpKind::Sync]).on_thread(thread));
        rt.plan(Plan::new().at(0, Action::Fail(IoError::Failed)));
        let (mut acked, mut refused, mut failure) = (Vec::new(), None, None);
        for k in 1..=STEPS {
            let text = format!(
                "insert users {{ id: users.key({k}), n: 0, t: \"{}\" }}",
                "x".repeat(4000)
            );
            let run = catch_unwind(AssertUnwindSafe(|| {
                db.query_text(&text, &[], &CallOptions::default())
            }));
            match run {
                Ok(Ok(_)) => acked.push(k),
                Ok(Err(e)) => panic!("seed {seed}: insert {k} on {thread} returned {e:?}"),
                Err(p) => match p.downcast::<FatalIo>() {
                    Ok(f) => {
                        refused = Some(k);
                        failure = Some(f.to_string());
                        break;
                    }
                    Err(p) => panic::resume_unwind(p),
                },
            }
            let churn = "update u in users set User { u with n: u.n + 1 }";
            if let Err(p) = catch_unwind(AssertUnwindSafe(|| {
                db.query_text(churn, &[], &CallOptions::default())
            })) {
                failure = p.downcast_ref::<FatalIo>().map(ToString::to_string);
                break;
            }
            common::sleep(&rt, Duration::from_millis(20));
        }
        let failure = failure.unwrap_or_else(|| panic!("seed {seed}: {thread} met no failure"));
        let after = vec![
            raised(|| {
                db.query_text("from u in users select u.id", &[], &CallOptions::default())
                    .map(|r| r.items.len())
            }),
            raised(|| db.begin(&TxnOptions::default()).map(drop)),
            raised(|| {
                session
                    .submit_text("from u in users select u.id", &[], TaskOptions::default())
                    .map(drop)
            }),
            raised(move || drop(db)),
        ];
        let struck = rt.numbered().struck().is_some();
        let db = open::opened(&rt, open::FILE, &log, &open::options(1));
        let mut reopened: Vec<u32> = api::query(&db, "from u in users select value(u.id)")
            .iter()
            .map(|r| r.parse().expect("a key"))
            .collect();
        reopened.sort_unstable();
        db.close().expect("the reopened database closes");
        halted = Some((
            failure,
            Halted {
                acked,
                refused,
                after,
                reopened,
                struck,
            },
        ));
    });
    assert_eq!(Outcome::Finished, outcome, "seed {seed}: {thread}");
    let (failure, halted) = halted.expect("the run ended");
    assert_eq!(vec![failure; 4], halted.after, "seed {seed}: {thread}");
    halted
}

#[test]
fn a_fatal_io_failure_on_a_maintenance_thread_stops_its_database_and_loses_no_acknowledged_commit()
{
    silence_fatal_panics();
    let mut acked = 0;
    for thread in ["background", "vacuum", "checkpoint"] {
        let mut struck = 0;
        for seed in sweep(0..2) {
            let h = halt_on(seed, thread);
            let missing: Vec<_> = h.acked.iter().filter(|k| !h.reopened.contains(k)).collect();
            assert_eq!(
                Vec::<&u32>::new(),
                missing,
                "seed {seed}: {thread}: acknowledged and lost"
            );
            let unknown: Vec<_> = (h.reopened.iter())
                .filter(|k| !h.acked.contains(k) && h.refused != Some(**k))
                .collect();
            assert_eq!(
                Vec::<&u32>::new(),
                unknown,
                "seed {seed}: {thread}: never inserted"
            );
            struck += usize::from(h.struck);
            acked += h.acked.len();
        }
        assert!(
            struck >= 1,
            "{thread}: a failure struck its op in {struck} runs, under 1"
        );
    }
    assert!(
        acked >= 1,
        "{acked} acknowledged commits read back, under 1"
    );
}

/// A lock its drop takes.
struct TakesAtDrop<'a>(&'a Lock<u32>, &'a SimRuntime);

impl Drop for TakesAtDrop<'_> {
    fn drop(&mut self) {
        *self.0.lock(self.1) += 1;
    }
}

#[test]
fn a_thread_that_unwinds_past_a_lock_another_holds_waits_until_it_is_released() {
    for seed in sweep(0..8) {
        let mut sim = Sim::new(seed, Config::default());
        let outcome = sim.run(|rt| {
            let held = Arc::new(Lock::new(0));
            let (theirs, rt2) = (held.clone(), rt.clone());
            let taken = Arc::new(AtomicBool::new(false));
            let seen = taken.clone();
            let holder = rt.spawn("holder", move || {
                let mut guard = theirs.lock(&rt2);
                seen.store(true, Ordering::SeqCst);
                for _ in 0..20 {
                    rt2.yield_now();
                }
                *guard += 10;
            });
            while !taken.load(Ordering::SeqCst) {
                rt.yield_now();
            }
            let unwound = catch_unwind(AssertUnwindSafe(|| {
                let _takes = TakesAtDrop(&held, &rt);
                assert_eq!(None, held.try_lock().map(|n| *n), "seed {seed}: held");
                panic::resume_unwind(Box::new("unwinds"));
            }));
            let payload = unwound.expect_err("the closure unwinds");
            assert_eq!(Some(&"unwinds"), payload.downcast_ref(), "seed {seed}");
            assert_eq!(11, *held.lock(&rt), "seed {seed}");
            rt.join(holder);
        });
        assert_eq!(Outcome::Finished, outcome, "seed {seed}");
    }
}

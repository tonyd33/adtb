//! The reads of `sys::sessions` and `sys::calls` beside the calls they show: a read in progress
//! holds back no call or commit, and no call of a session runs once a terminate has ended it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use adtb::runtime::Threads;
use adtb::testing::Step;
use adtb::{Error, Log, RejectReason, RoleSession, TaskOptions};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::api::{query, results};
use adtb_simkit::open::{FILE, opened, options};
use adtb_testkit::process::run;

use crate::server_files::finish;

const SHOP: &str = r"module shop
add module shop
add type Item = { n: I64 }
add relation items : Item key n
";

fn call(rt: &SimRuntime, s: &RoleSession<SimRuntime>, text: &str) -> Result<Vec<String>, Error> {
    let task = s.submit_text(text, &[], TaskOptions::default())?;
    finish(rt, &task)
}

/// A read of `sys::sessions` and one of `sys::calls`, each paused after it took the calls it
/// shows, wait while another thread submits a role call that inserts and commits it. Each read
/// shows what stood when it took its calls, and the commits are both there after.
#[test]
fn a_read_of_sessions_and_calls_in_progress_holds_back_no_submit_or_commit() {
    let mut sim = Sim::new(811, Config::default());
    run(&mut sim, |rt| {
        let db = opened(&rt, FILE, &Log::new([SHOP]), &options(2));
        let owner = db.role_authority().session("owner").expect("a session");
        let asked = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicUsize::new(0));
        let writer = {
            let (rt2, asked, done) = (rt.clone(), asked.clone(), done.clone());
            rt.spawn("writer", move || {
                for n in 1..=2 {
                    while asked.load(Ordering::Acquire) < n {
                        rt2.yield_now();
                    }
                    let text = format!("insert items {{ n: {n} }}");
                    call(&rt2, &owner, &text).expect("the insert commits");
                    done.store(n, Ordering::Release);
                }
            })
        };
        let paused = Arc::new(Mutex::new(Vec::new()));
        {
            let (rt2, asked, done, paused) = (rt.clone(), asked, done, paused.clone());
            db.testing().on_step(move |s| {
                if s == Step::ActivityRead {
                    let n = asked.fetch_add(1, Ordering::AcqRel) + 1;
                    while done.load(Ordering::Acquire) < n {
                        rt2.yield_now();
                    }
                    paused.lock().expect("unpoisoned").push(n);
                }
            });
        }
        let sessions = query(&db, "from s in sys::sessions select s.id");
        let calls = query(&db, "from c in sys::calls select c.id");
        db.testing().on_step(|_| {});
        rt.join(writer);
        assert_eq!(vec![1, 2], *paused.lock().expect("unpoisoned"));
        assert_eq!(
            vec!["sessions.key(1)", "sessions.key(2)", "sessions.key(3)"],
            sessions
        );
        assert_eq!(Vec::<String>::new(), calls);
        assert_eq!(vec!["1", "2"], query(&db, "from i in items select i.n"));
        db.close().expect("the database closes");
    });
}

/// The bound of the race's sweep: twice the most turns one side yields before the other starts.
const MAX_TURNS: u64 = 120;

/// A terminate of a session races a call of it, the terminating thread or the submitting one
/// yielding each number of turns first. The call is refused at its submit with `Terminated`, or
/// is among the calls the terminate returns and fails with `Terminated`. Both are reached.
#[test]
fn a_call_racing_a_terminate_of_its_session_never_runs_past_it() {
    let mut sim = Sim::new(812, Config::default());
    let (refused, stopped) = run(&mut sim, |rt| {
        let db = opened(&rt, FILE, &Log::new([SHOP]), &options(2));
        results(
            &db,
            "insert items from (from n in [1, 2, 3] select { n: n })",
        );
        let (mut refused, mut stopped) = (0, 0);
        let mut turns = 0;
        while turns <= MAX_TURNS {
            let owner = db.role_authority().session("owner").expect("a session");
            let victim = db.role_authority().session("owner").expect("a session");
            let key = (query(&db, "from s in sys::sessions select s.id").iter())
                .filter_map(|k| {
                    k.strip_prefix("sessions.key(")?
                        .strip_suffix(')')?
                        .parse::<u64>()
                        .ok()
                })
                .max()
                .expect("the victim's session");
            let got = Arc::new(Mutex::new(Vec::new()));
            let terminator = {
                let (rt2, got) = (rt.clone(), got.clone());
                rt.spawn("terminator", move || {
                    for _ in 0..turns / 2 * (1 - turns % 2) {
                        rt2.yield_now();
                    }
                    *got.lock().expect("unpoisoned") = call(
                        &rt2,
                        &owner,
                        &format!("terminate session sys::sessions.key({key})"),
                    )
                    .expect("the terminate runs");
                })
            };
            for _ in 0..turns / 2 * (turns % 2) {
                rt.yield_now();
            }
            let task =
                victim.submit_text("from i in items select i.n", &[], TaskOptions::default());
            rt.join(terminator);
            let ended = got.lock().expect("unpoisoned").clone();
            match task {
                Err(e) => {
                    assert_terminated(&e, turns);
                    assert_eq!(Vec::<String>::new(), ended, "turn {turns}");
                    refused += 1;
                }
                Ok(task) => {
                    let id = task.call().expect("a role call has a key");
                    match finish(&rt, &task) {
                        Err(e) => {
                            assert_terminated(&e, turns);
                            assert_eq!(vec![format!("Record([Int({id})])")], ended);
                            stopped += 1;
                        }
                        Ok(rows) => {
                            assert_eq!(vec!["Int(1)", "Int(2)", "Int(3)"], rows, "turn {turns}");
                            assert_eq!(Vec::<String>::new(), ended, "turn {turns}");
                        }
                    }
                }
            }
            turns += 1;
        }
        db.close().expect("the database closes");
        (refused, stopped)
    });
    assert!(refused >= 1, "no call was refused at its submit");
    assert!(stopped >= 1, "no call was stopped by the terminate");
}

fn assert_terminated(e: &Error, turns: u64) {
    match e {
        Error::Rejected {
            reason: RejectReason::Terminated,
        } => {}
        other => panic!("turn {turns}: {other:?}"),
    }
}

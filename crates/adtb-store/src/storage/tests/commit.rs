//! The commit path of the log: group commit, the order of acknowledgements, safe snapshot markers,
//! the pool's bounds and a failed create of the log.

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb_sim::{Action, Config, Ledger, Match, Outcome, Plan, Sim, SimRuntime};
use adtb_sys::fatal::contain;
use adtb_testkit::process::finished;

use crate::runtime::{Clock, Entropy, Io, IoError, Op, OpKind, Runtime, Threads};
use crate::storage::verify::LoggedMarker;
use crate::storage::{Lsn, Options, PageKind, Pager, Position};
use crate::test_world as harness;
use crate::testing::Probe;

fn options() -> Options {
    Options {
        segment_size: 64 * 1024,
        max_pages: 1024,
        ..harness::options(16)
    }
}

fn create(sim: &mut Sim) {
    finished(sim, |rt| {
        Pager::create(rt, &options()).expect("create");
    });
}

/// What the committers saw, outside the simulated process.
#[derive(Default)]
struct Seen {
    next: u64,
    /// Every event in the order it happened: a commit begun, or acknowledged at a position.
    events: Vec<(u64, Option<Position>)>,
}

/// Commit `per_thread` transactions from each of `threads` threads, each acknowledged once
/// `wait_durable` returns.
fn committers(
    rt: &SimRuntime,
    pager: &Pager<SimRuntime>,
    ledger: &Ledger,
    seen: &Arc<Mutex<Seen>>,
    threads: usize,
    per_thread: usize,
) {
    let workers: Vec<_> = (0..threads)
        .map(|i| {
            let (pager, ledger, seen, rt2) =
                (pager.clone(), ledger.clone(), seen.clone(), rt.clone());
            rt.spawn(&format!("committer {i}"), move || {
                for _ in 0..per_thread {
                    let xid = {
                        let mut s = seen.lock().unwrap();
                        s.next += 1;
                        let xid = s.next;
                        s.events.push((xid, None));
                        xid
                    };
                    ledger.submit(xid);
                    let lsn = pager.commit(xid, &[], |_| {}).unwrap();
                    let at = pager.wait_durable(lsn);
                    assert_eq!(lsn, at.lsn);
                    assert!(
                        Probe::of(&pager).durable() > lsn,
                        "acknowledged before it was durable"
                    );
                    ledger.acknowledge(xid);
                    seen.lock().unwrap().events.push((xid, Some(at)));
                    if rt2.next_u64().is_multiple_of(3) {
                        rt2.yield_now();
                    }
                }
            })
        })
        .collect();
    for w in workers {
        rt.join(w);
    }
}

#[test]
fn concurrent_commits_share_batches() {
    let mut sim = Sim::new(1, Config::default());
    create(&mut sim);
    let ledger = Ledger::new();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let (batches, commits) = {
        let mut out = (0, 0);
        finished(&mut sim, |rt| {
            let (pager, _) = Pager::open(rt.clone(), &options()).unwrap();
            let before = pager.batches();
            committers(&rt, &pager, &ledger, &seen, 8, 25);
            out = (pager.batches() - before, 8 * 25);
        });
        out
    };
    assert!(
        batches * 2 <= commits,
        "{batches} batches for {commits} commits: commits are not grouped"
    );
}

#[test]
fn a_commit_acknowledged_before_another_begins_has_the_earlier_position() {
    let mut sim = Sim::new(2, Config::default());
    create(&mut sim);
    let ledger = Ledger::new();
    let seen = Arc::new(Mutex::new(Seen::default()));
    finished(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt.clone(), &options()).unwrap();
        committers(&rt, &pager, &ledger, &seen, 6, 20);
    });
    let events = &seen.lock().unwrap().events;
    let position = |x: u64| {
        events
            .iter()
            .find_map(|(y, p)| (*y == x).then_some(*p).flatten())
            .unwrap()
    };
    let mut acked: Vec<u64> = Vec::new();
    let mut pairs = 0;
    for (x, p) in events {
        match p {
            None => {
                let later = position(*x);
                for &a in &acked {
                    assert!(position(a) < later, "{x} began after {a} was acknowledged");
                    pairs += 1;
                }
            }
            Some(at) => {
                assert_eq!(1, at.epoch);
                acked.push(*x);
            }
        }
    }
    assert!(pairs > 1000, "{pairs} ordered pairs");
}

#[test]
#[should_panic(expected = "no record was appended")]
fn waiting_for_a_record_never_appended_panics() {
    let mut sim = Sim::new(4, Config::default());
    create(&mut sim);
    sim.run(|rt| {
        let (pager, _) = Pager::open(rt, &options()).unwrap();
        pager.wait_durable(Lsn::from_raw(u64::MAX / 2));
    });
}

/// Waiters asleep behind a leader whose force of the log fails each raise the leader's failure.
#[test]
fn a_leader_whose_force_fails_wakes_its_waiters_to_raise_the_failure() {
    const WAITERS: usize = 3;
    let config = Config {
        latency: (Duration::from_millis(1), Duration::from_millis(2)),
        ..Config::default()
    };
    let mut sim = Sim::new(6, config);
    create(&mut sim);
    finished(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt.clone(), &options()).unwrap();
        let forces = Match::kind(OpKind::Sync).containing("-log/");
        rt.plan(Plan::new().rule(forces, Action::Fail(IoError::Failed)));
        let ended = Arc::new(Mutex::new(Vec::new()));
        let start = |name: &str, xid| {
            let (pager, rt2, ended) = (pager.clone(), rt.clone(), ended.clone());
            rt.spawn(name, move || {
                let lsn = pager.commit(xid, &[], |_| {}).unwrap();
                let from = rt2.now();
                let got = contain(AssertUnwindSafe(|| pager.wait_durable(lsn)));
                let got = got.map_err(|failure| failure.cause());
                ended.lock().unwrap().push((from, rt2.now(), got));
            })
        };
        let mut threads = vec![start("leader", 1)];
        let mut io = rt.io();
        io.submit(Op::Timer {
            at: rt.now() + Duration::from_micros(500),
        });
        while io.poll().is_none() {
            rt.park();
        }
        threads.extend((0..WAITERS).map(|i| start("waiter", 2 + i as u64)));
        for t in threads {
            rt.join(t);
        }
        let ended = ended.lock().unwrap();
        let led = ended[0].1;
        for (from, _, got) in ended.iter() {
            assert_eq!(Err(IoError::Failed), *got);
            assert!(*from < led, "a wait began after the force failed");
        }
        assert_eq!(1 + WAITERS, ended.len());
    });
}

#[test]
fn safe_snapshot_markers_are_logged_in_order_and_survive_a_crash() {
    let mut sim = Sim::new(5, Config::default());
    create(&mut sim);
    let mut logged = Vec::new();
    sim.crash_at(sim.now() + Duration::from_secs(1));
    let outcome = sim.run(|rt| {
        let (pager, _) = Pager::open(rt.clone(), &options()).unwrap();
        for i in 0..5u64 {
            let lsn = pager.commit(10 + i, &[], |_| {}).unwrap();
            let at = pager.wait_durable(lsn);
            let snapshot = vec![i as u8; 3 + i as usize];
            let marker = pager.log_safe_snapshot(at, &snapshot);
            assert!(marker > lsn, "a marker follows the commit it covers");
            logged.push(LoggedMarker {
                lsn: marker,
                at,
                snapshot,
            });
        }
        let last = logged.last().unwrap().lsn;
        pager.wait_durable(last);
        let mut io = rt.io();
        let at = rt.now() + Duration::from_secs(10);
        io.submit(Op::Timer { at });
        loop {
            rt.park();
        }
    });
    assert_eq!(Outcome::Crashed, outcome);
    let found = {
        let mut out = Vec::new();
        finished(&mut sim, |rt| {
            let (pager, _) = Pager::open(rt, &options()).unwrap();
            out = pager.verify().safe_snapshots;
        });
        out
    };
    assert_eq!(logged, found);
}

fn sized(threads: usize, pool_frames: usize) -> Options {
    Options {
        threads,
        pool_frames,
        ..options()
    }
}

#[test]
fn a_pool_serves_five_frames_per_thread_and_an_open_with_fewer_panics() {
    let mut sim = Sim::new(8, Config::default());
    create(&mut sim);
    finished(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt, &sized(4, 20)).unwrap();
        assert_eq!(4, pager.max_threads());
    });
    let mut sim = Sim::new(7, Config::default());
    create(&mut sim);
    let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
        sim.run(|rt| drop(Pager::open(rt, &sized(4, 19))));
    }));
    let payload = caught.expect_err("an open of 19 frames for 4 threads panics");
    assert_eq!(
        Some("a pool of 19 frames serves at most 3 threads, not 4".to_owned()),
        crate::panic_text(payload.as_ref())
    );
}

#[test]
#[should_panic(expected = "the pool is stalled")]
fn a_pool_every_frame_of_which_stays_latched_reports_a_stall() {
    let mut sim = Sim::new(9, Config::default());
    create(&mut sim);
    let options = Options {
        stall_after: Duration::from_millis(5),
        ..sized(1, 5)
    };
    sim.run(move |rt| {
        let (pager, _) = Pager::open(rt.clone(), &options).unwrap();
        let pages: Vec<_> = (0..6)
            .map(|_| pager.allocate(1, PageKind::HeapSlotted, 1).unwrap())
            .collect();
        let latched = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (p, first, rt2, flag) = (
            pager.clone(),
            pages[..3].to_vec(),
            rt.clone(),
            latched.clone(),
        );
        let holder = rt.spawn("holder", move || {
            let _held: Vec<_> = first.iter().map(|&pid| p.exclusive(pid).unwrap()).collect();
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            for _ in 0..100_000 {
                rt2.yield_now();
            }
        });
        while !latched.load(std::sync::atomic::Ordering::SeqCst) {
            rt.yield_now();
        }
        let _held: Vec<_> = pages[3..5]
            .iter()
            .map(|&pid| pager.exclusive(pid).unwrap())
            .collect();
        pager.read(pages[5]).unwrap();
        rt.join(holder);
    });
}

#[test]
fn a_failed_create_of_the_log_ends_the_process_with_its_cause() {
    let mut sim = Sim::new(32, Config::default());
    let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
        sim.run(|rt| {
            rt.arm(Match::kind(OpKind::CreateNew).containing("-log/"));
            rt.plan(Plan::new().at(0, Action::Fail(IoError::Failed)));
            drop(Pager::create(rt, &options()));
        })
    }));
    let struck = sim.numbered().struck().map(adtb_sim::Struck::kind);
    assert_eq!(Some(OpKind::CreateNew), struck, "the failure fired");
    let payload = caught.expect_err("the failed create ends the process");
    let cause = payload
        .downcast_ref::<crate::runtime::FatalIo>()
        .map(crate::runtime::FatalIo::cause);
    assert_eq!(Some(IoError::Failed), cause);
}

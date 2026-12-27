use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use super::super::page::HeapPage;
use crate::heap::{FieldType, Heap};
use crate::key::{Scalar, Tid, Value};
use crate::mvcc::{Fate, Writers, Xid};
use crate::runtime::{Clock, Threads};
use crate::storage::{Pager, Pid};
use crate::verify::{Finding, verify_store};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_store::storage::Options;
use adtb_store::test_world::options;

struct Db {
    pager: Pager<SimRuntime>,
    heap: Heap,
}

/// The seeds and page pairs of [`emptying_a_page_beside_a_settle_of_its_neighbours_entry_finishes`].
const VACATE_SEEDS: u64 = 16;
const VACATE_PAIRS: usize = 8;

/// The simulated time a pair of prunes takes at most before the search calls it deadlocked.
const VACATE_BOUND: Duration = Duration::from_millis(200);

/// Returns a row of which a page holds four, inline.
fn wide_row(key: i64) -> Vec<Value> {
    vec![Value::I64(key), Value::Bytes(vec![key as u8; 900])]
}

/// Prune every deleted version from page `pid` of `db`'s heap, dead slots first.
fn prune_deleted(db: &Db, pid: Pid) {
    let judge = |w: &Writers| {
        Ok(match w.deleter() {
            Some(_) => Fate::Remove,
            None => Fate::Keep,
        })
    };
    let dead = db.heap.dead_slots(&db.pager, pid, judge).unwrap();
    db.heap.prune(&db.pager, pid, judge, &dead, false).unwrap();
}

#[test]
fn emptying_a_page_beside_a_settle_of_its_neighbours_entry_finishes() {
    let mut raced = 0;
    for seed in 0..VACATE_SEEDS {
        let mut sim = Sim::new(
            seed,
            Config {
                switch_rate: 0.5,
                ..Config::default()
            },
        );
        let rounds = adtb_testkit::process::run(&mut sim, |rt| {
            let options = Options {
                threads: 5,
                ..options(64)
            };
            let pager = Pager::create(rt.clone(), &options).expect("create");
            let row = [Scalar::I64, Scalar::Bytes].map(FieldType::Scalar).into();
            let heap = Heap::create_with_fanout(&pager, 10, 9, row, 2).unwrap();
            let mut on: Vec<(Pid, Vec<Tid>)> = Vec::new();
            for key in 0.. {
                if on.len() > 2 * VACATE_PAIRS {
                    break;
                }
                let tid = heap
                    .insert(&pager, Xid::from_raw(1), &wide_row(key))
                    .unwrap();
                let pid = Pid::of(tid);
                match on.last_mut() {
                    Some((p, tids)) if *p == pid => tids.push(tid),
                    _ => on.push((pid, vec![tid])),
                }
            }
            let db = Arc::new(Db { pager, heap });
            let mut overlapped = 0;
            for pair in on.chunks(2).take(VACATE_PAIRS) {
                let [(emptied, gone), (roomier, thinned)] = pair else {
                    unreachable!("chunks of two")
                };
                let leaf = |pid: Pid| {
                    let page = db.pager.read(pid).unwrap();
                    let position = HeapPage::any(&page).unwrap().position();
                    db.heap.space().leaf_of(&db.pager, position).unwrap()
                };
                let shared = leaf(*emptied);
                assert!(
                    shared.is_some(),
                    "seed {seed}: {emptied:?} has a level-0 page"
                );
                assert_eq!(
                    shared,
                    leaf(*roomier),
                    "seed {seed}: {emptied:?} and {roomier:?} share a level-0 page"
                );
                for &t in gone.iter().chain(&thinned[..1]) {
                    db.heap
                        .delete(&db.pager, t, Xid::from_raw(2))
                        .kept(&crate::heap::Tested)
                        .unwrap()
                        .unchecked(&crate::heap::Tested);
                }
                let started = Arc::new(AtomicUsize::new(0));
                let finished = Arc::new(AtomicUsize::new(0));
                let beside = Arc::new(AtomicBool::new(false));
                let start = rt.now();
                let spawn = |pid: Pid| {
                    let (db, started, finished, beside) = (
                        db.clone(),
                        started.clone(),
                        finished.clone(),
                        beside.clone(),
                    );
                    rt.spawn("pruner", move || {
                        started.fetch_add(1, Ordering::Relaxed);
                        prune_deleted(&db, pid);
                        if finished.fetch_add(1, Ordering::Relaxed) == 0
                            && started.load(Ordering::Relaxed) == 2
                        {
                            beside.store(true, Ordering::Relaxed);
                        }
                    })
                };
                let a = spawn(*emptied);
                let b = spawn(*roomier);
                while finished.load(Ordering::Relaxed) < 2 {
                    assert!(
                        rt.now().saturating_since(start) < VACATE_BOUND,
                        "seed {seed}: pruning pages {emptied:?} and {roomier:?} deadlocked"
                    );
                    rt.yield_now();
                }
                rt.join(a);
                rt.join(b);
                overlapped += usize::from(beside.load(Ordering::Relaxed));
                assert!(
                    !db.heap.pages(&db.pager).unwrap().contains(emptied),
                    "seed {seed}: {emptied:?} left the heap"
                );
                assert_eq!(
                    Vec::<Finding>::new(),
                    verify_store(&db.pager, &db.heap).findings,
                    "seed {seed}"
                );
            }
            overlapped
        });
        raced += rounds;
    }
    assert!(raced > 0, "no pair of prunes ran at once");
}

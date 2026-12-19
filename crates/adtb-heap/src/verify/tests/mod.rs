use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::{Arc, Mutex};

use crate::mvcc::{Begun, Status, Transactions, Xid};
use crate::test_world::recovery::verify_after_crash;
use crate::testing::TxnProbe;
use crate::verify::Inventory;
use adtb_sim::{Config, Fate, Finding, Ledger, Recovered, Sim, SimRuntime};
use adtb_store::storage::{Edit, HEADER_LEN, PageKind, Pager, Pid};
use adtb_store::test_world::options;
use adtb_sys::runtime::Faults;
use adtb_testkit::crash::{Reopened, Rounds, crash_loop};
use adtb_testkit::entropy::below;
use adtb_testkit::process::run;
use adtb_testkit::seeds::{share, sweep};

mod scrub;
mod structure;

const FRAMES: usize = 6;

/// Create a database with a commit log and `heap_pages` scratch pages, returning their ids.
fn setup(sim: &mut Sim, heap_pages: usize) -> (Pid, Vec<Pid>) {
    run(sim, |rt| {
        let pager = Pager::create(rt.clone(), &options(FRAMES)).expect("create");
        let txns = Transactions::create(rt, &pager).expect("commit log");
        let pages = (0..heap_pages)
            .map(|_| {
                pager
                    .allocate(1, PageKind::HeapSlotted, 7)
                    .expect("allocate")
            })
            .collect();
        pager.flush_log();
        (txns.commit_log().root(), pages)
    })
}

/// What the client knows, kept outside the simulated process so it survives crashes.
#[derive(Default)]
struct World {
    /// Every id the database handed out, in order.
    assigned: Vec<Xid>,
}

#[derive(Debug, Default)]
struct Report {
    statuses: BTreeMap<Xid, Status>,
    findings: Vec<adtb_store::storage::Finding>,
    /// What the whole-file `verify` finds, leaked pages freed first.
    structure: Vec<String>,
    /// Each way the commit log disagrees with the log's commit records or the ids handed out.
    problems: Vec<String>,
}

impl Recovered for Report {
    fn committed(&self) -> BTreeSet<u64> {
        self.statuses
            .iter()
            .filter(|(_, s)| **s == Status::Committed)
            .map(|(x, _)| x.get())
            .collect()
    }

    fn verify(&self) -> Vec<Finding> {
        self.findings
            .iter()
            .map(|f| format!("{f:?}"))
            .chain(self.structure.iter().cloned())
            .map(|at| Finding {
                kind: adtb_sim::FindingKind::Structure,
                at,
            })
            .chain(self.problems.iter().map(|at| Finding {
                kind: adtb_sim::FindingKind::Logic,
                at: at.clone(),
            }))
            .collect()
    }
}

impl Reopened for Report {}

fn workload(rt: SimRuntime, root: Pid, pages: &[Pid], ledger: &Ledger, world: &Mutex<World>) {
    let Ok((pager, _)) = Pager::open(rt.clone(), &options(FRAMES)) else {
        return;
    };
    let txns = Transactions::open(rt.clone(), &pager, root).expect("open the commit log");
    let mut unacked: Vec<Xid> = Vec::new();
    let mut guards: BTreeMap<Xid, Begun> = BTreeMap::new();
    for _ in 0..4000 {
        match below(&rt, 12) {
            0..=3 => {
                let begun = txns.begin(&pager).expect("begin");
                let x = begun.xid();
                let mut w = world.lock().unwrap();
                assert!(
                    w.assigned.last().is_none_or(|&l| l < x),
                    "{x:?} assigned after {:?}",
                    w.assigned.last()
                );
                w.assigned.push(x);
                guards.insert(x, begun);
            }
            4 | 5 if !txns.running().is_empty() => {
                let running: Vec<Xid> = txns.running().iter().copied().collect();
                let x = running[below(&rt, running.len())];
                let pid = pages[below(&rt, pages.len())];
                let at = HEADER_LEN + below(&rt, 400) * 8;
                pager
                    .change(&[(
                        pid,
                        vec![Edit {
                            offset: at as u32,
                            bytes: x.get().to_le_bytes().to_vec(),
                        }],
                    )])
                    .expect("write");
            }
            6 | 7 if !txns.running().is_empty() => {
                let running: Vec<Xid> = txns.running().iter().copied().collect();
                let x = running[below(&rt, running.len())];
                ledger.submit(x.get());
                let begun = guards.remove(&x).expect("a running id has its guard");
                if below(&rt, 4) == 0 {
                    txns.abort(&pager, begun).expect("abort");
                    ledger.abort(x.get());
                } else {
                    txns.commit(&pager, begun).expect("commit").done();
                    unacked.push(x);
                }
            }
            8 => {
                pager.flush_log();
                for x in unacked.drain(..) {
                    ledger.acknowledge(x.get());
                }
            }
            9 => {
                pager.flush_pages(1 + below(&rt, 3));
            }
            10 if below(&rt, 4) == 0 => pager.checkpoint(),
            _ => {}
        }
    }
}

fn inspect(rt: SimRuntime, root: Pid, pages: &[Pid], assigned: &[Xid]) -> Report {
    let (pager, _) = Pager::open(rt.clone(), &options(FRAMES)).expect("open");
    let txns = Transactions::open(rt, &pager, root).expect("open the commit log");
    let statuses: BTreeMap<Xid, Status> = assigned
        .iter()
        .map(|&x| (x, txns.status_tested(&pager, x).expect("status")))
        .collect();
    let v = pager.verify();
    let inventory = Inventory {
        transactions: Some(&txns),
        pages: pages.to_vec(),
        ..Inventory::default()
    };
    let structure = verify_after_crash(&pager, &inventory);
    let logged: BTreeSet<u64> = v.commits.into_iter().collect();
    let mut problems = Vec::new();
    for (&x, &s) in &statuses {
        if s == Status::InProgress {
            problems.push(format!("{x:?} is still in progress"));
        }
        if (s == Status::Committed) != logged.contains(&x.get()) {
            problems.push(format!(
                "{x:?} reads {s:?} against the log's commit records"
            ));
        }
    }
    let next = TxnProbe::of(&txns).next_xid();
    if let Some(&last) = assigned.last()
        && next <= last
    {
        problems.push(format!("next id {next:?} after {last:?}"));
    }
    Report {
        statuses,
        findings: v.findings,
        structure,
        problems,
    }
}

/// Returns how many of `rounds` runs of a random workload under `faults` crashed, and how many of
/// its commits the ledger acknowledged.
#[must_use]
fn crash_rounds(seed: u64, faults: Faults, rounds: usize) -> (usize, usize) {
    let mut sim = Sim::new(seed, Config::default());
    let (root, pages) = setup(&mut sim, 6);
    let world = Arc::new(Mutex::new(World::default()));
    let rounds = Rounds::new(rounds, 400, 40_000);
    let out = crash_loop(
        &mut sim,
        seed,
        faults,
        rounds,
        &mut |r| {
            let (l, w) = (r.ledger().clone(), world.clone());
            r.crash(Box::new(|rt| workload(rt, root, &pages, &l, &w)));
        },
        &mut |rt, _| {
            let assigned = world.lock().unwrap().assigned.clone();
            inspect(rt, root, &pages, &assigned)
        },
    );
    let committed = world
        .lock()
        .unwrap()
        .assigned
        .iter()
        .filter(|x| out.ledger().fate(x.get()) == Some(Fate::Acknowledged))
        .count();
    (out.crashed(), committed)
}

#[test]
fn crashes_keep_commits_and_abort_what_was_running() {
    const SEEDS: Range<u64> = 0..10;
    let mut crashes = 0;
    let mut committed = 0;
    for seed in sweep(SEEDS) {
        let (c, n) = crash_rounds(
            seed,
            Faults {
                torn_p: 0.5,
                ..Faults::none(512)
            },
            6,
        );
        crashes += c;
        committed += n;
    }
    assert!(crashes >= share(SEEDS, 30), "{crashes} crashes");
    assert!(
        committed > share(SEEDS, 300),
        "{committed} acknowledged commits"
    );
}

#[test]
fn failed_writes_crash_and_recover_the_commit_log() {
    const SEEDS: Range<u64> = 100..106;
    let mut crashes = 0;
    for seed in sweep(SEEDS) {
        crashes += crash_rounds(
            seed,
            Faults {
                torn_p: 0.5,
                fail_p: 0.005,
                ..Faults::none(512)
            },
            4,
        )
        .0;
    }
    assert!(crashes >= share(SEEDS, 18), "{crashes} crashes");
}

//! The ledger's seals: each block of descriptors sealed in position order, at most 1024 to a
//! block, within a second of its first entry and at close, its hash chained to the block before.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::Rng;
use adtb_testkit::process::finished;
use adtb_testkit::profile::{assert_reached, sweep};

use crate::catalog::{LedgerRead, Seal};
use crate::runtime::{Clock as _, Threads as _};
use crate::test_world::open;
use crate::testing::Step;
use crate::{CallOptions, Database, Log, OpenOptions};

const USERS: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
";

pub(super) fn insert(db: &Database<SimRuntime>, id: u32) {
    let text = format!(r#"insert users {{ id: users.key({id}), name: "user {id}" }}"#);
    let done = db.query_text(&text, &[], &CallOptions::default());
    done.unwrap_or_else(|e| panic!("user {id} is inserted: {e:?}"));
}

fn ledger(db: &Database<SimRuntime>) -> LedgerRead {
    let w = db.tested_db();
    let tx = w.begin_untracked().expect("an untracked read begins");
    let seen = w.ledger_seen(&tx).expect("the ledger reads");
    w.end_untracked(tx);
    seen
}

/// Returns the hash of `seal`'s block from its stated inputs: BLAKE3-256 of `previous`, the
/// number, the first and last position and the root, each integer as eight little-endian bytes.
pub(super) fn stated_hash(previous: [u8; 32], seal: &Seal) -> [u8; 32] {
    let mut bytes = previous.to_vec();
    bytes.extend(seal.number.to_le_bytes());
    for p in [seal.first, seal.last] {
        bytes.extend(p.epoch.to_le_bytes());
        bytes.extend(p.lsn.to_le_bytes());
    }
    bytes.extend(seal.root);
    *blake3::hash(&bytes).as_bytes()
}

/// Check that the seals of `read` cover its descriptors whole, in blocks of consecutive
/// descriptors in position order from block 0, each chained to the one before. Returns the
/// count of each block's entries.
fn chained(read: &LedgerRead) -> Vec<usize> {
    let mut descriptors = read.descriptors.clone();
    descriptors.sort_by_key(|d| d.position);
    let mut seals = read.seals.clone();
    seals.sort_by_key(|s| s.number);
    let mut previous = [0; 32];
    let mut at = 0;
    let mut counts = Vec::new();
    for (n, seal) in seals.iter().enumerate() {
        assert_eq!(
            n as u64, seal.number,
            "blocks are numbered from 0 without a gap"
        );
        let block = &descriptors[at..at + seal.entries.len()];
        assert_eq!(
            (block[0].position, block[block.len() - 1].position),
            (seal.first, seal.last),
            "block {n} runs over the descriptors it counts"
        );
        assert_eq!(stated_hash(previous, seal), seal.hash, "block {n}'s hash");
        previous = seal.hash;
        at += block.len();
        counts.push(block.len());
    }
    assert_eq!(
        descriptors.len(),
        at,
        "every descriptor lies in a sealed block"
    );
    counts
}

/// Check the seals of `read` as [`chained`] does, leaving descriptors past the last seal open.
/// Returns the count of each block's entries.
fn chained_prefix(read: &LedgerRead) -> Vec<usize> {
    let last = read.seals.iter().map(|s| s.last).max();
    let sealed = LedgerRead {
        descriptors: (read.descriptors.iter())
            .filter(|d| last.is_some_and(|l| d.position <= l))
            .cloned()
            .collect(),
        seals: read.seals.clone(),
    };
    chained(&sealed)
}

#[test]
fn a_block_holds_at_most_1024_entries_and_a_close_seals_the_rest() {
    let users = 1030;
    let mut sim = Sim::new(61, Config::default());
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, open::FILE, &Log::new([USERS]), &open::options(4));
        let writers: Vec<_> = (0..4)
            .map(|w| {
                let db = db.clone();
                rt.spawn("writer", move || {
                    for id in (w..users).step_by(4) {
                        insert(&db, id);
                    }
                })
            })
            .collect();
        for w in writers {
            rt.join(w);
        }
        db.close().expect("the database closes");
        let reopen = OpenOptions {
            create: None,
            ..open::options(2)
        };
        let db = open::opened(&rt, open::FILE, &Log::new([USERS]), &reopen);
        let read = ledger(&db);
        let counts = chained(&read);
        assert!(
            counts.iter().all(|&n| n <= 1024),
            "no block holds over 1024 entries: {counts:?}"
        );
        assert!(
            counts.contains(&1024),
            "a block reached the limit and the next began: {counts:?}"
        );
        db.close().expect("the database closes");
    });
}

#[test]
fn a_block_is_sealed_within_a_second_of_its_first_entry() {
    let mut sim = Sim::new(62, Config::default());
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, open::FILE, &Log::new([USERS]), &open::options(2));
        adtb_testkit::common::sleep(&rt, Duration::from_millis(1100));
        let before = ledger(&db).descriptors.len();
        insert(&db, 1);
        let now = ledger(&db);
        assert_eq!(
            before + 1,
            now.descriptors.len(),
            "the insert has its descriptor"
        );
        let sealed: usize = chained_prefix(&now).iter().sum();
        assert_eq!(before, sealed, "the insert's entry is open as it commits");
        adtb_testkit::common::sleep(&rt, Duration::from_millis(1000));
        let counts = chained(&ledger(&db));
        assert_eq!(
            before + 1,
            counts.iter().sum::<usize>(),
            "the entry is sealed"
        );
        db.close().expect("the database closes");
    });
}

/// How long before the sealer's second a round's inserts may begin, and the microseconds they are
/// drawn over: some commit before the pass, some in it and some after it.
const EARLY: Duration = Duration::from_micros(2500);
const SPREAD: u64 = 2500;

/// The rounds of commits each seed of the search below draws.
const ROUNDS: u32 = 12;

/// Contract: no descriptor is open a second after its commit, whenever the commit lands about the
/// pass that seals and the rest that follows a pass finding none open. Each round, writers commit
/// about the sealer's next second, and none commits after them.
#[test]
fn no_descriptor_is_open_a_second_after_the_last_commit_about_a_pass_and_its_rest() {
    let mut raced = 0;
    for seed in sweep(63..67) {
        let mut sim = Sim::new(seed, Config::default());
        finished(&mut sim, |rt| {
            let options = OpenOptions {
                testing: crate::testing::Knobs::without_background_vacuum(),
                ..open::options(4)
            };
            let db = open::opened(&rt, open::FILE, &Log::new([USERS]), &options);
            adtb_testkit::common::sleep(&rt, Duration::from_millis(1100));
            insert(&db, 0);
            let sealing = Arc::new(OnceLock::new());
            let (at, clock) = (sealing.clone(), rt.clone());
            db.testing().on_step(move |step| {
                if step == Step::Recording {
                    at.get_or_init(|| clock.now());
                }
            });
            adtb_testkit::common::sleep(&rt, Duration::from_millis(1100));
            let first = *sealing.get().expect("the sealer commits a seal");
            let mut rng = Rng::new(seed);
            for round in 0..ROUNDS {
                let before = ledger(&db).descriptors.len();
                let passed = rt.now().saturating_since(first).as_secs();
                let from = first + (Duration::from_secs(passed + 1) - EARLY);
                let writers: Vec<_> = (1..=3)
                    .map(|w| {
                        let at = from + Duration::from_micros(rng.below(SPREAD));
                        let (db, clock) = (db.clone(), rt.clone());
                        rt.spawn("writer", move || {
                            adtb_testkit::common::sleep(&clock, at.saturating_since(clock.now()));
                            insert(&db, round * 3 + w);
                        })
                    })
                    .collect();
                for w in writers {
                    rt.join(w);
                }
                adtb_testkit::common::sleep(&rt, Duration::from_millis(1010));
                let read = ledger(&db);
                let sealed = read.seals.iter().map(|s| s.last).max();
                let open = (read.descriptors.iter())
                    .filter(|d| sealed.is_none_or(|last| d.position > last))
                    .count();
                assert_eq!(
                    (before + 3, 0),
                    (read.descriptors.len(), open),
                    "seed {seed}, round {round}: the descriptors, and those open"
                );
            }
            raced += db.raced_seals();
            db.close().expect("the database closes");
        });
    }
    assert_reached("a commit landing between a pass and its rest", raced, 5);
}

//! A write-heavy run on the simulator over a fixed live set: the data file's pages, the log's
//! segments and the ids the commit log keeps stay within a bound derived from the live data and
//! one round's writes, the same after N rounds as after 2N.
//!
//! The bounds, each from the constants below:
//! - Segments: those of two checkpoint thresholds of log, of the most log one round forced, and
//!   the segment being written.
//! - Ids past the commit log's truncation bound: the sweep lag, the ids of the round in which the
//!   sweep's vacuums run, and those of the round until the snapshots held when the bound was set
//!   aside are released.
//! - Pages of each live structure, and of the catalog's rows heap: its pages after the fill
//!   times `GROWTH`. A relation is due a vacuum once its dead versions reach the greater of its
//!   pages and `LEAST_DEAD`, so it holds at most its live versions, `LEAST_DEAD` dead ones, and
//!   the `ROUND_VERSIONS` written while its vacuum waits.
//! - Pages of the file: its pages after the fill and each structure's bound past its fill.

use std::collections::BTreeSet;
use std::time::Duration;

use adtb::testing::{Knobs, Object, Status, Xid};
use adtb::{Database, Log, OpenOptions, TxnOptions};
use adtb_sim::SimRuntime;
use adtb_simkit::{api, open};
use adtb_testkit::{common, process};

const SCHEMA: &str = r"module app
add module app
add type Item { id: Key items, n: I64 }
  = A { a: I64 }
  | B { b: I64 }
add relation items : Item key id generate sequence
  index (n)
";

const FILE: &str = "growth.adt";
const ITEMS: &str = "app::items";
const PAGE: u64 = 8192;
const SEGMENT: u64 = 64 * 1024;
/// The log forced between two checkpoints.
const EVERY: u64 = SEGMENT;
/// The ids past the commit log's truncation bound at which every heap is vacuumed past the
/// aborted id holding it.
const LAG: u64 = 64;

/// The rows the live set holds after every round.
const LIVE: i64 = 100;
/// The rows each round inserts past the newest, and deletes of the oldest.
const CHURN: i64 = 20;
/// The rounds of the shorter run; the longer runs twice as many.
const ROUNDS: i64 = 10;
/// The first key the aborted transactions insert, past every key a round keeps.
const ABORTED: i64 = 1_000_000;
/// The rows each aborted transaction inserts.
const ABORTED_ROWS: i64 = 10;
/// The dead versions a relation holds before it is due a vacuum, when more than its pages.
const LEAST_DEAD: i64 = 50;
/// The versions one round writes at most: its inserts, an update of every row, its retags and
/// the aborted inserts.
const ROUND_VERSIONS: i64 = CHURN + LIVE + LIVE / 10 + ABORTED_ROWS;
/// The most a structure's pages grow over its live pages.
const GROWTH: u64 = 1 + (LEAST_DEAD + ROUND_VERSIONS + LIVE - 1) as u64 / LIVE as u64;

fn options() -> OpenOptions {
    OpenOptions {
        pool_bytes: Some(512 * 1024),
        testing: Knobs::default()
            .with_segment_size(SEGMENT)
            .with_checkpoint_every(EVERY)
            .with_sweep_lag(LAG),
        ..open::options(2)
    }
}

fn insert(keys: std::ops::RangeInclusive<i64>) -> String {
    keys.map(|k| {
        let c = ["A { a", "B { b"][(k % 2) as usize];
        format!("insert items.{c}: {k}, id: items.key({k}), n: {k} }}\n")
    })
    .collect()
}

/// Run round `r`, from 1: insert `CHURN` rows past the newest, delete the `CHURN` oldest, update
/// every row, retag a tenth of the `A` rows, abort a transaction that inserts, and run `verify`,
/// which replaces its kept rows in the catalog's rows heap. Returns the id of the aborted
/// transaction.
fn round(db: &Database<SimRuntime>, r: i64) -> Xid {
    let newest = LIVE + (r - 1) * CHURN;
    api::results(db, &insert(newest + 1..=newest + CHURN));
    let gone = format!("delete i in items where value(key i) <= {}", r * CHURN);
    api::results(db, &gone);
    api::results(
        db,
        "update i in items.A set A { i with n: i.n + 1 }\nupdate i in items.B set B { i with n: i.n + 1 }",
    );
    let retag = format!(
        "update i in items.A where value(key i) % 10 == {} set B {{ b: 0 }}",
        r % 10
    );
    api::results(db, &retag);
    let own = db.testing().transactions().next();
    let mut tx = db.begin(&TxnOptions::default()).unwrap();
    let begun = db.testing().transactions().next();
    assert_eq!(
        own.get() + 1,
        begun.get(),
        "round {r}: the begin takes one id"
    );
    let from = ABORTED + r * CHURN;
    api::in_txn_results(&mut tx, &insert(from..=from + ABORTED_ROWS - 1));
    drop(tx);
    let status = db.testing().status(own);
    assert_eq!(Ok(Status::Aborted), status, "round {r}: {own:?} aborts");
    api::results(db, "verify items");
    own
}

/// What a run holds at the end of a round.
#[derive(Debug, Clone, Copy)]
struct Measured {
    /// Pages of the data file.
    pages: u64,
    /// Pages of the heaps of `A` and `B`, of the key index, of the index on `n` and of the
    /// catalog's rows heap.
    structures: [u64; 5],
    segments: u64,
    /// Ids assigned past the commit log's truncation bound.
    unswept: u64,
}

fn measured(rt: &SimRuntime, db: &Database<SimRuntime>) -> Measured {
    let files = rt.files();
    let t = db.testing();
    let txns = t.transactions();
    let structures = [
        t.heap(ITEMS, "A"),
        t.heap(ITEMS, "B"),
        t.index(ITEMS, "key id"),
        t.index(ITEMS, "index (n)"),
        Some(Object::CatalogRows),
    ];
    Measured {
        pages: files[FILE].len() as u64 / PAGE,
        structures: structures.map(|o| {
            let pages = t.pages(o.expect("a structure of the run"));
            pages.expect("a structure's pages").len() as u64
        }),
        segments: segments(rt).len() as u64,
        unswept: txns.next().get() - txns.commit_log().bound().get(),
    }
}

/// Returns the first LSN of each segment of the log.
fn segments(rt: &SimRuntime) -> Vec<u64> {
    let dir = format!("{FILE}-log/");
    (rt.files().keys())
        .filter_map(|k| k.strip_prefix(&dir))
        .map(|n| u64::from_str_radix(n, 16).expect("a segment is named by its first LSN"))
        .collect()
}

/// What one run of `2 * ROUNDS` rounds left.
struct Run {
    filled: Measured,
    /// At the end of round `ROUNDS` and of round `2 * ROUNDS`.
    at: [Measured; 2],
    /// The most log one round forced, and the most ids it assigned.
    round: (u64, u64),
    /// The transaction round `ROUNDS` aborted, long after the vacuum of every relation an open
    /// owes, and the commit log's truncation bound at the end.
    aborted: Xid,
    bound: Xid,
    /// The vacuums of the catalog's rows heap and the slots they freed.
    rows_vacuumed: (u64, u64),
    first_segment: u64,
    keys: BTreeSet<i64>,
}

fn run() -> Run {
    process::once(41, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([SCHEMA]), &options());
        api::results(&db, &insert(1..=LIVE));
        let filled = measured(&rt, &db);
        let mut at = Vec::new();
        let mut most = (0, 0);
        let mut aborted = None;
        for r in 1..=2 * ROUNDS {
            let (log, ids) = (
                db.testing().probe().durable(),
                db.testing().transactions().next(),
            );
            let x = round(&db, r);
            if r == ROUNDS {
                aborted = Some(x);
            }
            most.0 = most.0.max(db.testing().probe().durable().get() - log.get());
            most.1 = most
                .1
                .max(db.testing().transactions().next().get() - ids.get());
            common::sleep(&rt, Duration::from_millis(200));
            if r % ROUNDS == 0 {
                at.push(measured(&rt, &db));
            }
        }
        let keys = api::query(&db, "from i in items select value(key i)");
        let bound = db.testing().transactions().commit_log().bound();
        Run {
            filled,
            at: [at[0], at[1]],
            round: most,
            aborted: aborted.expect("round ROUNDS ran"),
            bound,
            rows_vacuumed: db.testing().rows_vacuumed(),
            first_segment: segments(&rt).into_iter().min().unwrap_or(0),
            keys: keys
                .iter()
                .map(|k| k.parse().expect("a key value"))
                .collect(),
        }
    })
}

#[test]
fn a_write_heavy_run_keeps_the_file_and_the_log_within_a_bound() {
    let run = run();
    let last = LIVE + 2 * ROUNDS * CHURN;
    let live: BTreeSet<i64> = (last - LIVE + 1..=last).collect();
    assert_eq!(
        live, run.keys,
        "the rows the rounds keep, and no aborted one"
    );
    let (log, ids) = run.round;
    let segments = 2 * EVERY.div_ceil(SEGMENT) + log.div_ceil(SEGMENT) + 1;
    let unswept = LAG + 2 * ids;
    let structures = run.filled.structures.map(|p| GROWTH * p);
    let pages = run.filled.pages + (GROWTH - 1) * run.filled.structures.iter().sum::<u64>();
    for (n, m) in [ROUNDS, 2 * ROUNDS].into_iter().zip(run.at) {
        let what = format!("after {n} rounds, {m:?}");
        for (got, most) in m.structures.into_iter().zip(structures) {
            assert!(got <= most, "{what}: a structure past {most} pages");
        }
        assert!(m.segments <= segments, "{what}: past {segments} segments");
        assert!(m.unswept <= unswept, "{what}: past {unswept} ids");
        assert!(m.pages <= pages, "{what}: past {pages} pages");
    }
    assert!(
        run.bound > run.aborted,
        "the commit log is truncated past {:?}, aborted in round {ROUNDS}, to {:?}",
        run.aborted,
        run.bound
    );
    let (vacuums, freed) = run.rows_vacuumed;
    assert!(
        vacuums >= 1 && freed >= 1,
        "the rows heap is vacuumed: {vacuums} vacuums freed {freed} slots"
    );
    assert!(run.first_segment > 0, "the log is recycled");
}

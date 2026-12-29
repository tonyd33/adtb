//! Generated interleavings of writers, aborts, read-only transactions held across steps, reads
//! of the past, `verify` and the background vacuum, which truncates the commit log: every read
//! answers as a model that never truncates does, and neither history heaps, which no sweep
//! reaches, nor a transaction the program dropped as its panic unwound hold the truncation back.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{self, AssertUnwindSafe};
use std::time::Duration;

use adtb::testing::{Knobs, Status, Xid};
use adtb::{
    AdHocTransaction, Database, Error, Log, OpenOptions, Position, RetryReason, TxnCallOptions,
    TxnOptions,
};
use adtb_sim::SimRuntime;
use adtb_simkit::{api, open};
use adtb_testkit::Rng;
use adtb_testkit::profile::sweep;
use adtb_testkit::{common, process};

const SCHEMA: &str = r"module app
add module app
add type Cell { id: Key cells, v: I64 }
  = A { a: I64 }
  | B { b: I64 }
add relation cells : Cell key id generate sequence
";

const FILE: &str = "search.adt";
/// The ids past the commit log's truncation bound at which every heap is vacuumed past the
/// aborted id holding it.
const LAG: u64 = 8;
/// The keys the rows take; every row churned at once makes a relation due a vacuum.
const KEYS: i64 = 64;
const STEPS: usize = 80;
const READ: &str = "from c in cells select value(key c) * 1000 + c.v";
/// History kept for reads of the past, and snapshots held across steps however long they last.
const SETTINGS: &str = "set setting RetentionWindow = { length: 2h }
set setting TransactionLimit = { limit: None }";

/// The committed rows, by key, each with its value.
type State = BTreeMap<i64, i64>;

fn options() -> OpenOptions {
    OpenOptions {
        testing: Knobs::default().with_sweep_lag(LAG),
        ..open::options(2)
    }
}

fn rows(state: &State) -> BTreeSet<i64> {
    state.iter().map(|(k, v)| k * 1000 + v).collect()
}

fn read(printed: &[String]) -> BTreeSet<i64> {
    printed
        .iter()
        .map(|r| r.parse().expect("an integer row"))
        .collect()
}

/// How a transaction of [`write`] is to end.
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    Commit,
    Drop,
    /// Drop it as a panic of the program unwinds.
    Unwind,
}

/// Write a few changes of keys drawn from `rng` in one transaction, after changing every row
/// when `rng` draws it, and end it as `end` says, dropping it when the serializer refuses a
/// statement or the commit. Returns the state the transaction leaves, the commit's position, and
/// the id of the transaction aborted.
fn write(
    db: &Database<SimRuntime>,
    rng: &mut Rng,
    state: &State,
    end: End,
) -> (State, Option<Position>, Option<Xid>) {
    let before = db.testing().transactions().next();
    let mut tx = db.begin(&TxnOptions::default()).unwrap();
    let mut next = state.clone();
    let mut texts = Vec::new();
    if rng.below(2) == 0 {
        texts.push(
            "update c in cells.A set A { c with v: (c.v + 1) % 1000 }\n\
             update c in cells.B set B { c with v: (c.v + 1) % 1000 }"
                .to_owned(),
        );
        next.values_mut().for_each(|v| *v = (*v + 1) % 1000);
    }
    for _ in 0..=rng.below(3) {
        let k = 1 + rng.below(KEYS as u64) as i64;
        let v = rng.below(1000) as i64;
        texts.push(match next.get(&k) {
            None => {
                let c = ["A { a", "B { b"][rng.below(2) as usize];
                next.insert(k, v);
                format!("insert cells.{c}: 0, id: cells.key({k}), v: {v} }}")
            }
            Some(_) if rng.below(3) == 0 => {
                next.remove(&k);
                format!("delete c in cells where value(key c) == {k}")
            }
            Some(_) => {
                next.insert(k, v);
                format!(
                    "update c in cells.A where value(key c) == {k} set A {{ c with v: {v} }}\n\
                     update c in cells.B where value(key c) == {k} set B {{ c with v: {v} }}"
                )
            }
        });
    }
    let mut refused = false;
    for text in &texts {
        match tx.query_text(text, &[], &TxnCallOptions::default()) {
            Ok(_) => {}
            Err(Error::Retry {
                reason: RetryReason::Serialization { .. },
            }) => {
                refused = true;
                break;
            }
            Err(e) => panic!("`{text}` fails: {e:?}"),
        }
    }
    match end {
        End::Commit if !refused => match tx.commit(None) {
            Ok(at) => return (next, Some(at), None),
            Err(Error::Retry {
                reason: RetryReason::Serialization { .. },
            }) => {}
            Err(e) => panic!("the commit fails: {e:?}"),
        },
        End::Unwind => {
            let unwound = panic::catch_unwind(AssertUnwindSafe(move || {
                let _held = tx;
                panic!("the program's own panic");
            }));
            assert_eq!(
                Some(&"the program's own panic"),
                unwound
                    .expect_err("the program's panic unwinds")
                    .downcast_ref::<&str>(),
                "the panic that unwound"
            );
        }
        End::Commit | End::Drop => drop(tx),
    }
    let after = db.testing().transactions().next();
    let aborted: Vec<Xid> = (before.get()..after.get())
        .map(Xid::from_raw)
        .filter(|&x| db.testing().status(x) == Ok(Status::Aborted))
        .collect();
    match aborted[..] {
        [x] => (state.clone(), None, Some(x)),
        _ => panic!("one transaction aborts, not {aborted:?}"),
    }
}

/// What one case reached.
#[derive(Default)]
struct Reached {
    held_reads: usize,
    past_reads: usize,
    deferrals: u64,
    /// The aborted ids the commit log was truncated past.
    swept: usize,
    /// The aborted ids, of those after a history heap first held a version, the commit log was
    /// truncated past.
    swept_beside_history: usize,
    /// The ids of transactions dropped as a panic unwound that the commit log was truncated past.
    unwound: usize,
}

/// Returns whether a history heap of `cells` holds a version.
fn history_holds(db: &Database<SimRuntime>) -> bool {
    let t = db.testing();
    ["A", "B"]
        .into_iter()
        .filter_map(|c| t.history("app::cells", c))
        .any(|h| {
            !t.versions(h, None)
                .expect("the history heap's versions")
                .is_empty()
        })
}

fn case(seed: u64) -> Reached {
    process::once(seed, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([SCHEMA]), &options());
        api::results(&db, SETTINGS);
        let mut rng = Rng::new(seed);
        let fill: String = (1..=KEYS)
            .map(|k| format!("insert cells.A {{ a: 0, id: cells.key({k}), v: {k} }}\n"))
            .collect();
        api::results(&db, &fill);
        let mut state: State = (1..=KEYS).map(|k| (k, k)).collect();
        let mut held: Vec<(AdHocTransaction<'_, SimRuntime>, BTreeSet<i64>)> = Vec::new();
        let mut commits: Vec<(Position, BTreeSet<i64>)> = Vec::new();
        let mut aborted = Vec::new();
        let mut unwound = Vec::new();
        let mut history_from = None;
        let mut reached = Reached::default();
        let only = TxnOptions {
            read_only: true,
            deferrable: true,
            ..TxnOptions::default()
        };
        for step in 0..STEPS {
            match rng.below(8) {
                0..=2 => {
                    let end = match rng.below(6) {
                        0 => End::Drop,
                        1 => End::Unwind,
                        _ => End::Commit,
                    };
                    let (next, at, x) = write(&db, &mut rng, &state, end);
                    state = next;
                    commits.extend(at.map(|at| (at, rows(&state))));
                    aborted.extend(x);
                    unwound.extend(x.filter(|_| end == End::Unwind));
                }
                3 => {
                    let mut tx = db.begin(&only).unwrap();
                    let seen = read(&api::in_txn(&mut tx, READ));
                    assert_eq!(
                        rows(&state),
                        seen,
                        "seed {seed} step {step}: a new snapshot"
                    );
                    held.push((tx, seen));
                }
                4 if !held.is_empty() => {
                    let i = rng.below(held.len() as u64) as usize;
                    let (tx, expected) = &mut held[i];
                    let seen = read(&api::in_txn(tx, READ));
                    assert_eq!(*expected, seen, "seed {seed} step {step}: a held snapshot");
                    reached.held_reads += 1;
                    if rng.below(2) == 0 {
                        held.swap_remove(i);
                    }
                }
                5 if !commits.is_empty() => {
                    let (at, expected) = rng.pick(&commits).clone();
                    let text = format!(
                        "at commit Position {{ epoch: {}, lsn: {}, history: {} }} {{ {READ} }}",
                        at.epoch, at.lsn, at.history
                    );
                    let seen = read(&api::query(&db, &text));
                    assert_eq!(expected, seen, "seed {seed} step {step}: a read at {at:?}");
                    reached.past_reads += 1;
                }
                6 => {
                    api::results(&db, "verify cells");
                }
                _ => {
                    let nap = Duration::from_millis(20 + rng.below(300));
                    common::sleep(&rt, nap);
                }
            }
            assert_eq!(
                rows(&state),
                read(&api::query(&db, READ)),
                "seed {seed} step {step}: a read of the latest commit"
            );
            if history_from.is_none() && history_holds(&db) {
                history_from = Some(aborted.len());
            }
        }
        drop(held);
        for _ in 0..4 {
            state = write(&db, &mut rng, &state, End::Commit).0;
            common::sleep(&rt, Duration::from_millis(500));
        }
        assert_eq!(
            rows(&state),
            read(&api::query(&db, READ)),
            "seed {seed}: at the end"
        );
        let bound = db.testing().transactions().commit_log().bound();
        reached.swept = aborted.iter().filter(|&&x| x < bound).count();
        reached.swept_beside_history = history_from.map_or(0, |from| {
            aborted[from..].iter().filter(|&&x| x < bound).count()
        });
        reached.unwound = unwound.iter().filter(|&&x| x < bound).count();
        reached.deferrals = db.testing().truncation_deferrals();
        reached
    })
}

#[test]
fn reads_answer_as_without_truncation_across_writers_aborts_snapshots_and_vacuum() {
    let mut total = Reached::default();
    for seed in sweep(0..4) {
        let r = case(seed);
        total.held_reads += r.held_reads;
        total.past_reads += r.past_reads;
        total.deferrals += r.deferrals;
        total.swept += r.swept;
        total.swept_beside_history += r.swept_beside_history;
        total.unwound += r.unwound;
    }
    let floors = [
        (
            "a read through a snapshot held across steps",
            total.held_reads,
        ),
        ("a read of the past", total.past_reads),
        (
            "a bound set aside and deferred by a snapshot or pin held",
            total.deferrals as usize,
        ),
        (
            "an aborted id truncated after its heaps were swept",
            total.swept,
        ),
        (
            "an aborted id truncated while a history heap holds versions no sweep reaches",
            total.swept_beside_history,
        ),
        (
            "an id of a transaction dropped as a panic unwound truncated past",
            total.unwound,
        ),
    ];
    for (what, n) in floors {
        assert!(n >= 1, "{what}: reached {n} times, under the floor of 1");
    }
}

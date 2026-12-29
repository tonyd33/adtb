//! The position a snapshot states across opens that turn the retention window on and off and end
//! in a close or a crash: at or after every commit the snapshot reads and before every other,
//! whatever the first act after the open that takes one.

use std::sync::Mutex;
use std::time::Duration;

use adtb_sim::{Config, Outcome, Sim, SimRuntime};
use adtb_testkit::Rng;
use adtb_testkit::common::sleep;
use adtb_testkit::profile::{assert_reached, sweep};
use adtb_testkit::scratch::Scratch;

use super::ledger_races::{Seen, USERS, archive, export, verifies_alone};
use crate::test_world::{api, open};
use crate::{CallOptions, Database, Log, Position, RejectReason, TxnOptions};

/// The first act after an open that takes a snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Act {
    ReadOnly,
    Deferrable,
    /// A read of the past at the position a deferrable read just stated.
    AtCommit,
    Dump,
    /// An archive, and a verify that is not given it.
    Archive,
}

const ACTS: [Act; 5] = [
    Act::ReadOnly,
    Act::Deferrable,
    Act::AtCommit,
    Act::Dump,
    Act::Archive,
];

const OPENS: usize = 12;

/// Longer than the engine waits before it seals a block.
const SEALED: Duration = Duration::from_millis(1100);

/// What the runs of one database acknowledged, and the window as the last of them left it.
#[derive(Default)]
struct Acked {
    /// The position of each insert, the `n`th inserting the user named `n`.
    commits: Vec<Position>,
    windowed: bool,
    /// Whether an open with the window on inserted a user, and whether the last run then opened
    /// with it off, inserted users, turned it on and crashed.
    retained: bool,
    unretained: bool,
}

/// Insert the next user. Returns the position of its commit.
fn insert(db: &Database<SimRuntime>, acked: &mut Acked) -> Position {
    let text = format!(r#"insert users {{ name: "{}" }}"#, acked.commits.len());
    let wrote = db.query_text(&text, &[], &CallOptions::default());
    let at = wrote.expect("a user").commit.expect("it wrote");
    acked.commits.push(at);
    at
}

fn set_window(db: &Database<SimRuntime>, on: bool) {
    let length = if on { "1h" } else { "0s" };
    let text = format!("set setting RetentionWindow = {{ length: {length} }}");
    db.query_text(&text, &[], &CallOptions::default())
        .expect("the window is set");
}

/// Returns the names a read-only transaction reads and the position it states.
fn read(db: &Database<SimRuntime>, deferrable: bool) -> (Vec<String>, Position) {
    let options = TxnOptions {
        read_only: true,
        deferrable,
        ..TxnOptions::default()
    };
    let mut t = db.begin(&options).expect("a read-only transaction");
    let names = api::in_txn(&mut t, NAMES);
    (names, t.commit(None).expect("it commits"))
}

const NAMES: &str = "from u in users select u.name";

/// Check that `act` on the just opened `db` reads every insert `acked`, and that the position it
/// states lies at or after each and before the next insert.
fn first(rt: &SimRuntime, db: &Database<SimRuntime>, act: Act, world: &World<'_>, what: &str) {
    let acked = &mut *world.acked.lock().unwrap();
    let mut every: Vec<String> = (0..acked.commits.len())
        .map(|n| format!("\"{n}\""))
        .collect();
    every.sort();
    let stated = match act {
        Act::ReadOnly | Act::Deferrable => {
            let (mut names, at) = read(db, act == Act::Deferrable);
            names.sort();
            assert_eq!(every, names, "{what}");
            at
        }
        Act::AtCommit => {
            let (_, at) = read(db, true);
            let text = format!(
                "at commit Position {{ epoch: {}, lsn: {}, history: {} }} {{ {NAMES} }}",
                at.epoch, at.lsn, at.history
            );
            let past = db.query_text(&text, &[], &CallOptions::default());
            if acked.windowed {
                let mut names = api::printed(past.expect("the past").items.remove(0));
                names.sort();
                assert_eq!(every, names, "{what}: at {at:?}");
            } else {
                let refusal = crate::Error::Rejected {
                    reason: RejectReason::HistoryUnavailable { oldest: at },
                };
                assert_eq!(Some(refusal), past.err(), "{what}: at {at:?}");
            }
            at
        }
        Act::Dump => {
            let path = format!("dump-{}", acked.commits.len());
            db.query_text(&format!("dump to \"{path}\""), &[], &CallOptions::default())
                .expect("it dumps");
            let (manifest, _) = adtb_store::storage::read_dump(rt, &path, None).expect("a dump");
            manifest.snapshot.into()
        }
        Act::Archive => {
            let mut rng = Rng::new(acked.commits.len() as u64);
            let taken = (0..40).any(|_| archive(db, world.dir, &mut rng, &world.seen));
            assert!(taken, "{what}: a number the last digest covers is drawn");
            sleep(rt, SEALED);
            export(db, &world.seen, what);
            verifies_alone(db, &world.seen, what);
            return;
        }
    };
    if let Some(last) = acked.commits.last() {
        assert!(*last <= stated, "{what}: {stated:?} before {last:?}");
    }
    let next = insert(db, acked);
    assert!(stated < next, "{what}: {stated:?} not before {next:?}");
}

/// The state of one database across its opens.
struct World<'a> {
    dir: &'a Scratch,
    seen: Mutex<Seen>,
    acked: Mutex<Acked>,
}

/// Open the database, do `act`, insert users, turn the window on or off as `rng` draws, and close
/// the database or crash it.
fn act_then_write(rt: &SimRuntime, act: Option<Act>, rng: &mut Rng, world: &World<'_>, what: &str) {
    let db = open::opened(rt, open::FILE, &Log::new([USERS]), &open::options(2));
    if let Some(act) = act {
        first(rt, &db, act, world, what);
    }
    let mut acked = world.acked.lock().unwrap();
    for _ in 0..=rng.below(3) {
        insert(&db, &mut acked);
    }
    sleep(rt, SEALED);
    export(&db, &world.seen, what);
    sleep(rt, SEALED);
    let (was, turned) = (acked.windowed, rng.below(4) > 0);
    if turned {
        set_window(&db, !was);
        acked.windowed = !was;
    }
    let crash = rng.below(4) > 0;
    acked.retained |= was;
    acked.unretained = acked.retained && !was && turned && crash;
    drop(acked);
    if crash {
        rt.crash_after(Duration::ZERO);
        sleep(rt, SEALED);
        unreachable!("the crash comes first");
    }
    db.close().expect("it closes");
}

/// Contract: a snapshot states one position, at or after every commit it reads and before every
/// other, which no retained commit of an earlier open stands in for; and the archive that is the
/// first write after an open leaves a ledger that verifies without it.
#[test]
fn a_snapshot_after_an_open_states_a_position_past_every_commit_whatever_the_window_kept() {
    let mut unretained = [0; ACTS.len()];
    let mut ends = [0; 2];
    for seed in sweep(0..5) {
        let dir = Scratch::new("ledger-windows", &format!("seed-{seed}"));
        let world = World {
            dir: &dir,
            seen: Mutex::default(),
            acked: Mutex::default(),
        };
        let mut rng = Rng::new(seed);
        let mut sim = Sim::new(seed, Config::default());
        for n in 0..OPENS {
            let lost = world.acked.lock().unwrap().unretained;
            let at = if lost {
                let least = unretained.iter().enumerate().min_by_key(|(_, n)| **n);
                least.map(|(i, _)| i)
            } else {
                (n > 0).then(|| usize::try_from(rng.below(5)).unwrap())
            };
            let act = at.map(|i| ACTS[i]);
            let what = format!("seed {seed}, open {n}, {act:?}");
            if let Some(i) = at.filter(|_| lost) {
                unretained[i] += 1;
            }
            let outcome = sim.run(|rt| act_then_write(&rt, act, &mut rng, &world, &what));
            ends[usize::from(outcome == Outcome::Crashed)] += 1;
        }
    }
    eprintln!("first after an unretained crash: {unretained:?}; closes and crashes: {ends:?}");
    for (act, n) in ACTS.iter().zip(unretained) {
        assert_reached(
            &format!("{act:?} first after a crash that left the last commits unretained"),
            n,
            1,
        );
    }
    assert_reached("an open ended by a close", ends[0], 1);
    assert_reached("an open ended by a crash", ends[1], 1);
}

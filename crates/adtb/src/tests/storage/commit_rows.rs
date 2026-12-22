//! The `Commit` row of `catalog::audit` each commit writes, its position stamped in the batch of
//! its commit record, across crashes, a dump and its restore, and an offline compaction.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb_sim::{Config, Outcome, Sim, SimRuntime};
use adtb_store::storage::LoggedCommit;
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, draw_until, sweep};

use crate::runtime::{ThreadId, Threads};
use crate::test_world::{api, open};
use crate::testing::Step;
use crate::{
    ArchiveTarget, CallOptions, Database, Log, OpenOptions, Position, RestorePoint, compact_in,
    restore_in,
};

const USERS: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
";
const FILE: &str = "rows.adt";

fn log() -> Log {
    Log::new([USERS])
}

fn reopen() -> OpenOptions {
    OpenOptions {
        create: None,
        ..open::options(2)
    }
}

fn insert(id: i64) -> String {
    format!(r#"insert users {{ id: users.key({id}), name: "user {id}" }}"#)
}

/// What the writers of one round did: each commit acknowledged with its position, the user each
/// running commit inserts, and those whose commit logged its record unacknowledged.
#[derive(Default)]
struct Seen {
    acked: BTreeMap<i64, Position>,
    running: BTreeMap<ThreadId, i64>,
    logged: BTreeSet<i64>,
}

/// Returns the users of `db`.
fn users(db: &Database<SimRuntime>) -> BTreeSet<i64> {
    let rows = api::query(db, "from u in users select u.id");
    (rows.iter())
        .map(|r| {
            let id = r.trim_start_matches("users.key(").trim_end_matches(')');
            id.parse().expect("a key prints as users.key(N)")
        })
        .collect()
}

/// Returns the position of each `Commit` row of `db`, by its sequence number.
fn commit_rows(db: &Database<SimRuntime>) -> BTreeMap<String, Position> {
    let text = "from a in catalog::audit.Commit select \
                { seq: a.seq, epoch: a.position.epoch, lsn: a.position.lsn }";
    let rows = api::query(db, text);
    (rows.iter())
        .map(|r| {
            let field = |name: &str| {
                let at = r.find(&format!("{name}: ")).expect("the field prints") + name.len() + 2;
                let end = at + r[at..].find([',', ' ']).expect("a field ends");
                r[at..end].to_owned()
            };
            let part = |name: &str| field(name).parse().expect("a part prints as a number");
            let at = Position {
                epoch: part("epoch"),
                lsn: part("lsn"),
            };
            (field("seq"), at)
        })
        .collect()
}

/// Run round `round` on `sim`: three writers commit one user each at a time from user
/// `1000 * round`, with pages flushed and checkpoints taken beside them, until a crash at a drawn
/// instant. Returns what the writers did.
fn crashed_round(sim: &mut Sim, round: u64) -> Seen {
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let first = i64::try_from(round).unwrap() * 1000;
    let shared = seen.clone();
    let outcome = sim.run(move |rt| {
        let db = open::opened(&rt, FILE, &log(), &reopen());
        let (hook_rt, hook_seen) = (rt.clone(), shared.clone());
        db.testing().on_step(move |step| {
            if step == Step::Logged {
                let mut s = hook_seen.lock().unwrap();
                if let Some(id) = s.running.get(&hook_rt.current()).copied() {
                    s.logged.insert(id);
                }
            }
        });
        rt.crash_after(Duration::from_micros(4000 + 1500 * (round % 8)));
        for w in 0..3 {
            let (db, rt_w, seen) = (db.clone(), rt.clone(), shared.clone());
            rt.spawn("writer", move || {
                for id in (first + w..).step_by(3) {
                    seen.lock().unwrap().running.insert(rt_w.current(), id);
                    let done = db.query_text(&insert(id), &[], &CallOptions::default());
                    let at = (done.expect("a commit acknowledges").commit).expect("it wrote");
                    let mut s = seen.lock().unwrap();
                    s.running.remove(&rt_w.current());
                    s.logged.remove(&id);
                    s.acked.insert(id, at);
                }
            });
        }
        loop {
            db.testing().flush_pages(usize::MAX);
            db.testing().checkpoint();
            rt.yield_now();
        }
    });
    assert_eq!(Outcome::Crashed, outcome, "round {round}");
    std::mem::take(&mut *seen.lock().unwrap())
}

/// What the rounds reached: the positions of acknowledged commits checked, the commits logged
/// and lost to their crash, the commit records whose stamp followed an image of its page, and the
/// batches of two stamped commits or more.
#[derive(Default)]
struct Reached {
    checked: BTreeSet<Position>,
    lost: usize,
    imaged: BTreeSet<u64>,
    shared: BTreeSet<Vec<u64>>,
}

impl Reached {
    /// Check `db`, recovered after round `round` whose writers did `seen`, as
    /// [`each_commit_row_holds_the_position_of_its_commit_record_across_crashes`] states.
    fn check(&mut self, db: &Database<SimRuntime>, round: u64, seen: &Seen) {
        let users = users(db);
        let rows = commit_rows(db);
        let logged: Vec<LoggedCommit> = db.testing().probe().logged_commits();
        let by_lsn: BTreeMap<u64, &LoggedCommit> =
            logged.iter().map(|c| (c.lsn.get(), c)).collect();
        let positions: BTreeSet<Position> = rows.values().copied().collect();
        assert_eq!(
            rows.len(),
            positions.len(),
            "round {round}: positions repeat"
        );
        assert_eq!(
            users.len(),
            rows.len(),
            "round {round}: a row for each user"
        );
        for (id, at) in &seen.acked {
            assert!(users.contains(id), "round {round}: user {id} lost");
            assert!(
                positions.contains(at),
                "round {round}: no row at {at:?} of {id}"
            );
            self.checked.insert(*at);
        }
        for (seq, at) in &rows {
            let commit = by_lsn.get(&at.lsn).unwrap_or_else(|| {
                panic!("round {round}: row {seq} at {at:?} names no commit record")
            });
            assert_eq!(
                vec![at.epoch],
                commit.stamps.iter().map(|s| s.1).collect::<Vec<_>>(),
                "round {round}: the stamps of the commit of row {seq}"
            );
        }
        self.lost += seen.logged.iter().filter(|id| !users.contains(id)).count();
        let mut batches: BTreeMap<usize, Vec<u64>> = BTreeMap::new();
        for c in logged.iter().filter(|c| !c.stamps.is_empty()) {
            batches.entry(c.batch).or_default().push(c.lsn.get());
            if c.stamps.iter().any(|s| s.2) {
                self.imaged.insert(c.lsn.get());
            }
        }
        (self.shared).extend(batches.into_values().filter(|b| b.len() >= 2));
    }

    /// Returns whether a floor is not reached yet.
    fn short(&self) -> bool {
        self.checked.len() < 64 || self.lost < 2 || self.imaged.len() < 2 || self.shared.len() < 2
    }
}

/// Rounds of three writers committing one user each at a time, with pages flushed and
/// checkpoints taken beside them, each crashed at a drawn instant, until the floors are reached.
/// After each recovery: every acknowledged commit holds one `Commit` row whose position is the
/// one it was acknowledged with; every `Commit` row's position is the LSN of a commit record of
/// the retained log whose batch stamped one field with that epoch and LSN right before it; and
/// there is one `Commit` row for each user. A dump restores and an offline compaction copies
/// every `Commit` row with its position.
#[test]
fn each_commit_row_holds_the_position_of_its_commit_record_across_crashes() {
    let mut sim = Sim::new(61, Config::default());
    process::run(&mut sim, |rt| {
        open::opened(&rt, FILE, &log(), &open::options(2))
            .close()
            .unwrap();
    });
    let (mut reached, mut crashed) = (Reached::default(), 0);
    draw_until(sweep(0..8), 8..64, &mut |round| {
        let seen = crashed_round(&mut sim, round);
        crashed += 1;
        process::run(&mut sim, |rt| {
            let db = open::open(&rt, FILE, &log(), &reopen()).unwrap();
            reached.check(&db, round, &seen);
            db.close().unwrap();
        });
        reached.short()
    });
    assert_reached("a crashed round", crashed, 1);
    assert_reached("an acknowledged commit checked", reached.checked.len(), 64);
    assert_reached("a commit logged and lost to its crash", reached.lost, 2);
    assert_reached(
        "a stamp after an image of its page",
        reached.imaged.len(),
        2,
    );
    assert_reached("a batch of two stamped commits", reached.shared.len(), 2);
    process::run(&mut sim, |rt| {
        let db = open::open(&rt, FILE, &log(), &reopen()).unwrap();
        let rows = commit_rows(&db);
        api::results(&db, r#"dump to "rows-dump""#);
        db.close().unwrap();
        let archive = ArchiveTarget::path("rows-dump").unwrap();
        let latest = RestorePoint::Latest;
        restore_in(rt.clone(), &archive, "restored.adt", latest, &reopen()).unwrap();
        compact_in(rt.clone(), FILE, "compacted.adt", &reopen()).unwrap();
        for copy in ["restored.adt", "compacted.adt"] {
            let db = open::open(&rt, copy, &log(), &reopen()).unwrap();
            assert_eq!(rows, commit_rows(&db), "{copy}");
            db.close().unwrap();
        }
    });
}

//! The `Commit` row of `catalog::audit` each commit writes, its position stamped in the batch of
//! its commit record, for commits in process and over role sessions beside failed and denied calls,
//! across crashes, a dump and its restore, and an offline compaction.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::task::Waker;
use std::time::Duration;

use adtb_sim::{Config, Outcome, Sim, SimRuntime};
use adtb_store::storage::LoggedCommit;
use adtb_testkit::Rng;
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, draw_until, sweep};

use crate::catalog::{At, Descriptor, Seal};
use crate::runtime::{ThreadId, Threads};
use crate::test_world::{api, open};
use crate::testing::Step;
use crate::{
    ArchiveTarget, CallOptions, Capability, Completion, Database, Error, Log, Observation,
    OpenOptions, Pins, Position, Registration, RejectReason, RestorePoint, RoleSession, Task,
    TaskOptions, Value, compact_in, restore_in,
};

const USERS: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
";
/// The registered call of a bound session, ordinal 1.
const CALLS: &str = r"import app
txn add_user (id: I64, name: Text) -> Key users =
  transact
    let u = insert users { id: users.key(id), name: name }
    return key u
";
const FILE: &str = "rows.adt";
/// The writers of a round: two in process, one by the text of a role session and one by the
/// registered call of a bound one.
const WRITERS: i64 = 4;
/// A role that may run text and holds no grant on `users`.
const GUEST: &str = "guest";

fn log() -> Log {
    Log::new([USERS])
}

fn reopen() -> OpenOptions {
    OpenOptions {
        create: None,
        registrations: vec![Registration::new("calls", CALLS)],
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
    /// Those of the acknowledged that a role session committed.
    by_session: BTreeSet<i64>,
    running: BTreeMap<ThreadId, i64>,
    logged: BTreeSet<i64>,
    failed: Calls,
    denied: Calls,
}

/// The calls of one outcome: those sent, and those answered with it.
#[derive(Clone, Copy, Debug, Default)]
struct Calls {
    sent: usize,
    answered: usize,
}

/// Returns the completion of `task`, its rows dropped.
fn completion(rt: &SimRuntime, task: &Task<SimRuntime>) -> Completion {
    task.supply(usize::MAX);
    loop {
        match task.observe(Waker::noop()) {
            Observation::Pending => rt.yield_now(),
            Observation::Layout(_) | Observation::Batch(_) => {}
            Observation::End => task.drained(),
            Observation::Done(c) => return c,
        }
    }
}

/// Submit `text` for `session` and return its completion, that of a refusal at the submit too.
fn sent(rt: &SimRuntime, session: &RoleSession<SimRuntime>, text: &str) -> Completion {
    match session.submit_text(text, &[], TaskOptions::default()) {
        Ok(task) => completion(rt, &task),
        Err(e) => Completion::Failed(e),
    }
}

/// Commit users from `first`, every [`WRITERS`]th, over a role session: by text, or by the
/// registered call when `bound`. After each, send a call that fails on the user's key and one a
/// role without the grant may not run.
fn write_over_session(
    rt: &SimRuntime,
    db: &Database<SimRuntime>,
    first: i64,
    bound: bool,
    seen: &Mutex<Seen>,
) {
    let authority = db.role_authority();
    let owner = authority.session("owner").expect("the owner's session");
    let guest = authority.session(GUEST).expect("the guest's session");
    let binding = bound.then(|| {
        let bound = authority.bind(&owner, "calls", &Pins::default());
        bound.expect("the owner binds")
    });
    for id in (first..).step_by(usize::try_from(WRITERS).unwrap()) {
        let done = match &binding {
            Some(b) => {
                let args = vec![Value::Int(id), Value::Text(format!("user {id}").into())];
                let task = b.submit(1, args, TaskOptions::default());
                completion(rt, &task.expect("the call is admitted"))
            }
            None => sent(rt, &owner, &insert(id)),
        };
        let Completion::Committed { position, .. } = done else {
            panic!("the insert of user {id} commits: {done:?}");
        };
        {
            let mut s = seen.lock().unwrap();
            s.acked.insert(id, position);
            s.by_session.insert(id);
            s.failed.sent += 1;
        }
        let failed = |reason| Completion::Failed(Error::Rejected { reason });
        let taken = failed(RejectReason::KeyViolation {
            relation: "app::users".to_owned(),
            key: format!("users.key({id})"),
        });
        assert_eq!(taken, sent(rt, &owner, &insert(id)));
        {
            let mut s = seen.lock().unwrap();
            s.failed.answered += 1;
            s.denied.sent += 1;
        }
        let denied = failed(RejectReason::Denied {
            detail: format!("role `{GUEST}` may not run this text"),
        });
        assert_eq!(denied, sent(rt, &guest, &insert(id)));
        seen.lock().unwrap().denied.answered += 1;
    }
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

/// Returns, in hex as a query prints it, the BLAKE3-256 hash of the change set of the insert of
/// user `id`: one constructor relation, `users` (relation variable id 1026) and `User` (tag
/// 1025) as `uvarint`s, then one inserted row, its key as eight little-endian bytes and its name
/// as a length and its bytes, and no deleted row.
fn changes_of(id: i64) -> String {
    let name = format!("user {id}");
    let mut set = vec![1, 0x82, 0x08, 0x81, 0x08, 1];
    set.extend(id.to_le_bytes());
    set.push(u8::try_from(name.len()).expect("a name under 128 bytes"));
    set.extend(name.as_bytes());
    set.push(0);
    format!("0x{}", blake3::hash(&set).to_hex())
}

/// Returns the position of each `Commit` row of `db`, by the user of `users` its change set
/// inserts.
///
/// Panics:
/// - A row's change set inserts no user of `users`, or two rows insert one.
fn commit_rows(db: &Database<SimRuntime>, users: &BTreeSet<i64>) -> BTreeMap<i64, Position> {
    let text = "from a in catalog::audit.Commit \
                select { changes: a.changes, epoch: a.position.epoch, lsn: a.position.lsn, \
                history: a.position.history }";
    let of: BTreeMap<String, i64> = users.iter().map(|&id| (changes_of(id), id)).collect();
    let rows = api::query(db, text);
    let placed: Vec<(i64, Position)> = (rows.iter())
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
                history: part("history"),
            };
            let changes = field("changes");
            let id = of.get(&changes).unwrap_or_else(|| {
                panic!("the change set {changes} inserts a user of the database")
            });
            (*id, at)
        })
        .collect();
    let by_user: BTreeMap<i64, Position> = placed.iter().copied().collect();
    assert_eq!(by_user.len(), placed.len(), "one row inserts each user");
    by_user
}

/// Returns the `seq` of each row of `catalog::audit` of `db`.
pub(super) fn audit_seqs(db: &Database<SimRuntime>) -> BTreeSet<i64> {
    (api::query(db, "from a in catalog::audit select a.seq").iter())
        .map(|r| {
            let n = r.trim_start_matches("audit.key(").trim_end_matches(')');
            n.parse()
                .unwrap_or_else(|_| panic!("a key prints as audit.key(N): {r}"))
        })
        .collect()
}

/// Returns the descriptors of the ledger of `db` in position order and its seals in number order.
pub(super) fn ledger(db: &Database<SimRuntime>) -> (Vec<Descriptor>, Vec<Seal>) {
    let w = db.tested_db();
    let tx = w.begin_untracked().expect("an untracked read begins");
    let mut seen = w.ledger_seen(&tx).expect("the ledger reads");
    w.end_untracked(tx);
    seen.descriptors.sort_by_key(|d| d.position);
    seen.seals.sort_by_key(|s| s.number);
    (seen.descriptors, seen.seals)
}

/// Returns the `seq` lists of the descriptors of the ledger of `db`, by position.
fn descriptors(db: &Database<SimRuntime>) -> BTreeMap<At, Vec<i64>> {
    let w = db.tested_db();
    let tx = w.begin_untracked().expect("an untracked read begins");
    let seen = w.ledger_seen(&tx).expect("the ledger reads");
    w.end_untracked(tx);
    let placed: Vec<(At, Vec<i64>)> = (seen.descriptors.into_iter())
        .map(|d| (d.position, d.seqs))
        .collect();
    let by_position: BTreeMap<At, Vec<i64>> = placed.iter().cloned().collect();
    assert_eq!(
        by_position.len(),
        placed.len(),
        "one descriptor at each position"
    );
    by_position
}

/// Run round `round` on `sim`: [`WRITERS`] writers commit one user each at a time from user
/// `1000 * round`, those over sessions sending failing calls between, with pages flushed and checkpoints taken beside them, until a crash at a drawn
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
        let mut draw = Rng::new(round);
        rt.crash_after(Duration::from_micros(4000 + draw.below(12_000)));
        for w in 0..WRITERS {
            let (db, rt_w, seen) = (db.clone(), rt.clone(), shared.clone());
            rt.spawn("writer", move || {
                if w >= 2 {
                    return write_over_session(&rt_w, &db, first + w, w == 3, &seen);
                }
                for id in (first + w..).step_by(usize::try_from(WRITERS).unwrap()) {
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
    /// Those of the checked that a role session committed.
    by_session: usize,
    failed: Calls,
    denied: Calls,
    lost: usize,
    imaged: BTreeSet<u64>,
    shared: BTreeSet<Vec<u64>>,
}

impl Reached {
    /// Check `db`, recovered after round `round` whose writers did `seen`, as
    /// [`each_commit_row_holds_the_position_of_its_commit_record_across_crashes`] states.
    fn check(&mut self, db: &Database<SimRuntime>, round: u64, seen: &Seen) {
        let users = users(db);
        let rows = commit_rows(db, &users);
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
            users,
            rows.keys().copied().collect::<BTreeSet<_>>(),
            "round {round}: a row for each user, inserting it"
        );
        for (id, at) in &seen.acked {
            assert_eq!(
                rows.get(id),
                Some(at),
                "round {round}: the row of user {id} holds the position it was acknowledged with"
            );
            self.checked.insert(*at);
        }
        self.by_session += seen.by_session.len();
        for (all, of, text) in [
            (
                &mut self.failed,
                seen.failed,
                "from a in catalog::audit.Call select a.outcome",
            ),
            (
                &mut self.denied,
                seen.denied,
                "from a in catalog::audit.Denied select a.origin",
            ),
        ] {
            all.sent += of.sent;
            all.answered += of.answered;
            let rows = api::query(db, text);
            let found = rows.iter().filter(|r| *r != "Succeeded").count();
            assert!(
                (all.answered..=all.sent).contains(&found),
                "round {round}: {found} rows of {all:?} calls: {text}"
            );
        }
        for (id, at) in &rows {
            let commit = by_lsn.get(&at.lsn).unwrap_or_else(|| {
                panic!("round {round}: the row of user {id} at {at:?} names no commit record")
            });
            assert_eq!(
                vec![at.epoch; 2],
                commit.stamps.iter().map(|s| s.epoch).collect::<Vec<_>>(),
                "round {round}: the stamps of the `Commit` row and the ledger descriptor of the \
                 commit of the row of user {id}"
            );
        }
        let described = descriptors(db);
        for (id, at) in &rows {
            let place = At {
                epoch: at.epoch,
                lsn: at.lsn,
            };
            assert!(
                described.contains_key(&place),
                "round {round}: the commit of the row of user {id} at {at:?} has a descriptor"
            );
        }
        let named: Vec<i64> = described.values().flatten().copied().collect();
        assert_eq!(
            audit_seqs(db),
            named.iter().copied().collect::<BTreeSet<_>>(),
            "round {round}: the descriptors name every row of catalog::audit and no other"
        );
        assert_eq!(
            named.len(),
            audit_seqs(db).len(),
            "round {round}: no two descriptors name one row"
        );
        self.lost += seen.logged.iter().filter(|id| !users.contains(id)).count();
        let mut batches: BTreeMap<usize, Vec<u64>> = BTreeMap::new();
        for c in logged.iter().filter(|c| !c.stamps.is_empty()) {
            batches.entry(c.batch).or_default().push(c.lsn.get());
            if c.stamps.iter().any(|s| s.imaged) {
                self.imaged.insert(c.lsn.get());
            }
        }
        (self.shared).extend(batches.into_values().filter(|b| b.len() >= 2));
    }

    /// Returns whether a floor is not reached yet.
    fn short(&self) -> bool {
        self.checked.len() < 64
            || self.by_session < 32
            || self.failed.answered < 16
            || self.denied.answered < 16
            || self.lost < 2
            || self.imaged.len() < 2
            || self.shared.len() < 2
    }
}

/// Rounds of two writers in process and two over role sessions committing one user each at a time,
/// the sessions sending a failing and a denied call after each, with pages flushed and
/// checkpoints taken beside them, each crashed at a drawn instant, until the floors are reached.
/// After each recovery: every acknowledged commit holds one `Commit` row whose position is the
/// one it was acknowledged with; every `Commit` row's position is the LSN of a commit record of
/// the retained log whose batch stamped one field with that epoch and LSN right before it; and
/// there is one `Commit` row for each user, so none for a call that failed; and each failed or
/// denied call answered left its one `Call` or `Denied` row. A dump restores and an offline compaction copies
/// every `Commit` row with its position.
#[test]
fn each_commit_row_holds_the_position_of_its_commit_record_across_crashes() {
    let mut sim = Sim::new(61, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &log(), &open::options(2));
        let authority = db.role_authority();
        authority.create_role(GUEST).expect("the role");
        (authority.grant_capability(GUEST, Capability::Adhoc, false)).expect("the capability");
        db.close().unwrap();
    });
    let (mut reached, mut crashed) = (Reached::default(), 0);
    let kept = sweep(0..8);
    draw_until(kept.clone(), kept.end..kept.end + 56, &mut |round| {
        let seen = crashed_round(&mut sim, round);
        crashed += 1;
        process::run(&mut sim, |rt| {
            let db = open::open(&rt, FILE, &log(), &reopen()).unwrap();
            reached.check(&db, round, &seen);
            db.close().unwrap();
        });
        reached.short()
    });
    eprintln!(
        "reached over {crashed} rounds: {} acknowledged commits checked against 64, {} of them over \
         sessions against 32, {} failed and {} denied calls against 16, {} commits lost to their \
         crash against 2, {} stamps after an owed image against 2, {} batches of two stamped \
         commits against 2",
        reached.checked.len(),
        reached.by_session,
        reached.failed.answered,
        reached.denied.answered,
        reached.lost,
        reached.imaged.len(),
        reached.shared.len()
    );
    assert_reached("a crashed round", crashed, 1);
    assert_reached("an acknowledged commit checked", reached.checked.len(), 64);
    assert_reached("a commit of a session checked", reached.by_session, 32);
    assert_reached("a failed call answered", reached.failed.answered, 16);
    assert_reached("a denied call answered", reached.denied.answered, 16);
    assert_reached("a commit logged and lost to its crash", reached.lost, 2);
    assert_reached(
        "a stamp after an image of its page",
        reached.imaged.len(),
        2,
    );
    assert_reached("a batch of two stamped commits", reached.shared.len(), 2);
    process::run(&mut sim, |rt| {
        let db = open::open(&rt, FILE, &log(), &reopen()).unwrap();
        db.close().unwrap();
        let db = open::open(&rt, FILE, &log(), &reopen()).unwrap();
        let users = users(&db);
        let rows = commit_rows(&db, &users);
        let sealed = ledger(&db);
        assert!(!sealed.1.is_empty(), "the source holds a sealed block");
        api::results(&db, r#"dump to "rows-dump""#);
        db.close().unwrap();
        let archive = ArchiveTarget::path("rows-dump").unwrap();
        let latest = RestorePoint::Latest;
        restore_in(rt.clone(), &archive, "restored.adt", latest, &reopen()).unwrap();
        compact_in(rt.clone(), FILE, "compacted.adt", &reopen()).unwrap();
        for copy in ["restored.adt", "compacted.adt"] {
            let db = open::open(&rt, copy, &log(), &reopen()).unwrap();
            assert_eq!(rows, commit_rows(&db, &users), "{copy}");
            assert_eq!(
                sealed,
                ledger(&db),
                "{copy}: the ledger as the source holds it"
            );
            db.close().unwrap();
        }
    });
}

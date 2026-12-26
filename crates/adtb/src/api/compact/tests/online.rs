//! Online compaction by the `compact` command: what the database holds and where its files are
//! after the switch, commits and reads interleaved with the copy, catch-up and switch, and a crash
//! at any point of the run.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb_sim::{Action, Config, Match, Plan, Sim, SimRuntime};
use adtb_testkit::profile::{assert_reached, count};
use adtb_testkit::{process, search};

use crate::api::OUTPACED;
use crate::catalog::Reading;
use crate::runtime::{Clock, Io, Op, OpKind, Runtime, Threads};
use crate::test_world::open;
use crate::{CallOptions, Database, Error, Log, OpenOptions, Value};
use adtb_store::storage::file_id_at;

const FILE: &str = "app.adt";
const COPY: &str = "copy.adt";
const APP: &str = r"module app
add module app
add type Entry = { id: I64, by: I64 }
add relation entries : Entry key id
add type Pair = { side: Text, amount: I64 }
add relation pairs : Pair key side
";
/// The total the two rows of `pairs` hold after every transfer.
const TOTAL: i64 = 100;
/// The first id of the entries a seeded file holds, above every id a run's writers insert.
const SEEDED: u64 = 1_000_000;

fn log() -> Log {
    Log::new([APP])
}

fn no_create() -> OpenOptions {
    OpenOptions {
        create: None,
        ..open::options(2)
    }
}

fn run(db: &Database<SimRuntime>, text: &str) -> Result<Vec<crate::DynRows>, Error> {
    db.query_text(text, &[], &CallOptions::default())
        .map(|r| r.items)
}

/// Returns the rows `text` answers on `db`, each printed.
fn printed(db: &Database<SimRuntime>, text: &str) -> Vec<String> {
    let mut results = run(db, text).unwrap_or_else(|e| panic!("`{text}`: {e:?}"));
    let rows = results.pop().expect("a query has a result");
    let form = rows.form().clone();
    let mut out: Vec<String> = rows
        .map(|r| adtb_lang::textual::print(&r.unwrap(), &form).unwrap())
        .collect();
    out.sort();
    out
}

/// Returns the ids of the rows of `entries`.
fn entry_ids(db: &Database<SimRuntime>) -> BTreeSet<u64> {
    let mut results = run(db, "from e in app::entries select e.id").expect("entries read");
    let rows = results.pop().expect("a query has a result");
    rows.map(|r| match r.unwrap() {
        Value::Int(id) => u64::try_from(id).expect("an id is positive"),
        other => panic!("an id is an integer, not {other:?}"),
    })
    .collect()
}

/// Sleep `d` of the simulated clock.
fn nap(rt: &SimRuntime, d: Duration) {
    let mut io = rt.io();
    io.submit(Op::Timer { at: rt.now() + d });
    while io.poll().is_none() {
        rt.park();
    }
}

/// Wait until `sys::jobs` shows no job.
fn wait_jobs(rt: &SimRuntime, db: &Database<SimRuntime>) {
    while !printed(db, "sys::jobs").is_empty() {
        nap(rt, Duration::from_millis(1));
    }
}

/// Returns a device holding `FILE` with both rows of `pairs` and the entries `0..n`, closed.
fn seeded(n: u64) -> search::Files {
    let mut sim = Sim::new(1, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &log(), &open::options(2));
        run(
            &db,
            &format!(
                r#"transact
  insert pairs {{ side: "a", amount: {TOTAL} }}
  insert pairs {{ side: "b", amount: 0 }}"#
            ),
        )
        .unwrap();
        for id in 0..n {
            let id = SEEDED + id;
            run(&db, &format!("insert entries {{ id: {id}, by: 0 }}")).unwrap();
        }
        db.close().unwrap();
    });
    sim.files()
}

#[test]
fn compact_starts_a_job_and_the_database_moves_to_the_new_file() {
    let mut sim = Sim::with_files(2, Config::default(), seeded(20));
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::default(), &no_create());
        let old = file_id_at(&rt, FILE).unwrap();
        let mut older = Some(insert_uncommitted(&db, 2 * SEEDED));
        let job = printed(&db, r#"compact into "copy.adt""#);
        assert_eq!(vec!["{ job: jobs.key(1) }".to_owned()], job);
        let text = "from j in sys::jobs where j.id == sys::jobs.key(1) \
                    select { kind: j.kind, target: j.target, phase: j.phase, done: j.done }";
        let mut seen: Vec<(String, f64)> = Vec::new();
        loop {
            let rows = printed(&db, text);
            let [row] = rows.as_slice() else {
                assert_eq!(Vec::<String>::new(), rows, "at most the job's row");
                break;
            };
            let field = |name: &str| row.split(&format!("{name}: ")).nth(1).unwrap().to_owned();
            let done = field("done").split(' ').next().unwrap().to_owned();
            let phase = field("phase").split('"').nth(1).unwrap().to_owned();
            let whole = format!(
                r#"{{ kind: Compact, target: "copy.adt", phase: "{phase}", done: {done} }}"#
            );
            assert_eq!(&whole, row);
            let done: f64 = done.parse().unwrap();
            if phase.starts_with("waiting")
                && let Some(t) = older.take()
            {
                t.rollback().unwrap();
            }
            if seen.last().is_none_or(|(p, d)| *p != phase || *d != done) {
                seen.push((phase, done));
            }
            nap(&rt, Duration::from_millis(1));
        }
        assert!(
            older.is_none(),
            "the job never waited for the older transaction"
        );
        drop(older);
        assert_reached("a phase of the job", seen.len(), 2);
        for pair in seen.windows(2) {
            assert!(pair[0].1 <= pair[1].1, "the job's progress fell: {seen:?}");
        }
        assert_eq!(Vec::<String>::new(), printed(&db, "sys::verify_findings"));
        assert_eq!(
            (SEEDED..SEEDED + 20).collect::<BTreeSet<u64>>(),
            entry_ids(&db)
        );
        run(&db, "insert entries { id: 1, by: 1 }").unwrap();
        let new = file_id_at(&rt, FILE).unwrap();
        assert_ne!(old, new, "the database file is the new file");
        assert_eq!(
            None,
            file_id_at(&rt, COPY).unwrap(),
            "the new file left its name"
        );
        db.close().unwrap();
        let db = open::opened(&rt, FILE, &Log::default(), &no_create());
        let held: BTreeSet<u64> = [1].into_iter().chain(SEEDED..SEEDED + 20).collect();
        assert_eq!(held, entry_ids(&db));
        db.close().unwrap();
    });
    assert_eq!(
        Vec::<String>::new(),
        leftovers(&sim.files()),
        "files besides the database"
    );
}

/// Each acknowledged commit's id, with the device events recorded when it was acknowledged.
type Acks = Arc<Mutex<Vec<(usize, u64)>>>;

/// What the clients of one run saw, outside the simulated process.
#[derive(Default)]
struct Seen {
    next: u64,
    /// Whether the compaction's job runs, as the starting client last saw it.
    running: bool,
    /// The commits acknowledged while the job ran.
    during: usize,
    /// Whether the job ended, which ends the reads.
    ended: bool,
    /// The reads made, by the id of the database file once each was answered.
    reads: Vec<Option<[u8; 16]>>,
    /// How long the job of the last run took, from the command to the end of `sys::jobs`'s row.
    job: Duration,
}

/// The writers and readers of a run, each on a thread of its own.
const WRITERS: usize = 3;
const WRITES: usize = 12;
/// The pause between two reads.
const READ_GAP: Duration = Duration::from_millis(20);
/// The pause between two moves, which go on until the job ends.
const MOVE_GAP: Duration = Duration::from_millis(3);
/// The reads made after the job ended.
const READS_AFTER: usize = 3;
/// How long the writes after the job last.
const TAIL: Duration = Duration::from_millis(200);

/// Run `compact` on `db` while writers insert entries under ids `ledger` records and a client
/// moves amounts between the two rows of `pairs`, and a reader reads both. Panic when a read
/// sees the rows of `pairs` sum to other than [`TOTAL`] or sees fewer entries than an earlier
/// read, or, unless the run may crash, when a write fails.
fn workload(rt: &SimRuntime, db: &Database<SimRuntime>, acks: &Acks, seen: &Arc<Mutex<Seen>>) {
    let mut threads = Vec::new();
    for w in 0..WRITERS {
        let (db, acks, seen, rt2) = (db.clone(), acks.clone(), seen.clone(), rt.clone());
        threads.push(rt.spawn(&format!("writer {w}"), move || {
            for _ in 0..WRITES {
                let id = {
                    let mut s = seen.lock().unwrap();
                    s.next += 1;
                    s.next
                };
                let text = format!("insert entries {{ id: {id}, by: {w} }}");
                match run(&db, &text) {
                    Ok(_) => {
                        acks.lock().unwrap().push((rt2.recorded(), id));
                        let mut s = seen.lock().unwrap();
                        if s.running {
                            s.during += 1;
                        }
                    }
                    Err(e) => panic!("`{text}`: {e:?}"),
                }
            }
        }));
    }
    {
        let (db, seen, rt2) = (db.clone(), seen.clone(), rt.clone());
        threads.push(rt.spawn("mover", move || {
            let mut moves = 0;
            while moves < WRITES || !seen.lock().unwrap().ended {
                let text = r#"transact
  update p in pairs where p.side == "a" set Pair { p with amount: p.amount - 1 }
  update p in pairs where p.side == "b" set Pair { p with amount: p.amount + 1 }"#;
                run(&db, text).unwrap_or_else(|e| panic!("a move: {e:?}"));
                moves += 1;
                nap(&rt2, MOVE_GAP);
            }
        }));
    }
    {
        let (db, seen, rt2) = (db.clone(), seen.clone(), rt.clone());
        threads.push(rt.spawn("reader", move || {
            let (mut least, mut past) = (0, 0);
            while past < READS_AFTER {
                if seen.lock().unwrap().ended {
                    past += 1;
                }
                let text = "{ total: sum(p.amount for p in pairs), \
                            entries: count(e for e in entries) }";
                let got = printed(&db, text);
                let (total, entries) = totals(&got);
                assert_eq!(TOTAL, total, "a read sees one snapshot: {got:?}");
                assert!(
                    entries >= least,
                    "a read lost entries: {entries} after {least}"
                );
                least = entries;
                let id = file_id_at(&rt2, FILE).unwrap();
                seen.lock().unwrap().reads.push(id);
                nap(&rt2, READ_GAP);
            }
        }));
    }
    let t0 = rt.now();
    seen.lock().unwrap().running = true;
    let job = printed(db, &format!(r#"compact into "{COPY}""#));
    assert_eq!(1, job.len(), "one row names the job: {job:?}");
    wait_jobs(rt, db);
    seen.lock().unwrap().job = rt.now().saturating_since(t0);
    {
        let mut s = seen.lock().unwrap();
        s.running = false;
        s.ended = true;
    }
    for t in threads {
        rt.join(t);
    }
    for _ in 0..WRITES {
        let id = {
            let mut s = seen.lock().unwrap();
            s.next += 1;
            s.next
        };
        let text = format!("insert entries {{ id: {id}, by: {WRITERS} }}");
        run(db, &text).unwrap_or_else(|e| panic!("`{text}`: {e:?}"));
        acks.lock().unwrap().push((rt.recorded(), id));
        nap(rt, TAIL / WRITES as u32);
    }
}

/// Returns the `total` and `entries` of the one row `got` prints.
fn totals(got: &[String]) -> (i64, i64) {
    let [row] = got else {
        panic!("one row: {got:?}");
    };
    let field = |name: &str| -> i64 {
        let at = row
            .find(&format!("{name}: "))
            .expect("the field is printed")
            + name.len()
            + 2;
        let digits: String = row[at..]
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        digits.parse().expect("an integer")
    };
    (field("total"), field("entries"))
}

#[test]
fn every_acknowledged_commit_is_in_the_new_file_and_every_read_sees_one_snapshot() {
    use std::sync::atomic::Ordering;
    let waiting = &crate::api::CAUGHT_WHILE_WAITING;
    let mut caught_over_seeds = 0;
    for seed in 0..count(3) {
        let caught = waiting.load(Ordering::Relaxed);
        let mut sim = Sim::with_files(seed, Config::default(), seeded(40));
        let acks: Acks = Arc::default();
        let seen = Arc::new(Mutex::new(Seen::default()));
        process::run(&mut sim, |rt| {
            let db = open::opened(&rt, FILE, &Log::default(), &no_create());
            let old = file_id_at(&rt, FILE).unwrap();
            workload(&rt, &db, &acks, &seen);
            assert_eq!(
                Vec::<String>::new(),
                printed(&db, "sys::verify_findings"),
                "seed {seed}"
            );
            assert_ne!(old, file_id_at(&rt, FILE).unwrap(), "seed {seed}: switched");
            let live = entry_ids(&db);
            db.close().unwrap();
            let db = open::opened(&rt, FILE, &Log::default(), &no_create());
            assert_eq!(live, entry_ids(&db), "seed {seed}: the reopened file");
            let acked: BTreeSet<u64> = acks.lock().unwrap().iter().map(|(_, id)| *id).collect();
            assert_eq!(
                (WRITERS + 1) * WRITES,
                acked.len(),
                "seed {seed}: every write"
            );
            let lost: Vec<&u64> = acked.difference(&live).collect();
            assert_eq!(
                Vec::<&u64>::new(),
                lost,
                "seed {seed}: acknowledged commits lost"
            );
            db.close().unwrap();
        });
        let s = seen.lock().unwrap();
        assert_reached(
            &format!("seed {seed}: a commit during the job"),
            s.during,
            1,
        );
        let first = s.reads.first().copied().flatten();
        let before = s.reads.iter().filter(|id| **id == first).count();
        let after = s.reads.len() - before;
        assert_reached(&format!("seed {seed}: a read of the old file"), before, 1);
        assert_reached(&format!("seed {seed}: a read of the new file"), after, 1);
        caught_over_seeds += waiting.load(Ordering::Relaxed) - caught;
    }
    assert_reached("a row copied while calls waited", caught_over_seeds, 1);
}

/// The steps of a compaction a crash search must crash at, each by the ops that take it.
const STEPS: [&str; 7] = [
    "a header note write",
    "a directory sync",
    "the old log set aside",
    "the new log taking the database's log name",
    "the new file taking the database's name",
    "the old log's removal",
    "a commit acknowledged",
];

/// Returns the step of [`STEPS`] op `op` takes, if any.
fn step_of(op: &adtb_sim::Submitted) -> Option<usize> {
    let log = format!("{FILE}-log");
    let retired = format!("{log}.retired");
    let header = |o: &adtb_sim::Submitted| {
        matches!(o.offset(), Some(0 | 8192))
            && o.bytes()
                .is_some_and(|b| b.len() > 2036 && b[2032..2036] != [0; 4])
    };
    match op.kind() {
        OpKind::Write if [FILE, COPY].contains(&op.path()?) && header(op) => Some(0),
        OpKind::SyncDir => Some(1),
        OpKind::Rename if op.from() == Some(log.as_str()) => Some(2),
        OpKind::Rename if op.path() == Some(log.as_str()) => Some(3),
        OpKind::Rename if op.path() == Some(FILE) => Some(4),
        OpKind::Remove | OpKind::RemoveDir if op.path()?.starts_with(&retired) => Some(5),
        _ => None,
    }
}

#[test]
fn a_crash_anywhere_in_a_compaction_keeps_every_acknowledged_commit_and_one_file() {
    crash_search(0);
}

#[test]
fn a_crash_anywhere_in_a_compaction_of_another_interleaving_keeps_every_acknowledged_commit() {
    crash_search(1);
}

#[test]
fn a_crash_anywhere_in_a_compaction_of_a_third_interleaving_keeps_every_acknowledged_commit() {
    crash_search(2);
}

/// Crash a compaction run with seed `seed` at chosen device events, the ops of each of [`STEPS`]
/// among them, and check that every acknowledged commit is in the file that opens and nothing
/// else is left.
fn crash_search(seed: u64) {
    let files = seeded(40);
    let mut reached = [0; STEPS.len()];
    {
        let acks: Acks = Arc::default();
        let old = Arc::new(Mutex::new(None));
        let steps: Arc<Mutex<BTreeMap<usize, usize>>> = Arc::default();
        let (mut before, mut after) = (0, 0);
        let workload = {
            let (acks, old, steps) = (acks.clone(), old.clone(), steps.clone());
            Box::new(move |rt: &SimRuntime| {
                let db = open::opened(rt, FILE, &Log::default(), &no_create());
                *old.lock().unwrap() = file_id_at(rt, FILE).unwrap();
                rt.arm(Match::any());
                let ops = rt.logged(Match::any());
                workload(rt, &db, &acks, &Arc::new(Mutex::new(Seen::default())));
                db.close().unwrap();
                let end = rt.recorded();
                let mut by_step: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
                for op in ops.entries() {
                    if let Some(step) = step_of(&op) {
                        by_step.entry(step).or_default().push(op.recorded());
                    }
                }
                let acked = acks.lock().unwrap().iter().map(|&(at, _)| at).collect();
                by_step.insert(STEPS.len() - 1, acked);
                let mut steps = steps.lock().unwrap();
                for (step, ats) in by_step {
                    let ends = [ats.first(), ats.last()].into_iter().flatten();
                    for at in ends.flat_map(|&at| [at, at + 1]).filter(|&at| at <= end) {
                        steps.insert(at, step);
                    }
                }
                steps.keys().copied().collect()
            })
        };
        search::each_distinct_crash_image(&files, seed, count(4), 1, workload, &mut |at, image| {
            let events = at.clone();
            let (first, at) = at.into_inner();
            let acked: BTreeSet<u64> = acks
                .lock()
                .unwrap()
                .iter()
                .filter(|(recorded, _)| *recorded <= at)
                .map(|(_, id)| *id)
                .collect();
            let mut sim = Sim::with_files(first as u64, Config::default(), image);
            let (ids, total, now) = process::run(&mut sim, |rt| {
                let db = open::opened(&rt, FILE, &Log::default(), &no_create());
                let got = printed(&db, "{ total: sum(p.amount for p in pairs), entries: 0 }");
                let ids = entry_ids(&db);
                db.close().unwrap();
                (ids, totals(&got).0, file_id_at(&rt, FILE).unwrap())
            });
            assert_eq!(TOTAL, total, "seed {seed} event {at}: the pairs");
            let lost: Vec<&u64> = acked.difference(&ids).collect();
            assert_eq!(
                Vec::<&u64>::new(),
                lost,
                "seed {seed} event {at}: acknowledged commits lost"
            );
            assert_eq!(
                Vec::<String>::new(),
                leftovers(&sim.files()),
                "seed {seed} event {at}: after the reopen"
            );
            if now == *old.lock().unwrap() {
                before += 1;
            } else {
                after += 1;
            }
            for &step in steps.lock().unwrap().range(events).map(|(_, step)| step) {
                reached[step] += 1;
            }
        });
        assert_reached(
            &format!("seed {seed}: an image before the switch"),
            before,
            1,
        );
        assert_reached(&format!("seed {seed}: an image after the switch"), after, 1);
    }
    for (step, n) in STEPS.iter().zip(reached) {
        assert_reached(&format!("seed {seed}: a crash at {step}"), n, 1);
    }
}

/// Returns every file of `files` but the database file and its log.
fn leftovers(files: &search::Files) -> Vec<String> {
    files
        .keys()
        .filter(|p| !p.starts_with(&format!("{FILE}-log/")) && p.as_str() != FILE)
        .cloned()
        .collect()
}

fn invalid(detail: &str) -> Error {
    Error::Rejected {
        reason: crate::RejectReason::Invalid {
            detail: detail.into(),
        },
    }
}

/// Contract: a compaction's target is refused when it exists, lies in a directory that does not
/// exist or does not fit the file header, a compaction is refused while one runs and so is a
/// reindex, and after a
/// compaction the next incremental backup into a chain of the old file is refused naming the
/// chain, while a new chain takes a base and an incremental backup.
#[test]
fn after_a_compaction_an_old_chain_refuses_an_incremental_backup_and_a_new_chain_starts() {
    let mut sim = Sim::with_files(4, Config::default(), seeded(10));
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::default(), &no_create());
        printed(&db, r#"backup to "old""#);
        run(&db, "insert entries { id: 1, by: 0 }").unwrap();
        printed(&db, r#"backup to "old" incremental"#);
        let exists = "the compaction target `old` exists";
        adtb_testkit::refused_as(run(&db, r#"compact into "old""#), &invalid(exists), exists);
        printed(&db, &format!(r#"compact into "{COPY}""#));
        let runs = "a compaction of the database runs already";
        adtb_testkit::refused_as(
            run(&db, r#"compact into "other.adt""#),
            &invalid(runs),
            runs,
        );
        let reindex = "a compaction of the database runs";
        adtb_testkit::refused_as(run(&db, "reindex entries"), &invalid(reindex), reindex);
        wait_jobs(&rt, &db);
        let missing = "the directory of the compaction target `sub/none/x.adt` does not exist";
        let refused = run(&db, r#"compact into "sub/none/x.adt""#);
        adtb_testkit::refused_as(refused, &invalid(missing), missing);
        run(&db, "insert entries { id: 2, by: 0 }").unwrap();
        let holds = "the backup target `old` holds files";
        adtb_testkit::refused_as(
            run(&db, r#"backup to "old" incremental"#),
            &invalid(holds),
            holds,
        );
        printed(&db, r#"backup to "new""#);
        run(&db, "insert entries { id: 3, by: 0 }").unwrap();
        printed(&db, r#"backup to "new" incremental"#);
        db.close().unwrap();
        let db = open::opened(&rt, FILE, &Log::default(), &no_create());
        let long = format!("{}.adt", "s".repeat(2100));
        let full = format!(
            "the compaction target `{long}` does not fit the file header of 8192-byte pages"
        );
        let refused = run(&db, &format!(r#"compact into "{long}""#));
        adtb_testkit::refused_as(refused, &invalid(&full), &full);
        db.close().unwrap();
    });
    let left: Vec<String> = sim
        .files()
        .keys()
        .filter(|p| p.starts_with("sss"))
        .cloned()
        .collect();
    assert_eq!(
        Vec::<String>::new(),
        left,
        "a refused compaction leaves nothing"
    );
}

/// Contract: a close while a compaction runs stops it, leaves the database as it was with the
/// new file and everything its build made removed, and records why.
#[test]
fn a_close_during_a_compaction_leaves_the_old_file_and_nothing_else() {
    let mut sim = Sim::with_files(5, Config::default(), seeded(20));
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::default(), &no_create());
        let old = file_id_at(&rt, FILE).unwrap();
        printed(&db, &format!(r#"compact into "{COPY}""#));
        db.close().unwrap();
        assert_eq!(old, file_id_at(&rt, FILE).unwrap());
        let db = open::opened(&rt, FILE, &Log::default(), &no_create());
        assert_eq!(
            (SEEDED..SEEDED + 20).collect::<BTreeSet<u64>>(),
            entry_ids(&db)
        );
        let found = printed(
            &db,
            "from f in sys::verify_findings.Structure select f.where",
        );
        let why = format!(r#""compact into {COPY}: the call was cancelled""#);
        assert_eq!(vec![why], found);
        db.close().unwrap();
    });
    assert_eq!(Vec::<String>::new(), leftovers(&sim.files()));
}

/// Returns the phase of the one job `sys::jobs` shows, `None` when it shows none.
fn phase(db: &Database<SimRuntime>) -> Option<String> {
    let rows = printed(db, "from j in sys::jobs select j.phase");
    match rows.as_slice() {
        [] => None,
        [one] => Some(one.trim_matches('"').to_owned()),
        more => panic!("one job at most: {more:?}"),
    }
}

/// Wait until the one job of `db` shows `want` as its phase.
fn await_phase(rt: &SimRuntime, db: &Database<SimRuntime>, want: &str) {
    loop {
        match phase(db) {
            Some(now) if now == want => return,
            Some(_) => nap(rt, Duration::from_millis(1)),
            None => panic!("the job ended before its phase was {want}"),
        }
    }
}

/// Insert entry `id` in a transaction of `db` left open.
fn insert_uncommitted(
    db: &Database<SimRuntime>,
    id: u64,
) -> crate::AdHocTransaction<'_, SimRuntime> {
    let mut t = db.begin(&crate::TxnOptions::default()).unwrap();
    let text = format!("insert entries {{ id: {id}, by: 0 }}");
    t.query_text(&text, &[], &crate::TxnCallOptions::default())
        .unwrap_or_else(|e| panic!("`{text}`: {e:?}"));
    t
}

/// Contract: a switch keeps the findings of `verify` and its counters, the key of the next job
/// among them, and a read after the position of a commit made while the job ran sees that commit,
/// whether the commit's transaction began before the job, which the copy waits for, or during it.
#[test]
fn a_switch_keeps_findings_counters_and_the_positions_of_commits_made_during_the_job() {
    let mut sim = Sim::with_files(6, Config::default(), seeded(10));
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::default(), &no_create());
        printed(&db, r#"compact into "stopped.adt""#);
        db.close().unwrap();
        let db = open::opened(&rt, FILE, &Log::default(), &no_create());
        let found = printed(&db, "sys::verify_findings");
        assert_eq!(
            1,
            found.len(),
            "the stopped compaction's finding: {found:?}"
        );
        let before = insert_uncommitted(&db, 1);
        let job = printed(&db, &format!(r#"compact into "{COPY}""#));
        assert_eq!(vec!["{ job: jobs.key(2) }".to_owned()], job);
        let during = insert_uncommitted(&db, 2);
        await_phase(&rt, &db, "waiting for older transactions");
        let first = before.commit(None).unwrap();
        await_phase(&rt, &db, "waiting for calls");
        let old = file_id_at(&rt, FILE).unwrap();
        let positions = [first, during.commit(None).unwrap()];
        wait_jobs(&rt, &db);
        assert_ne!(old, file_id_at(&rt, FILE).unwrap(), "switched");
        for (id, at) in [1, 2].into_iter().zip(positions) {
            let options = CallOptions {
                after: Some(at),
                ..CallOptions::default()
            };
            let text = format!("from e in entries where e.id == {id} select e.by");
            let got = db.query_text(&text, &[], &options);
            let rows: Vec<Value> = got
                .unwrap()
                .items
                .pop()
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(
                vec![Value::Int(0)],
                rows,
                "entry {id} read after its commit"
            );
        }
        assert_eq!(found, printed(&db, "sys::verify_findings"));
        let next = printed(&db, r#"compact into "third.adt""#);
        assert_eq!(vec!["{ job: jobs.key(3) }".to_owned()], next);
        wait_jobs(&rt, &db);
        db.close().unwrap();
    });
}

/// Returns the deployment facts the latest commit of the closed `file` holds.
fn facts(rt: &SimRuntime, file: &str) -> crate::catalog::Deployed {
    let options = adtb_store::storage::Options {
        page_size: 8192,
        ..adtb_store::storage::Options::new(file)
    };
    let (pager, _) = adtb_store::storage::Pager::open(rt.clone(), &options).unwrap();
    let (catalog, txns, _) = crate::catalog::Catalog::open(rt.clone(), &pager).unwrap();
    let deployed = catalog
        .deployed(&mut Reading::default(), &pager, &txns)
        .unwrap();
    drop((catalog, txns));
    pager.close();
    deployed
}

/// Returns the id of the bundle whose registration's text names `name`.
fn registered(facts: &crate::catalog::Deployed, name: &str) -> i64 {
    let mut ids =
        (facts.registered.iter()).filter(|(_, m)| m.text.contains(&format!("bundle {name} ")));
    let (&id, _) = ids
        .next()
        .unwrap_or_else(|| panic!("no registration of {name}"));
    id
}

/// Contract: a bundle registered and a lease latched expired while a compaction runs, after its
/// copy, are in the file the database switched to.
#[test]
fn deployment_facts_written_during_a_compaction_are_in_the_new_file() {
    use crate::api::tests::dump::bundle;
    const READS: &str = "query one () -> I64 = 1\n";
    let mut sim = Sim::with_files(8, Config::default(), crate::api::tests::dump::undumped());
    process::run(&mut sim, |rt| {
        let log = Log::default();
        let db = open::opened(&rt, FILE, &log, &open::options(2));
        let authority = db.role_authority();
        let owner = authority.session("owner").unwrap();
        authority
            .register(&owner, &bundle("brief-1.0", " lease 1h", READS))
            .unwrap();
        adtb_testkit::common::sleep(&rt, Duration::from_secs(4 * 3600));
        db.close().unwrap();
        let before = facts(&rt, FILE);
        let brief = registered(&before, "brief-1.0");
        assert!(
            !before.expired.contains_key(&brief),
            "brief-1.0 not latched yet"
        );
        let db = open::opened(&rt, FILE, &log, &open::options(2));
        printed(&db, &format!(r#"compact into "{COPY}""#));
        let open_txn = db.begin(&crate::TxnOptions::default()).unwrap();
        await_phase(&rt, &db, "waiting for calls");
        let authority = db.role_authority();
        let owner = authority.session("owner").unwrap();
        authority
            .register(&owner, &bundle("late-1.0", "", READS))
            .unwrap();
        run(&db, "set setting LeaseGrace = { grace: 3h }").unwrap();
        let old = file_id_at(&rt, FILE).unwrap();
        open_txn.commit(None).unwrap();
        wait_jobs(&rt, &db);
        assert_ne!(old, file_id_at(&rt, FILE).unwrap(), "switched");
        db.close().unwrap();
        let after = facts(&rt, FILE);
        let late = registered(&after, "late-1.0");
        assert_eq!(
            None,
            before.registered.get(&late),
            "late-1.0 registered during the job"
        );
        assert!(
            after.expired.contains_key(&brief),
            "the latch of brief-1.0: {after:?}"
        );
        let mut families = before.families;
        families.insert("late".to_owned(), 1);
        assert_eq!(
            families, after.families,
            "the owner of family late, the owner role"
        );
    });
}

/// Contract: a compaction ends while a writer commits without pause until it has, switched to
/// the new file or stopped with a finding that writes outpaced the copy, and the database holds
/// every acknowledged commit.
#[test]
fn a_compaction_ends_under_a_writer_that_never_stops() {
    let mut sim = Sim::with_files(9, Config::default(), seeded(40));
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::default(), &no_create());
        let old = file_id_at(&rt, FILE).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let acked: Arc<Mutex<BTreeSet<u64>>> = Arc::default();
        let writer = {
            let (db, stop, acked) = (db.clone(), stop.clone(), acked.clone());
            rt.spawn("writer", move || {
                let mut id = 2 * SEEDED;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    id += 1;
                    let text = format!("insert entries {{ id: {id}, by: 0 }}");
                    run(&db, &text).unwrap_or_else(|e| panic!("`{text}`: {e:?}"));
                    acked.lock().unwrap().insert(id);
                }
            })
        };
        printed(&db, &format!(r#"compact into "{COPY}""#));
        let deadline = rt.now() + Duration::from_secs(600);
        while !printed(&db, "sys::jobs").is_empty() {
            assert!(
                rt.now() < deadline,
                "the job ends within 600 s of the sim's clock"
            );
            nap(&rt, Duration::from_millis(1));
        }
        let during = acked.lock().unwrap().len();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        rt.join(writer);
        let found = printed(&db, "sys::verify_findings");
        if file_id_at(&rt, FILE).unwrap() == old {
            let stopped = format!("where: \"compact into {COPY}: {OUTPACED}\" }}");
            assert_eq!(1, found.len(), "{found:?}");
            assert!(
                found[0].ends_with(&stopped),
                "the stop's finding: {found:?}"
            );
            assert_eq!(Vec::<String>::new(), leftovers(&rt.files()));
        } else {
            assert_eq!(Vec::<String>::new(), found, "switched");
        }
        assert_reached("a commit while the job ran", during, 1);
        let lost: Vec<u64> = acked
            .lock()
            .unwrap()
            .difference(&entry_ids(&db))
            .copied()
            .collect();
        assert_eq!(Vec::<u64>::new(), lost, "acknowledged commits lost");
        db.close().unwrap();
    });
}

/// Contract: when the rows commits change during a compaction pass the budget it keeps them in,
/// the job stops: the database stays the old file, the new one is removed, a finding says writes
/// outpaced the copy and the commit is in the database.
#[test]
fn a_compaction_whose_kept_rows_pass_the_budget_stops_and_keeps_the_old_file() {
    crate::write::KEPT_LIMIT.store(1, std::sync::atomic::Ordering::Relaxed);
    let mut sim = Sim::with_files(10, Config::default(), seeded(10));
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::default(), &no_create());
        let old = file_id_at(&rt, FILE).unwrap();
        printed(&db, &format!(r#"compact into "{COPY}""#));
        let blocker = db.begin(&crate::TxnOptions::default()).unwrap();
        await_phase(&rt, &db, "waiting for calls");
        run(
            &db,
            &format!("insert entries {{ id: {}, by: 0 }}", 2 * SEEDED),
        )
        .unwrap();
        blocker.commit(None).unwrap();
        wait_jobs(&rt, &db);
        let found = printed(&db, "sys::verify_findings");
        let stopped = format!("where: \"compact into {COPY}: {OUTPACED}\" }}");
        assert_eq!(1, found.len(), "{found:?}");
        assert!(
            found[0].ends_with(&stopped),
            "the stop's finding: {found:?}"
        );
        assert_eq!(old, file_id_at(&rt, FILE).unwrap(), "the old file stays");
        assert!(
            entry_ids(&db).contains(&(2 * SEEDED)),
            "the commit during the job"
        );
        db.close().unwrap();
        assert_eq!(Vec::<String>::new(), leftovers(&rt.files()));
    });
}

/// Contract: a compaction whose switch closes the old file without sealing its ledger leaves the
/// database open on the old file, serving reads and writes, with a finding that says why.
#[test]
fn a_switch_that_cannot_seal_the_ledger_leaves_the_source_open_and_serving() {
    let mut sim = Sim::with_files(12, Config::default(), seeded(3));
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::default(), &no_create());
        let old = file_id_at(&rt, FILE).unwrap();
        // The switch closes the new file, caught up with the old one's ledger, before the old one.
        let source = db.clone();
        let forge = Action::Run(Box::new(move || forge_descriptor(&source)));
        rt.plan(Plan::new().first(Match::kind(OpKind::Close).path(COPY), forge));
        printed(&db, &format!(r#"compact into "{COPY}""#));
        wait_jobs(&rt, &db);
        assert_eq!(old, file_id_at(&rt, FILE).unwrap(), "the old file stays");
        let why = format!(
            "compact into {COPY}: fatal: storage failure: the ledger's open block was not \
             sealed: a row of the ledger describing the commit at 1/{FORGED} names row 999999 of \
             catalog::audit, which is gone; the database stays the old file"
        );
        let text = "from f in sys::verify_findings.Structure select f.where";
        let found = printed(&db, text);
        assert!(found.contains(&format!("{why:?}")), "{found:?}");
        let insert = format!("insert entries {{ id: {}, by: 0 }}", 2 * SEEDED);
        run(&db, &insert).expect("the source serves writes");
        assert_eq!(4, entry_ids(&db).len(), "and reads");
        drop(db.close());
    });
}

/// The position of a commit no file holds.
const FORGED: u64 = 1 << 40;

/// Insert into the ledger of `db` a descriptor of a commit it does not hold.
fn forge_descriptor(db: &Database<SimRuntime>) {
    let w = db.tested_db();
    let tx = w.begin().expect("a transaction begins");
    let forged = crate::catalog::LedgerRead {
        descriptors: vec![crate::catalog::Descriptor {
            position: crate::catalog::At {
                epoch: 1,
                lsn: FORGED,
            },
            seqs: vec![999_999],
        }],
        seals: Vec::new(),
    };
    w.write_ledger(&tx, &forged)
        .expect("the descriptor is written");
    w.commit(tx, crate::write::Recorded::EngineOnly)
        .expect("the descriptor commits");
}

/// Contract: a switch ends while the program's metrics callback calls the database, and the
/// callback's calls succeed before and after it.
#[test]
fn a_switch_ends_while_the_metrics_callback_calls_the_database() {
    let mut sim = Sim::with_files(11, Config::default(), seeded(10));
    process::run(&mut sim, |rt| {
        let slot: Arc<Mutex<Option<Database<SimRuntime>>>> = Arc::default();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let f = {
            let (slot, calls) = (slot.clone(), calls.clone());
            move |_: &crate::Metrics| {
                let db = slot.lock().unwrap().clone();
                if let Some(db) = db {
                    run(&db, "count(e for e in entries)").unwrap();
                    calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        };
        let options = OpenOptions {
            on_metrics: Some(crate::MetricsCallback::new(Duration::from_millis(1), f)),
            ..no_create()
        };
        let db = open::opened(&rt, FILE, &Log::default(), &options);
        *slot.lock().unwrap() = Some(db.clone());
        let old = file_id_at(&rt, FILE).unwrap();
        printed(&db, &format!(r#"compact into "{COPY}""#));
        let deadline = rt.now() + Duration::from_secs(600);
        while !printed(&db, "sys::jobs").is_empty() {
            assert!(
                rt.now() < deadline,
                "the job ends within 600 s of the sim's clock"
            );
            nap(&rt, Duration::from_millis(1));
        }
        assert_ne!(old, file_id_at(&rt, FILE).unwrap(), "switched");
        let before = calls.load(std::sync::atomic::Ordering::Relaxed);
        nap(&rt, Duration::from_millis(20));
        let after = calls.load(std::sync::atomic::Ordering::Relaxed);
        assert_reached("a callback call before the switch ended", before, 1);
        assert_reached("a callback call after the switch", after - before, 1);
        slot.lock().unwrap().take();
        db.close().unwrap();
    });
}

/// Returns the ledger of `db`, its descriptors in position order and its seals in number order.
fn ledger_of(db: &Database<SimRuntime>) -> crate::catalog::LedgerRead {
    let w = db.tested_db();
    let tx = w.begin_untracked().expect("an untracked read begins");
    let mut seen = w.ledger_seen(&tx).expect("the ledger reads");
    w.end_untracked(tx);
    seen.descriptors.sort_by_key(|d| d.position);
    seen.seals.sort_by_key(|s| s.number);
    seen
}

/// Returns the `seq` of each row of `catalog::audit` of `db`.
fn audit_seqs(db: &Database<SimRuntime>) -> BTreeSet<i64> {
    (printed(db, "from a in catalog::audit select a.seq").iter())
        .map(|r| {
            let n = r.trim_start_matches("audit.key(").trim_end_matches(')');
            n.parse()
                .unwrap_or_else(|_| panic!("a key prints as audit.key(N): {r}"))
        })
        .collect()
}

/// Contract: what `archive audit` removes while a compaction runs, after its copy, the rows of
/// `catalog::audit`, the seal of each block it empties and the descriptors that block counts, is
/// not in the file the database switched to, and every seal and row it left is.
#[test]
fn an_archive_during_a_compaction_removes_its_blocks_and_rows_from_the_new_file() {
    let dir = adtb_testkit::scratch::Scratch::new("compact", "archive");
    let archive = dir.path().join("a.txt");
    let mut sim = Sim::new(10, Config::default());
    process::run(&mut sim, move |rt| {
        let db = open::opened(&rt, FILE, &log(), &open::options(2));
        for block in 0..3 {
            for i in 0..3 {
                run(
                    &db,
                    &format!("insert entries {{ id: {}, by: 0 }}", block * 10 + i),
                )
                .unwrap();
            }
            nap(&rt, Duration::from_millis(1100));
        }
        printed(&db, "ledger digest");
        printed(&db, &format!(r#"compact into "{COPY}""#));
        let open_txn = db.begin(&crate::TxnOptions::default()).unwrap();
        await_phase(&rt, &db, "waiting for calls");
        let before = ledger_of(&db);
        let first = &before.seals[0];
        let gone: Vec<_> = (before.descriptors.iter())
            .filter(|d| first.first <= d.position && d.position <= first.last)
            .cloned()
            .collect();
        let n = gone.iter().flat_map(|d| d.seqs.clone()).max().unwrap();
        printed(
            &db,
            &format!(
                "archive audit through {n} to {:?}",
                archive.display().to_string()
            ),
        );
        let left = ledger_of(&db);
        let rows = audit_seqs(&db);
        assert!(
            !left.seals.contains(first) && rows.iter().all(|&s| s > n),
            "the archive removed block {} and the rows through {n}",
            first.number
        );
        let old = file_id_at(&rt, FILE).unwrap();
        open_txn.commit(None).unwrap();
        wait_jobs(&rt, &db);
        assert_ne!(old, file_id_at(&rt, FILE).unwrap(), "switched");
        let now = ledger_of(&db);
        assert!(
            (now.seals.iter()).all(|s| s.number != first.number),
            "block {} left the new file: {:?}",
            first.number,
            now.seals
        );
        assert!(
            gone.iter().all(|d| !now.descriptors.contains(d)),
            "the descriptors of block {} left the new file",
            first.number
        );
        for s in &left.seals {
            assert!(
                now.seals.contains(s),
                "the new file keeps block {}",
                s.number
            );
        }
        let kept = audit_seqs(&db);
        assert!(kept.is_superset(&rows), "the new file keeps every row left");
        assert!(
            kept.iter().all(|&s| s > n),
            "no row through {n} is in the new file"
        );
        db.close().unwrap();
    });
}

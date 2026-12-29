//! The ledger under commits that hold a sequence number while others commit, seal, export and
//! archive past it, and beside an online compaction: every digest exported verifies, each row
//! acknowledged is in the file or one archive, and no block of a compacted file spans the switch.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::Rng;
use adtb_testkit::common::sleep;
use adtb_testkit::process::finished;
use adtb_testkit::profile::{assert_reached, sweep};
use adtb_testkit::scratch::Scratch;

use crate::api::Gathered;
use crate::exec::Val;
use crate::runtime::Threads as _;
use crate::test_world::{api, open};
use crate::{CallOptions, Database, Error, Log, RejectReason};
use adtb_store::steps::Step;

pub(super) const USERS: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
";

const WRITERS: u64 = 3;

/// The numbers drawn for an archive before a round goes on without one.
const DRAWS: usize = 4;

/// The longest a writer holds a sequence number it drew before its commit.
const HELD: u64 = 4000;

fn seq_of(row: &Val) -> i64 {
    match row {
        Val::Ctor(_, fields) => match fields.first() {
            Some(&Val::Int(seq)) => seq,
            _ => panic!("an audit row leads with its seq: {row}"),
        },
        _ => panic!("an audit row is a constructor: {row}"),
    }
}

fn unhex(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex"))
        .collect()
}

/// Run the command `text` on `db`, again for as long as it fails to serialize. Returns its rows,
/// printed.
pub(super) fn run(db: &Database<SimRuntime>, text: &str) -> Result<Vec<String>, Error> {
    loop {
        match db.query_text(text, &[], &CallOptions::default()) {
            Err(Error::Retry { .. }) => {}
            Err(e) => return Err(e),
            Ok(mut done) => {
                let rows = done.items.pop().expect("the command has a result");
                return Ok(api::printed(rows));
            }
        }
    }
}

/// An archive taken: the number it reached through, and its text.
struct Archive {
    through: i64,
    text: String,
}

impl Archive {
    /// Returns the `seq` of each row the archive's document holds.
    fn rows(&self) -> BTreeSet<i64> {
        (self.text.lines())
            .skip_while(|l| *l != "data catalog::audit")
            .skip(1)
            .take_while(|l| *l != "ledger")
            .map(|l| {
                let (_, rest) = (l.split_once("seq: audit.key(")).expect("a row prints its seq");
                let (n, _) = rest.split_once(')').expect("a key closes");
                n.parse().expect("a seq is a number")
            })
            .collect()
    }

    /// Returns the `seq` of each row of each commit the archive describes, by its position.
    fn entries(&self) -> BTreeMap<(u64, u64), BTreeSet<i64>> {
        (self.text.lines())
            .filter_map(|l| l.strip_prefix("descriptor "))
            .map(|l| {
                let words: Vec<&str> = l.split(' ').collect();
                let [e, l, seqs] = words.as_slice() else {
                    panic!("a descriptor line holds three words: {l}")
                };
                let seqs = seqs.split(',').map(|n| n.parse().expect("a seq"));
                (
                    (e.parse().expect("an epoch"), l.parse().expect("an LSN")),
                    seqs.collect(),
                )
            })
            .collect()
    }
}

/// What the clients of a run saw.
#[derive(Default)]
pub(super) struct Seen {
    /// The position each insert was acknowledged at.
    acked: Vec<(u64, u64)>,
    digests: Vec<Vec<u8>>,
    archives: Vec<Archive>,
}

/// What the search reached.
#[derive(Default)]
struct Reached {
    seeds: usize,
    archives: usize,
    digests: usize,
    /// The archives through a number below that of an earlier one.
    lower: usize,
    /// The rows an archive passed over that a later one held.
    late_archived: usize,
    /// The rows an archive passed over that a sealed block of the file held after it, each deleted
    /// from a copy.
    late_deleted: usize,
    /// The blocks a compacted file sealed after its switch.
    after_switch: usize,
    /// The archives taken before a switch.
    before_switch: usize,
    /// The archives verified against a digest exported before them.
    uncovered: usize,
}

/// Insert users into `db` as writer `w` of seed `seed` until `ended`, recording each
/// acknowledged position in `seen`.
fn writer(
    rt: &SimRuntime,
    db: &Database<SimRuntime>,
    seed: u64,
    w: u64,
    seen: &Mutex<Seen>,
    ended: &AtomicBool,
) {
    let mut rng = Rng::new(seed * 100 + w);
    for n in 0.. {
        if ended.load(Ordering::Acquire) {
            return;
        }
        let id = w * 100_000 + n;
        let text = format!(r#"insert users {{ id: users.key({id}), name: "u" }}"#);
        let done = (db.query_text(&text, &[], &CallOptions::default()))
            .unwrap_or_else(|e| panic!("seed {seed}: user {id} is inserted: {e:?}"));
        let at = done.commit.expect("an insert commits");
        seen.lock().unwrap().acked.push((at.epoch, at.lsn));
        sleep(rt, Duration::from_millis(rng.below(400)));
    }
}

/// Export the digest of `db` into `seen`.
pub(super) fn export(db: &Database<SimRuntime>, seen: &Mutex<Seen>, what: &str) {
    let rows = run(db, "ledger digest").unwrap_or_else(|e| panic!("{what}: it exports: {e:?}"));
    let hex = (rows[0].strip_prefix("{ digest: 0x"))
        .and_then(|r| r.strip_suffix(" }"))
        .unwrap_or_else(|| panic!("`{{ digest: 0x... }}`: {rows:?}"));
    seen.lock().unwrap().digests.push(unhex(hex));
}

/// Archive `db` through a number `rng` draws, one an earlier archive passed over when there is
/// one and the draw says so, into `dir`. Returns whether the command took it and did not refuse
/// it.
pub(super) fn archive(
    db: &Database<SimRuntime>,
    dir: &Scratch,
    rng: &mut Rng,
    seen: &Mutex<Seen>,
) -> bool {
    let rows: Vec<i64> = db.ledger_gathered().rows.iter().map(seq_of).collect();
    let (count, reached) = {
        let s = seen.lock().unwrap();
        let reached = s.archives.iter().map(|a| a.through).max();
        (s.archives.len(), reached.unwrap_or(0))
    };
    let late: Vec<i64> = rows.iter().copied().filter(|&n| n <= reached).collect();
    let n = match rng.pick_some(&late) {
        Some(&n) if rng.below(2) == 0 => n,
        _ => *rng.pick(&rows),
    };
    let path = dir.path().join(format!("a{count}.txt"));
    match run(db, &format!("archive audit through {n} to {path:?}")) {
        Ok(_) => {
            let text = std::fs::read_to_string(path).expect("the archive reads");
            let taken = Archive { through: n, text };
            seen.lock().unwrap().archives.push(taken);
            true
        }
        Err(Error::Rejected {
            reason: RejectReason::Invalid { .. },
        }) => false,
        Err(e) => panic!("the archive through {n} is taken or refused: {e:?}"),
    }
}

/// Check that `db` verifies with no finding against its last digest alone.
pub(super) fn verifies_alone(db: &Database<SimRuntime>, seen: &Mutex<Seen>, what: &str) {
    let s = seen.lock().unwrap();
    let last = s.digests.last().expect("a digest is exported");
    let found = db
        .verify_ledger(last, &[])
        .expect("the ledger reads")
        .findings;
    assert_eq!(Vec::<String>::new(), found, "{what}: alone");
}

/// Check that `db`, an archive just taken, verifies against its last digest alone, exported
/// before the archive, with findings that each say that the digest does not cover the archive.
fn uncovered(db: &Database<SimRuntime>, seen: &Mutex<Seen>, what: &str) {
    let s = seen.lock().unwrap();
    let last = s.digests.last().expect("a digest is exported");
    let found = db
        .verify_ledger(last, &[])
        .expect("the ledger reads")
        .findings;
    let says = "only a `Truncate` row past the block of the digest given accounts for that, so \
                the digest does not cover the archive: give the archives, or a digest exported \
                after it";
    assert!(!found.is_empty(), "{what}: the archive's rows are missed");
    for line in found {
        assert!(line.ends_with(says), "{what}: {line}");
    }
}

/// Check that `db` verifies with no finding against each digest of `seen` with every archive.
fn verifies_whole(db: &Database<SimRuntime>, seen: &Mutex<Seen>, what: &str) {
    let s = seen.lock().unwrap();
    let file = db.ledger_gathered();
    let archives: Vec<&str> = s.archives.iter().map(|a| a.text.as_str()).collect();
    assert!(!archives.is_empty(), "{what}: an archive is taken");
    for (k, digest) in s.digests.iter().enumerate() {
        let found = db.ledger_findings(&file, &archives, digest);
        assert_eq!(
            Vec::<String>::new(),
            found,
            "{what}: digest {k} with every archive"
        );
    }
}

/// Check that each commit `seen` records is described once by the file or described by it or an
/// archive holding its rows, and that each of its rows lies in one of them, `file` what the file
/// holds.
fn nothing_lost(file: &Gathered, seen: &Seen, what: &str) {
    let mut holders: BTreeMap<i64, usize> = BTreeMap::new();
    let mut entries: BTreeMap<(u64, u64), BTreeSet<i64>> = BTreeMap::new();
    for d in &file.ledger.descriptors {
        let at = (d.position.epoch, d.position.lsn);
        entries.insert(at, d.seqs.iter().copied().collect());
    }
    for a in &seen.archives {
        entries.extend(a.entries());
    }
    let archived = seen.archives.iter().flat_map(Archive::rows);
    for seq in file.rows.iter().map(seq_of).chain(archived) {
        *holders.entry(seq).or_default() += 1;
    }
    for at in &seen.acked {
        let seqs = (entries.get(at)).unwrap_or_else(|| panic!("{what}: {at:?} has its entry"));
        assert!(!seqs.is_empty(), "{what}: the entry at {at:?} names a row");
        for seq in seqs {
            let held = holders.get(seq).copied().unwrap_or(0);
            assert_eq!(1, held, "{what}: row {seq} of the commit at {at:?}");
        }
    }
}

/// Check that deleting a row of a sealed block of `file` that an archive of `seen` passed over is
/// found. Returns how many it deleted, each from a copy.
fn deletions_found(db: &Database<SimRuntime>, seen: &Mutex<Seen>, what: &str) -> usize {
    let (s, file) = (seen.lock().unwrap(), db.ledger_gathered());
    let through = s.archives.iter().map(|a| a.through).max().unwrap_or(0);
    let last = s.digests.last().expect("a digest is exported");
    let mut deleted = 0;
    for (i, seq) in file.rows.iter().map(seq_of).enumerate() {
        if seq > through {
            continue;
        }
        let d = (file.ledger.descriptors.iter())
            .find(|d| d.seqs.contains(&seq))
            .unwrap_or_else(|| panic!("{what}: an entry names row {seq}"));
        let sealed =
            (file.ledger.seals.iter()).find(|s| s.first <= d.position && d.position <= s.last);
        let Some(s) = sealed else {
            continue;
        };
        let mut edited = file.clone();
        edited.rows.remove(i);
        let gone = format!(
            "block {}: row {seq}, which the commit at {}/{} wrote, is gone",
            s.number, d.position.epoch, d.position.lsn
        );
        let found = db.ledger_findings(&edited, &[], last);
        assert_eq!(vec![gone], found, "{what}: row {seq} deleted");
        deleted += 1;
    }
    deleted
}

/// Count into `reached` the rows of the archives `seen` holds that an earlier one passed over.
fn passed_over(seen: &Seen, reached: &mut Reached) {
    let mut through = 0;
    for a in &seen.archives {
        reached.late_archived += a.rows().range(..=through).count();
        reached.lower += usize::from(a.through < through);
        through = through.max(a.through);
    }
}

/// Run the clients of seed `seed` beside archives, and beside an online compaction when
/// `compacts`, and check what they leave.
fn raced(rt: &SimRuntime, dir: &Scratch, seed: u64, compacts: bool, reached: &mut Reached) {
    let what = format!("seed {seed}");
    let db = open::opened(rt, open::FILE, &Log::new([USERS]), &open::options(2));
    let (seen, ended) = (
        Arc::new(Mutex::new(Seen::default())),
        Arc::new(AtomicBool::new(false)),
    );
    let mut rng = Rng::new(seed);
    if seed.is_multiple_of(2) {
        run(&db, "set setting RetentionWindow = { length: 1h }").expect("the window is set");
    }
    if !compacts {
        hold_numbers(rt, &db, seed);
    }
    let writers: Vec<_> = (0..WRITERS)
        .map(|w| {
            let (rt, db) = (rt.clone(), db.clone());
            let (seen, ended) = (seen.clone(), ended.clone());
            let threads = rt.clone();
            threads.spawn(&format!("writer {w}"), move || {
                writer(&rt, &db, seed, w, &seen, &ended);
            })
        })
        .collect();
    sleep(rt, Duration::from_millis(1100));
    let old = db.ledger_gathered().ledger.descriptors[0].position.epoch;
    let rounds = if compacts { 4 } else { 10 };
    for round in 0..rounds {
        sleep(rt, Duration::from_millis(300 + rng.below(900)));
        export(&db, &seen, &what);
        reached.late_deleted += deletions_found(&db, &seen, &what);
        for _ in 0..DRAWS {
            if archive(&db, dir, &mut rng, &seen) {
                uncovered(&db, &seen, &what);
                reached.uncovered += 1;
                sleep(rt, Duration::from_millis(1100));
                export(&db, &seen, &what);
                break;
            }
        }
        if compacts && round == 1 {
            reached.before_switch += seen.lock().unwrap().archives.len();
            run(&db, r#"compact into "copy.adt""#).expect("the compaction starts");
        }
        verifies_alone(&db, &seen, &what);
    }
    if compacts {
        while !api::query(&db, "sys::jobs").is_empty() {
            sleep(rt, Duration::from_millis(50));
        }
        assert_eq!(
            Vec::<String>::new(),
            api::query(&db, "sys::verify_findings"),
            "{what}: the compaction ends"
        );
        sleep(rt, Duration::from_millis(1100));
    }
    ended.store(true, Ordering::Release);
    for w in writers {
        rt.join(w);
    }
    sleep(rt, Duration::from_millis(1100));
    export(&db, &seen, &what);
    verifies_alone(&db, &seen, &what);
    verifies_whole(&db, &seen, &what);
    let file = db.ledger_gathered();
    if compacts {
        let mut epochs = BTreeSet::new();
        for s in &file.ledger.seals {
            assert_eq!(
                s.first.epoch, s.last.epoch,
                "{what}: block {} spans the switch",
                s.number
            );
            epochs.insert(s.last.epoch);
            reached.after_switch += usize::from(s.last.epoch != old);
        }
        assert!(epochs.len() >= 2 || !epochs.contains(&old), "{what}");
    }
    let s = seen.lock().unwrap();
    nothing_lost(&file, &s, &what);
    passed_over(&s, reached);
    reached.archives += s.archives.len();
    reached.digests += s.digests.len();
    reached.seeds += 1;
    drop(s);
    db.close().expect("the database closes");
}

/// Hold some of the commits of `db` between the draw of their `Commit` row's number and their
/// commit, for as long as seed `seed` draws, up to [`HELD`] milliseconds.
fn hold_numbers(rt: &SimRuntime, db: &Database<SimRuntime>, seed: u64) {
    let (rt, rng) = (rt.clone(), Mutex::new(Rng::new(seed ^ 0x5eed)));
    db.tested_pager().steps().set(Arc::new(move |step| {
        if step != Step::WriteInserted {
            return;
        }
        let pause = {
            let mut rng = rng.lock().unwrap();
            (rng.below(4) == 0).then(|| rng.below(HELD))
        };
        if let Some(ms) = pause {
            sleep(&rt, Duration::from_millis(ms));
        }
    }));
}

/// The most simulated time a scheduling step takes. The sealer takes a step each time it finds its
/// lock held, by an archive whose commit is held for up to [`HELD`] milliseconds.
const STEP: Duration = Duration::from_micros(100);

fn search(name: &str, seeds: std::ops::Range<u64>, compacts: bool) -> Reached {
    let mut reached = Reached::default();
    for seed in sweep(seeds) {
        let dir = Scratch::new(name, &format!("seed-{seed}"));
        let config = Config {
            jitter: STEP,
            ..Config::default()
        };
        let mut sim = Sim::new(seed, config);
        let (dir, reached) = (&dir, &mut reached);
        finished(&mut sim, move |rt| raced(&rt, dir, seed, compacts, reached));
    }
    assert_reached("seeds", reached.seeds, 1);
    assert_reached("archives", reached.archives, 2 * reached.seeds);
    assert_reached("digests", reached.digests, 4 * reached.seeds);
    assert_reached(
        "an archive its digest precedes",
        reached.uncovered,
        reached.seeds,
    );
    reached
}

/// Contract: a row whose number an archive passed over, since its commit came after, is verified,
/// is archived by a later archive and is lost by none, and its deletion is a finding.
#[test]
fn a_row_committed_after_an_archive_passed_its_number_is_verified_archived_and_never_lost() {
    let r = search("ledger-late", 300..308, false);
    assert_reached("an archive through a lower number", r.lower, 1);
    assert_reached("a late row in a later archive", r.late_archived, 3);
    assert_reached("a late row deleted", r.late_deleted, 3);
}

/// Contract: a compacted file keeps the source's block boundaries, so every digest exported and
/// every archive taken before the switch or after it verifies.
#[test]
fn a_compaction_keeps_the_blocks_the_digests_and_the_archives_of_its_source() {
    let r = search("ledger-compact", 320..322, true);
    assert_reached("an archive before the switch", r.before_switch, 1);
    assert_reached("a block sealed after the switch", r.after_switch, 1);
}

//! Restores of a chain of backups and the log archive to a commit position, an instant or a
//! schema version past the chain's end, checked against the state the test kept at each commit.

use crate::testing::Knobs;
use adtb_testkit::process;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use crate::runtime::{IoError, OpKind, Runtime};
use crate::test_world::{api, open};
use crate::{
    ArchiveTarget, Database, Error, Log, OpenOptions, Position, RejectReason, RestorePoint,
    TxnCallOptions, TxnOptions, restore_in,
};
use adtb_sim::{Action, Config, Match, Outcome, Plan, Sim, SimRuntime};
use adtb_sys::runtime::{Clock, Entropy, Threads};

use adtb_testkit::common;
use adtb_testkit::profile::{assert_reached, every_case, spread, sweep};
use adtb_testkit::search::{self, Files};

const FILE: &str = "src.adt";
const PAGE: usize = 8192;
const TARGET: &str = "bk";
const DEST: &str = "store";
const SEGMENT: u64 = 1 << 14;
/// A log block that holds more than one commit with its `Commit` row.
const LOG_BLOCK: u32 = 4096;
const COMMITS: usize = 10;
const PADS: i64 = 12;
const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Pad = { id: Key pads, body: Text }
add relation pads : Pad key id generate sequence
";

const MIGRATIONS: [&str; 3] = [
    APP,
    "module two\nadd module two\nadd type T = { id: Key ts }\nadd relation ts : T key id generate sequence\n",
    "module three\nadd module three\nadd type H = { id: Key hs }\nadd relation hs : H key id generate sequence\n",
];

/// The users the chain of backups holds: those of the base and of each incremental backup after it.
const CHAINED: i64 = 8;

fn log() -> Log {
    Log::new([APP])
}

/// Returns the log of the source's first `n` migrations.
fn first(n: usize) -> Log {
    Log::new(MIGRATIONS[..n].iter().copied())
}

fn source_options() -> OpenOptions {
    let mut testing = Knobs::default().with_segment_size(SEGMENT);
    testing.log_block = Some(LOG_BLOCK);
    OpenOptions {
        log_archive: Some(DEST.into()),
        testing,
        ..open::options(2)
    }
}

fn restore_options() -> OpenOptions {
    OpenOptions {
        create: None,
        log_archive: Some(DEST.into()),
        ..open::options(2)
    }
}

fn copy_options() -> OpenOptions {
    OpenOptions {
        create: None,
        ..open::options(2)
    }
}

/// A commit of one insert or delete of a user the source acknowledged, with the wall clock in
/// microseconds before it began and after it returned.
#[derive(Clone, Copy, Debug)]
struct Acked {
    at: Position,
    before: i64,
    after: i64,
    user: i64,
    insert: bool,
}

/// Returns the users after `acked`, in the order of their positions, that `covers` takes from the
/// users the backup holds.
fn users_after(acked: &[Acked], covers: impl Fn(&Acked) -> bool) -> BTreeSet<i64> {
    let mut users: BTreeSet<i64> = (0..CHAINED).collect();
    for a in acked.iter().filter(|a| covers(a)) {
        if a.insert {
            users.insert(a.user);
        } else {
            users.remove(&a.user);
        }
    }
    users
}

/// Returns the users as committed at instant `t`, `None` when a commit may have been recorded on
/// either side of it.
fn users_at(acked: &[Acked], t: i64) -> Option<BTreeSet<i64>> {
    if acked.iter().any(|a| a.before <= t && t < a.after) {
        return None;
    }
    Some(users_after(acked, |a| a.after <= t))
}

fn micros(rt: &SimRuntime) -> i64 {
    let since = rt.wall().duration_since(UNIX_EPOCH).unwrap();
    i64::try_from(since.as_micros()).unwrap()
}

fn commit(db: &Database<SimRuntime>, text: &str) -> Position {
    let mut t = db.begin(&TxnOptions::default()).unwrap();
    t.query_text(text, &[], &TxnCallOptions::default())
        .unwrap_or_else(|e| panic!("`{text}` fails: {e:?}"));
    t.commit(None).unwrap()
}

fn users(db: &Database<SimRuntime>) -> BTreeSet<i64> {
    api::query(db, "from u in users select u.id")
        .iter()
        .map(|row| {
            let digits: String = row.chars().filter(char::is_ascii_digit).collect();
            digits.parse().unwrap()
        })
        .collect()
}

/// Commit `PADS` rows of another relation, so the segments holding the commits before them
/// complete and an instant after each has a commit recorded after it.
fn pad(db: &Database<SimRuntime>, from: i64) {
    for id in from..from + PADS {
        let body = "p".repeat(3000);
        commit(
            db,
            &format!(r#"insert pads {{ id: pads.key({id}), body: "{body}" }}"#),
        );
    }
}

struct Run {
    files: Files,
    /// In the order of their positions.
    acked: Vec<Acked>,
    /// How many of `acked` committed before migration 2, and before migration 3.
    migrated: [usize; 2],
    /// The archive could not hold the last acknowledged commit when the source crashed.
    held: bool,
    crashed: bool,
}

/// Commit `COMMITS` inserts and deletes of users `writer` owns, drawn by the runtime, each followed
/// by up to a millisecond.
fn write(db: &Database<SimRuntime>, rt: &SimRuntime, writer: i64, acked: &Mutex<Vec<Acked>>) {
    let mut io = rt.io();
    let mut live = BTreeSet::new();
    let mut next = 100 * (writer + 1);
    for _ in 0..COMMITS {
        let delete = !live.is_empty() && rt.next_u64().is_multiple_of(3);
        let (user, text) = if delete {
            let id = *live
                .iter()
                .nth(rt.next_u64() as usize % live.len())
                .unwrap();
            live.remove(&id);
            (
                id,
                format!("delete u in users where u.id == users.key({id})"),
            )
        } else {
            live.insert(next);
            next += 1;
            (next - 1, insert(next - 1))
        };
        let before = micros(rt);
        let at = commit(db, &text);
        acked.lock().unwrap().push(Acked {
            at,
            before,
            after: micros(rt),
            user,
            insert: !delete,
        });
        let pause = 1 + rt.next_u64() % 200;
        common::sleep_on(rt, &mut io, Duration::from_micros(pause));
    }
}

/// Run the source of seed `seed`: users 0 to 3, a backup, users 4 and 5, an incremental backup,
/// users 6 and 7 and another, then the commits of [`write`] of writers 0, 1, 4 and 5 at once. A
/// reopen applies migration 2, then come the commits of writer 3; another applies migration 3,
/// then come those of writer 2 alone. When the seed is even, every file the archive would
/// create fails from then on and the source crashes among those commits. A last reopen, its
/// archive working, pads the log and closes, archiving every complete segment.
fn source(seed: u64) -> Run {
    let root = Files::from([(format!("{DEST}/keep"), Vec::new())]);
    let mut sim = Sim::with_files(seed, Config::default(), root);
    let acked: Arc<Mutex<Vec<Acked>>> = Arc::default();
    let shared = acked.clone();
    let migrated: Arc<Mutex<[usize; 2]>> = Arc::default();
    let before = migrated.clone();
    let crash = seed.is_multiple_of(2);
    let outcome = sim.run(move |rt| {
        let db = open::opened(&rt, FILE, &log(), &source_options());
        for id in 0..4 {
            commit(&db, &insert(id));
        }
        api::results(&db, &format!("backup to \"{TARGET}\""));
        for id in 4..CHAINED {
            commit(&db, &insert(id));
            if id % 2 == 1 {
                api::results(&db, &format!("backup to \"{TARGET}\" incremental"));
            }
        }
        let writers: Vec<_> = [0, 1, 4, 5]
            .into_iter()
            .map(|w| {
                let (db, runtime, shared) = (db.clone(), rt.clone(), shared.clone());
                rt.spawn("writer", move || write(&db, &runtime, w, &shared))
            })
            .collect();
        for w in writers {
            rt.join(w);
        }
        db.close().unwrap();
        before.lock().unwrap()[0] = shared.lock().unwrap().len();
        let db = open::opened(&rt, FILE, &first(2), &source_options());
        write(&db, &rt, 3, &shared);
        db.close().unwrap();
        before.lock().unwrap()[1] = shared.lock().unwrap().len();
        let db = open::opened(&rt, FILE, &first(3), &source_options());
        if crash {
            let creates = Match::kind(OpKind::CreateNew).prefixed(DEST);
            rt.plan(Plan::new().rule(creates, Action::Fail(IoError::Full)));
            rt.crash_after(Duration::from_millis(2 + rt.next_u64() % 10));
        }
        write(&db, &rt, 2, &shared);
        pad(&db, 0);
        db.close().unwrap();
    });
    let crashed = outcome == Outcome::Crashed;
    assert_eq!(
        crash, crashed,
        "seed {seed}: the source crashes only when drawn to"
    );
    let held = archived_end(&sim.files());
    process::run(&mut sim, |rt| {
        rt.plan(Plan::new());
        let db = open::opened(&rt, FILE, &first(3), &source_options());
        pad(&db, 1000);
        db.close().unwrap();
    });
    let mut acked = acked.lock().unwrap().clone();
    acked.sort_by_key(|a| a.at);
    let migrated = *migrated.lock().unwrap();
    let held = crashed && acked.last().is_some_and(|a| held <= a.at.lsn);
    Run {
        files: sim.files(),
        acked,
        migrated,
        crashed,
        held,
    }
}

fn insert(id: i64) -> String {
    format!(r#"insert users {{ id: users.key({id}), name: "user {id}" }}"#)
}

/// Returns the LSN past the last segment the archive in `files` holds.
fn archived_end(files: &Files) -> u64 {
    let bases = files.keys().filter_map(|p| {
        let name = p.strip_prefix(&format!("{DEST}/"))?.rsplit('/').next()?;
        u64::from_str_radix(name.split_once('-')?.0, 16).ok()
    });
    bases.max().map_or(0, |b| b + SEGMENT)
}

/// Returns the schema version the source ran at its `k`th acknowledged commit.
fn version_at(run_migrated: [usize; 2], k: usize) -> u64 {
    1 + run_migrated.iter().filter(|&&m| m <= k).count() as u64
}

/// Restore the backup to `point` as `name`, assert it holds migrations 1 to `version` and return
/// the users it holds.
fn restored(
    rt: &SimRuntime,
    name: &str,
    (point, version): (RestorePoint, u64),
) -> Result<BTreeSet<i64>, Error> {
    restored_at(rt, name, (point, version), &restore_options())
}

/// Restore the backup to `point` as `name` under `options`, open it given no migrations, assert it
/// holds migrations 1 to `version`, and return the users it holds once it verifies clean.
fn restored_at(
    rt: &SimRuntime,
    name: &str,
    (point, version): (RestorePoint, u64),
    options: &OpenOptions,
) -> Result<BTreeSet<i64>, Error> {
    let target = ArchiveTarget::path(TARGET).unwrap();
    restore_in(rt.clone(), &target, name, point, options)?;
    Ok(held_users(rt, name, version))
}

/// Open the file `name` given no migrations, assert it holds migrations 1 to `version` and
/// verifies clean, and return the users it holds.
fn held_users(rt: &SimRuntime, name: &str, version: u64) -> BTreeSet<i64> {
    let db = open::opened(rt, name, &Log::default(), &copy_options());
    let held: Vec<u64> = api::query(&db, "from m in catalog::migrations select m.version")
        .iter()
        .map(|row| {
            row.chars()
                .filter(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .unwrap()
        })
        .collect();
    assert_eq!(
        (1..=version).collect::<Vec<_>>(),
        held,
        "{name}: its migrations"
    );
    let got = users(&db);
    assert!(
        db.testing().verify_holding().unwrap().next().is_none(),
        "{name} verifies clean"
    );
    db.close().unwrap();
    got
}

/// Returns whether the restored files `a` and `b` of `sim` hold the same bytes, their logs
/// included, but for an epoch, which each restore draws, and a checksum in each header copy.
fn alike(sim: &Sim, a: &str, b: &str) -> bool {
    let held = |name: &str| -> Files {
        let files = sim.files_where(&|path| path.starts_with(name));
        let files = files.into_iter();
        files
            .map(|(path, bytes)| (path[name.len()..].to_owned(), bytes))
            .collect()
    };
    let (mut a, mut b) = (held(a), held(b));
    let (Some(x), Some(y)) = (a.remove(""), b.remove("")) else {
        return false;
    };
    let headers = 2 * PAGE;
    let drawn = |copy: usize| {
        let at = copy * PAGE..(copy + 1) * PAGE;
        let bytes = x[at.clone()].iter().zip(&y[at]);
        bytes.filter(|(m, n)| m != n).count() <= size_of::<u64>() + size_of::<u32>()
    };
    a == b && x[headers..] == y[headers..] && drawn(0) && drawn(1)
}

/// Restore the backup in `files` to commit `at` as one file and to the instant `after` as another,
/// and return the users each holds at schema version `version`, checked as [`held_users`] does.
/// The second is not opened when it is [`alike`] to the first.
fn restored_twice(
    files: &Files,
    seed: u64,
    (at, after, version): (Position, Option<i64>, u64),
) -> [Option<Result<BTreeSet<i64>, Error>>; 2] {
    let names = ["p.adt", "t.adt"];
    let points = [
        Some(RestorePoint::Position(at)),
        after.map(RestorePoint::Instant),
    ];
    let mut sim = Sim::with_files(seed, Config::default(), files.clone());
    let made = process::run(&mut sim, |rt| {
        let target = ArchiveTarget::path(TARGET).unwrap();
        [0, 1].map(|i| {
            let options = restore_options();
            points[i].map(|p| restore_in(rt.clone(), &target, names[i], p, &options).map(drop))
        })
    });
    let once = made == [Some(Ok(())), Some(Ok(()))] && alike(&sim, names[0], names[1]);
    process::run(&mut sim, |rt| {
        let [first, second] = made;
        let holds = |i: usize| held_users(&rt, names[i], version);
        let first = first.map(|r| r.map(|()| holds(0)));
        let second = if once {
            first.clone()
        } else {
            second.map(|r| r.map(|()| holds(1)))
        };
        [first, second]
    })
}

/// Assert a restore to `point` of a commit whose record is at `at` yields `want`, or is refused as
/// past what the archive holds, which only a commit too near its end may be.
fn assert_restores(
    got: Result<BTreeSet<i64>, Error>,
    want: &BTreeSet<i64>,
    at: Position,
    next: Position,
    end: u64,
    label: &str,
) -> bool {
    match got {
        Ok(users) => {
            assert_eq!(*want, users, "{label}");
            true
        }
        Err(Error::Rejected {
            reason: RejectReason::RestorePointUnavailable { newest, .. },
        }) => {
            assert!(
                next.lsn + SEGMENT >= end && newest.lsn < next.lsn.max(at.lsn) + SEGMENT,
                "{label}: refused though the archive holds it, newest {newest:?}, end {end}"
            );
            false
        }
        Err(e) => panic!("{label}: {e:?}"),
    }
}

/// Restore before versions 2 and 3, which the source migrated to after the first `migrated`
/// commits of `acked` in position order: each holds those commits and the migrations before it.
/// Before version 1, which the chain holds, is refused naming the chain's end `end` as the oldest
/// point. Returns how many restored.
fn before_versions(rt: &SimRuntime, acked: &[Acked], migrated: [usize; 2], end: Position) -> usize {
    for (v, n) in [(2, migrated[0]), (3, migrated[1])] {
        let want = users_after(&acked[..n], |_| true);
        let point = (RestorePoint::Version(v), v - 1);
        let got = restored_at(rt, &format!("v{v}.adt"), point, &restore_options());
        assert_eq!(Ok(want), got, "before version {v}");
    }
    let target = ArchiveTarget::path(TARGET).unwrap();
    let got = restore_in(
        rt.clone(),
        &target,
        "v1.adt",
        RestorePoint::Version(1),
        &restore_options(),
    );
    let Err(Error::Rejected {
        reason: RejectReason::RestorePointUnavailable { oldest, .. },
    }) = got
    else {
        panic!("a restore before the chain's version is refused as unavailable: {got:?}");
    };
    assert_eq!(end, oldest);
    2
}

#[test]
fn each_commit_past_a_backup_restores_by_position_and_instant_as_the_source_held_it() {
    restores_each_commit(false);
}

#[test]
fn each_commit_past_a_backup_restores_by_position_and_instant_when_the_source_crashed() {
    restores_each_commit(true);
}

/// Restore a chain of backups and the archive at each commit acknowledged after the chain, by its
/// position and by the instant it returned at, and before each schema version, the source crashing
/// with its archive failing when `crashes`: each restored file verifies clean and holds the
/// migrations and users the test kept at that point, one restored by instant opened only when its
/// bytes differ from the one by position. The chain restores to its end with and without the
/// archive.
fn restores_each_commit(crashes: bool) {
    let (mut by_position, mut by_instant, mut crashed, mut shared) = (0, 0, 0, 0);
    let (mut chained, mut by_version, mut held) = (0, 0, 0);
    // A source of an even seed crashes.
    let seeds: Vec<u64> = (sweep(0..2).map(|n| 2 * n + u64::from(!crashes))).collect();
    for &seed in &seeds {
        let run = source(seed);
        crashed += usize::from(run.crashed);
        held += usize::from(run.held);
        let end = archived_end(&run.files);
        let acked = run.acked;
        let indices: Vec<usize> = (0..acked.len()).collect();
        let mut sim = Sim::with_files(seed, Config::default(), run.files.clone());
        let drawn = process::run(&mut sim, |rt| {
            let (manifest, _) = adtb_store::storage::read_chain(&rt, TARGET).unwrap();
            let block = u64::from(manifest.header.log_block);
            let mut drawn = if every_case() {
                indices.clone()
            } else {
                spread(&indices, 8)
            };
            let sharing = |&k: &usize| {
                let (a, next) = (acked[k].at, acked.get(k + 1).map_or(acked[k].at, |n| n.at));
                next.lsn / block == a.lsn / block && next != a
            };
            if !drawn.iter().any(sharing) {
                drawn.extend(indices.iter().find(|k| sharing(k)));
            }
            let chain_end = Position::from(manifest.end);
            for (name, point, options) in [
                ("c.adt", RestorePoint::Latest, copy_options()),
                (
                    "ce.adt",
                    RestorePoint::Position(chain_end),
                    restore_options(),
                ),
            ] {
                let got = restored_at(&rt, name, (point, 1), &options);
                assert_eq!(
                    Ok((0..CHAINED).collect()),
                    got,
                    "seed {seed}: the chain by {point:?}"
                );
                chained += 1;
            }
            by_version += before_versions(&rt, &acked, run.migrated, chain_end);
            shared += drawn.iter().filter(|k| sharing(k)).count();
            drawn
        });
        for k in drawn {
            let a = acked[k];
            let next = acked.get(k + 1).map_or(a.at, |n| n.at);
            let label = format!("seed {seed} commit {k} at {:?}", a.at);
            let version = version_at(run.migrated, k);
            let at_instant = users_at(&acked, a.after);
            let point = (a.at, at_instant.is_some().then_some(a.after), version);
            let [position, instant] = restored_twice(&run.files, seed, point);
            let want = users_after(&acked, |b| b.at <= a.at);
            let got = position.expect("a restore by position");
            by_position += usize::from(assert_restores(got, &want, a.at, a.at, end, &label));
            if let Some((want, got)) = at_instant.zip(instant) {
                by_instant += usize::from(assert_restores(got, &want, a.at, next, end, &label));
            }
        }
    }
    let seeds = seeds.len();
    assert_reached("a restore of the chain", chained, 2 * seeds);
    assert_reached("a restore before a schema version", by_version, 2 * seeds);
    assert_reached("a restore by position", by_position, seeds);
    assert_reached("a restore by instant", by_instant, seeds);
    assert_eq!(if crashes { seeds } else { 0 }, crashed, "sources crashed");
    if crashes {
        assert_reached("a crash the archive could not keep up with", held, 1);
    }
    assert_reached(
        "a target sharing its log block with the next commit",
        shared,
        1,
    );
}

/// Crash a restore by position at each device event: the restored file is absent, and a retry
/// restores, or it is whole and holds the users the test kept at that commit.
#[test]
fn a_restore_past_a_backup_crashed_anywhere_is_absent_or_whole() {
    let run = source(0);
    let end = archived_end(&run.files);
    let mut reachable =
        (run.acked.iter().enumerate()).filter(|(_, a)| a.at.lsn + 2 * SEGMENT < end);
    let (k, &target) = reachable.next_back().expect("a commit the archive holds");
    let version = version_at(run.migrated, k);
    let want = users_after(&run.acked, |b| b.at <= target.at);
    let point = RestorePoint::Position(target.at);
    let workload = move |rt: &SimRuntime| {
        rt.arm(Match::any());
        let target = ArchiveTarget::path(TARGET).unwrap();
        restore_in(rt.clone(), &target, "copy.adt", point, &restore_options()).unwrap();
        rt.disarm();
    };
    search::each_crash(
        &run.files,
        95,
        24,
        2,
        Box::new(workload),
        &|image| image.contains_key("copy.adt"),
        &mut |at, image| {
            let label = format!("event {at}");
            let whole = image.contains_key("copy.adt");
            let mut sim = Sim::with_files(at as u64, Config::default(), image);
            process::run(&mut sim, |rt| {
                let got = if whole {
                    Ok(held_users(&rt, "copy.adt", version))
                } else {
                    let log_left = rt.files().keys().any(|p| p.starts_with("copy.adt-log/"));
                    if log_left {
                        return;
                    }
                    restored(&rt, "copy.adt", (point, version))
                };
                assert_eq!(Ok(want.clone()), got, "{label}");
            });
        },
    );
}

fn unavailable(oldest: Position, newest: Position) -> Error {
    Error::Rejected {
        reason: RejectReason::RestorePointUnavailable { oldest, newest },
    }
}

/// Refuse a point the chain of backups and the archive cannot reach, naming the chain's end as
/// the oldest and the end of the log read as the newest: a position past that log or before the
/// chain's end, an instant before the chain's end or with no commit recorded after it, and a
/// version the chain holds or no commit migrated to. A segment of the archive whose bytes are not
/// those its name states is refused naming it, and a chain missing its first incremental backup
/// while it holds the second is refused naming the missing one. Each refusal writes nothing.
#[test]
fn a_point_past_the_archive_a_damaged_archive_or_a_broken_chain_is_refused_and_writes_nothing() {
    let run = source(1);
    let mut files = run.files;
    let end = archived_end(&files);
    let held = |dir: &str| -> usize {
        let parts = files.iter().filter(|(p, _)| p.starts_with(dir));
        parts.map(|(_, bytes)| bytes.len()).sum()
    };
    let (base, link) = (held("bk/pages/"), held("bk/increments/1/pages/"));
    assert!(
        0 < link && link < base,
        "an incremental backup copies only changed pages"
    );
    let mut sim = Sim::with_files(1, Config::default(), files.clone());
    let (oldest, newest) = process::run(&mut sim, |rt| {
        let (manifest, _) = adtb_store::storage::read_chain(&rt, TARGET).unwrap();
        let oldest = Position::from(manifest.end);
        let target = ArchiveTarget::path(TARGET).unwrap();
        let restore = |point| restore_in(rt.clone(), &target, "x.adt", point, &restore_options());
        let past = Position {
            epoch: oldest.epoch,
            lsn: end + 1,
            ..oldest
        };
        let Err(Error::Rejected {
            reason: RejectReason::RestorePointUnavailable { newest, .. },
        }) = restore(RestorePoint::Position(past))
        else {
            panic!("a position past the archive is refused as unavailable");
        };
        assert!(
            newest.epoch == oldest.epoch && end - SEGMENT < newest.lsn && newest.lsn <= end,
            "the newest is in the last segment archived: {newest:?} {end}"
        );
        let refused = Err(unavailable(oldest, newest));
        let before = Position {
            lsn: oldest.lsn - 1,
            ..oldest
        };
        let other = Position {
            epoch: oldest.epoch + 1,
            ..oldest
        };
        let late = i64::MAX;
        for point in [
            RestorePoint::Position(before),
            RestorePoint::Position(other),
            RestorePoint::Instant(0),
            RestorePoint::Instant(late),
            RestorePoint::Instant(-1),
            RestorePoint::Version(1),
            RestorePoint::Version(4),
        ] {
            assert_eq!(refused, restore(point).map(drop), "{point:?}");
        }
        (oldest, newest)
    });
    assert!(oldest.lsn < newest.lsn);
    let outside = |files: &Files| {
        let mut kept = files.clone();
        kept.retain(|p, _| !p.starts_with("x.adt"));
        kept
    };
    assert!(sim.files() == files, "a refused restore wrote");
    let segment = files
        .keys()
        .filter(|p| p.starts_with(&format!("{DEST}/")) && p.matches('/').count() == 3)
        .filter(|p| !p.contains("/epoch-"))
        .max()
        .expect("the archive holds a segment")
        .clone();
    files.get_mut(&segment).unwrap()[100] ^= 1;
    let mut sim = Sim::with_files(2, Config::default(), files.clone());
    process::run(&mut sim, |rt| {
        let target = ArchiveTarget::path(TARGET).unwrap();
        let got = restore_in(
            rt,
            &target,
            "x.adt",
            RestorePoint::Latest,
            &restore_options(),
        );
        let damaged = Error::Rejected {
            reason: RejectReason::BackupDamaged {
                part: segment.clone(),
            },
        };
        assert_eq!(Err(damaged), got.map(drop));
    });
    assert!(outside(&sim.files()) == files && !sim.files().contains_key("x.adt"));
    assert_broken_chain_refused(files);
}

/// Remove the first incremental backup of the chain in `files` and assert a restore of the chain
/// is refused naming it and writes nothing.
fn assert_broken_chain_refused(mut files: Files) {
    let link = format!("{TARGET}/increments/1/");
    files.retain(|p, _| !p.starts_with(&link));
    let mut sim = Sim::with_files(3, Config::default(), files.clone());
    process::run(&mut sim, |rt| {
        let target = ArchiveTarget::path(TARGET).unwrap();
        let got = restore_in(rt, &target, "x.adt", RestorePoint::Latest, &copy_options());
        let broken = Error::Rejected {
            reason: RejectReason::BackupDamaged {
                part: "increments/1".into(),
            },
        };
        assert_eq!(Err(broken), got.map(drop));
    });
    assert!(sim.files() == files, "a restore of a broken chain wrote");
}

//! Full backups of a database under writers, restores of them to new files, and the test restore
//! that proves one.

use crate::testing::Plant;
use adtb_testkit::process;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::runtime::{Done, IoError, Op, OpKind, Runtime, Threads};
use crate::test_world::api;
use crate::test_world::open;
use crate::{
    ArchiveTarget, CallOptions, CancelToken, CreateOptions, Database, Error, FatalReason, Log,
    OpenOptions, Position, Proof, RejectReason, RestorePoint, TxnCallOptions, TxnOptions, proof_in,
    prove_in, restore_in,
};
use adtb_sim::{Action, Config, Match, Plan, Sim, SimRuntime, Struck};
use adtb_store::storage::{
    self, BackupError, BackupRun, Envelope, HEADER_LEN, Lsn, Manifest, Options, Pager, Pid,
};
use adtb_testkit::common;
use adtb_testkit::damage::DataFile;
use adtb_testkit::profile::{assert_reached, deep, every_case, spread, sweep};
use adtb_testkit::search::{self, Files};

mod faults;

const FILE: &str = "backup.adt";
const TARGET: &str = "bk";
const COPY: &str = "copy.adt";
const DB: DataFile = DataFile::new(FILE, 8192);
const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
";

fn options() -> OpenOptions {
    open::options(2)
}

fn no_create() -> OpenOptions {
    OpenOptions {
        create: None,
        ..open::options(2)
    }
}

/// Returns the manifest of the backup in [`TARGET`].
fn backed_up_manifest<R: Runtime>(rt: &R) -> Manifest {
    storage::read_manifest(rt, TARGET).unwrap().0
}

fn insert_text(id: i64) -> String {
    format!(r#"insert users {{ id: users.key({id}), name: "user {id}" }}"#)
}

fn insert(db: &Database<SimRuntime>, ids: std::ops::Range<i64>) {
    for id in ids {
        api::results(db, &insert_text(id));
    }
}

/// Commit the insert of `id` and return its position.
fn commit(db: &Database<SimRuntime>, id: i64) -> Position {
    let mut t = db.begin(&TxnOptions::default()).unwrap();
    t.query_text(&insert_text(id), &[], &TxnCallOptions::default())
        .unwrap();
    t.commit(None).unwrap()
}

fn ids(db: &Database<SimRuntime>) -> BTreeSet<i64> {
    api::query(db, "from u in users select u.id")
        .iter()
        .map(|row| {
            let digits: String = row.chars().filter(char::is_ascii_digit).collect();
            digits.parse().unwrap()
        })
        .collect()
}

fn envelope() -> Envelope {
    Envelope {
        release: "test".into(),
        edition: "2026-10".into(),
        schema_version: 1,
        schema_hash: "00".into(),
        catalog_version: 1,
    }
}

/// Back `db` up to `target`, calling `visit` with each page as it is first read.
fn db_backup<R: Runtime>(
    db: &Database<R>,
    target: &str,
    visit: &mut dyn FnMut(Pid, &mut [u8]) -> bool,
) -> Result<Manifest, BackupError> {
    db.testing().backup(target, envelope(), visit)
}

/// Back `pager` up to `target`, calling `visit` with each page as it is first read.
fn backup_with<R: Runtime>(
    pager: &Pager<R>,
    target: &str,
    visit: &mut dyn FnMut(Pid, &mut [u8]) -> bool,
) -> Result<Manifest, BackupError> {
    pager.backup(
        &mut BackupRun {
            target,
            envelope: envelope(),
            visit,
            name: &|q| format!("{q:?}"),
        },
        &adtb_store::testing::held_by_nothing,
    )
}

fn archive() -> ArchiveTarget {
    ArchiveTarget::path(TARGET).unwrap()
}

fn restore(rt: &SimRuntime) -> Result<(), Error> {
    restore_in(
        rt.clone(),
        &archive(),
        COPY,
        RestorePoint::Latest,
        &no_create(),
    )
    .map(|_| ())
}

fn backup_text(db: &Database<SimRuntime>) -> Result<(), Error> {
    db.query_text(
        &format!("backup to \"{TARGET}\""),
        &[],
        &CallOptions::default(),
    )
    .map(|_| ())
}

/// Returns a file with `rows` users, closed cleanly, and a backup of it in `bk`.
fn backed_up(rows: i64) -> Files {
    let mut sim = Sim::new(1, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        insert(&db, 0..rows);
        backup_text(&db).unwrap();
        db.close().unwrap();
    });
    sim.files()
}

fn restored_rows(files: Files) -> Result<BTreeSet<i64>, Error> {
    let mut sim = Sim::with_files(2, Config::default(), files);
    process::run(&mut sim, |rt| {
        restore(&rt)?;
        let db = open::open(&rt, COPY, &Log::new([APP]), &no_create()).unwrap();
        let rows = ids(&db);
        db.close().unwrap();
        Ok(rows)
    })
}

fn invalid(detail: &str) -> Result<(), Error> {
    Err(Error::Rejected {
        reason: RejectReason::Invalid {
            detail: detail.into(),
        },
    })
}

fn occupied() -> Result<(), Error> {
    invalid(&format!("the backup target `{TARGET}` holds files"))
}

fn exists(path: &str) -> Result<(), Error> {
    invalid(&format!("the restore path `{path}` exists"))
}

fn file_with_rows(rows: i64) -> Files {
    let mut sim = Sim::new(1, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        insert(&db, 0..rows);
        db.close().unwrap();
    });
    sim.files()
}

/// Back up with `backup to` while a writer commits on another thread: the restore holds exactly the
/// commits acknowledged below the backup's end, and the writer committed during the backup and
/// past its end.
#[test]
fn a_backup_under_a_writer_restores_exactly_the_commits_acked_below_its_end() {
    let (mut during, mut past) = (0, 0);
    for seed in sweep(0..2) {
        let acked: Arc<Mutex<Vec<(i64, Position)>>> = Arc::default();
        let inside = Arc::new(AtomicU64::new(0));
        let mut sim = Sim::new(seed, Config::default());
        let (a, counted) = (acked.clone(), inside.clone());
        process::run(&mut sim, move |rt| {
            let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
            let before: Vec<_> = (0..16).map(|id| (id, commit(&db, id))).collect();
            a.lock().unwrap().extend(before);
            let (copying, stop) = (
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            );
            let (w, c, s, shared, clock) = (
                db.clone(),
                copying.clone(),
                stop.clone(),
                a.clone(),
                rt.clone(),
            );
            let writer = rt.spawn("writer", move || {
                let mut id = 16;
                while !s.load(Ordering::SeqCst) {
                    let began = c.load(Ordering::SeqCst);
                    let at = commit(&w, id);
                    shared.lock().unwrap().push((id, at));
                    if began && c.load(Ordering::SeqCst) {
                        counted.fetch_add(1, Ordering::SeqCst);
                    }
                    id += 1;
                    clock.yield_now();
                }
            });
            copying.store(true, Ordering::SeqCst);
            backup_text(&db).unwrap();
            copying.store(false, Ordering::SeqCst);
            stop.store(true, Ordering::SeqCst);
            rt.join(writer);
            a.lock().unwrap().push((1000, commit(&db, 1000)));
            db.close().unwrap();
        });
        let mut restored = Sim::with_files(seed, Config::default(), sim.files());
        let (end, rows) = process::run(&mut restored, |rt| {
            let manifest = backed_up_manifest(&rt);
            restore(&rt).unwrap();
            let db = open::open(&rt, COPY, &Log::new([APP]), &no_create()).unwrap();
            let rows = ids(&db);
            db.close().unwrap();
            (manifest.end, rows)
        });
        let acked = acked.lock().unwrap().clone();
        let below: BTreeSet<i64> = acked
            .iter()
            .filter(|(_, at)| at.lsn < end.lsn.0)
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(below, rows, "seed {seed}: end {end:?}");
        during += inside.load(Ordering::SeqCst) as usize;
        past += usize::from(below.len() < acked.len());
    }
    assert_reached("a commit acknowledged while the backup copied", during, 1);
    assert_reached("a commit acknowledged past the backup's end", past, 1);
}

#[test]
fn page_torn_mid_copy_retried_under_latch() {
    let mut sim = Sim::new(8, Config::default());
    let mut torn = 0;
    let mut got = None;
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        insert(&db, 0..8);
        got = Some(
            db_backup(&db, TARGET, &mut |_, page| {
                if !page.is_empty() && torn == 0 && page.iter().any(|&b| b != 0) {
                    page[100] ^= 0xff;
                    torn += 1;
                }
                true
            })
            .unwrap(),
        );
        db.close().unwrap();
    });
    assert_eq!(1, torn);
    assert_eq!(Vec::<Pid>::new(), got.unwrap().damaged);
    assert_eq!(8, restored_rows(sim.files()).unwrap().len());
}

/// Flip a byte of the first page of `users` in `files`, past every full-page image the next open
/// replays, and return the page.
fn rot_users_page(files: &mut Files) -> Pid {
    let mut sim = Sim::with_files(9, Config::default(), files.clone());
    let pid = process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        let t = db.testing();
        let pid = t.pages(t.heap("app::users", "User").unwrap()).unwrap()[0];
        db.close().unwrap();
        pid
    });
    *files = sim.files();
    DB.flip(files, pid, 200 - HEADER_LEN);
    pid
}

#[test]
fn header_names_backup_checkpoint_not_later_one() {
    let mut sim = Sim::new(11, Config::default());
    let mut got = None;
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        insert(&db, 0..4);
        let t = db.testing();
        let last = {
            let mut copied = 0;
            db_backup(&db, "probe", &mut |pid, _| {
                copied = copied.max(pid.0);
                true
            })
            .unwrap();
            copied
        };
        let mut id = 100;
        let manifest = db_backup(&db, TARGET, &mut |pid, _| {
            if pid.0 == last {
                commit(&db, id);
                id += 1;
                t.flush_pages(usize::MAX);
                t.checkpoint();
            }
            true
        })
        .unwrap();
        got = Some(manifest);
        db.close().unwrap();
    });
    let rows = restored_rows(sim.files()).unwrap();
    assert!(rows.contains(&100), "a commit after the page's copy");
    assert_eq!(5, rows.len());
    let m = got.unwrap();
    assert!(m.header.checkpoint < m.end.lsn);
}

#[test]
fn page_allocated_after_copy_rebuilt_from_log() {
    let mut sim = Sim::new(12, Config::default());
    let big = "x".repeat(2000);
    let mut pages_copied = 0;
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        insert(&db, 0..2);
        let last = {
            let mut copied = 0;
            db_backup(&db, "probe", &mut |pid, _| {
                copied = copied.max(pid.0);
                true
            })
            .unwrap();
            copied
        };
        let manifest = db_backup(&db, TARGET, &mut |pid, _| {
            if pid.0 == last {
                for id in 2..60 {
                    let text = format!(r#"insert users {{ id: users.key({id}), name: "{big}" }}"#);
                    api::results(&db, &text);
                }
            }
            true
        })
        .unwrap();
        pages_copied = manifest
            .parts
            .iter()
            .filter(|p| p.name.starts_with("pages"))
            .count();
        db.close().unwrap();
    });
    assert_eq!(1, pages_copied);
    let mut restored = Sim::with_files(13, Config::default(), sim.files());
    process::run(&mut restored, |rt| {
        restore(&rt).unwrap();
        let db = open::open(&rt, COPY, &Log::new([APP]), &no_create()).unwrap();
        assert_eq!(60, ids(&db).len());
        assert!(db.testing().probe().refusals().is_empty());
        assert_eq!(0, db.testing().verify_holding().unwrap().count());
        insert(&db, 60..62);
        assert_eq!(62, ids(&db).len());
        db.close().unwrap();
    });
}

fn part_named(files: &Files, dir: &str) -> String {
    files
        .keys()
        .find_map(|k| k.strip_prefix(&format!("{TARGET}/")))
        .into_iter()
        .chain(
            files
                .keys()
                .filter_map(|k| k.strip_prefix(&format!("{TARGET}/"))),
        )
        .find(|k| k.starts_with(dir))
        .unwrap()
        .to_owned()
}

/// Returns `body` with the line of `key` holding `value`.
fn replaced(body: &str, key: &str, value: &str) -> String {
    let line = |l: &str| match l.strip_prefix(key) {
        Some(rest) if rest.starts_with(' ') => format!("{key} {value}\n"),
        _ => format!("{l}\n"),
    };
    body.lines().map(line).collect()
}

/// Returns each backup of `base` resealed to record a file format this build does not open, with
/// the refusal of its restore: the open's text.
fn file_format_cases(base: &Files) -> Vec<(String, Files, RejectReason)> {
    let f = storage::FILE_FORMAT;
    [
        (
            (f - 1, f - 1),
            format!(
                "the file is of the older format {}, which this release does not open",
                f - 1
            ),
        ),
        (
            (f + 1, f + 1),
            format!("the file was written by the newer format {}", f + 1),
        ),
    ]
    .into_iter()
    .map(|(formats, detail)| {
        let value = format!("{} {}", formats.0, formats.1);
        let files = resealed(base.clone(), |b| replaced(b, "page_formats", &value));
        (
            format!("page_formats {value}"),
            files,
            RejectReason::Invalid { detail },
        )
    })
    .collect()
}

/// Damage a part, drop one, flip the manifest's bytes, or seal a manifest naming a format, a file
/// format, a field out of bounds, a part outside the backup or no log: a restore refuses each
/// naming the first part that fails, or the format it does not read, and writes nothing.
#[test]
fn every_damaged_or_resealed_backup_is_refused_naming_what_failed_and_writes_nothing() {
    let base = backed_up(4);
    let (pages, log) = (part_named(&base, "pages/"), part_named(&base, "log/"));
    let edited = |edit: &dyn Fn(&mut Files)| {
        let mut files = base.clone();
        edit(&mut files);
        files
    };
    let damaged = |part: &str| RejectReason::BackupDamaged { part: part.into() };
    let manifest = || damaged("manifest");
    let mut cases = vec![
        (
            format!("a flipped byte of {pages}"),
            edited(&|f| f.get_mut(&format!("{TARGET}/{pages}")).unwrap()[5000] ^= 1),
            damaged(&pages),
        ),
        (
            format!("{log} missing"),
            edited(&|f| drop(f.remove(&format!("{TARGET}/{log}")))),
            damaged(&log),
        ),
        (
            "a flipped byte of the manifest".into(),
            edited(&|f| {
                f.get_mut(&format!("{TARGET}/manifest")).unwrap()[30] ^= 1;
            }),
            manifest(),
        ),
        (
            "format 9".into(),
            resealed(base.clone(), |b| replaced(b, "format", "9")),
            RejectReason::Invalid {
                detail: "this engine does not read backup format 9".into(),
            },
        ),
        (
            "no log part".into(),
            resealed(base.clone(), |b| {
                let kept = b.lines().filter(|l| !l.starts_with("part log/"));
                kept.map(|l| format!("{l}\n")).collect()
            }),
            damaged("log"),
        ),
        (
            "a checkpoint naming no record".into(),
            resealed(base.clone(), |b| {
                let at = b
                    .lines()
                    .find_map(|l| l.strip_prefix("checkpoint "))
                    .unwrap();
                replaced(
                    b,
                    "checkpoint",
                    &(at.parse::<u64>().unwrap() + 1).to_string(),
                )
            }),
            damaged("log"),
        ),
    ];
    cases.extend(file_format_cases(&base));
    let max = u64::MAX.to_string();
    let out_of_bounds = [
        ("log_block", "0"),
        ("log_block", "1000"),
        ("segment_size", "0"),
        ("segment_size", "4097"),
        ("page_size", "0"),
        ("page_size", "5000"),
        ("page_formats", "2 1"),
        ("file_pages", "0"),
        ("catalog_root", &max),
        ("quarantine_page", &max),
        ("start", &format!("1/{max}")),
        ("end", "1/0"),
        ("checkpoint", "0"),
    ];
    for (key, value) in out_of_bounds {
        let files = resealed(base.clone(), |b| replaced(b, key, value));
        cases.push((format!("{key} {value}"), files, manifest()));
    }
    for line in [
        "part ../outside 0 00".to_owned(),
        "part pages/a/b 0 00".to_owned(),
        format!("damaged {max}"),
    ] {
        let files = resealed(base.clone(), |b| format!("{b}{line}\n"));
        cases.push((line, files, manifest()));
    }
    for (label, files, reason) in &cases {
        let mut sim = Sim::with_files(15, Config::default(), files.clone());
        let got = process::run(&mut sim, |rt| restore(&rt));
        let want = Error::Rejected {
            reason: reason.clone(),
        };
        assert_eq!(Err(want), got, "{label}");
        assert!(*files == sim.files(), "{label}: the refused restore wrote");
    }
    assert_reached("a damaged or resealed backup", cases.len(), 24);
}

/// A restore given create options stating a page size this build does not write is refused, with
/// the text of the open's refusal, and writes nothing.
#[test]
fn a_restore_given_another_page_size_is_refused_and_writes_nothing() {
    let base = backed_up(4);
    let mut sim = Sim::with_files(15, Config::default(), base.clone());
    let options = OpenOptions {
        create: Some(CreateOptions::default().with_page_size(4096)),
        ..no_create()
    };
    let got = process::run(&mut sim, |rt| {
        restore_in(rt, &archive(), COPY, RestorePoint::Latest, &options).map(|_| ())
    });
    let detail = "page size 4096 expands past this build's limits".to_owned();
    let want = Error::Rejected {
        reason: RejectReason::Invalid { detail },
    };
    assert_eq!(Err(want), got);
    assert!(base == sim.files(), "the refused restore wrote");
}

/// Returns the text of a `restore` of `TARGET` to `to` at `point`.
fn restore_at_text(to: &str, point: RestorePoint) -> String {
    let at = match point {
        RestorePoint::Latest => String::new(),
        RestorePoint::Version(v) => format!(" before version {v}"),
        RestorePoint::Instant(_) => unreachable!("no point of this file is an instant"),
        RestorePoint::Position(p) => {
            format!(" at position {{ epoch: {}, lsn: {} }}", p.epoch, p.lsn)
        }
    };
    format!("restore from \"{TARGET}\" to \"{to}\"{at}")
}

/// Restore a backup at each point, through the API and the command: the latest and its end
/// restore, and any other point is unavailable naming the end as the oldest and newest. Each
/// restored file begins an epoch of its own: it holds the commits below the end, keeps them across
/// a reopen, and a position of the source past the end or of another restore is not on its
/// history.
#[test]
fn a_backup_restores_at_its_end_only_and_each_restore_begins_an_epoch() {
    let mut sim = Sim::new(21, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        insert(&db, 0..2);
        let inside = commit(&db, 2);
        backup_text(&db).unwrap();
        let past = commit(&db, 3);
        let manifest = backed_up_manifest(&rt);
        let end = Position::from(manifest.end);
        assert!(past.lsn >= end.lsn, "{past:?} {end:?}");
        let moved = |lsn| RestorePoint::Position(Position { lsn, ..end });
        let unavailable = Err(Error::Rejected {
            reason: RejectReason::RestorePointUnavailable {
                oldest: end,
                newest: end,
            },
        });
        let points = [
            (RestorePoint::Latest, Ok(())),
            (RestorePoint::Position(end), Ok(())),
            (RestorePoint::Version(1), unavailable.clone()),
            (moved(end.lsn - 1), unavailable.clone()),
            (moved(end.lsn + 1), unavailable.clone()),
            (RestorePoint::Position(past), unavailable),
        ];
        for (i, (point, want)) in points.iter().enumerate() {
            let (by_api, by_text) = (format!("api{i}.adt"), format!("text{i}.adt"));
            let got = restore_in(rt.clone(), &archive(), &by_api, *point, &no_create());
            assert_eq!(*want, got.map(drop), "{point:?} by the API");
            let text = restore_at_text(&by_text, *point);
            let got = db.query_text(&text, &[], &CallOptions::default());
            assert_eq!(*want, got.map(drop), "{text}");
        }
        db.close().unwrap();
        let app_at = |name: &str| open::open(&rt, name, &Log::new([APP]), &no_create()).unwrap();
        let (a, b) = (app_at("api0.adt"), app_at("text1.adt"));
        let (at_a, at_b) = (commit(&a, 10), commit(&b, 20));
        assert!(
            at_a.epoch > inside.epoch && at_a.lsn > inside.lsn,
            "{at_a:?} {inside:?}"
        );
        assert_ne!(at_a.epoch, at_b.epoch);
        for (db, foreign) in [(&a, past), (&a, at_b), (&b, at_a)] {
            let after = CallOptions {
                after: Some(foreign),
                ..CallOptions::default()
            };
            let got = db.query_text("from u in users select u.id", &[], &after);
            let off = RejectReason::PositionNotOnHistory { position: foreign };
            assert_eq!(Err(Error::Rejected { reason: off }), got.map(drop));
        }
        let after = CallOptions {
            after: Some(inside),
            ..CallOptions::default()
        };
        let on: Vec<_> = a
            .query_text("from u in users select u.id", &[], &after)
            .unwrap();
        let on: Vec<_> = on.into_iter().map(api::sorted).collect();
        let want = vec![vec![
            "users.key(0)",
            "users.key(1)",
            "users.key(10)",
            "users.key(2)",
        ]];
        assert_eq!(want, on, "a position of the source below the end");
        a.close().unwrap();
        b.close().unwrap();
        let again = app_at("api0.adt");
        assert_eq!(BTreeSet::from([0, 1, 2, 10]), ids(&again));
        again.close().unwrap();
    });
}

#[test]
fn backup_of_quarantined_heap_lists_it() {
    process::once(27, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        insert(&db, 0..2);
        let t = db.testing();
        let heap = t.own_mark(t.heap("app::users", "User").unwrap()).unwrap();
        t.plant(Plant::Mark(heap)).unwrap();
        backup_text(&db).unwrap();
        db.close().unwrap();
        let manifest = backed_up_manifest(&rt);
        assert_eq!(vec!["app::users.User".to_owned()], manifest.quarantined);
    });
}

/// Cancel a `backup to` before it copies: it answers `Cancelled` and leaves nothing at its target.
#[test]
fn a_cancelled_backup_leaves_nothing() {
    let mut sim = Sim::new(30, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        insert(&db, 0..2);
        let cancel = CancelToken::new();
        cancel.cancel();
        let cancelled = db.query_text(
            &format!("backup to \"{TARGET}\""),
            &[],
            &CallOptions {
                cancel: Some(cancel),
                ..CallOptions::default()
            },
        );
        let reason = RejectReason::Cancelled;
        assert_eq!(Err(Error::Rejected { reason }), cancelled.map(drop));
        assert!(!sim_has(&rt, TARGET), "the cancelled backup's target");
        backup_text(&db).unwrap();
        db.close().unwrap();
    });
    assert_eq!(2, restored_rows(sim.files()).unwrap().len());
}

/// Returns `files` with the backup's manifest rewritten by `edit` and sealed again.
fn resealed(mut files: Files, edit: impl FnOnce(&str) -> String) -> Files {
    let at = format!("{TARGET}/manifest");
    let bytes = files.remove(&at).unwrap();
    let text = String::from_utf8(bytes).unwrap();
    let body = text
        .trim_end_matches('\0')
        .rsplit_once("checksum ")
        .unwrap()
        .0;
    let body = edit(body);
    let sealed = format!("{body}checksum {}\n", storage::manifest_hash(&body));
    let mut bytes = sealed.into_bytes();
    bytes.resize(bytes.len().next_multiple_of(4096), 0);
    files.insert(at, bytes);
    files
}

/// Return the pages a manifest lists as copied damaged from a restore that succeeds.
#[test]
fn restore_returns_the_listed_damage() {
    let mut files = file_with_rows(4);
    let pid = rot_users_page(&mut files);
    let mut sim = Sim::with_files(42, Config::default(), files);
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        backup_text(&db).unwrap();
        db.close().unwrap();
        let got = restore_in(rt, &archive(), COPY, RestorePoint::Latest, &no_create());
        assert_eq!(vec![pid.0], got.unwrap());
    });
}

/// Withdraw an earlier proof when a part has rotted since.
#[test]
fn a_part_rotted_after_a_proof_withdraws_it() {
    let mut files = backed_up(2);
    let mut sim = Sim::with_files(43, Config::default(), files.clone());
    process::run(&mut sim, |rt| {
        let log = Log::new([APP]);
        assert_eq!(
            Proof::Proven,
            prove_in(rt.clone(), &archive(), &log, &no_create()).unwrap()
        );
        assert_eq!(Proof::Proven, proof_in(&rt, &archive()).unwrap());
    });
    files = sim.files();
    assert!(
        !files.keys().any(|name| name.contains("scratch")),
        "a proof keeps no scratch database"
    );
    let part = part_named(&files, "pages/");
    files.get_mut(&format!("{TARGET}/{part}")).unwrap()[5000] ^= 1;
    let mut sim = Sim::with_files(44, Config::default(), files);
    process::run(&mut sim, |rt| {
        let got = prove_in(rt.clone(), &archive(), &Log::new([APP]), &no_create());
        let reason = RejectReason::BackupDamaged { part: part.clone() };
        assert_eq!(Err(Error::Rejected { reason }), got);
        assert_eq!(
            Proof::Unproven { function: None },
            proof_in(&rt, &archive()).unwrap()
        );
    });
}

#[test]
fn a_page_that_lost_a_write_before_the_open_is_listed() {
    let mut before = file_with_rows(4);
    let pid = rot_users_page(&mut before);
    DB.flip(&mut before, pid, 200 - HEADER_LEN);
    let mut sim = Sim::with_files(10, Config::default(), before.clone());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        api::results(
            &db,
            r#"update u in users where key u == users.key(0) set User { u with name: "later" }"#,
        );
        db.close().unwrap();
    });
    let mut files = sim.files();
    DB.replace(&mut files, pid, DB.page(&before, pid));
    let mut sim = Sim::with_files(10, Config::default(), files);
    process::run(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt, &Options::new(FILE)).unwrap();
        let got = backup_with(&pager, TARGET, &mut |_, _| true).unwrap();
        assert_eq!(vec![pid], got.damaged);
        pager.close();
    });
}

/// Keep the epochs a header holds, forget the oldest past its capacity, and refuse an epoch it never
/// held.
#[test]
fn history_truncates_at_capacity() {
    let files = resealed(backed_up(1), |body| {
        let lines: String = (1..=127_u64)
            .map(|k| format!("epoch_ended {k} {}\n", k * 1000))
            .collect();
        let end = body.lines().find(|l| l.starts_with("end ")).unwrap();
        let lsn = end.rsplit_once('/').unwrap().1;
        let raised = format!("end 100000/{lsn}");
        format!("{}{lines}", body.replace(end, &raised))
    });
    let mut sim = Sim::with_files(62, Config::default(), files);
    process::run(&mut sim, |rt| {
        restore(&rt).unwrap();
        let db = open::open(&rt, COPY, &Log::new([APP]), &no_create()).unwrap();
        let t = db.testing();
        let on = |epoch, lsn| {
            t.probe().on_history(storage::Position {
                epoch,
                lsn: Lsn(lsn),
            })
        };
        assert!(on(2, 2000), "the oldest kept epoch");
        assert!(!on(2, 2001), "past that epoch's end");
        assert!(on(1, 2000), "a forgotten epoch up to the oldest end");
        assert!(!on(1, 2001), "a forgotten epoch past the oldest end");
        assert!(!on(500, 1), "an epoch the history never held");
        db.close().unwrap();
    });
}

/// Returns whether an entry named `name` is in the top directory.
fn sim_has(rt: &SimRuntime, name: &str) -> bool {
    let mut io = rt.io();
    let listed = common::complete(rt, &mut io, Op::List { dir: String::new() }).result;
    match listed {
        Ok(Done::Listed(paths)) => paths.iter().any(|p| p == name),
        other => panic!("{other:?}"),
    }
}

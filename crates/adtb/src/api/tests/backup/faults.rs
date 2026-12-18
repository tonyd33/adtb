//! Backups, restores and proves under a failed op, a failed read or a crash at each point, and
//! two of them run at once on one target.

use super::*;

fn restore_text(db: &Database<SimRuntime>) -> Result<(), Error> {
    db.query_text(
        &format!("restore from \"{TARGET}\" to \"{COPY}\""),
        &[],
        &CallOptions::default(),
    )
    .map(|_| ())
}

fn storage_failure(detail: &str) -> Error {
    Error::Fatal {
        reason: FatalReason::Storage {
            detail: detail.into(),
        },
    }
}

/// Fail every read once a restore opens the manifest, a prove opens a part, a read of the proof
/// opens it, or a restore by a running source opens the restored log: each answers a storage
/// failure, never damage, and changes nothing. The proof stays, the source keeps taking writes,
/// and a retry restores.
#[test]
fn a_failed_read_of_a_backup_is_a_storage_failure_and_changes_nothing() {
    let mut sim = Sim::with_files(60, Config::default(), backed_up(1));
    process::run(&mut sim, |rt| {
        let open_op = |path: &str| Match::kind(OpKind::Open).path(path);
        let log = Log::new([APP]);
        let before = rt.files();
        rt.plan(fail_reads_after_open(&rt, open_op("bk/manifest")));
        let got = restore(&rt);
        assert_eq!(
            Err(storage_failure(
                "`bk/manifest`: the device refused the operation"
            )),
            got
        );
        rt.plan(Plan::new());
        assert!(before == rt.files(), "the failed manifest read wrote");
        let manifest = backed_up_manifest(&rt);
        prove_in(rt.clone(), &archive(), &log, &no_create()).unwrap();
        let pages = Match::kind(OpKind::Open).prefixed("bk/pages/");
        let before = rt.files();
        rt.plan(fail_reads_after_open(&rt, pages));
        let got = prove_in(rt.clone(), &archive(), &log, &no_create());
        let pages = manifest.parts.iter().find(|p| p.name.starts_with("pages/"));
        let part = format!(
            "`{TARGET}/{}`: the device refused the operation",
            pages.unwrap().name
        );
        assert_eq!(Err(storage_failure(&part)), got);
        rt.plan(Plan::new());
        assert!(before == rt.files(), "the failed part read wrote");
        assert_eq!(Proof::Proven, proof_in(&rt, &archive()).unwrap());
        let before = rt.files();
        rt.plan(fail_reads_after_open(&rt, open_op("bk/proof")));
        let got = proof_in(&rt, &archive());
        assert_eq!(
            Err(storage_failure(
                "`bk/proof`: the device refused the operation"
            )),
            got
        );
        rt.plan(Plan::new());
        assert!(before == rt.files(), "the failed proof read wrote");
        let db = open::open(&rt, FILE, &log, &no_create()).unwrap();
        let restored_log = Match::kind(OpKind::Open).prefixed("copy.adt-log");
        let before = outside_source(&rt);
        rt.plan(fail_reads_after_open(&rt, restored_log));
        let got = restore_text(&db);
        let start = manifest.start.lsn.0;
        let first = start - start % u64::from(manifest.header.log_block);
        let block = format!("`log block at {first}`: the device refused the operation");
        assert_eq!(Err(storage_failure(&block)), got);
        rt.plan(Plan::new());
        insert(&db, 2..3);
        assert!(
            before == outside_source(&rt),
            "the failed restore by the source wrote outside the source"
        );
        restore_text(&db).unwrap();
        db.close().unwrap();
    });
}

/// Returns every file but those of the source database `FILE`.
fn outside_source(rt: &SimRuntime) -> Files {
    let mut files = rt.files();
    files.retain(|path, _| !path.starts_with(FILE));
    files
}

/// Fail a backup to a target it creates, to an empty target it finds, and a restore to a nested
/// path: each removes what it created and nothing it found. Run each whole: it forces the
/// directories it creates and no directory above them.
#[test]
fn a_backup_or_restore_removes_and_forces_only_the_directories_it_creates() {
    let mut sim = Sim::new(74, Config::default());
    process::run(&mut sim, |rt| {
        let pager = Pager::create(rt.clone(), &plain_options(FILE)).unwrap();
        let mut io = rt.io();
        for dir in ["up", "up/mid", "up/found"] {
            let dir = dir.to_owned();
            common::complete(&rt, &mut io, Op::CreateDir { dir })
                .result
                .unwrap();
        }
        for target in ["up/mid/bk", "up/found"] {
            let got = backup_with(&pager, target, &mut |_, _| false);
            assert_eq!(Some(BackupError::Stopped), got.err(), "{target}");
        }
        let mut up = listed(&rt, "up");
        up.sort();
        assert_eq!(vec!["up/found".to_owned(), "up/mid".to_owned()], up);
        assert_eq!(Vec::<String>::new(), listed(&rt, "up/mid"));
        let forces = rt.logged(Match::kind(OpKind::SyncDir));
        let refused = |dir| Match::kind(OpKind::SyncDir).path(dir);
        rt.plan(
            Plan::new()
                .rule(refused("up"), Action::Fail(IoError::Failed))
                .rule(refused(""), Action::Fail(IoError::Failed)),
        );
        backup_with(&pager, "up/mid/bk", &mut |_, _| true).unwrap();
        storage::restore_file(&rt, "up/mid/bk", "up/mid/new/copy.adt", "up/mid/new/log").unwrap();
        let forced: BTreeSet<String> = forces
            .entries()
            .iter()
            .filter_map(|e| e.path().map(str::to_owned))
            .collect();
        for dir in ["up/mid", "up/mid/new"] {
            assert!(forced.contains(dir), "{dir}: {forced:?}");
        }
        rt.plan(Plan::new().rule(Match::kind(OpKind::Write), Action::Fail(IoError::Full)));
        let got = storage::restore_file(&rt, "up/mid/bk", "deep/er/copy.adt", "deep/er/log");
        let (manifest, _) = storage::read_manifest(&rt, "up/mid/bk").unwrap();
        let pages = manifest.parts.iter().find(|p| p.name.starts_with("pages/"));
        let full = BackupError::Io {
            what: format!("up/mid/bk/{}", pages.unwrap().name),
            error: IoError::Full,
        };
        assert_eq!(Err(full), got.map(drop));
        rt.plan(Plan::new());
        assert_eq!(Vec::<String>::new(), listed(&rt, "deep/er"));
        storage::restore_file(&rt, "up/mid/bk", "deep/er/copy.adt", "deep/er/log").unwrap();
        pager.close();
    });
}

const SEARCH_ROWS: i64 = 3;
const LATER_ROW: i64 = 100;
const FAILURES: u64 = 4;
const CRASH_POINTS: u64 = 4;
const CRASH_IMAGES: usize = 2;
const STARTS: u64 = 2;
/// How many reads of a test restore's data file a search fails, and how many of its log, each
/// spread over every such read, as `deep` scales it.
const FAILED_READS: u64 = 6;
/// The fewest of those whose read failure fails the prove.
const FAILED_READS_FAILING: usize = 4;

fn rows_upto(rows: i64) -> BTreeSet<i64> {
    (0..rows).collect()
}

fn is_aside(path: &str) -> bool {
    path.contains(".partial-")
}

/// Returns `files` outside every private name.
fn final_files(files: &Files) -> Files {
    let finals = files.iter().filter(|(path, _)| !is_aside(path));
    finals.map(|(p, b)| (p.clone(), b.clone())).collect()
}

/// Accept every op of a run, and of the source only those a failure may answer without ending it.
fn searched() -> Match {
    let source = Match::any_of([
        Match::any().path(FILE),
        Match::any().prefixed("backup.adt-log"),
    ]);
    let answered = Match::kinds([OpKind::Read, OpKind::Open, OpKind::List]);
    Match::any()
        .except(Match::kinds([OpKind::Close, OpKind::Timer]))
        .except(source.except(answered))
}

/// Returns `ops` limited to those on the database a test restore opened, but its renames.
fn on_the_test_database(ops: Match) -> Match {
    ops.containing("scratch.partial-")
        .containing("/restored.adt")
        .except(Match::any().containing("/restored.adt.partial-"))
        .except(Match::any().containing("/restored.adt-log.partial-"))
        .except(Match::kind(OpKind::Rename))
}

/// Returns whether a failure of the op `struck` may leave a private name behind.
fn stops_a_cleanup(struck: &Struck) -> bool {
    matches!(
        struck.kind(),
        OpKind::Remove | OpKind::RemoveDir | OpKind::List
    )
}

/// Returns whether `struck` is a read of the source's data file or log.
fn reads_the_source(struck: &Struck) -> bool {
    struck.kind() == OpKind::Read
        && struck
            .path()
            .is_some_and(|p| p == FILE || p.starts_with(&format!("{FILE}-log")))
}

/// Returns a plan failing every read once an open `opening` matches has come.
fn fail_reads_after_open(rt: &SimRuntime, opening: Match) -> Plan {
    let planner = rt.clone();
    let then = Action::Run(Box::new(move || {
        let reads = Match::kind(OpKind::Read);
        planner.plan(Plan::new().rule(reads, Action::Fail(IoError::Failed)));
    }));
    Plan::new().first(opening, then)
}

fn asides_at_top(rt: &SimRuntime) -> Vec<String> {
    let mut io = rt.io();
    let listed = common::complete(rt, &mut io, Op::List { dir: String::new() }).result;
    match listed {
        Ok(Done::Listed(paths)) => paths.into_iter().filter(|p| is_aside(p)).collect(),
        other => panic!("{other:?}"),
    }
}

struct BackupOutcome {
    got: Result<(), Error>,
    published: bool,
    retried: Result<(), Error>,
    asides: Vec<String>,
}

/// Assert the retry's answer and what the published backup restores to.
fn assert_backup_outcome(published: bool, retried: &Result<(), Error>, files: Files, label: &str) {
    let mut expected = rows_upto(SEARCH_ROWS);
    if published {
        assert_eq!(&occupied(), retried, "{label}: the retry");
    } else {
        assert_eq!(&Ok(()), retried, "{label}: the retry");
        expected.insert(LATER_ROW);
    }
    assert_eq!(expected, restored_rows(files).unwrap(), "{label}");
}

/// Fail each op of a backup: the source lives, the target is absent or whole, and a retry answers
/// by which. After a failed read of the source, the source reopens before it takes a write and the
/// retry.
#[test]
fn a_backup_with_any_op_failed() {
    let workload = |rt: &SimRuntime| {
        let db = Database::open_in(rt.clone(), FILE, &Log::new([APP]), &no_create()).unwrap();
        let files_open = rt.files_open();
        rt.arm(searched());
        let got = backup_text(&db);
        rt.disarm();
        assert_eq!(files_open, rt.files_open(), "{:?}", rt.numbered().struck());
        let published = sim_has(rt, TARGET);
        let asides = asides_at_top(rt);
        let db = if rt.numbered().struck().is_some_and(reads_the_source) {
            db.close().unwrap();
            Database::open_in(rt.clone(), FILE, &Log::new([APP]), &no_create()).unwrap()
        } else {
            db
        };
        insert(&db, LATER_ROW..LATER_ROW + 1);
        let retried = backup_text(&db);
        db.close().unwrap();
        BackupOutcome {
            got,
            published,
            retried,
            asides,
        }
    };
    search::each_failure(
        &file_with_rows(SEARCH_ROWS),
        90,
        FAILURES,
        &workload,
        &mut |failed| {
            let label = format!("op {} {}", failed.at, failed.struck);
            let out = failed.out;
            if out.got == Ok(()) {
                assert!(
                    out.published,
                    "{label}: answered success with nothing published"
                );
            }
            if !stops_a_cleanup(&failed.struck) && out.got.is_err() {
                assert!(out.asides.is_empty(), "{label}: {:?}", out.asides);
            }
            assert_backup_outcome(out.published, &out.retried, failed.files, &label);
        },
    );
}

/// Crash a backup at each device event: the source recovers and takes commits, and the target is
/// absent or whole.
#[test]
fn a_backup_crashed_anywhere() {
    let workload = |rt: &SimRuntime| {
        let db = Database::open_in(rt.clone(), FILE, &Log::new([APP]), &no_create()).unwrap();
        rt.arm(searched());
        backup_text(&db).unwrap();
        rt.disarm();
        db.close().unwrap();
    };
    let files = file_with_rows(SEARCH_ROWS);
    search::each_crash(
        &files,
        91,
        CRASH_POINTS,
        CRASH_IMAGES,
        Box::new(workload),
        &|image| image.keys().any(|p| p.starts_with("bk/")),
        &mut |at, image| {
            let label = format!("event {at}");
            let published = image.keys().any(|p| p.starts_with("bk/"));
            let mut sim = Sim::with_files(at as u64, Config::default(), image);
            let retried = process::run(&mut sim, |rt| {
                let db = open::open(&rt, FILE, &Log::new([APP]), &no_create()).unwrap();
                assert_eq!(rows_upto(SEARCH_ROWS), ids(&db), "{label}");
                assert!(
                    db.testing().verify_holding().unwrap().next().is_none(),
                    "{label}"
                );
                if published {
                    storage::check_backup(&rt, TARGET).expect("what is published is whole");
                }
                insert(&db, LATER_ROW..LATER_ROW + 1);
                let retried = backup_text(&db);
                db.close().unwrap();
                retried
            });
            assert_backup_outcome(published, &retried, sim.files(), &label);
        },
    );
}

/// Start a second backup to one target at each op of a first: one wins, whole, and the loser leaves
/// nothing.
#[test]
fn two_backups_to_one_target() {
    let workload = |rt: &SimRuntime, at: Option<u64>| {
        let db = Database::open_in(rt.clone(), FILE, &Log::new([APP]), &no_create()).unwrap();
        let second = Arc::new(Mutex::new(None));
        let thread = Arc::new(Mutex::new(None));
        if let Some(at) = at {
            let (db, second, thread, spawner) =
                (db.clone(), second.clone(), thread.clone(), rt.clone());
            let body = move || {
                let run = move || {
                    let got = db_backup(&db, TARGET, &mut |_, _| true);
                    *second.lock().unwrap() = Some(got.map(|_| ()));
                };
                *thread.lock().unwrap() = Some(spawner.spawn("second backup", run));
            };
            rt.plan(Plan::new().at(at, Action::Run(Box::new(body))));
        }
        rt.arm(searched());
        let first = db_backup(&db, TARGET, &mut |_, _| true).map(|_| ());
        rt.disarm();
        if at.is_some() {
            let joined = thread.lock().unwrap().take();
            let joined = joined.expect("the second run started");
            rt.join(joined);
            let second = second.lock().unwrap().take().expect("the thread ended");
            let wins = usize::from(first.is_ok()) + usize::from(second.is_ok());
            assert_eq!(1, wins, "op {at:?}: {first:?} {second:?}");
            let loser = first.err().or(second.err());
            let occupied = BackupError::Occupied(TARGET.into());
            assert_eq!(Some(occupied), loser, "op {at:?}");
        }
        db.close().unwrap();
    };
    let files = file_with_rows(SEARCH_ROWS);
    search::each_start(&files, 92, STARTS, &workload, &mut |at, files| {
        assert!(!files.keys().any(|p| is_aside(p)), "op {at}");
        assert_eq!(
            rows_upto(SEARCH_ROWS),
            restored_rows(files).unwrap(),
            "op {at}"
        );
    });
}

/// Assert `files` holds `base` and nothing else, or that plus a whole restore, and that a retry
/// answers by which. A crash alone may leave the final log directory without the file.
fn assert_restore_state(base: &Files, files: &Files, crashed: bool, seed: u64, label: &str) {
    let finals = final_files(files);
    for (path, bytes) in final_files(base) {
        assert!(finals.get(&path) == Some(&bytes), "{label}: changed {path}");
    }
    let log_dir = format!("{COPY}-log/");
    for path in finals.keys().filter(|p| !base.contains_key(*p)) {
        assert!(
            path == COPY || path.starts_with(&log_dir),
            "{label}: stray {path}"
        );
    }
    let has_file = finals.contains_key(COPY);
    let has_log = finals.keys().any(|p| p.starts_with(&log_dir));
    assert!(!has_file || has_log, "{label}: a file without its log");
    assert!(
        has_file || !has_log || crashed,
        "{label}: a log directory after an answered failure"
    );
    let mut sim = Sim::with_files(seed, Config::default(), files.clone());
    process::run(&mut sim, |rt| {
        if has_file {
            assert_eq!(exists(COPY), restore(&rt), "{label}: the retry");
        } else if has_log {
            assert_eq!(
                exists("copy.adt-log"),
                restore(&rt),
                "{label}: the retry onto the log alone"
            );
        } else {
            assert_eq!(Ok(()), restore(&rt), "{label}: the retry");
        }
        if has_log && !has_file {
            return;
        }
        let db = open::open(&rt, COPY, &Log::new([APP]), &no_create()).unwrap();
        assert_eq!(rows_upto(SEARCH_ROWS), ids(&db), "{label}");
        assert!(
            db.testing().verify_holding().unwrap().next().is_none(),
            "{label}"
        );
        commit(&db, LATER_ROW);
        db.close().unwrap();
    });
}

fn restore_copy(rt: &SimRuntime) -> Result<(), Error> {
    let got = restore_in(
        rt.clone(),
        &archive(),
        COPY,
        RestorePoint::Latest,
        &no_create(),
    );
    got.map(|_| ())
}

/// Fail each op of a restore: nothing shows, or all of it, and a retry answers by which.
#[test]
fn a_restore_with_any_op_failed() {
    let base = backed_up(SEARCH_ROWS);
    let workload = |rt: &SimRuntime| {
        rt.arm(searched());
        let got = restore_copy(rt);
        rt.disarm();
        (got, rt.files_open())
    };
    search::each_failure(&base, 93, FAILURES, &workload, &mut |failed| {
        let label = format!("op {} {}", failed.at, failed.struck);
        let (got, files_open) = failed.out;
        assert_eq!(0, files_open, "{label}");
        match &got {
            Ok(()) => assert!(
                failed.files.contains_key(COPY),
                "{label}: answered success with nothing published"
            ),
            Err(_) => {
                let path = failed.struck.path().unwrap_or_default();
                let device = match failed.struck.kind() {
                    OpKind::Write | OpKind::Allocate => "the device is full",
                    _ => "the device refused the operation",
                };
                let detail = format!("`{path}`: {device}");
                adtb_testkit::refused_as(
                    got.clone(),
                    &Error::Fatal {
                        reason: FatalReason::Storage {
                            detail: detail.clone(),
                        },
                    },
                    &format!("fatal: storage failure: {detail}"),
                );
            }
        }
        if !stops_a_cleanup(&failed.struck) && got.is_err() {
            let left: Vec<_> = failed.files.keys().filter(|p| is_aside(p)).collect();
            assert!(left.is_empty(), "{label}: {left:?}");
        }
        assert_restore_state(&base, &failed.files, false, 93, &label);
    });
}

/// Crash a restore at each device event: the file's name is the commit point. An open with
/// `create` of a path whose log the crash left with no file is refused and leaves the log as it
/// was.
#[test]
fn a_restore_crashed_anywhere() {
    let base = backed_up(SEARCH_ROWS);
    let workload = |rt: &SimRuntime| {
        rt.arm(searched());
        restore_copy(rt).unwrap();
        rt.disarm();
    };
    let log_dir = format!("{COPY}-log");
    let mut between = 0;
    search::each_crash(
        &base,
        94,
        CRASH_POINTS,
        CRASH_IMAGES,
        Box::new(workload),
        &|image| image.contains_key(COPY),
        &mut |at, image| {
            assert_restore_state(&base, &image, true, at as u64, &format!("event {at}"));
            let segments = segments_of(&image, &log_dir);
            if final_files(&image).contains_key(COPY) || segments.is_empty() {
                return;
            }
            between += 1;
            let mut sim = Sim::with_files(at as u64, Config::default(), image);
            let opened = process::run(&mut sim, |rt| {
                Database::open_in(rt, COPY, &Log::new([APP]), &options()).map(Database::close)
            });
            let Err(crate::OpenError::Corrupt { detail }) = opened else {
                panic!("event {at}: {opened:?}");
            };
            let foreign = "the log directory holds a log that no file here wrote";
            assert_eq!(foreign, detail, "event {at}");
            assert!(
                segments == segments_of(&sim.files(), &log_dir),
                "event {at}: the refusal changed the log"
            );
        },
    );
    assert_reached("a crash between the renames", between, 1);
}

fn segments_of(files: &Files, log_dir: &str) -> Files {
    let log_dir = format!("{log_dir}/");
    let mut held = final_files(files);
    held.retain(|path, _| path.starts_with(&log_dir));
    held
}

/// Open with `create` through `open_in` at each op of a restore: one of them wins, and nobody
/// loses a log they were told is theirs.
#[test]
fn an_open_at_each_op_of_a_restore() {
    let (restore_won, open_won) = (AtomicU64::new(0), AtomicU64::new(0));
    let workload = |rt: &SimRuntime, at: Option<u64>| {
        let opened = Arc::new(Mutex::new(None));
        let thread = Arc::new(Mutex::new(None));
        if let Some(at) = at {
            let (other, opened, thread, spawner) =
                (rt.clone(), opened.clone(), thread.clone(), rt.clone());
            let body = move || {
                let run = move || {
                    let log = Log::new([APP]);
                    let got = Database::open_in(other, COPY, &log, &options())
                        .map(|db| db.close().unwrap());
                    *opened.lock().unwrap() = Some(got);
                };
                *thread.lock().unwrap() = Some(spawner.spawn("opener", run));
            };
            rt.plan(Plan::new().at(at, Action::Run(Box::new(body))));
        }
        rt.arm(searched());
        let restored = restore_copy(rt);
        rt.disarm();
        if at.is_some() {
            let joined = thread.lock().unwrap().take();
            let joined = joined.expect("the second run started");
            rt.join(joined);
            let opened = opened.lock().unwrap().take().expect("the thread ended");
            match (&restored, &opened) {
                (Ok(()), _) | (_, Ok(())) => {}
                _ => panic!("op {at:?}: neither wins: {restored:?} {opened:?}"),
            }
            let tally = if restored.is_ok() {
                &restore_won
            } else {
                &open_won
            };
            tally.fetch_add(1, Ordering::Relaxed);
            let db = open::open(rt, COPY, &Log::new([APP]), &no_create())
                .expect("the winner's database opens");
            let expected = if restored.is_ok() {
                rows_upto(SEARCH_ROWS)
            } else {
                BTreeSet::new()
            };
            assert_eq!(expected, ids(&db), "op {at:?}");
            db.close().unwrap();
        }
    };
    let base = backed_up(SEARCH_ROWS);
    search::each_start(&base, 95, STARTS, &workload, &mut |at, files| {
        assert!(!files.keys().any(|p| is_aside(p)), "op {at}");
    });
    let (restore, open) = (
        restore_won.load(Ordering::Relaxed) as usize,
        open_won.load(Ordering::Relaxed) as usize,
    );
    assert_reached("the restore winning", restore, 1);
    assert_reached("the open winning", open, 1);
}

fn with_rows_of_seed(seed: u64, rows: i64) -> Files {
    let mut sim = Sim::new(seed, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        insert(&db, 0..rows);
        db.close().unwrap();
    });
    sim.files()
}

/// Refuse to publish a backup when the live log holds a block another file wrote.
#[test]
fn a_backup_refuses_a_block_of_another_file_in_the_log() {
    const BLOCK: usize = 512;
    let segment = format!("{FILE}-log/");
    let ours = with_rows_of_seed(7, 8);
    let theirs = with_rows_of_seed(8, 40);
    let (name, bytes) = ours
        .iter()
        .find(|(path, _)| path.starts_with(&segment))
        .expect("a segment");
    let last = bytes
        .chunks(BLOCK)
        .rposition(|block| block.iter().any(|&b| b != 0))
        .expect("a written block")
        * BLOCK;
    let foreign = theirs[name.as_str()][last..last + BLOCK].to_vec();
    let mut sim = Sim::with_files(10, Config::default(), ours.clone());
    process::run(&mut sim, |rt| {
        let db = open::open(&rt, FILE, &Log::new([APP]), &no_create()).unwrap();
        let mut io = rt.io();
        let file = common::open(&rt, &mut io, name, false).unwrap().0;
        common::write(&rt, &mut io, file, last as u64, &foreign).unwrap();
        let text = format!("backup to {TARGET:?}");
        let at = u64::from_str_radix(&name[name.len() - 16..], 16).expect("a segment name")
            + last as u64;
        let detail = format!("`log block at {at}`: the device refused the operation");
        adtb_testkit::refused_as(
            db.query_text(&text, &[], &CallOptions::default()),
            &Error::Fatal {
                reason: FatalReason::Storage {
                    detail: detail.clone(),
                },
            },
            &format!("fatal: storage failure: {detail}"),
        );
        assert_eq!(
            Some(BackupError::Absent(TARGET.into())),
            storage::read_manifest(&rt, TARGET).err(),
            "nothing was published"
        );
        drop(db);
    });
}

/// Start a second restore to one path at each op of a first: one wins, whole.
#[test]
fn two_restores_to_one_path() {
    let workload = |rt: &SimRuntime, at: Option<u64>| {
        let second = Arc::new(Mutex::new(None));
        let thread = Arc::new(Mutex::new(None));
        if let Some(at) = at {
            let (other, second, thread, spawner) =
                (rt.clone(), second.clone(), thread.clone(), rt.clone());
            let body = move || {
                let run = move || {
                    *second.lock().unwrap() = Some(restore_copy(&other));
                };
                *thread.lock().unwrap() = Some(spawner.spawn("second restore", run));
            };
            rt.plan(Plan::new().at(at, Action::Run(Box::new(body))));
        }
        rt.arm(searched());
        let first = restore_copy(rt);
        rt.disarm();
        if at.is_some() {
            let joined = thread.lock().unwrap().take();
            let joined = joined.expect("the second run started");
            rt.join(joined);
            let second = second.lock().unwrap().take().expect("the thread ended");
            match (&first, &second) {
                (Ok(()), Err(_)) | (Err(_), Ok(())) => {}
                _ => panic!("op {at:?}: not exactly one wins: {first:?} {second:?}"),
            }
            let lost = first.and(second);
            assert!(
                lost == exists(COPY) || lost == exists("copy.adt-log"),
                "op {at:?}: {lost:?}"
            );
        }
    };
    let base = backed_up(SEARCH_ROWS);
    search::each_start(&base, 95, STARTS, &workload, &mut |at, files| {
        assert!(!files.keys().any(|p| is_aside(p)), "op {at}");
        assert_restore_state(&base, &files, false, at, &format!("op {at}"));
    });
}

/// Assert `files` holds `base`, with a whole proof or none, and a retry proves it and it restores.
fn assert_prove_state(base: &Files, files: &Files, seed: u64, label: &str) {
    let finals = final_files(files);
    let proof = format!("{TARGET}/proof");
    let mut without = finals;
    let had_proof = without.remove(&proof).is_some();
    assert!(
        without == final_files(base),
        "{label}: a change outside the proof: {:?}",
        without.keys().collect::<Vec<_>>()
    );
    let mut sim = Sim::with_files(seed, Config::default(), files.clone());
    process::run(&mut sim, |rt| {
        let expected = if had_proof {
            Proof::Proven
        } else {
            Proof::Unproven { function: None }
        };
        assert_eq!(expected, proof_in(&rt, &archive()).unwrap(), "{label}");
        let log = Log::new([APP]);
        let got = prove_in(rt.clone(), &archive(), &log, &no_create());
        assert_eq!(Ok(Proof::Proven), got, "{label}: the retry");
        restore(&rt).unwrap();
    });
}

fn prove_archive(rt: &SimRuntime) -> Result<Proof, Error> {
    prove_in(rt.clone(), &archive(), &Log::new([APP]), &no_create())
}

/// Fail each op of a prove: the backup stays, and no proof but a true one shows.
#[test]
fn a_prove_with_any_op_failed() {
    let base = backed_up(SEARCH_ROWS);
    let workload = |rt: &SimRuntime| {
        rt.arm(searched().except(on_the_test_database(Match::any())));
        let got = prove_archive(rt);
        rt.disarm();
        (got, rt.files_open())
    };
    search::each_failure(&base, 96, FAILURES, &workload, &mut |failed| {
        let label = format!("op {} {}", failed.at, failed.struck);
        let (got, files_open) = failed.out;
        assert_eq!(0, files_open, "{label}");
        if !stops_a_cleanup(&failed.struck) && got.is_err() {
            let left: Vec<_> = failed.files.keys().filter(|p| is_aside(p)).collect();
            assert!(left.is_empty(), "{label}: {left:?}");
        }
        assert_prove_state(&base, &failed.files, 96, &label);
    });
}

/// Fail reads of the database a test restore opened, spread over the reads a prove makes of its
/// data file and over those of its log. Each prove answers a storage failure or a true proof,
/// records no other verdict, and a retry proves the backup.
#[test]
fn a_failed_read_of_the_test_database_records_no_verdict() {
    let base = backed_up(SEARCH_ROWS);
    let workload = |rt: &SimRuntime| {
        rt.arm(on_the_test_database(Match::kind(OpKind::Read)));
        let got = prove_archive(rt);
        rt.disarm();
        got
    };
    let mut sim = Sim::with_files(96, Config::default(), base.clone());
    process::run(&mut sim, |rt| assert_eq!(Ok(Proof::Proven), workload(&rt)));
    let numbered = sim.numbered();
    let reads_of = |log: bool| -> Vec<u64> {
        let paths = numbered.paths().iter().enumerate();
        paths
            .filter(|(_, p)| {
                p.as_deref()
                    .is_some_and(|p| p.contains("/restored.adt-log/"))
                    == log
            })
            .map(|(at, _)| at as u64)
            .collect()
    };
    let (data, log) = (reads_of(false), reads_of(true));
    let mut struck_in = [0; 2];
    let (mut failed, mut proven) = (0, 0);
    let ats = spread(&data, deep(FAILED_READS)).into_iter();
    for at in ats.chain(spread(&log, deep(FAILED_READS))) {
        let mut sim = Sim::with_files(96, Config::default(), base.clone());
        let fail = Plan::new().at(at, Action::Fail(IoError::Failed));
        sim.own_plan("a failed read of the test database", fail);
        let mut got = None;
        process::run(&mut sim, |rt| got = Some(workload(&rt)));
        let struck = sim.numbered().struck().cloned().expect("the read failed");
        let in_log = struck
            .path()
            .is_some_and(|p| p.contains("/restored.adt-log/"));
        struck_in[usize::from(in_log)] += 1;
        let label = format!("op {at} {struck}");
        match got.expect("the prove returned") {
            Ok(proof) => {
                assert_eq!(Proof::Proven, proof, "{label}: a false verdict");
                proven += 1;
            }
            Err(Error::Fatal {
                reason: FatalReason::Storage { .. },
            }) => failed += 1,
            Err(e) => panic!("{label}: not a storage failure: {e:?}"),
        }
        assert_prove_state(&base, &sim.files(), 96, &label);
    }
    assert_reached(
        "a prove failing on a failed read",
        failed,
        FAILED_READS_FAILING,
    );
    assert_reached("a prove passing a failed read", proven, 1);
    assert_reached("a failed read of the data file", struck_in[0], 1);
    assert_reached("a failed read of the log", struck_in[1], 1);
}

/// Crash a prove at each device event: a whole proof or none, and the backup untouched.
#[test]
fn a_prove_crashed_anywhere() {
    let base = backed_up(SEARCH_ROWS);
    let workload = |rt: &SimRuntime| {
        rt.arm(searched());
        assert_eq!(Ok(Proof::Proven), prove_archive(rt));
        rt.disarm();
    };
    let proof = format!("{TARGET}/proof");
    let mut retried = BTreeSet::new();
    let mut with_aside = 0;
    search::each_crash(
        &base,
        97,
        CRASH_POINTS,
        CRASH_IMAGES,
        Box::new(workload),
        &|image| image.contains_key(&proof),
        &mut |at, image| {
            let names: BTreeSet<String> = image.keys().cloned().collect();
            if retried.insert(names.clone()) || every_case() {
                if names.iter().any(|p| p.contains(".partial-")) {
                    with_aside += 1;
                }
                assert_prove_state(&base, &image, at as u64, &format!("event {at}"));
            }
        },
    );
    assert_reached("an image retried", retried.len(), 4);
    assert_reached("an image holding a scratch", with_aside, 2);
}

/// Start a second prove at each op of a first: neither sees the other's scratch, and both prove it.
#[test]
fn two_proves_of_one_backup() {
    let workload = |rt: &SimRuntime, at: Option<u64>| {
        let second = Arc::new(Mutex::new(None));
        let thread = Arc::new(Mutex::new(None));
        if let Some(at) = at {
            let (other, second, thread, spawner) =
                (rt.clone(), second.clone(), thread.clone(), rt.clone());
            let body = move || {
                let run = move || {
                    *second.lock().unwrap() = Some(prove_archive(&other));
                };
                *thread.lock().unwrap() = Some(spawner.spawn("second prove", run));
            };
            rt.plan(Plan::new().at(at, Action::Run(Box::new(body))));
        }
        rt.arm(searched());
        let first = prove_archive(rt);
        rt.disarm();
        assert_eq!(Ok(Proof::Proven), first, "op {at:?}");
        if at.is_some() {
            let joined = thread.lock().unwrap().take();
            let joined = joined.expect("the second run started");
            rt.join(joined);
            let second = second.lock().unwrap().take().expect("the thread ended");
            assert_eq!(Ok(Proof::Proven), second, "op {at:?}");
        }
        assert_eq!(Proof::Proven, proof_in(rt, &archive()).unwrap());
    };
    let base = backed_up(SEARCH_ROWS);
    search::each_start(&base, 98, STARTS, &workload, &mut |at, files| {
        assert!(!files.keys().any(|p| is_aside(p)), "op {at}");
        let mut finals = final_files(&files);
        finals.remove(&format!("{TARGET}/proof"));
        assert!(
            finals == final_files(&base),
            "op {at}: a change outside the proof"
        );
    });
}

/// Show no restored file under its final name while the restore can still fail.
#[test]
fn a_restore_that_fails_its_check_never_shows_a_file() {
    let mut sim = Sim::with_files(80, Config::default(), backed_up(2));
    process::run(&mut sim, |rt| {
        let names_the_file = Match::any_of([
            Match::kind(OpKind::Open).creating(),
            Match::kinds([OpKind::CreateNew, OpKind::Rename]),
        ]);
        let shown = rt.counted(names_the_file.path(COPY));
        rt.plan(fail_reads_after_open(
            &rt,
            Match::kind(OpKind::Open).prefixed("copy.adt-log"),
        ));
        let manifest = backed_up_manifest(&rt);
        let start = manifest.start.lsn.0;
        let first = start - start % u64::from(manifest.header.log_block);
        let detail = format!("`log block at {first}`: the device refused the operation");
        adtb_testkit::refused_as(
            restore_in(rt, &archive(), COPY, RestorePoint::Latest, &no_create()),
            &Error::Fatal {
                reason: FatalReason::Storage {
                    detail: detail.clone(),
                },
            },
            &format!("fatal: storage failure: {detail}"),
        );
        assert_eq!(
            0,
            shown.get(),
            "an op put a file another thread could open at {COPY}"
        );
    });
}

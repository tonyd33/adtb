//! The continuous log archive: complete segments copied in order under the file's id and epoch.

use std::collections::BTreeMap;
use std::time::Duration;

use adtb_sim::{Action, Config, Crash, Match, Outcome, Plan, Sim, SimRuntime};
use adtb_testkit::process;
use adtb_testkit::search::{self, Files};
use adtb_testkit::seeds::assert_reached;

use crate::runtime::{IoError, OpKind, Runtime};
use crate::storage::{
    self, ArchiveStatus, Archiver, BackupError, Life, Lsn, Options, PageKind, Pager, Pid, Point,
    Position,
};
use crate::test_world::{backup_with, rooted, segments};

const FILE: &str = "archived.adt";
const COPY: &str = "copy.adt";
const DEST: &str = "store";
const SEGMENT: u64 = 1 << 14;

fn options(name: &str) -> Options {
    Options {
        page_size: 4096,
        segment_size: SEGMENT,
        pool_frames: 64,
        max_pages: 4096,
        ..Options::new(name)
    }
}

/// Log changes until the first `segments` segments are complete.
fn fill<R: Runtime>(pager: &Pager<R>, segments: u64) {
    fill_page(
        pager,
        pager.allocate(1, PageKind::HeapSlotted, 7).unwrap(),
        segments,
    );
}

fn fill_page<R: Runtime>(pager: &Pager<R>, pid: Pid, segments: u64) {
    while pager.durable().get() < segments * SEGMENT {
        (pager.update(&[pid], |v| v[0][100] = v[0][100].wrapping_add(1))).unwrap();
        pager.flush_log();
    }
}

/// Returns a closed file whose first three segments are complete, none archived.
fn filled() -> Files {
    let mut sim = rooted(1, DEST);
    process::run(&mut sim, |rt| {
        let pager = Pager::create(rt, &options(FILE)).unwrap();
        fill(&pager, 3);
        pager.close();
    });
    sim.files()
}

/// Open `FILE` of `files`, run `body` with it and an archiver of it, and return the status of a
/// last pass and the files after.
fn archived(
    seed: u64,
    files: Files,
    body: impl FnOnce(&Pager<SimRuntime>),
) -> (ArchiveStatus, Files) {
    let mut sim = Sim::with_files(seed, Config::default(), files);
    let status = process::run(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt, &options(FILE)).unwrap();
        body(&pager);
        let archiver = Archiver::new(pager.clone(), DEST);
        archiver.archive();
        let status = archiver.status();
        pager.close();
        status
    });
    (status, sim.files())
}

fn ok(through: u64) -> ArchiveStatus {
    ArchiveStatus {
        through: Some(Lsn::from_raw(through)),
        failure: None,
        gap: None,
    }
}

fn stopped(through: Option<u64>, failure: BackupError) -> ArchiveStatus {
    ArchiveStatus {
        through: through.map(Lsn::from_raw),
        failure: Some(failure),
        gap: None,
    }
}

fn absent(what: impl Into<String>) -> BackupError {
    BackupError::Io {
        what: what.into(),
        error: IoError::NotFound,
    }
}

/// Assert the archive holds one epoch directory, as [`assert_archived`] states.
fn assert_one(files: &Files, log_dir: &str, run: (u64, u64)) {
    let dirs = epochs(files);
    assert_eq!(1, dirs.len());
    assert_archived(dirs.values().next().unwrap(), files, log_dir, run);
}

/// Returns each epoch directory of the archive, as `ID/EPOCH`, with its files by name.
fn epochs(files: &Files) -> BTreeMap<String, BTreeMap<String, Vec<u8>>> {
    let mut out: BTreeMap<String, BTreeMap<String, Vec<u8>>> = BTreeMap::new();
    for (path, bytes) in files {
        if let Some((dir, name)) = path
            .strip_prefix(&format!("{DEST}/"))
            .and_then(|rest| rest.rsplit_once('/'))
        {
            out.entry(dir.to_owned())
                .or_default()
                .insert(name.to_owned(), bytes.clone());
        }
    }
    out
}

/// Returns the name and bytes of the segment at `base` in `entries`.
fn at_base(entries: &BTreeMap<String, Vec<u8>>, base: u64) -> (&String, &Vec<u8>) {
    let stem = format!("{base:016x}-");
    entries.iter().find(|(n, _)| n.starts_with(&stem)).unwrap()
}

fn named(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Assert `entries` hold exactly the segments of `log_dir` in `files` from `first` below `through`,
/// each named by its first LSN and hash.
fn assert_archived(
    entries: &BTreeMap<String, Vec<u8>>,
    files: &Files,
    log_dir: &str,
    (first, through): (u64, u64),
) {
    let mut want = BTreeMap::new();
    for base in (first..through).step_by(SEGMENT as usize) {
        let bytes = &files[&format!("{log_dir}/{base:016x}")];
        want.insert(format!("{base:016x}-{}", named(bytes)), bytes.clone());
    }
    assert_eq!(
        want.keys().collect::<Vec<_>>(),
        entries.keys().collect::<Vec<_>>()
    );
    assert!(
        want == *entries,
        "every published segment holds the log's bytes"
    );
}

#[test]
fn every_complete_segment_is_archived_in_order_under_its_hash() {
    let mut sim = rooted(2, DEST);
    let (first, last, epoch) = process::run(&mut sim, |rt| {
        let pager = Pager::create(rt, &options(FILE)).unwrap();
        let archiver = Archiver::new(pager.clone(), DEST);
        assert_eq!(None, archiver.archived_through());
        fill(&pager, 2);
        archiver.archive();
        let first = archiver.status();
        fill(&pager, 5);
        archiver.archive();
        let last = archiver.status();
        let epoch = pager.position(Lsn::from_raw(0)).epoch;
        pager.close();
        (first, last, epoch)
    });
    assert_eq!(ok(2 * SEGMENT), first);
    assert_eq!(ok(5 * SEGMENT), last);
    let files = sim.files();
    let dir = epochs(&files).into_keys().next().unwrap();
    assert_eq!(
        Some((32, format!("{epoch:016x}"))),
        dir.split_once('/').map(|(i, e)| (i.len(), e.to_owned()))
    );
    let log_dir = format!("{FILE}-log");
    assert_one(&files, &log_dir, (0, 5 * SEGMENT));
    assert!(
        files.contains_key(&format!("{log_dir}/{:016x}", 5 * SEGMENT)),
        "the incomplete tail is not archived"
    );
}

#[test]
fn a_segment_missing_from_the_log_stops_the_archive_with_a_recorded_failure() {
    let mut files = filled();
    let missing = format!("{FILE}-log/{SEGMENT:016x}");
    assert!(files.remove(&missing).is_some());
    let (status, files) = archived(5, files, |_| {});
    assert_eq!(stopped(Some(SEGMENT), absent(missing)), status);
    assert_one(&files, &format!("{FILE}-log"), (0, SEGMENT));
    let (_, mut files) = archived(16, filled(), |_| {});
    files.retain(|p, _| !p.ends_with("/0000000000000000") && !p.contains("/0000000000000000-"));
    let mut gap = None;
    let first = |p: &Pager<SimRuntime>| gap = Some(p.position(Lsn::from_raw(SEGMENT)));
    let (status, _) = archived(17, files, first);
    assert_eq!(
        ArchiveStatus {
            gap,
            ..ok(3 * SEGMENT)
        },
        status,
        "a run whose first segments were removed"
    );
}

/// Fail a pass at each of a copy's creation, its rename, and the directory force after the rename:
/// `through` stays at the last forced segment, and the next pass catches up gapless.
#[test]
fn a_failed_copy_holds_through_and_the_next_pass_catches_up_gapless() {
    let (mut failures, mut files, mut created) = (Vec::new(), Files::new(), Vec::new());
    for kind in ["create", "rename", "force"] {
        let mut sim = rooted(6, DEST);
        let (failed, caught_up, creates) = process::run(&mut sim, |rt| {
            let pager = Pager::create(rt.clone(), &options(FILE)).unwrap();
            let archiver = Archiver::new(pager.clone(), DEST);
            fill(&pager, 2);
            archiver.archive();
            let full = || Action::Fail(IoError::Full);
            let renames = Match::kind(OpKind::Rename).prefixed(DEST);
            let plan = match kind {
                "create" => Plan::new().rule(Match::kind(OpKind::CreateNew).prefixed(DEST), full()),
                "rename" => Plan::new().rule(renames, full()),
                _ => {
                    let planner = rt.clone();
                    let forces = Match::kind(OpKind::SyncDir).prefixed(DEST);
                    let after = Action::Run(Box::new(move || {
                        planner.plan(Plan::new().rule(forces, full()));
                    }));
                    Plan::new().first(renames, after)
                }
            };
            let creates = rt.logged(Match::kind(OpKind::CreateNew).prefixed(DEST));
            rt.plan(plan);
            fill(&pager, 4);
            archiver.archive();
            let failed = archiver.status();
            let creates = creates.entries();
            rt.plan(Plan::new());
            archiver.archive();
            let caught_up = archiver.status();
            pager.close();
            (failed, caught_up, creates)
        });
        assert_eq!(Some(Lsn::from_raw(2 * SEGMENT)), failed.through, "{kind}");
        failures.push(failed.failure);
        created.push(creates);
        assert_eq!(ok(4 * SEGMENT), caught_up, "{kind}");
        files = sim.files();
        assert_one(&files, &format!("{FILE}-log"), (0, 4 * SEGMENT));
    }
    let dir = format!("{DEST}/{}", epochs(&files).into_keys().next().unwrap());
    let base = 2 * SEGMENT;
    let bytes = &files[&format!("{FILE}-log/{base:016x}")];
    let segment = format!("{dir}/{base:016x}");
    let full = |what: String| BackupError::Io {
        what,
        error: IoError::Full,
    };
    let partial = created[0]
        .first()
        .and_then(|c| c.path())
        .expect("the failed pass creates its partial copy");
    assert!(
        partial.starts_with(&format!("{segment}.partial-")),
        "{partial}"
    );
    let wanted = [
        full(partial.to_owned()),
        full(format!("{segment}-{}", named(bytes))),
        full(dir),
    ];
    assert_eq!(wanted.map(Some).to_vec(), failures);
}

/// Crash a pass at each device event: no partial segment is published, and the next pass finishes
/// the archive.
#[test]
fn a_crash_during_an_archive_copy_publishes_no_partial_segment_and_the_next_pass_finishes() {
    let workload = |rt: &SimRuntime| {
        let (pager, _) = Pager::open(rt.clone(), &options(FILE)).unwrap();
        let archiver = Archiver::new(pager.clone(), DEST);
        rt.arm(Match::any().prefixed(DEST));
        archiver.archive();
        rt.disarm();
        pager.close();
    };
    let is_segment = |path: &str| {
        path.starts_with(&format!("{DEST}/"))
            && !path.contains(".partial-")
            && !path.ends_with("/keep")
    };
    let log_dir = format!("{FILE}-log");
    search::each_crash(
        &filled(),
        7,
        8,
        2,
        Box::new(workload),
        &|image| image.keys().any(|p| is_segment(p)),
        &mut |at, image| {
            for (path, bytes) in image.iter().filter(|(p, _)| is_segment(p)) {
                let (base, hash) = path.rsplit_once('/').unwrap().1.split_once('-').unwrap();
                assert_eq!(named(bytes), hash, "event {at}: {path}");
                assert_eq!(
                    &image[&format!("{log_dir}/{base}")],
                    bytes,
                    "event {at}: {path}"
                );
            }
            let (status, files) = archived(at as u64, image, |_| {});
            assert_eq!(ok(3 * SEGMENT), status, "event {at}");
            assert_one(&files, &log_dir, (0, 3 * SEGMENT));
        },
    );
}

/// Archive a log to 6 segments, then pass over a copy of the file as it was at 3, with other writes
/// to 4: the archive of the other history stays as it was, and the copy's log goes in a run of its
/// own from the oldest segment kept. The copy goes on with its run, and the file that went on, put
/// back in its turn, begins another.
#[test]
fn a_file_put_back_from_a_copy_is_archived_in_a_run_of_its_own() {
    let mut sim = rooted(10, DEST);
    process::run(&mut sim, |rt| {
        let pager = Pager::create(rt, &options(FILE)).unwrap();
        fill(&pager, 3);
        pager.close();
    });
    let copy = sim.files();
    let (status, went_on) = archived(19, copy.clone(), |pager| fill(pager, 6));
    assert_eq!(ok(6 * SEGMENT), status);
    let with_archive = |own: &Files, archive: &Files| {
        let in_dest = |p: &str| p.starts_with(&format!("{DEST}/"));
        let mut files = own.clone();
        files.retain(|p, _| !in_dest(p));
        let archive = archive.iter().filter(|(p, _)| in_dest(p));
        files.extend(archive.map(|(p, b)| (p.clone(), b.clone())));
        files
    };
    let first = epochs(&went_on);
    let (status, put_back) = archived(12, with_archive(&copy, &went_on), |pager| {
        pager.allocate(1, PageKind::HeapSlotted, 9).unwrap();
        fill(pager, 4);
    });
    assert_eq!(ok(4 * SEGMENT), status);
    let log_dir = format!("{FILE}-log");
    let runs = epochs(&put_back);
    let (dir, held) = first.iter().next().unwrap();
    let second = format!("{dir}.1");
    assert_eq!(vec![dir, &second], runs.keys().collect::<Vec<_>>());
    assert_eq!(*held, runs[dir]);
    assert_archived(&runs[&second], &put_back, &log_dir, (0, 4 * SEGMENT));
    let (status, put_back) = archived(20, put_back, |p| fill(p, 5));
    assert_eq!(ok(5 * SEGMENT), status);
    let (status, went_on) = archived(21, with_archive(&went_on, &put_back), |p| fill(p, 7));
    assert_eq!(ok(7 * SEGMENT), status);
    let (runs, third) = (epochs(&went_on), format!("{dir}.2"));
    assert_eq!(vec![dir, &second, &third], runs.keys().collect::<Vec<_>>());
    assert_eq!(*held, runs[dir]);
    assert_archived(&runs[&second], &put_back, &log_dir, (0, 5 * SEGMENT));
    assert_archived(&runs[&third], &went_on, &log_dir, (0, 7 * SEGMENT));
}

#[test]
fn two_names_for_one_segment_are_refused() {
    let (status, mut files) = archived(13, filled(), |_| {});
    assert_eq!(ok(3 * SEGMENT), status);
    let first = files.keys().find(|p| p.contains("/0000000000000000-"));
    let dir = first.unwrap().rsplit_once('/').unwrap().0.to_owned();
    files.insert(
        format!("{dir}/0000000000000000-{}", named(b"other")),
        b"other".to_vec(),
    );
    let (status, _) = archived(14, files, |_| {});
    let refused = BackupError::Damaged {
        part: format!("{dir}/{}", "0".repeat(16)),
    };
    assert_eq!(stopped(None, refused), status);
}

#[test]
fn a_missing_destination_is_refused_and_not_made() {
    let mut sim = Sim::new(15, Config::default());
    let status = process::run(&mut sim, |rt| {
        let pager = Pager::create(rt, &options(FILE)).unwrap();
        fill(&pager, 1);
        let archiver = Archiver::new(pager.clone(), DEST);
        archiver.archive();
        pager.close();
        archiver.status()
    });
    assert_eq!(stopped(None, absent(DEST)), status);
    assert!(sim.files().keys().all(|p| !p.starts_with(DEST)));
}

/// Restore a backup whose log spans two segments: the restored epoch archives from the segment
/// holding its branch, under its own directory.
#[test]
fn a_restored_epoch_archives_from_its_branch_to_its_own_directory() {
    let mut sim = rooted(8, DEST);
    let end = process::run(&mut sim, |rt| {
        let pager = Pager::create(rt.clone(), &options(FILE)).unwrap();
        fill(&pager, 2);
        let pid = pager.allocate(1, PageKind::HeapSlotted, 7).unwrap();
        let manifest = backup_with(&pager, "bk", &mut |_, _| {
            fill_page(&pager, pid, 3);
            true
        })
        .unwrap();
        fill(&pager, 5);
        let source = Archiver::new(pager.clone(), DEST);
        source.archive();
        assert_eq!(ok(5 * SEGMENT), source.status());
        pager.close();
        storage::restore_file(&rt, "bk", COPY, &format!("{COPY}-log")).unwrap();
        let (copy, _) = Pager::open(rt, &options(COPY)).unwrap();
        fill(&copy, 6);
        let archiver = Archiver::new(copy.clone(), DEST);
        archiver.archive();
        assert_eq!(ok(6 * SEGMENT), archiver.status());
        copy.close();
        manifest.end
    });
    let files = sim.files();
    let dirs = epochs(&files);
    let id = dirs.keys().next().unwrap().split_once('/').unwrap().0;
    let source = format!("{id}/{:016x}", end.epoch);
    assert_eq!(2, dirs.len());
    let log = format!("{FILE}-log");
    assert_archived(&dirs[&source], &files, &log, (0, 5 * SEGMENT));
    assert!(end.lsn.get() < 5 * SEGMENT, "the backup's end is covered");
    let (restored, entries) = dirs.iter().find(|(d, _)| **d != source).unwrap();
    assert_eq!(id, restored.split_once('/').unwrap().0);
    let branch = end.lsn.get() - end.lsn.get() % SEGMENT;
    let lowest = segments(&files, &format!("{COPY}-log"))[0];
    assert!(lowest < branch, "the backup's log spans two segments");
    assert_archived(
        entries,
        &files,
        &format!("{COPY}-log"),
        (branch, 6 * SEGMENT),
    );
    let (source, restored) = (at_base(&dirs[&source], branch), at_base(entries, branch));
    assert_ne!(
        source.1, restored.1,
        "the two epochs wrote that segment differently"
    );
}

/// Contract: the end of an archive left for another file is no latest state, until its own file
/// archives again.
#[test]
fn an_archive_left_for_another_file_restores_to_its_end_only_once_taken_up_again() {
    let mut sim = rooted(22, DEST);
    process::run(&mut sim, |rt| {
        let pager = Pager::create(rt.clone(), &options(FILE)).unwrap();
        fill(&pager, 2);
        backup_with(&pager, "bk", &mut |_, _| true).unwrap();
        fill(&pager, 4);
        let archiver = Archiver::new(pager.clone(), DEST);
        archiver.archive();
        let end = pager.position(Lsn::from_raw(4 * SEGMENT));
        let restored = |to: &str, point| {
            let log = format!("{to}-log");
            let done = storage::restore_to(&rt, "bk", to, &log, Some(DEST), point);
            done.map(|(_, reached)| reached.end)
        };
        archiver.leave().unwrap();
        let refused = restored("a", Point::Latest);
        assert!(
            matches!(refused, Err(BackupError::Superseded { end: at }) if at == end),
            "{refused:?}"
        );
        restored("b", Point::Position(end)).unwrap();
        archiver.archive();
        assert_eq!(ok(4 * SEGMENT), archiver.status());
        assert_eq!(end, restored("c", Point::Latest).unwrap());
        pager.close();
    });
}

/// Contract: an archive goes on with its run while an open cannot read the page of the list of
/// lives, when the file still shows the run is its own, and otherwise says what its new run lacks.
///
/// Space: 0 to 3 opens that fill no segment between the last archived segment and the open refused
/// the page x the log before that segment's end recycled or kept.
#[test]
fn an_archive_beside_an_unread_page_of_lives_goes_on_or_says_what_it_lacks() {
    let mut split = 0;
    for short in 0..=3 {
        for recycled in [false, true] {
            let what = format!("{short} opens between, the log recycled: {recycled}");
            let mut sim = rooted(21, DEST);
            let page = process::run(&mut sim, |rt| {
                let pager = Pager::create(rt, &options(FILE)).unwrap();
                fill(&pager, 3);
                Archiver::new(pager.clone(), DEST).archive();
                pager.close();
                pager.lives_page()
            });
            for open in 0..=short {
                process::run(&mut sim, |rt| {
                    let last = open == short;
                    if last {
                        let read = Match::kind(OpKind::Read).path(FILE);
                        let read = read.covers(page.get() * 4096);
                        rt.plan(Plan::new().rule(read, Action::Fail(IoError::Failed)));
                    }
                    let (pager, _) = Pager::open(rt, &options(FILE)).unwrap();
                    pager.release_session_log();
                    if recycled {
                        pager.flush_pages(usize::MAX);
                        pager.checkpoint();
                        pager.recycle_log();
                    }
                    if last {
                        assert!(pager.unread_lives().is_some(), "{what}");
                        fill(&pager, 5);
                        let archiver = Archiver::new(pager.clone(), DEST);
                        archiver.archive();
                        let status = archiver.status();
                        assert_eq!(Some(Lsn::from_raw(5 * SEGMENT)), status.through, "{what}");
                        let runs = epochs(&pager.rt().files()).len();
                        assert_eq!(runs > 1, status.gap.is_some(), "{what}: {status:?}");
                        split += usize::from(runs > 1);
                        if !recycled {
                            assert_eq!(1, runs, "{what}");
                        }
                    }
                    pager.close();
                });
            }
        }
    }
    assert_reached("a run begun beside the last", split, 1);
}

/// A file made after a dumped position starts its own log at 0: it archives from there.
#[test]
fn a_new_file_after_a_position_archives_its_own_log_from_the_start() {
    let mut sim = rooted(18, DEST);
    let status = process::run(&mut sim, |rt| {
        let after = Position {
            epoch: 1,
            lsn: Lsn::from_raw(10 * SEGMENT + 5),
            life: Life::from_le_bytes([7; 8]),
        };
        let pager = Pager::create(
            rt,
            &Options {
                after: Some(after),
                ..options(FILE)
            },
        )
        .unwrap();
        fill(&pager, 3);
        let archiver = Archiver::new(pager.clone(), DEST);
        archiver.archive();
        pager.close();
        archiver.status()
    });
    assert_eq!(ok(3 * SEGMENT), status);
    assert_one(&sim.files(), &format!("{FILE}-log"), (0, 3 * SEGMENT));
}

/// Contract: a backup that ends past where an archive begins is one a restore through it reads,
/// also after the power fails as the backup returns.
#[test]
fn an_archive_begun_late_asks_for_no_backup_once_one_was_taken() {
    let mut sim = rooted(19, DEST);
    process::run(&mut sim, |rt| {
        let pager = Pager::create(rt, &options(FILE)).unwrap();
        fill(&pager, 3);
        pager.release_session_log();
        pager.flush_pages(usize::MAX);
        pager.checkpoint();
        assert!(pager.recycle_log() > 0);
        pager.close();
    });
    sim.set_crash(Crash::Power);
    let outcome = sim.run(|rt| {
        let (pager, _) = Pager::open(rt.clone(), &options(FILE)).unwrap();
        let archiver = Archiver::new(pager.clone(), DEST);
        archiver.archive();
        assert!(archiver.status().gap.is_some(), "the log's start is gone");
        backup_with(&pager, "bk", &mut |_, _| true).unwrap();
        rt.crash_after(Duration::ZERO);
        pager.checkpoint();
    });
    assert_eq!(Outcome::Crashed, outcome);
    let (status, _) = archived(20, sim.files(), |_| {});
    assert_eq!(None, status.gap);
}

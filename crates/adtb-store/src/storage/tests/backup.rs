//! Backups of a pager and restores of them: the pages a backup lists as copied damaged, the log it
//! keeps, and the files and directories a stopped or failed backup or restore leaves.

use std::collections::BTreeSet;

use adtb_sim::{Action, Config, Match, Plan, Sim, SimRuntime};
use adtb_sys::runtime::Faults;
use adtb_testkit::common;
use adtb_testkit::damage::DataFile;
use adtb_testkit::process;
use adtb_testkit::profile::assert_reached;
use adtb_testkit::search::Files;

use crate::runtime::{Done, IoError, Op, OpKind, Runtime};
use crate::storage::{
    self, BackupError, Bitmapped, Damage, HEADER_LEN, Lsn, Manifest, Options, PageError, PageKind,
    Pager, Pid,
};
use crate::test_world::backup_with;

const FILE: &str = "backup.adt";
const TARGET: &str = "bk";
const COPY: &str = "copy.adt";

/// Restore the backup in [`TARGET`] to [`COPY`], its log beside it.
fn restored_copy<R: Runtime>(rt: &R) -> Result<Manifest, BackupError> {
    storage::restore_file(rt, TARGET, COPY, &format!("{COPY}-log"))
}

fn plain_options(name: &str) -> Options {
    pager_options(name, false, 1 << 20)
}

fn pager_options(name: &str, atomic: bool, segment: u64) -> Options {
    Options {
        page_size: 4096,
        segment_size: segment,
        pool_frames: 64,
        max_pages: 4096,
        atomic_page_writes: atomic,
        ..Options::new(name)
    }
}

#[test]
fn atomic_page_writes_backup_restores() {
    let mut sim = Sim::new(14, Config::default());
    process::run(&mut sim, |rt| {
        let pager = Pager::create(rt.clone(), &pager_options(FILE, true, 1 << 16)).unwrap();
        let pid = pager.allocate(1, PageKind::HeapSlotted, 7).unwrap();
        pager.update(&[pid], |v| v[0][100] = 1).unwrap();
        let mut n = 2;
        backup_with(&pager, TARGET, &mut |at, _| {
            if at != Pid::from_raw(0) {
                pager.update(&[pid], |v| v[0][100] = n).unwrap();
                n += 1;
            }
            true
        })
        .unwrap();
        let last = n - 1;
        pager.update(&[pid], |v| v[0][100] = 99).unwrap();
        pager.close();
        restored_copy(&rt).unwrap();
        let (copy, _) = Pager::open(rt, &pager_options(COPY, true, 1 << 16)).unwrap();
        assert_eq!(last, copy.read(pid).unwrap()[100]);
        assert!(copy.verify().findings.is_empty());
        copy.close();
    });
}

#[test]
fn segments_covering_redo_retained_through_backup() {
    let mut sim = Sim::new(19, Config::default());
    process::run(&mut sim, |rt| {
        let options = pager_options(FILE, false, 1 << 14);
        let pager = Pager::create(rt.clone(), &options).unwrap();
        let pid = pager.allocate(1, PageKind::HeapSlotted, 7).unwrap();
        let other = pager.allocate(1, PageKind::HeapSlotted, 7).unwrap();
        for i in 0..64u8 {
            pager
                .update(&[pid, other], |v| {
                    v[0][100] = i;
                    v[1][100] = i;
                })
                .unwrap();
            pager.flush_log();
        }
        let manifest = backup_with(&pager, TARGET, &mut |_, _| {
            for _ in 0..8 {
                pager
                    .update(&[pid], |v| v[0][101] = v[0][101] % 200 + 1)
                    .unwrap();
                pager.flush_pages(usize::MAX);
            }
            pager.flush_log();
            true
        })
        .unwrap();
        let logs: Vec<&storage::Part> = manifest
            .parts
            .iter()
            .filter(|p| p.name.starts_with("log/"))
            .collect();
        let first = u64::from_str_radix(logs[0].name.strip_prefix("log/").unwrap(), 16).unwrap();
        assert!(first <= manifest.start.lsn.get());
        assert!(first > 0, "the backup holds no segment before redo's");
        assert!(logs.len() > 1, "the log crosses a segment during the copy");
        assert!(
            logs.iter().any(|p| p.len < options.segment_size),
            "the last part stops at end"
        );
        pager.close();
        restored_copy(&rt).unwrap();
        let (copy, opening) = Pager::open(rt, &pager_options(COPY, false, 1 << 14)).unwrap();
        let recovery = opening.recovery().cloned().expect("the open recovered");
        assert_eq!(manifest.end.lsn, recovery.end);
        assert_eq!(Vec::<(Pid, Damage)>::new(), recovery.damaged);
        let found = copy.verify().findings;
        assert!(found.is_empty(), "{found:?}");
        assert_ne!(0, copy.read(pid).unwrap()[101]);
        copy.close();
    });
}

fn manifest_absent<R: Runtime>(rt: &R) {
    let got = storage::read_manifest(rt, TARGET).map(drop);
    assert_eq!(Err(BackupError::Absent(TARGET.into())), got);
}

/// Refuse a backup whose log range has lost a segment.
#[test]
fn a_hole_in_the_log_fails_the_backup() {
    let mut sim = Sim::new(40, Config::default());
    process::run(&mut sim, |rt| {
        let options = pager_options(FILE, false, 1 << 14);
        let pager = Pager::create(rt.clone(), &options).unwrap();
        let pid = pager.allocate(1, PageKind::HeapSlotted, 7).unwrap();
        let mut io = rt.io();
        let mut removed = None;
        let got = backup_with(&pager, TARGET, &mut |_, _| {
            if removed.is_none() {
                for i in 0..200u32 {
                    pager
                        .update(&[pid], |v| v[0][100] = (i % 200) as u8 + 1)
                        .unwrap();
                    pager.flush_pages(usize::MAX);
                }
                pager.flush_log();
                let dir = options.log_dir();
                let listed = common::complete(&rt, &mut io, Op::List { dir }).result;
                let Ok(Done::Listed(mut segments)) = listed else {
                    panic!("{listed:?}");
                };
                segments.sort();
                assert!(segments.len() > 2, "{segments:?}");
                let path = segments[segments.len() - 2].clone();
                removed = path.rsplit('/').next().map(str::to_owned);
                common::complete(&rt, &mut io, Op::Remove { path })
                    .result
                    .unwrap();
            }
            true
        });
        let hole = BackupError::Io {
            what: format!("log segment {}", removed.unwrap()),
            error: IoError::NotFound,
        };
        assert_eq!(Err(hole), got.map(drop));
        manifest_absent(&rt);
    });
}

/// Returns a file of one used page and the pids of that page and of its group's bitmap.
fn pager_with_bitmap(options: &Options) -> (Files, Pid, Pid) {
    let mut sim = Sim::new(45, Config::default());
    let (used, bitmap) = process::run(&mut sim, |rt| {
        let pager = Pager::create(rt, options).unwrap();
        let used = pager.allocate(1, PageKind::HeapSlotted, 7).unwrap();
        pager.update(&[used], |v| v[0][100] = 9).unwrap();
        let bitmap = Pid::FIRST_DATA;
        assert_eq!(
            PageKind::AllocationBitmap as u16,
            storage::kind(&pager.read(bitmap).unwrap())
        );
        pager.close();
        (used, bitmap)
    });
    (sim.files(), used, bitmap)
}

/// List a corrupt page of a group whose bitmap cannot be read.
#[test]
fn a_corrupt_page_under_an_unreadable_bitmap_is_listed() {
    let options = plain_options(FILE);
    let (mut files, used, bitmap) = pager_with_bitmap(&options);
    let data = DataFile::new(&options.name, options.page_size as usize);
    data.flip(&mut files, bitmap, 200 - HEADER_LEN);
    data.flip(&mut files, used, 200 - HEADER_LEN);
    let mut sim = Sim::with_files(46, Config::default(), files);
    process::run(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt, &options).unwrap();
        let manifest = backup_with(&pager, TARGET, &mut |_, _| true).unwrap();
        assert!(manifest.damaged.contains(&used), "{:?}", manifest.damaged);
        assert!(manifest.damaged.contains(&bitmap), "{:?}", manifest.damaged);
        pager.close();
    });
}

/// Leave out of the list a corrupt page the bitmap calls free.
#[test]
fn a_corrupt_free_page_is_not_listed() {
    let options = plain_options(FILE);
    let (mut files, _, _) = pager_with_bitmap(&options);
    let mut sim = Sim::with_files(47, Config::default(), files.clone());
    let free = process::run(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt, &options).unwrap();
        let free = pager.allocate(1, PageKind::HeapSlotted, 7).unwrap();
        pager.free(free).unwrap();
        pager.close();
        free
    });
    files = sim.files();
    DataFile::new(&options.name, options.page_size as usize).flip(
        &mut files,
        free,
        200 - HEADER_LEN,
    );
    let mut sim = Sim::with_files(48, Config::default(), files);
    process::run(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt, &options).unwrap();
        assert_eq!(Bitmapped::Free, pager.bitmapped(free));
        let manifest = backup_with(&pager, TARGET, &mut |_, _| true).unwrap();
        assert!(!manifest.damaged.contains(&free));
        pager.close();
    });
}

/// Copy the pool's changed version of a page whose stored bytes have gone bad during the backup.
#[test]
fn a_changed_page_with_a_corrupt_store_is_copied_from_the_pool() {
    let options = plain_options(FILE);
    let mut sim = Sim::new(49, Config::default());
    process::run(&mut sim, |rt| {
        let pager = Pager::create(rt.clone(), &options).unwrap();
        let first = pager.allocate(1, PageKind::HeapSlotted, 7).unwrap();
        let page = pager.allocate(1, PageKind::HeapSlotted, 7).unwrap();
        assert!(first < page);
        let mut io = rt.io();
        let mut spoiled = false;
        let manifest = backup_with(&pager, TARGET, &mut |at, _| {
            if !spoiled && at.get() < page.get() {
                spoiled = true;
                pager.update(&[page], |v| v[0][100] = 7).unwrap();
                let file = common::open(&rt, &mut io, FILE, false).unwrap().0;
                common::write(
                    &rt,
                    &mut io,
                    file,
                    DataFile::new(&options.name, options.page_size as usize)
                        .range(page)
                        .start as u64,
                    &vec![0xee; 4096],
                )
                .unwrap();
            }
            true
        })
        .unwrap();
        assert!(spoiled);
        assert!(!manifest.damaged.contains(&page), "{:?}", manifest.damaged);
        pager.close();
        restored_copy(&rt).unwrap();
        let (copy, _) = Pager::open(rt, &plain_options(COPY)).unwrap();
        assert_eq!(7, copy.read(page).unwrap()[100]);
        copy.close();
    });
}

/// List a page the device refuses to read, and show the visit an empty page.
#[test]
fn an_unreadable_page_is_listed() {
    let options = plain_options(FILE);
    let mut sim = Sim::new(50, Config::default());
    process::run(&mut sim, |rt| {
        let pager = Pager::create(rt.clone(), &options).unwrap();
        let page = pager.allocate(1, PageKind::HeapSlotted, 7).unwrap();
        pager.update(&[page], |v| v[0][100] = 7).unwrap();
        pager.flush_log();
        pager.flush_pages(usize::MAX);
        let reads = Match::kind(OpKind::Read).offset(
            DataFile::new(&options.name, options.page_size as usize)
                .range(page)
                .start as u64,
        );
        rt.plan(Plan::new().rule(reads, Action::Fail(IoError::Failed)));
        let mut empty = false;
        let manifest = backup_with(&pager, TARGET, &mut |at, bytes| {
            empty |= at == page && bytes.is_empty();
            true
        })
        .unwrap();
        assert!(empty);
        assert!(manifest.damaged.contains(&page));
    });
}

/// Assert `got` failed on a full device writing the private file a restore to `path` builds, whose
/// name ends in a drawn number of 16 digits.
fn full_beside<T>(path: &str, got: Result<T, BackupError>) {
    let what = match &got {
        Err(BackupError::Io { what, .. }) => what.clone(),
        _ => String::new(),
    };
    let drawn = what.strip_prefix(&format!("{path}.partial-"));
    assert!(
        drawn.is_some_and(|n| n.len() == 16 && n.bytes().all(|b| b.is_ascii_hexdigit())),
        "a private name beside {path}: {what:?}"
    );
    let error = IoError::Full;
    assert_eq!(Err(BackupError::Io { what, error }), got.map(drop));
}

/// Close every file a stopped or failed backup or restore opened.
#[test]
fn early_returns_close_their_files() {
    let options = plain_options(FILE);
    let mut sim = Sim::new(61, Config::default());
    process::run(&mut sim, |rt| {
        let pager = Pager::create(rt.clone(), &options).unwrap();
        for _ in 0..700 {
            pager.allocate(1, PageKind::HeapSlotted, 7).unwrap();
        }
        pager.flush_log();
        pager.flush_pages(usize::MAX);
        let open = rt.files_open();
        let got = backup_with(&pager, TARGET, &mut |at, _| at.get() < 600);
        assert_eq!(Some(BackupError::Stopped), got.err());
        assert_eq!(open, rt.files_open(), "a stop among the pages");
        let got = backup_with(&pager, TARGET, &mut |at, _| at != Pid::from_raw(0));
        assert_eq!(Some(BackupError::Stopped), got.err(), "a stop in the log");
        assert_eq!(open, rt.files_open(), "a stop in the log");
        manifest_absent(&rt);
        backup_with(&pager, TARGET, &mut |_, _| true).unwrap();
        rt.arm(Match::kind(OpKind::Write));
        rt.plan(Plan::new().at(2, Action::Fail(IoError::Full)));
        full_beside(COPY, restored_copy(&rt));
        assert_eq!(open, rt.files_open(), "a failed restore");
    });
}

/// Returns the entries of directory `dir`.
fn listed(rt: &SimRuntime, dir: &str) -> Vec<String> {
    let mut io = rt.io();
    let dir = dir.to_owned();
    match common::complete(rt, &mut io, Op::List { dir }).result {
        Ok(Done::Listed(paths)) => paths,
        other => panic!("{other:?}"),
    }
}

/// Restore a backup taken under a rotted bitmap: the copy opens and lists the damage.
#[test]
fn a_restore_under_a_rotted_bitmap_opens_and_lists_it() {
    let options = plain_options(FILE);
    let (mut files, used, bitmap) = pager_with_bitmap(&options);
    DataFile::new(&options.name, options.page_size as usize).flip(
        &mut files,
        bitmap,
        200 - HEADER_LEN,
    );
    let mut sim = Sim::with_files(79, Config::default(), files);
    process::run(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt.clone(), &options).unwrap();
        backup_with(&pager, TARGET, &mut |_, _| true).unwrap();
        pager.close();
        let manifest = restored_copy(&rt).unwrap();
        assert!(manifest.damaged.contains(&bitmap), "{:?}", manifest.damaged);
        let copy = plain_options(COPY);
        let (pager, _) = Pager::open(rt, &copy).unwrap();
        assert_eq!(
            Some(PageError {
                pid: bitmap,
                damage: Damage::Checksum
            }),
            pager.read(bitmap).err(),
            "the bitmap stays rotted"
        );
        assert_eq!(
            storage::kind(&pager.read(used).unwrap()),
            PageKind::HeapSlotted as u16
        );
        pager.close();
    });
}

/// Restore a page this open refused, but whose stored bytes verify, as copied and unlisted, unless
/// it was refused as stale.
#[test]
fn a_refused_page_with_sound_bytes_restores_as_copied_unless_stale() {
    let options = plain_options(FILE);
    let (files, used, _) = pager_with_bitmap(&options);
    let stale = Damage::Stale {
        expected: Lsn::from_raw(1 << 40),
        found: Lsn::from_raw(1),
    };
    let cases = [
        (Damage::Unreadable, Ok(9), vec![]),
        (Damage::Checksum, Ok(9), vec![]),
        (stale, Err(Damage::Checksum), vec![used]),
    ];
    for (damage, want, listed) in cases {
        let mut sim = Sim::with_files(51, Config::default(), files.clone());
        let got = process::run(&mut sim, |rt| {
            let (pager, _) = Pager::open(rt.clone(), &options).unwrap();
            pager.damage(used, damage);
            let manifest = backup_with(&pager, TARGET, &mut |_, _| true).unwrap();
            assert_eq!(listed, manifest.damaged, "{damage:?}");
            pager.close();
            restored_copy(&rt).unwrap();
            let (copy, _) = Pager::open(rt, &plain_options(COPY)).unwrap();
            let got = copy.read(used).map(|p| p[100]).map_err(|e| e.damage);
            copy.close();
            got
        });
        assert_eq!(want, got, "{damage:?}");
    }
}

/// Where a page last flushed is when the backup copies it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Flushed {
    Evicted,
    /// Evicted, and read during the backup after its copy.
    ReadAfterCopy,
    Resident,
}

/// What a backup of a page whose byte 100 was set to 7 and flushed made of it.
#[derive(Debug, PartialEq)]
struct FlushedCopy {
    listed: Vec<Pid>,
    restored: Result<u8, Damage>,
    source: Result<u8, Damage>,
}

/// Set byte 100 of a page to 7 and flush it, losing the write when `lost`, leave it `at`, back
/// it up and restore the backup. Returns the copy, the page, and the stale damage a lost write is
/// refused with.
fn backup_after_flush(seed: u64, lost: bool, at: Flushed) -> (FlushedCopy, Pid, Damage) {
    let mut sim = Sim::new(seed, Config::default());
    process::run(&mut sim, |rt| {
        let (pager, pages, found, expected) = flushed(&rt, false, lost);
        let (victim, last) = (pages[0], pages[15]);
        let evicting = if at == Flushed::Resident { 0 } else { 3 };
        for _ in 0..evicting {
            for &pid in &pages[1..] {
                drop(pager.read(pid).unwrap());
            }
        }
        let byte = |p: &Pager<SimRuntime>| p.read(victim).map(|g| g[100]).map_err(|e| e.damage);
        let mut during = None;
        let manifest = backup_with(&pager, TARGET, &mut |pid, _| {
            if at == Flushed::ReadAfterCopy && pid == last && during.is_none() {
                during = Some(byte(&pager));
            }
            true
        })
        .unwrap();
        let stale = Damage::Stale { expected, found };
        let source = byte(&pager);
        if at == Flushed::ReadAfterCopy {
            assert_eq!(Some(source), during, "{at:?}");
        }
        pager.close();
        restored_copy(&rt).unwrap();
        let (copy, _) = Pager::open(rt, &plain_options(COPY)).unwrap();
        let restored = byte(&copy);
        copy.close();
        let listed = manifest.damaged;
        let copy = FlushedCopy {
            listed,
            restored,
            source,
        };
        (copy, victim, stale)
    })
}

/// Back up a page whose last flush was lost or landed, with the page evicted, read during the
/// backup after its copy, or resident: a lost write is listed and its copy restores refused, and a
/// landed one restores with its value.
#[test]
fn a_backup_lists_a_lost_write_wherever_the_pool_holds_its_page() {
    let places = [Flushed::Evicted, Flushed::ReadAfterCopy, Flushed::Resident];
    let mut reached = 0;
    for (lost, seed) in [(true, 53), (false, 56)] {
        for at in places {
            let (copy, pid, stale) = backup_after_flush(seed, lost, at);
            let source = match (lost, at) {
                (true, Flushed::Evicted | Flushed::ReadAfterCopy) => Err(stale),
                (true, Flushed::Resident) | (false, _) => Ok(7),
            };
            let want = FlushedCopy {
                listed: if lost { vec![pid] } else { vec![] },
                restored: if lost { Err(Damage::Checksum) } else { Ok(7) },
                source,
            };
            assert_eq!(want, copy, "lost {lost}, {at:?}");
            reached += 1;
        }
    }
    assert_reached("a flush and a place of its page", reached, 6);
}

/// Create a pager of 8 frames, allocate 16 pages and flush them, then set byte 100 of the first to
/// 7 and flush it, losing the write when `lost`. Returns the pager, the pages and the first's LSN
/// before and after the change.
fn flushed(rt: &SimRuntime, atomic: bool, lost: bool) -> (Pager<SimRuntime>, Vec<Pid>, Lsn, Lsn) {
    let options = Options {
        pool_frames: 8,
        ..pager_options(FILE, atomic, 1 << 20)
    };
    let pager = Pager::create(rt.clone(), &options).unwrap();
    let pages: Vec<Pid> = (0..16)
        .map(|_| pager.allocate(1, PageKind::HeapSlotted, 7).unwrap())
        .collect();
    pager.flush_log();
    pager.flush_pages(usize::MAX);
    let found = storage::lsn(&pager.read(pages[0]).unwrap());
    let expected = pager.update(&[pages[0]], |v| v[0][100] = 7).unwrap();
    pager.flush_log();
    let lost_write_p = if lost { 1.0 } else { 0.0 };
    rt.set_faults(Faults {
        lost_write_p,
        ..Faults::none(512)
    });
    pager.flush_pages(usize::MAX);
    rt.set_faults(Faults::none(512));
    (pager, pages, found, expected)
}

/// Copy from the pool a lost write that a writer changes again during the backup, before its copy.
#[test]
fn a_lost_write_changed_again_before_its_copy_restores_both_changes() {
    let mut sim = Sim::new(57, Config::default());
    let got = process::run(&mut sim, |rt| {
        let (pager, pages, _, _) = flushed(&rt, true, true);
        let victim = pages[0];
        pager.checkpoint();
        let bytes = |p: &Pager<SimRuntime>| {
            p.read(victim)
                .map(|g| (g[100], g[101]))
                .map_err(|e| e.damage)
        };
        let manifest = backup_with(&pager, TARGET, &mut |pid, _| {
            if pid == victim {
                pager.update(&[victim], |v| v[0][101] = 8).unwrap();
            }
            true
        })
        .unwrap();
        let source = bytes(&pager);
        pager.close();
        restored_copy(&rt).unwrap();
        let (copy, _) = Pager::open(rt, &pager_options(COPY, true, 1 << 20)).unwrap();
        let restored = bytes(&copy);
        copy.close();
        (manifest.damaged, source, restored)
    });
    assert_eq!((vec![], Ok((7, 8)), Ok((7, 8))), got);
}

/// Heal in the restored file a listed page that a full-page image in the backup's log overwrites.
#[test]
fn a_listed_page_a_replayed_image_overwrites_restores_healed() {
    let options = plain_options(FILE);
    let (mut files, used, _) = pager_with_bitmap(&options);
    DataFile::new(&options.name, options.page_size as usize).flip(
        &mut files,
        used,
        200 - HEADER_LEN,
    );
    let mut sim = Sim::with_files(52, Config::default(), files);
    process::run(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt.clone(), &options).unwrap();
        let from = pager.allocate(1, PageKind::HeapSlotted, 7).unwrap();
        pager.update(&[from], |v| v[0][100] = 5).unwrap();
        assert!(used < from);
        let refused = pager.read(used).map(|_| ()).map_err(|e| e.damage);
        assert_eq!(Err(Damage::Checksum), refused);
        let mut replaced = false;
        let manifest = backup_with(&pager, TARGET, &mut |at, _| {
            if at == from && !replaced {
                replaced = true;
                pager.replace_contents(used, from, None).unwrap();
            }
            true
        })
        .unwrap();
        assert!(replaced);
        assert_eq!(vec![used], manifest.damaged);
        pager.close();
        restored_copy(&rt).unwrap();
        let (copy, _) = Pager::open(rt, &plain_options(COPY)).unwrap();
        assert_eq!(5, copy.read(used).unwrap()[100]);
        copy.close();
    });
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
        full_beside("deep/er/copy.adt", got);
        rt.plan(Plan::new());
        assert_eq!(Vec::<String>::new(), listed(&rt, "deep/er"));
        storage::restore_file(&rt, "up/mid/bk", "deep/er/copy.adt", "deep/er/log").unwrap();
        pager.close();
    });
}

/// Contract: a backup whose publishing fails is witnessed exactly when it stands at its target, so
/// a link goes on it then, and is refused as absent when nothing stands.
#[test]
fn a_backup_whose_publishing_fails_takes_a_link_exactly_when_it_stands() {
    for stands in [false, true] {
        let mut sim = Sim::new(15, Config::default());
        process::run(&mut sim, |rt| {
            let pager = Pager::create(rt.clone(), &plain_options(FILE)).unwrap();
            let renames = || Match::kind(OpKind::Rename).prefixed(TARGET);
            let failed = || Action::Fail(IoError::Failed);
            let planner = rt.clone();
            let after = Action::Run(Box::new(move || {
                planner.plan(Plan::new().first(Match::kind(OpKind::SyncDir), failed()));
            }));
            rt.plan(Plan::new().first(renames(), if stands { after } else { failed() }));
            let got = backup_with(&pager, TARGET, &mut |_, _| true).map(drop);
            let what = if stands { "" } else { TARGET };
            let error = IoError::Failed;
            let what = what.to_owned();
            assert_eq!(Err(BackupError::Io { what, error }), got, "{stands}");
            rt.plan(Plan::new());
            let witnesses = rt
                .files()
                .into_keys()
                .filter(|p| p.contains("-log/backup-"));
            assert_eq!(usize::from(stands), witnesses.count(), "{stands}");
            let mut run = storage::BackupRun {
                target: TARGET,
                envelope: crate::test_world::envelope(),
                visit: &mut |_, _| true,
                name: &|q| format!("{q:?}"),
            };
            let link = pager.backup_incremental(&mut run, &crate::testing::held_by_nothing);
            let absent = BackupError::Absent(TARGET.to_owned());
            let want = if stands { Ok(()) } else { Err(absent) };
            assert_eq!(want, link.map(drop), "{stands}");
            pager.close();
        });
    }
}

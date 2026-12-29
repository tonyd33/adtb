use std::collections::{BTreeMap, BTreeSet};

use adtb_sys::os::{Backend, Faults, OsRuntime};
use adtb_testkit::scratch::Scratch;

use super::alloc::diff;
use super::arming::Unarmed;
use super::block::{
    Accepted, InMemory, LogFinding, LogImage, LogProblem, Mode, Unsettled, batch_at, frame,
    resolutions_from, scan,
};
use super::crc::{crc32c, crc32c_skipping};
use super::error::{Damage, OpenError};
use super::header::{FileHeader, choose};
use super::page;
use super::pager::{Options, PageError, Pager};
use super::record::{Begun, Edit, Malformed, MapRoot, Record};
use super::{Life, Lsn, Pid, Position};

mod archive;
mod backup;
mod bitmap;
mod checkpoint;
mod commit;
mod damage_log;
mod damage_race;
mod evidence;
mod histories;
mod in_session;
mod incarnation;
mod lengths;
mod mapping_race;
mod pager;
mod real_file;
mod second_read;
mod stamp_latch;
mod unforced;
mod ways;

const BLOCK: usize = 128;
const LIFE: Life = Life::from_le_bytes([1; 8]);

/// A pager's options and the scratch directory holding its files.
pub(super) struct Bed {
    scratch: Scratch,
    options: Options,
}

impl Bed {
    pub(super) fn new(name: &str) -> Bed {
        let options = Options {
            pool_frames: 16,
            max_pages: 1024,
            ..Options::new("bed.adt")
        };
        let scratch = Scratch::new("storage", name);
        Bed { scratch, options }
    }

    pub(super) fn options(&self) -> &Options {
        &self.options
    }

    pub(super) fn rt(&self) -> OsRuntime {
        let (pool, faults) = (Backend::Pool { threads: 1 }, Faults::none(4096));
        OsRuntime::with_faults(self.scratch.path(), pool, faults)
    }

    fn file(&self) -> std::path::PathBuf {
        self.scratch.path().join(&self.options.name)
    }
}

/// Returns the header copy of `bed`'s file that an open chooses.
fn newest_header(bed: &Bed, pager: &Pager<OsRuntime>) -> FileHeader {
    let file = std::fs::read(bed.file()).expect("read the file");
    let page = pager.page_size();
    let copies = [
        FileHeader::decode(0, &file[..page]),
        FileHeader::decode(1, &file[page..]),
    ];
    let [first, second] = copies;
    choose(first, second).expect("a copy verifies").1
}

#[test]
fn an_older_checkpoint_keeps_the_group_count_and_a_lower_one_never_lowers_it() {
    let (bed, pager) = created("group-count");
    pager.write_header(Some((Lsn::from_raw(u64::MAX / 2), 7)));
    pager.write_header(Some((Lsn::from_raw(1), 9)));
    pager.write_header(Some((Lsn::from_raw(u64::MAX / 2), 3)));
    let at_header = pager.checkpoint_lsn();
    assert_eq!(Lsn::from_raw(u64::MAX / 2), at_header);
    assert_eq!(9, pager.read_header(|h| h.bitmap_groups));
    pager.write_header(None);
    pager.close();
    assert_eq!(9, newest_header(&bed, &pager).bitmap_groups);
}

const SEGMENT: u64 = 16 * BLOCK as u64;

#[test]
fn a_map_root_whose_root_has_no_record_in_its_batch_refuses_the_open() {
    let (bed, pager) = created("unproven-root");
    pager
        .fold(&BTreeMap::from([(Pid::from_raw(1), Lsn::from_raw(1))]))
        .expect("fold");
    let root = pager.map_root().expect("the fold made a map").root;
    pager.flush_log();
    let at = pager.log().append(&Record::MapRoot { root, height: 1 });
    pager.flush_log();
    drop(pager);
    let damage = Damage::LogUnproven { at };
    assert_eq!(
        Some(OpenError::Page(PageError { pid: root, damage })),
        Pager::open(bed.rt(), &bed.options).err()
    );
}

/// Space: a change of the map root outside a fold, then a checkpoint in the same session or in
/// the open after a crash that replays the change.
#[test]
fn a_checkpoint_names_the_map_root_at_its_last_change_in_session_or_replayed() {
    for crash in [false, true] {
        let (bed, mut pager) = created("root-lsn");
        pager
            .fold(&BTreeMap::from([(Pid::from_raw(1), Lsn::from_raw(1))]))
            .expect("fold");
        pager.checkpoint();
        let root = pager.map_root().expect("the fold made a map").root;
        let changed = pager
            .update(&[root], |p| p[0][page::HEADER_LEN + 16] = 3)
            .expect("change the root");
        if crash {
            pager.flush_log();
            drop(pager);
            pager = Pager::open(bed.rt(), &bed.options).expect("reopen").0;
        }
        pager.checkpoint();
        let at = pager.checkpoint_lsn();
        let (_pin, mut img) = pager.load_log().expect("load the log");
        let start = img.batch_start(at).expect("the checkpoint's batch");
        let block = img.block();
        let batch = batch_at(&mut img, start).expect("the batch");
        let named = batch
            .records(block)
            .find_map(|r| match r.expect("records") {
                (lsn, Record::Checkpoint { map, .. }) if lsn == at => map,
                _ => None,
            });
        assert_eq!(
            Some((root, changed)),
            named.map(|m| (m.root, m.lsn)),
            "crashed: {crash}"
        );
        drop(img);
        pager.close();
    }
}

#[test]
fn the_parent_of_a_path_keeps_the_root() {
    use super::create::parent;
    assert_eq!("/", parent("/a"));
    assert_eq!("/a", parent("/a/b"));
    assert_eq!("a", parent("a/b"));
    assert_eq!("", parent("a"));
}

#[test]
fn crc32c_check_value() {
    assert_eq!(0xE306_9283, crc32c(b"123456789"));
    assert_eq!(0, crc32c(b""));
}

#[test]
fn a_page_checksum_keeps_its_value_on_disk() {
    let page: Vec<u8> = (0..4096u32).map(|i| (i * 7 + i / 5) as u8).collect();
    assert_eq!(0xD23B_3D67, crc32c_skipping(Some(7), &page, 8));
}

fn header(seq: u64) -> FileHeader {
    FileHeader {
        seq,
        file_id: [7; 16],
        page_size: 8192,
        log_block: 512,
        segment_size: 1 << 20,
        lowest_format: 1,
        highest_format: 2,
        upgrade_state: 0,
        atomic_page_writes: true,
        checkpoint: Lsn::from_raw(1234),
        catalog_root: Pid::from_raw(9),
        quarantine: Pid::from_raw(11),
        opened: Begun {
            life: Life::from_le_bytes([5; 8]),
            prev: Life::from_le_bytes([4; 8]),
            ended: Lsn::from_raw(1000),
            epoch: 3,
        },
        encryption: 0,
        bitmap_groups: 3,
        start: Lsn::from_raw(1024),
        forced: Lsn::from_raw(2048),
        lives: Pid::from_raw(15),
        backed_up: Lsn::from_raw(900),
        damage_list: Pid::from_raw(13),
        log_damage: vec![LogFinding {
            lsn: Lsn::from_raw(4096),
            problem: LogProblem::Stale,
        }],
        log_damage_full: true,
    }
}

#[test]
fn header_copy_round_trips_and_binds_its_copy_number() {
    let bytes = header(4).encode(1);
    assert_eq!(Some(header(4)), FileHeader::decode(1, &bytes));
    assert_eq!(None, FileHeader::decode(0, &bytes));
    let mut torn = bytes;
    torn[70] ^= 0x10;
    assert_eq!(None, FileHeader::decode(1, &torn));
}

/// Contract: a build of file format 11 told that a file is newer than it opens.
///
/// It reads layout 3, a `u32` count at byte 2048 that is at most 127, then the highest format.
#[test]
fn a_header_reads_as_a_newer_format_to_a_build_of_format_11() {
    let bytes = header(4).encode(1);
    let at = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
    assert_eq!((3, 0), (at(12), at(2048)));
    assert_eq!([2, 0], bytes[58..60], "the highest format");
}

#[test]
fn a_header_written_names_the_marks_and_list_pages_as_they_are_at_the_write() {
    let (bed, pager) = created("header-owners");
    let first = (pager.quarantine_page(), pager.damage_list_page());
    let (new, marks) = pager.reserve_marks().expect("reserve a marks page");
    pager
        .format_marks(new, marks)
        .expect("format the marks page");
    pager.create_damage_list().expect("format a list page");
    let now = (pager.quarantine_page(), pager.damage_list_page());
    assert_ne!(first.0, now.0);
    assert_ne!(first.1, now.1);
    assert_eq!(now, pager.read_header(|h| (h.quarantine, h.damage_list)));
    pager.write_header(None);
    let newest = newest_header(&bed, &pager);
    assert_eq!(now, (newest.quarantine, newest.damage_list));
    pager.close();
}

#[test]
fn choose_takes_the_valid_copy_with_the_higher_sequence() {
    assert_eq!(
        Some((1, header(5))),
        choose(Some(header(4)), Some(header(5)))
    );
    assert_eq!(
        Some((0, header(6))),
        choose(Some(header(6)), Some(header(5)))
    );
    assert_eq!(Some((1, header(3))), choose(None, Some(header(3))));
    assert_eq!(None, choose(None, None));
}

#[test]
fn records_round_trip() {
    let records = [
        Record::Change {
            pid: Pid::from_raw(3),
            prev: Lsn::from_raw(40),
            edits: vec![
                Edit {
                    offset: 24,
                    bytes: vec![1, 2, 3],
                },
                Edit {
                    offset: 900,
                    bytes: vec![],
                },
            ],
        },
        Record::Commit {
            xid: 8,
            wall_nanos: 99,
            migrated: None,
        },
        Record::Commit {
            xid: 10,
            wall_nanos: 100,
            migrated: Some(3),
        },
        Record::Abort { xid: 9 },
        Record::XidAllocation { next: 1000 },
        Record::Checkpoint {
            redo: Lsn::from_raw(36),
            dirty: vec![
                (Pid::from_raw(2), Lsn::from_raw(36)),
                (Pid::from_raw(7), Lsn::from_raw(80)),
            ],
            map: None,
        },
        Record::Checkpoint {
            redo: Lsn::from_raw(36),
            dirty: vec![],
            map: Some(MapRoot {
                root: Pid::from_raw(9),
                lsn: Lsn::from_raw(70),
                height: 2,
            }),
        },
        Record::MapRoot {
            root: Pid::from_raw(9),
            height: 3,
        },
        Record::SafeSnapshot {
            at: Position {
                epoch: 3,
                lsn: Lsn::from_raw(4096),
                life: LIFE,
            },
            snapshot: vec![1, 2, 3, 4, 5],
        },
        Record::SafeSnapshot {
            at: Position {
                epoch: 1,
                lsn: Lsn::from_raw(36),
                life: LIFE,
            },
            snapshot: Vec::new(),
        },
    ];
    let mut bytes = Vec::new();
    for r in &records {
        r.encode(&mut bytes);
    }
    let mut at = 0;
    for r in &records {
        let (got, n) = Record::decode(&bytes[at..], 4096).unwrap();
        assert_eq!(*r, got);
        at += n;
    }
    assert_eq!(bytes.len(), at);
    assert_eq!(Err(Malformed), Record::decode(&bytes[..3], 4096));
}

/// Returns pages of `size` bytes whose zero runs start and end at every position a case draws,
/// with the run each is meant to elide.
fn zero_run_pages(size: usize) -> Vec<(Vec<u8>, usize)> {
    let mut out = vec![(vec![0; size], size), (vec![7; size], 0)];
    let edges = [0, 1, 7, 8, 24, size / 2, size - 9, size - 1, size];
    for &from in &edges {
        for &to in edges.iter().filter(|&&to| to > from) {
            let mut page = vec![3; size];
            page[from..to].fill(0);
            out.push((page, to - from));
        }
    }
    let mut page = vec![1; size];
    page[10..20].fill(0);
    page[100..150].fill(0);
    page[size - 30..].fill(0);
    out.push((page, 50));
    out
}

#[test]
fn a_page_image_round_trips_logged_without_its_longest_zero_run() {
    let mut cases = 0;
    for size in [4096, 65536] {
        for (page, run) in zero_run_pages(size) {
            let image = Record::Image {
                pid: Pid::from_raw(4),
                prev: Lsn::from_raw(12),
                page: page.clone(),
            };
            let mut bytes = Vec::new();
            image.encode(&mut bytes);
            assert_eq!(
                5 + 24 + size - run,
                bytes.len(),
                "page of {size} eliding {run}"
            );
            let (got, n) = Record::decode(&bytes, size).unwrap();
            assert_eq!(
                (image, bytes.len()),
                (got, n),
                "page of {size} eliding {run}"
            );
            cases += 1;
        }
    }
    assert!(cases >= 70, "{cases} pages drawn");
}

#[test]
fn a_page_record_that_does_not_fit_the_data_pages_is_malformed_and_fails_recovery() {
    let size = 64;
    let mut page = vec![9; size];
    page[10..30].fill(0);
    let mut good = Vec::new();
    Record::Image {
        pid: Pid::from_raw(4),
        prev: Lsn::from_raw(12),
        page,
    }
    .encode(&mut good);
    let kept = good[29..].to_vec();
    let header = |at: u32, run: u32| {
        let mut bytes = good.clone();
        bytes[21..25].copy_from_slice(&at.to_le_bytes());
        bytes[25..29].copy_from_slice(&run.to_le_bytes());
        bytes
    };
    let edges = (0..=size as u32 + 2).chain([u32::MAX]);
    let mut fitted = 0;
    for at in edges.clone() {
        for run in edges.clone() {
            let (a, r) = (at as usize, run as usize);
            let fits = a <= kept.len() && kept.len() + r == size;
            let expected = if fits {
                fitted += 1;
                let page = kept[..a]
                    .iter()
                    .copied()
                    .chain(std::iter::repeat_n(0, r))
                    .chain(kept[a..].iter().copied())
                    .collect();
                Ok((
                    Record::Image {
                        pid: Pid::from_raw(4),
                        prev: Lsn::from_raw(12),
                        page,
                    },
                    good.len(),
                ))
            } else {
                Err(Malformed)
            };
            assert_eq!(
                expected,
                Record::decode(&header(at, run), size),
                "run at {at} of {run}"
            );
        }
    }
    assert_eq!(kept.len() + 1, fitted);

    let recovered = |bytes: &[u8]| {
        let segment = 16 * TAIL_BLOCK as u64;
        let mut seg = frame(Lsn::from_raw(0), 1, LIFE, &[0; 16], bytes, TAIL_BLOCK);
        seg.resize(segment as usize, 0);
        let mut img =
            LogImage::in_memory(TAIL_BLOCK, segment, size, BTreeMap::from([(0, Some(seg))]));
        scan(&mut img, Lsn::from_raw(0), Mode::Recovery, |_, _| {}).fatal
    };
    assert_eq!(None, recovered(&good));
    let malformed = LogFinding {
        lsn: Lsn::from_raw(0),
        problem: LogProblem::Malformed,
    };
    assert_eq!(Some(malformed), recovered(&header(10, 21)));
    for pid in [0, 1] {
        let mut bytes = good.clone();
        bytes[5] = pid;
        assert_eq!(Some(malformed), recovered(&bytes), "page {pid}");
    }
    let edits = [
        (65, 0),
        (60, 8),
        (u32::MAX - 2, 8),
        (11, 1),
        (12, 52),
        (64, 0),
    ];
    for (n, (offset, len)) in edits.into_iter().enumerate() {
        let mut bytes = Vec::new();
        Record::Change {
            pid: Pid::from_raw(4),
            prev: Lsn::from_raw(12),
            edits: vec![Edit {
                offset,
                bytes: vec![5; len],
            }],
        }
        .encode(&mut bytes);
        assert_eq!((n < 4).then_some(malformed), recovered(&bytes), "edit {n}");
    }
}

#[test]
fn diff_edits_turn_old_into_new_at_every_alignment() {
    let old: Vec<u8> = (0..100u32).map(|i| (i * 13) as u8).collect();
    for a in 0..old.len() {
        for b in [a, a + 1, a + 7, a + 8, a + 17, a + 40] {
            let mut new = old.clone();
            new[a] ^= 0xff;
            if b < new.len() {
                new[b] ^= 0x0f;
            }
            let mut rebuilt = old.clone();
            for e in diff(&old, &new) {
                let at = e.offset as usize;
                assert_ne!(old[at], new[at], "edit at {at} starts on an unchanged byte");
                rebuilt[at..at + e.bytes.len()].copy_from_slice(&e.bytes);
            }
            assert_eq!(new, rebuilt, "changes at {a} and {b}");
        }
    }
}

fn records(n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for xid in 0..n as u64 {
        Record::Commit {
            xid,
            wall_nanos: 0,
            migrated: None,
        }
        .encode(&mut out);
    }
    out
}

/// Returns a one-segment log holding batches of `sizes` commit records each, numbered from 1,
/// and the first LSN of each batch followed by the end.
fn image(sizes: &[usize]) -> (Vec<u8>, Vec<Lsn>) {
    let mut seg = vec![0; SEGMENT as usize];
    let mut at = 0;
    let mut starts = Vec::new();
    for (i, &n) in sizes.iter().enumerate() {
        let b = frame(
            Lsn::from_raw(at as u64),
            i as u64 + 1,
            LIFE,
            &[0; 16],
            &records(n),
            BLOCK,
        );
        seg[at..at + b.len()].copy_from_slice(&b);
        starts.push(Lsn::from_raw(at as u64));
        at += b.len();
    }
    starts.push(Lsn::from_raw(at as u64));
    (seg, starts)
}

/// Returns the log of the one segment `seg`.
fn log(seg: Vec<u8>) -> LogImage<InMemory> {
    LogImage::in_memory(BLOCK, SEGMENT, 4096, BTreeMap::from([(0, Some(seg))]))
}

/// What a scan of a log found: the start and record count of each batch it accepted, the index
/// of each batch it accepted after a gap, the end, the finding that stops recovery and every
/// finding.
#[derive(Debug, PartialEq, Eq)]
struct Scanned {
    batches: Vec<(Lsn, usize)>,
    resumed: Vec<usize>,
    end: Lsn,
    fatal: Option<LogFinding>,
    findings: Vec<LogFinding>,
}

/// Returns what a scan of `img` from its start in `mode` finds.
fn scanned(img: &mut LogImage<InMemory>, mode: Mode) -> Scanned {
    let mut batches = Vec::new();
    let mut resumed = Vec::new();
    let s = scan(img, Lsn::from_raw(0), mode, |b, after_gap| {
        if after_gap {
            resumed.push(batches.len());
        }
        batches.push((b.start(), b.records(BLOCK).map(Result::unwrap).count()));
    });
    assert_eq!(s.batches, batches.len());
    assert_eq!(s.resumed, resumed.len());
    Scanned {
        batches,
        resumed,
        end: s.end,
        fatal: s.fatal,
        findings: s.findings,
    }
}

/// Returns a scan of a log that ends cleanly at `end` after `batches`, with `findings`.
fn ended(batches: Vec<(Lsn, usize)>, end: Lsn, findings: Vec<LogFinding>) -> Scanned {
    Scanned {
        batches,
        resumed: Vec::new(),
        end,
        fatal: None,
        findings,
    }
}

fn found(lsn: Lsn, problem: LogProblem) -> LogFinding {
    LogFinding { lsn, problem }
}

/// Space: each kind of block past the last accepted batch, a gap, a skipped sequence number and
/// an unreadable segment, each scanned for recovery, and for verify but the last two. Verify
/// resumes past a gap at the next batch's first block.
#[test]
fn a_scan_accepts_whole_batches_in_sequence_and_stops_or_reports_at_the_rest() {
    use LogProblem::{Damaged, Gap, Stale, Unreadable};
    let mut got = Vec::new();
    let mut want = Vec::new();
    let mut row =
        |name: &str, mut img: LogImage<InMemory>, recovery: Scanned, verify: Option<Scanned>| {
            let verify = verify.map(|v| (Mode::Verify, v));
            for (mode, scan) in [(Mode::Recovery, recovery)].into_iter().chain(verify) {
                got.push((name.to_owned(), mode, scanned(&mut img, mode)));
                want.push((name.to_owned(), mode, scan));
            }
        };

    let (seg, s) = image(&[3, 9, 1]);
    let whole = || ended(vec![(s[0], 3), (s[1], 9), (s[2], 1)], s[3], Vec::new());
    row("zero past the end", log(seg), whole(), Some(whole()));

    let (mut seg, s) = image(&[3, 9]);
    let second = s[1].get() as usize + BLOCK;
    seg[second..second + BLOCK].fill(0);
    let first = || ended(vec![(s[0], 3)], s[1], Vec::new());
    row("a batch missing a block", log(seg), first(), Some(first()));

    let (mut seg, s) = image(&[3, 9]);
    seg[second + 50] ^= 4;
    let damaged = vec![found(Lsn::from_raw(s[1].get() + BLOCK as u64), Damaged)];
    row(
        "a torn block",
        log(seg),
        first(),
        Some(ended(vec![(s[0], 3)], s[1], damaged)),
    );

    let (mut seg, s) = image(&[3]);
    let elsewhere = frame(
        Lsn::from_raw(s[1].get() + BLOCK as u64),
        2,
        LIFE,
        &[0; 16],
        &records(1),
        BLOCK,
    );
    let at = s[1].get() as usize;
    seg[at..at + BLOCK].copy_from_slice(&elsewhere);
    let damaged = vec![found(s[1], Damaged)];
    let lost = found(s[1], Gap);
    let refused = Scanned {
        fatal: Some(lost),
        ..ended(vec![(s[0], 3)], s[1], vec![lost])
    };
    row(
        "a block valid elsewhere",
        log(seg),
        refused,
        Some(ended(vec![(s[0], 3)], s[1], damaged)),
    );

    let (mut seg, s) = image(&[3, 9, 2]);
    seg[s[1].get() as usize + 40] ^= 1;
    let gap = found(s[1], Gap);
    let stopped = Scanned {
        fatal: Some(gap),
        ..ended(vec![(s[0], 3)], s[1], vec![gap])
    };
    let mut findings = vec![found(s[1], Damaged), gap];
    findings.sort();
    let resumed = Scanned {
        resumed: vec![1],
        ..ended(vec![(s[0], 3), (s[2], 2)], s[1], findings)
    };
    row("a batch after a bad one", log(seg), stopped, Some(resumed));

    let (mut seg, s) = image(&[2]);
    let at = s[1].get() as usize;
    let discarded = frame(s[1], 2, LIFE, &[0; 16], &records(9), BLOCK);
    let rewritten = frame(s[1], 2, LIFE, &[0; 16], &records(1), BLOCK);
    let newer = frame(
        Lsn::from_raw(s[1].get() + BLOCK as u64),
        3,
        LIFE,
        &[0; 16],
        &records(1),
        BLOCK,
    );
    seg[at..at + discarded.len()].copy_from_slice(&discarded);
    seg[at..at + rewritten.len()].copy_from_slice(&rewritten);
    seg[at + BLOCK..at + BLOCK + newer.len()].copy_from_slice(&newer);
    let end = Lsn::from_raw(s[1].get() + 2 * BLOCK as u64);
    let stale: Vec<LogFinding> = (2..discarded.len() / BLOCK)
        .map(|i| found(Lsn::from_raw(s[1].get() + (i * BLOCK) as u64), Stale))
        .collect();
    let accepted = vec![
        (s[0], 2),
        (s[1], 1),
        (Lsn::from_raw(s[1].get() + BLOCK as u64), 1),
    ];
    let rewrite = || ended(accepted.clone(), end, stale.clone());
    row(
        "blocks of an older batch",
        log(seg),
        rewrite(),
        Some(rewrite()),
    );

    let (mut seg, s) = image(&[2, 2]);
    let skipped = frame(s[1], 7, LIFE, &[0; 16], &records(2), BLOCK);
    let at = s[1].get() as usize;
    seg[at..at + skipped.len()].copy_from_slice(&skipped);
    let gap = found(s[1], Gap);
    let stopped = Scanned {
        fatal: Some(gap),
        ..ended(vec![(s[0], 2)], s[1], vec![gap])
    };
    row("a sequence number skipped", log(seg), stopped, None);

    let (seg, s) = image(&[2]);
    let segments = BTreeMap::from([(0, Some(seg)), (SEGMENT, None)]);
    let img = LogImage::in_memory(BLOCK, SEGMENT, 4096, segments);
    let unreadable = found(Lsn::from_raw(SEGMENT), Unreadable);
    let stopped = Scanned {
        fatal: Some(unreadable),
        ..ended(vec![(s[0], 2)], s[1], vec![unreadable])
    };
    row("an unreadable segment", img, stopped, None);

    assert_eq!(14, got.len());
    assert_eq!(want, got);
}

#[test]
fn a_first_segment_opening_on_a_batch_begun_before_it_starts_at_the_next_batch() {
    let block = 512;
    let segment = 2 * block as u64;
    let long = frame(
        Lsn::from_raw(0),
        1,
        LIFE,
        &[0; 16],
        &vec![7; block * 2],
        block,
    );
    let blocks = long.len() / block;
    assert_eq!(3, blocks);
    let mut held = vec![0; segment as usize];
    held[..block].copy_from_slice(&long[2 * block..]);
    let mut img = LogImage::in_memory(
        block,
        segment,
        4096,
        BTreeMap::from([(segment, Some(held))]),
    );
    assert_eq!(
        Some(Lsn::from_raw(segment + block as u64)),
        img.first_batch()
    );
    let whole = frame(Lsn::from_raw(segment), 1, LIFE, &[0; 16], &[7; 8], block);
    let mut held = vec![0; segment as usize];
    held[..block].copy_from_slice(&whole);
    let mut img = LogImage::in_memory(
        block,
        segment,
        4096,
        BTreeMap::from([(segment, Some(held))]),
    );
    assert_eq!(Some(Lsn::from_raw(segment)), img.first_batch());
}

/// The segments of a log by their first LSN, `None` for one the device cannot read.
type Segments = BTreeMap<u64, Option<Vec<u8>>>;

/// Returns three segments of one-block batches, the batch at block `n` holding the commit of
/// transaction `n`.
fn committed_segments() -> Segments {
    let per = SEGMENT / BLOCK as u64;
    let segment = |s: u64| {
        let mut seg = vec![0; SEGMENT as usize];
        for (i, b) in seg.chunks_mut(BLOCK).enumerate() {
            let n = s * per + i as u64;
            let mut data = Vec::new();
            Record::Commit {
                xid: n,
                wall_nanos: 0,
                migrated: None,
            }
            .encode(&mut data);
            b.copy_from_slice(&frame(
                Lsn::from_raw(n * BLOCK as u64),
                n + 1,
                LIFE,
                &[0; 16],
                &data,
                BLOCK,
            ));
        }
        (s * SEGMENT, Some(seg))
    };
    (0..3).map(segment).collect()
}

fn block_at(n: u64) -> Lsn {
    Lsn::from_raw(n * BLOCK as u64)
}

/// Space: a whole log, logs lacking their first segment, a middle segment unreadable or missing,
/// the last missing, an undecodable batch and a batch straddling the first segment, each read
/// from a start before or inside the damage, up to the end of the log or before the damage.
#[test]
fn commits_from_a_log_are_those_from_the_batch_holding_the_start_or_fail_at_its_damage() {
    let whole = committed_segments;
    let without = |base: u64| {
        let mut held = committed_segments();
        held.remove(&base);
        held
    };
    let mut unreadable = committed_segments();
    unreadable.insert(SEGMENT, None);
    let mut undecoded = committed_segments();
    let at = (block_at(20).get() - SEGMENT) as usize;
    let bad = frame(block_at(20), 21, LIFE, &[0; 16], &[0xff; 8], BLOCK);
    undecoded.get_mut(&SEGMENT).unwrap().as_mut().unwrap()[at..at + BLOCK].copy_from_slice(&bad);
    let mut straddled = without(0);
    let straddling = frame(block_at(15), 16, LIFE, &[0; 16], &records(6), BLOCK);
    assert_eq!(2 * BLOCK, straddling.len());
    straddled.get_mut(&SEGMENT).unwrap().as_mut().unwrap()[..BLOCK]
        .copy_from_slice(&straddling[BLOCK..]);
    let rows = [
        (
            "whole",
            whole(),
            Lsn::from_raw(block_at(20).get() + 5),
            48,
            Ok((20..48).collect()),
        ),
        (
            "first missing",
            without(0),
            block_at(3),
            48,
            Ok((16..48).collect()),
        ),
        (
            "middle unreadable",
            unreadable,
            block_at(2),
            48,
            Err(Unsettled::Unread(Unarmed::LogBlock(block_at(16)))),
        ),
        (
            "middle missing",
            without(SEGMENT),
            block_at(2),
            48,
            Err(Unsettled::At(block_at(16))),
        ),
        (
            "middle missing, from it",
            without(SEGMENT),
            block_at(18),
            48,
            Err(Unsettled::At(block_at(18))),
        ),
        (
            "last missing",
            without(2 * SEGMENT),
            block_at(2),
            48,
            Err(Unsettled::At(block_at(32))),
        ),
        (
            "last missing, to it",
            without(2 * SEGMENT),
            block_at(2),
            32,
            Ok((2..32).collect()),
        ),
        (
            "undecodable",
            undecoded,
            block_at(2),
            48,
            Err(Unsettled::At(block_at(20))),
        ),
        (
            "straddling",
            straddled,
            Lsn::from_raw(block_at(16).get() + 50),
            48,
            Ok((17..48).collect()),
        ),
    ];
    for (name, segments, since, to, want) in rows {
        let mut img = LogImage::in_memory(BLOCK, SEGMENT, 4096, segments);
        let got: Result<Vec<u64>, Unsettled> =
            resolutions_from(&mut img, since, block_at(to), &BTreeSet::new())
                .map(|r| r.commits.into_iter().collect());
        assert_eq!(want, got, "{name}");
    }
}

#[test]
fn a_chain_break_after_a_replayed_change_refuses_the_page() {
    let (bed, pager, p, updated) = changed_page("chain-break");
    pager.flush_log();
    pager.log().append(&change(p, Lsn::from_raw(1)));
    pager.flush_log();
    drop(pager);
    let (pager, opening) = Pager::open(bed.rt(), &bed.options).expect("open");
    let recovery = opening.recovery().cloned().expect("the open recovered");
    let damage = Damage::Stale {
        expected: updated,
        found: Lsn::from_raw(1),
    };
    assert_eq!(vec![(p, damage)], recovery.damaged);
    pager.close();
}

#[test]
fn verify_reports_a_chain_break_of_a_page_freed_since() {
    let (_bed, pager, p, updated) = changed_page("freed-break");
    pager.log().append(&change(p, Lsn::from_raw(1)));
    pager.free(p).expect("free");
    pager.flush_log();
    let broken = super::Finding::Page {
        pid: p,
        damage: Damage::Stale {
            expected: updated,
            found: Lsn::from_raw(1),
        },
    };
    let of_p = |f: &super::Finding| matches!(f, super::Finding::Page { pid, .. } if *pid == p);
    let found: Vec<super::Finding> = pager.verify().findings.into_iter().filter(of_p).collect();
    assert_eq!(vec![broken], found);
    pager.close();
}

/// Returns a new pager in the scratch directory `name`, a page it allocated and changed, and the
/// LSN of that change.
fn changed_page(name: &str) -> (Bed, Pager<OsRuntime>, Pid, Lsn) {
    let (bed, pager) = created(name);
    let p = pager
        .allocate(1, super::PageKind::HeapSlotted, 7)
        .expect("allocate");
    let updated = pager
        .update(&[p], |x| x[0][page::HEADER_LEN] = 1)
        .expect("update");
    (bed, pager, p, updated)
}

fn change(pid: Pid, prev: Lsn) -> Record {
    Record::Change {
        pid,
        prev,
        edits: vec![],
    }
}

pub(super) fn created(name: &str) -> (Bed, Pager<OsRuntime>) {
    let bed = Bed::new(name);
    let pager = Pager::create(bed.rt(), &bed.options).expect("create pager");
    (bed, pager)
}

#[test]
#[should_panic(expected = "the meta lock is taken under the log lock only by an append")]
fn taking_the_meta_lock_under_the_log_outside_an_append_panics() {
    let (_bed, pager) = created("log-then-meta");
    let _log = pager.log();
    drop(pager.dirty_table());
}

/// The kinds of block a scan reports past a blank run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Planted {
    /// A block of the batch with sequence 1, a byte flipped.
    Torn,
    /// A whole block of the batch with sequence 1.
    Stale,
    /// A whole block of the next batch, written for another file.
    Foreign,
    /// A whole block of the next batch, written for the block after it.
    Misplaced,
}

/// Returns a segment of `len` bytes holding batches of one commit record, sequence 1 to
/// `batches`, one block each from the start, then zeros, and `planted` as the block at `at`.
fn tailed(len: usize, batches: u64, planted: Planted, at: u64) -> Vec<u8> {
    let block = TAIL_BLOCK as u64;
    let mut seg = vec![0; len];
    for i in 0..batches {
        let b = frame(
            Lsn::from_raw(i * block),
            i + 1,
            LIFE,
            &[0; 16],
            &records(1),
            TAIL_BLOCK,
        );
        seg[(i * block) as usize..][..TAIL_BLOCK].copy_from_slice(&b);
    }
    let lsn = Lsn::from_raw(at * block);
    let mut b = match planted {
        Planted::Torn | Planted::Stale => frame(lsn, 1, LIFE, &[0; 16], &records(1), TAIL_BLOCK),
        Planted::Foreign => frame(lsn, batches + 1, LIFE, &[7; 16], &records(1), TAIL_BLOCK),
        Planted::Misplaced => frame(
            Lsn::from_raw(lsn.get() + block),
            batches + 1,
            LIFE,
            &[0; 16],
            &records(1),
            TAIL_BLOCK,
        ),
    };
    if let Planted::Torn = planted {
        b[TAIL_BLOCK - 1] ^= 1;
    }
    seg[(at * block) as usize..][..TAIL_BLOCK].copy_from_slice(&b);
    seg
}

/// Returns what a scan in `mode` of a log of `batches` one-block batches followed by blank blocks
/// up to `planted` at block `at` finds, from the log format: a torn block is damage only to
/// verify, a stale or foreign block is reported to both, a foreign one stops recovery, and a
/// misplaced one stops recovery at a gap at the end of the log and is damage to verify. A scan
/// before an LSN past the log's end finds what verify does, and one before its end nothing.
fn tail_expected(mode: Mode, batches: u64, planted: Planted, at: u64) -> Scanned {
    let block = TAIL_BLOCK as u64;
    let lsn = Lsn::from_raw(at * block);
    let finding = match (planted, mode) {
        (_, Mode::Before(end)) if end.get() <= batches * block => None,
        (Planted::Torn, Mode::Recovery) => None,
        (Planted::Torn | Planted::Misplaced, Mode::Verify | Mode::Before(_)) => {
            Some(found(lsn, LogProblem::Damaged))
        }
        (Planted::Stale, _) => Some(found(lsn, LogProblem::Stale)),
        (Planted::Foreign, _) => Some(found(lsn, LogProblem::Foreign)),
        (Planted::Misplaced, Mode::Recovery) => {
            Some(found(Lsn::from_raw(batches * block), LogProblem::Gap))
        }
    };
    let fatal = finding.filter(|f| {
        mode == Mode::Recovery && matches!(f.problem, LogProblem::Foreign | LogProblem::Gap)
    });
    Scanned {
        batches: (0..batches)
            .map(|i| (Lsn::from_raw(i * block), 1))
            .collect(),
        resumed: Vec::new(),
        end: Lsn::from_raw(batches * block),
        fatal,
        findings: finding.into_iter().collect(),
    }
}

/// Returns what a scan of `img` from its start in `mode` finds.
fn tail_scanned<S: super::block::LogSource>(img: &mut LogImage<S>, mode: Mode) -> Scanned {
    let mut batches = Vec::new();
    let s = scan(img, Lsn::from_raw(0), mode, |b, _| {
        batches.push((b.start(), b.records(TAIL_BLOCK).map(Result::unwrap).count()));
    });
    Scanned {
        batches,
        resumed: Vec::new(),
        end: s.end,
        fatal: s.fatal,
        findings: s.findings,
    }
}

const TAIL_BLOCK: usize = 512;

const PLANTED: [Planted; 4] = [
    Planted::Torn,
    Planted::Stale,
    Planted::Foreign,
    Planted::Misplaced,
];

/// Space: each kind of block a scan reports, after a blank run of every length from one block to
/// past a chunk's end, at a chunk's first, middle and last block and at the segment's last, read
/// from memory and from segment files, scanned for recovery and verify, and from memory before
/// the log's end and before the LSN past it; and the tail clear of
/// each file whose log recovery accepts, which leaves the log's batches and zeros every byte
/// after them.
#[test]
fn a_block_after_a_blank_run_of_any_length_is_found_and_cleared() {
    use super::driver::Driver;
    use super::log::{CHUNK, FileSource, SegmentFile, Segments};
    use crate::runtime::AlignedBuf;

    let block = TAIL_BLOCK as u64;
    let chunk = (CHUNK / TAIL_BLOCK) as u64;
    let segment = 3 * CHUNK as u64;
    let last = segment / block - 1;
    let ats = [chunk, chunk + chunk / 2, 2 * chunk - 1, last];
    let mut cases = Vec::new();
    for at in ats {
        for run in 1..=(chunk + 2).min(at - 1) {
            for planted in PLANTED {
                cases.push((planted, at, at - run));
            }
        }
    }
    let crossing = cases
        .iter()
        .filter(|&&(_, at, batches)| batches / chunk != at / chunk)
        .count();
    assert!(crossing > 0, "a run crosses a chunk's end");

    let mut got = Vec::new();
    let mut want = Vec::new();
    for &(planted, at, batches) in &cases {
        let seg = tailed(segment as usize, batches, planted, at);
        let mut img =
            LogImage::in_memory(TAIL_BLOCK, segment, 4096, BTreeMap::from([(0, Some(seg))]));
        let end = Lsn::from_raw(batches * block);
        let bounded = [Mode::Before(end), Mode::Before(end.plus(1))];
        for mode in [Mode::Recovery, Mode::Verify].into_iter().chain(bounded) {
            got.push((planted, at, batches, mode, tail_scanned(&mut img, mode)));
            want.push((
                planted,
                at,
                batches,
                mode,
                tail_expected(mode, batches, planted, at),
            ));
        }
    }

    let mut sim = adtb_sim::Sim::new(1, adtb_sim::Config::default());
    let (mut cleared, mut refused) = (0, 0);
    let mut left = Vec::new();
    crate::test_world::finished(&mut sim, |rt| {
        let mut drv = Driver::alone(rt.clone());
        drv.create_dir("log");
        let (file, _) = drv
            .open("log/0000000000000000", true)
            .unwrap_or_else(|f| drv.fatal("open the segment", f.cause()));
        for &(planted, at, batches) in &cases {
            let seg = tailed(segment as usize, batches, planted, at);
            drv.write_all(vec![(file, 0, AlignedBuf::from_slice(&seg))]);
            let image = || {
                let files = BTreeMap::from([(
                    0,
                    SegmentFile {
                        id: file,
                        len: segment,
                    },
                )]);
                FileSource::image(
                    Driver::alone(rt.clone()),
                    TAIL_BLOCK,
                    segment,
                    [0; 16],
                    4096,
                    files,
                )
            };
            for mode in [Mode::Recovery, Mode::Verify] {
                got.push((planted, at, batches, mode, tail_scanned(&mut image(), mode)));
                want.push((
                    planted,
                    at,
                    batches,
                    mode,
                    tail_expected(mode, batches, planted, at),
                ));
            }
            let mut segments = Segments::new("log".into(), TAIL_BLOCK, segment, [0; 16], 4096);
            let stop = tail_expected(Mode::Recovery, batches, planted, at).fatal;
            let log = match Accepted::scan(segments.load(&mut drv), Lsn::MIN) {
                Ok(log) => log,
                Err(f) => {
                    refused += 1;
                    assert_eq!(stop, Some(f), "{planted:?} at {at} after {batches}");
                    segments.close(&mut drv);
                    continue;
                }
            };
            assert_eq!(None, stop, "{planted:?} at {at} after {batches}");
            assert_eq!(Lsn::from_raw(batches * block), log.found().end);
            segments.clear_tail(&mut drv, &log);
            segments.close(&mut drv);
            let (after, _) = drv
                .read(file, 0, segment as usize)
                .unwrap_or_else(|f| drv.fatal("read the segment", f.cause()));
            let mut kept = seg;
            kept[(batches * block) as usize..].fill(0);
            cleared += 1;
            if *after != *kept {
                left.push((planted, at, batches));
            }
        }
        drv.close(file);
    });

    assert_eq!(
        cases.len(),
        PLANTED.len() * (chunk - 1 + 3 * (chunk + 2)) as usize
    );
    assert_eq!(6 * cases.len(), got.len());
    assert_eq!(want, got);
    assert_eq!([cases.len() / 2; 2], [cleared, refused]);
    assert_eq!(
        Vec::<(Planted, u64, u64)>::new(),
        left,
        "clears that left a byte"
    );
}

#[test]
fn verify_judges_the_batches_after_one_that_does_not_decode_and_no_chain_across_it() {
    let (_bed, pager, p, updated) = changed_page("malformed-batch");
    pager.flush_log();
    let batch = pager.durable();
    let mut bytes = Vec::new();
    change(p, updated).encode(&mut bytes);
    bytes.extend_from_slice(&[0xff, 0, 0, 0, 0]);
    let undecoded = pager.log().append_bytes(&bytes);
    pager.flush_log();
    let after = pager.log().append(&change(p, undecoded));
    pager.flush_log();
    pager.log().append(&change(p, Lsn::from_raw(1)));
    pager.flush_log();
    let broken = super::Finding::Page {
        pid: p,
        damage: Damage::Stale {
            expected: after,
            found: Lsn::from_raw(1),
        },
    };
    let malformed = super::Finding::Log(LogFinding {
        lsn: batch,
        problem: LogProblem::Malformed,
    });
    assert_eq!(vec![broken, malformed], pager.verify().findings);
    pager.close();
}

//! Files shorter or longer than they were written, or gone, and reads that move fewer bytes than
//! asked: what an acknowledged write left is served, or its loss is reported.

use std::collections::BTreeMap;
use std::ops::Range;

use adtb_sim::{Config, Outcome, Sim, SimRuntime};
use adtb_sys::runtime::Faults;
use adtb_testkit::Rng;
use adtb_testkit::seeds::{assert_reached, share, sweep};

use crate::storage::backup::restore_to;
use crate::storage::{
    Archiver, BackupError, Finding, HEADER_LEN, LogFinding, LogProblem, Lsn, OpenError, Options,
    PageKind, Pager, Pid, Point,
};
use crate::test_world::{backup_with, rooted};

type Files = BTreeMap<String, Vec<u8>>;

const NAME: &str = "app.adt";
const COPY: &str = "copy.adt";
const BACKUP: &str = "backup";
const DEST: &str = "archive";
const BLOCK: usize = 512;
const PAGES: usize = 8;

fn options(name: &str) -> Options {
    Options {
        page_size: 4096,
        segment_size: 8192,
        pool_frames: 64,
        max_pages: 4096,
        ..Options::new(name)
    }
}

/// A database whose process ended with its log open, a backup of it and an archive of its log.
struct Made {
    files: Files,
    pages: Vec<Pid>,
    /// The last write of each page, each acknowledged.
    wrote: Vec<u64>,
}

fn made(seed: u64) -> Made {
    let mut rng = Rng::new(seed);
    let mut sim = rooted(seed, DEST);
    let (mut pages, mut wrote) = (Vec::new(), vec![0; PAGES]);
    let outcome = sim.run(|rt| {
        let pager = Pager::create(rt, &options(NAME)).expect("create");
        let page = |_| {
            pager
                .allocate(1, PageKind::HeapSlotted, 7)
                .expect("allocate")
        };
        pages = (0..PAGES).map(page).collect();
        let archiver = Archiver::new(pager.clone(), DEST);
        let commits = 20 + rng.below(20);
        for k in 1..=commits {
            let i = rng.below(PAGES as u64) as usize;
            let end = [HEADER_LEN + 8, 2048][rng.below(2) as usize];
            let write = |v: &mut [&mut [u8]]| {
                for word in v[0][HEADER_LEN..end].as_chunks_mut::<8>().0 {
                    word.copy_from_slice(&k.to_le_bytes());
                }
            };
            pager.commit(k, &[pages[i]], write).expect("a sound page");
            pager.flush_log();
            wrote[i] = k;
            if rng.below(16) == 0 {
                pager.flush_pages(usize::MAX);
                pager.checkpoint();
            }
            if k == commits / 2 {
                backup_with(&pager, BACKUP, &mut |_, _| true).expect("back up");
            }
        }
        archiver.archive();
    });
    assert_eq!(Outcome::Finished, outcome, "seed {seed}");
    Made {
        files: sim.files(),
        pages,
        wrote,
    }
}

/// What an open of a file shows: the last write of each page it serves, and what it reports.
#[derive(Debug, PartialEq)]
struct Shown {
    wrote: Vec<Option<u64>>,
    findings: Vec<Finding>,
    reports: bool,
}

fn show(rt: SimRuntime, name: &str, pages: &[Pid]) -> Result<Shown, OpenError> {
    let (pager, opening) = Pager::open(rt, &options(name))?;
    let number = |&pid: &Pid| {
        let page = pager.read(pid).ok()?;
        let at = page[HEADER_LEN..HEADER_LEN + 8].try_into();
        Some(u64::from_le_bytes(at.expect("eight bytes")))
    };
    let wrote: Vec<Option<u64>> = pages.iter().map(number).collect();
    let verified = pager.verify_live();
    let log = &opening.recovery().expect("an open recovers").log;
    let reports = !verified.findings.is_empty()
        || !verified.unread().is_empty()
        || !log.is_empty()
        || pager.unarmed().is_some()
        || wrote.contains(&None);
    Ok(Shown {
        wrote,
        findings: verified.findings,
        reports,
    })
}

/// Restore the backup through the archive's end and show the copy.
fn restored(rt: &SimRuntime, pages: &[Pid]) -> Result<Shown, BackupError> {
    let log_dir = options(COPY).log_dir();
    restore_to(rt, BACKUP, COPY, &log_dir, Some(DEST), Point::Latest)?;
    Ok(show(rt.clone(), COPY, pages).expect("a restored file opens"))
}

/// Run `body` over `files` under `faults`, and return its answer and the short reads it met.
fn over<T>(files: &Files, faults: Faults, body: impl FnOnce(SimRuntime) -> T) -> (T, usize) {
    let config = Config {
        faults,
        ..Config::default()
    };
    let mut sim = Sim::with_files(1, config, files.clone()).with_trace();
    let mut out = None;
    let outcome = sim.run(|rt| out = Some(body(rt)));
    assert_eq!(Outcome::Finished, outcome);
    let short = sim.trace().matches("fault short read").count();
    (out.expect("a finished run returns"), short)
}

const QUIET: Faults = Faults::none(512);

/// Returns `files` with the file at `path` cut or grown to `len` bytes, or gone.
fn resized(files: &Files, path: &str, len: Option<usize>, rng: &mut Rng) -> Files {
    let mut files = files.clone();
    match len {
        Some(len) => {
            let filler = [0, 0xa5][rng.below(2) as usize];
            files.get_mut(path).expect("the file").resize(len, filler);
        }
        None => {
            files.remove(path);
        }
    }
    files
}

/// Returns the lengths to give a file of `len` bytes: none, a block, each drawn cut at a block or
/// inside one, and drawn growths.
fn lengths(len: usize, rng: &mut Rng) -> Vec<Option<usize>> {
    let mut out = vec![None, Some(0), Some(100)];
    for _ in 0..6 {
        let at = rng.below(len as u64) as usize;
        out.push(Some(at / BLOCK * BLOCK));
        out.push(Some(at));
    }
    for _ in 0..2 {
        out.push(Some(len + BLOCK * (1 + rng.below(20) as usize)));
        out.push(Some(len + 1 + rng.below(9000) as usize));
    }
    out
}

/// What the log says of a segment left `len` bytes, when it can say it: a finding at the end of the
/// bytes left. Nothing tells a segment gone whole at the end of the log, whose first block starts a
/// batch, from one never written.
fn expected(files: &Files, path: &str, len: Option<usize>) -> Option<LogFinding> {
    let was = &files[path];
    let base = u64::from_str_radix(path.rsplit_once('/')?.1, 16).expect("a segment's name");
    let left = len.unwrap_or(0);
    let holds = was[..left.min(was.len())].iter().any(|&b| b != 0);
    let index = u32::from_le_bytes(was[20..24].try_into().expect("four bytes"));
    (left != was.len() && (holds || left > was.len() || index > 0)).then_some(LogFinding {
        lsn: Lsn::from_raw(base + left as u64),
        problem: LogProblem::Length,
    })
}

/// Returns the refusal of a restore from a copy whose file at `path` is left `len` bytes, or gone:
/// a part by its name in the backup, an archived segment by its path, one gone by its place.
fn refusal(path: &str, len: Option<usize>) -> BackupError {
    let part = match (path.strip_prefix("backup/"), len) {
        (Some("manifest"), None) => return BackupError::Absent(BACKUP.to_owned()),
        (Some(part), _) => part,
        (None, Some(_)) => path,
        (None, None) => path.rsplit_once('-').expect("a segment and its hash").0,
    };
    BackupError::Damaged {
        part: part.to_owned(),
    }
}

/// Space: seeds x each file of a database, its log, a backup and an archive x drawn lengths shorter
/// and longer than it was written, and its absence. A witness of the log directory says what it does
/// by its name alone, so an open shows the same without it.
#[test]
fn a_file_of_another_length_loses_no_acknowledged_write_without_a_report() {
    const SEEDS: Range<u64> = 0..2;
    let (mut refused, mut found, mut unseen, mut copies, mut data) = (0, 0, 0, 0, 0);
    let mut witnesses = 0;
    let mut failed = Vec::new();
    for seed in sweep(SEEDS) {
        let Made {
            files,
            pages,
            wrote,
        } = made(seed);
        let mut rng = Rng::new(seed);
        let log_dir = options(NAME).log_dir();
        let whole: Vec<Option<u64>> = wrote.iter().copied().map(Some).collect();
        let is_segment = |p: &str| {
            p.strip_prefix(&log_dir)
                .is_some_and(|name| name.len() == 17)
        };
        let last = files.keys().rfind(|p| is_segment(p)).cloned();
        let (sound, _) = over(&files, QUIET, |rt| restored(&rt, &pages));
        let sound = sound.expect("a sound backup restores");
        for (path, bytes) in &files {
            for len in lengths(bytes.len().max(1), &mut rng) {
                let what = format!("seed {seed}: {path} of {} bytes left {len:?}", bytes.len());
                let changed = resized(&files, path, len, &mut rng);
                if path.starts_with(BACKUP) || path.starts_with(DEST) {
                    match over(&changed, QUIET, |rt| restored(&rt, &pages)).0 {
                        Ok(shown) if shown == sound => {}
                        Ok(shown) => {
                            // An archive that ends sooner restores to its end.
                            let gone = len.is_none() && path.starts_with(DEST);
                            assert!(gone, "{what}: restores {shown:?}, not {sound:?}");
                        }
                        Err(e) => {
                            assert_eq!(refusal(path, len), e, "{what}");
                            copies += 1;
                        }
                    }
                    continue;
                }
                let (shown, _) = over(&changed, QUIET, |rt| show(rt, NAME, &pages));
                if !path.starts_with(&log_dir) {
                    if let Ok(shown) = shown {
                        assert!(shown.wrote == whole || shown.reports, "{what}: {shown:?}");
                    }
                    data += 1;
                    continue;
                }
                if !is_segment(path) {
                    let same = matches!(&shown, Ok(s) if !s.reports && s.wrote == whole);
                    assert!(same, "{what}: a witness: {shown:?}");
                    witnesses += 1;
                    continue;
                }
                let Some(finding) = expected(&files, path, len) else {
                    unseen += usize::from(bytes.iter().any(|&b| b != 0));
                    let silent = Some(path) == last.as_ref();
                    let reports = !matches!(&shown, Ok(s) if !s.reports && s.wrote != whole);
                    assert!(silent || reports, "{what}: {shown:?}");
                    continue;
                };
                match &shown {
                    Err(e) if *e == OpenError::Log(finding) => refused += 1,
                    Ok(s) if s.findings.contains(&Finding::Log(finding)) && s.wrote == whole => {
                        found += 1;
                    }
                    _ => failed.push(format!("{what}: {shown:?}, not {finding:?}")),
                }
            }
        }
    }
    assert_eq!(Vec::<String>::new(), failed);
    for (what, count, floor) in [
        ("opens refused for a segment's length", refused, 50),
        ("lengths found by verify", found, 65),
        ("segments lost whole at a batch's start", unseen, 3),
        ("copies refused", copies, 100),
        ("lengths of the data file", data, 19),
        ("lengths of a witness", witnesses, 19),
    ] {
        assert_reached(what, count, share(SEEDS, floor));
    }
}

/// Space: seeds x an open that verifies, and a restore through the archive, with half of the reads
/// of more than a sector moving some of its first sectors alone. Each shows what whole reads show.
#[test]
fn a_read_that_moves_fewer_bytes_than_asked_changes_nothing_an_open_or_a_restore_shows() {
    const SEEDS: Range<u64> = 0..24;
    let short = Faults {
        short_p: 0.5,
        ..QUIET
    };
    let mut cut = 0;
    for seed in sweep(SEEDS) {
        let Made { files, pages, .. } = made(seed);
        let whole = over(&files, QUIET, |rt| show(rt, NAME, &pages)).0;
        let (shown, n) = over(&files, short, |rt| show(rt, NAME, &pages));
        assert_eq!(whole, shown, "seed {seed}: an open");
        assert!(!shown.expect("a sound file opens").reports, "seed {seed}");
        let whole = over(&files, QUIET, |rt| restored(&rt, &pages)).0;
        let (shown, m) = over(&files, short, |rt| restored(&rt, &pages));
        assert_eq!(whole, shown, "seed {seed}: a restore");
        cut += n + m;
    }
    assert_reached("short reads", cut, share(SEEDS, 1000));
}

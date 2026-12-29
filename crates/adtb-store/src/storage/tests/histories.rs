//! Backups, increments and archives of files put back from copies, opened with the archive and
//! without. The model: a history is the commits a file holds with their LSNs, and a restore holds
//! the commits below its end of one history the backup is of.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::Rng;
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, share, sweep_until};
use adtb_testkit::search::Files;

use crate::storage::{
    self, Archiver, BackupError, BackupRun, HEADER_LEN, Lsn, Options, PageKind, Pager, Pid, Point,
    Position,
};
use crate::test_world::{backup_with, envelope, rooted, segments};
use crate::testing::held_by_nothing;

const DEST: &str = "store";
const SEGMENT: u64 = 1 << 14;
const PAGES: usize = 8;
const ROUNDS: usize = 9;
const SEEDS: Range<u64> = 0..24;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Commit {
    value: u64,
    lsn: u64,
    pages: Vec<usize>,
}

type History = Vec<Commit>;

/// A database file as the model holds it.
#[derive(Clone)]
struct Source {
    name: String,
    epoch: u64,
    history: History,
    /// The link of each chain, by target, last taken of this file or its copy.
    taken: BTreeMap<String, usize>,
}

/// The last link of a chain of backups.
#[derive(Clone)]
struct Backup {
    target: String,
    link: usize,
    end: Position,
    history: History,
}

struct Case {
    rng: Rng,
    value: u64,
    pages: Vec<Pid>,
    source: Source,
    copies: Vec<(Source, Files)>,
    /// Every history a file left, with its epoch.
    left: Vec<(u64, History)>,
    backups: Vec<Backup>,
    restores: usize,
    tally: BTreeMap<&'static str, usize>,
}

fn options(name: &str) -> Options {
    Options {
        page_size: 4096,
        segment_size: SEGMENT,
        pool_frames: 14,
        max_pages: 4096,
        checkpoint_every: 32 * 1024,
        ..Options::new(name)
    }
}

/// Returns what each page holds once the commits of `history` below `end` ran.
fn state(history: &History, end: u64) -> Vec<u64> {
    let mut pages = vec![0; PAGES];
    for c in history.iter().filter(|c| c.lsn < end) {
        c.pages.iter().for_each(|&i| pages[i] = c.value);
    }
    pages
}

impl Case {
    fn reached(&mut self, what: &'static str) {
        *self.tally.entry(what).or_default() += 1;
    }

    fn commit(&mut self, pager: &Pager<SimRuntime>) {
        let some = 1 + self.rng.below(3);
        let pages: BTreeSet<usize> = (0..some)
            .map(|_| self.rng.below(PAGES as u64) as usize)
            .collect();
        let pages = Vec::from_iter(pages);
        let pids: Vec<Pid> = pages.iter().map(|&i| self.pages[i]).collect();
        self.value += 1;
        let (value, wide) = (self.value, self.rng.below(3) == 0);
        let filled = if wide { 3000 } else { 8 };
        let lsn = pager.commit(value, &pids, |held| {
            for page in held {
                for word in page[HEADER_LEN..HEADER_LEN + filled].as_chunks_mut::<8>().0 {
                    *word = value.to_le_bytes();
                }
            }
        });
        let lsn = lsn.expect("the pages are sound").get();
        self.source.history.push(Commit { value, lsn, pages });
        pager.flush_log();
    }

    fn churn(&mut self, pager: &Pager<SimRuntime>, n: u64) {
        for _ in 0..n {
            match self.rng.below(10) {
                0..=6 => self.commit(pager),
                7 => drop(pager.flush_pages(2)),
                8 => pager.checkpoint(),
                _ => drop(pager.recycle_log()),
            }
        }
    }

    /// Back the source up in full, or into a chain any source began. A link is refused unless
    /// this file, or the one it was copied from before the copy, took the chain's last.
    fn back_up(&mut self, pager: &Pager<SimRuntime>, at: &str) {
        let grown = self.rng.below(2 * self.backups.len() as u64 + 1) as usize;
        if let Some(i) = Some(grown).filter(|&i| i < self.backups.len()) {
            let Backup { target, link, .. } = self.backups[i].clone();
            let mut run = BackupRun {
                target: &target,
                envelope: envelope(),
                visit: &mut |_, _| true,
                name: &|q| format!("{q:?}"),
            };
            let got = pager.backup_incremental(&mut run, &held_by_nothing);
            if self.source.taken.get(&target) != Some(&link) {
                let refused = BackupError::OtherHistory(target.clone());
                assert_eq!(Err(refused), got.map(drop), "{at}: link {link} of {target}");
                return self.reached("link refused");
            }
            let end = got.unwrap_or_else(|e| panic!("{at}: {target}: {e:?}")).end;
            self.reached("link taken");
            return self.took(i, target, link + 1, end);
        }
        let target = format!("b{}", self.backups.len());
        let end = backup_with(pager, &target, &mut |_, _| true).unwrap().end;
        self.took(self.backups.len(), target, 0, end);
    }

    fn took(&mut self, i: usize, target: String, link: usize, end: Position) {
        self.source.taken.insert(target.clone(), link);
        let history = self.source.history.clone();
        let taken = Backup {
            target,
            link,
            end,
            history,
        };
        if i < self.backups.len() {
            self.backups[i] = taken;
        } else {
            self.backups.push(taken);
        }
    }

    /// Restore `b` to `to` and return the file's name, its end and what its pages hold.
    fn restored(
        &mut self,
        rt: &SimRuntime,
        b: &Backup,
        archive: bool,
        to: Point,
        at: &str,
    ) -> Result<(String, u64, Vec<u64>), BackupError> {
        self.restores += 1;
        let name = format!("r{}", self.restores);
        let log_dir = format!("{name}-log");
        let archive = archive.then_some(DEST);
        let (_, reached) = storage::restore_to(rt, &b.target, &name, &log_dir, archive, to)?;
        let (copy, _) = Pager::open(rt.clone(), &options(&name)).unwrap();
        let read = |&pid: &Pid| {
            let page = copy.read(pid).unwrap_or_else(|e| panic!("{at}: {e:?}"));
            u64::from_le_bytes(page[HEADER_LEN..HEADER_LEN + 8].try_into().unwrap())
        };
        let held = self.pages.iter().map(read).collect();
        let found = copy.verify().findings;
        assert!(found.is_empty(), "{at}: {found:?}");
        copy.close();
        Ok((name, reached.end.lsn.get(), held))
    }

    /// Restore a drawn backup, its archive given or not: it yields the end of the backup without
    /// one, and with one a state some history of the backup committed at or past there, or a
    /// refusal. One naming the end of a run later ones go on past restores to there. Now and then go on with the restored file.
    fn restore_drawn(&mut self, rt: &SimRuntime, at: &str) {
        let i = self.rng.below(self.backups.len() as u64) as usize;
        let (b, archive) = (self.backups[i].clone(), self.rng.below(3) > 0);
        let at = format!("{at}: {} link {} archive {archive}", b.target, b.link);
        let latest = self.restored(rt, &b, archive, Point::Latest, &at);
        let last = last_run(&rt.files(), b.end.epoch).first().copied();
        let covered = last.is_some_and(|first| first < b.end.lsn.get());
        let (name, end, held) = match latest {
            Ok(restored) => {
                assert!(!archive || covered, "{at}: stops at a run before the last");
                restored
            }
            Err(BackupError::Superseded { end }) => {
                assert!(archive, "{at}: ends at {end:?}");
                self.reached("a later run goes on");
                let restored = self.restored(rt, &b, true, Point::Position(end), &at);
                let restored = restored.unwrap_or_else(|e| panic!("{at}: {end:?}: {e:?}"));
                assert_eq!(end.lsn.get(), restored.1, "{at}");
                restored
            }
            Err(e) => {
                let uncovered = BackupError::Uncovered {
                    archive: DEST.to_owned(),
                    end: b.end,
                };
                assert_eq!((true, uncovered), (archive, e), "{at}");
                return self.reached("backup no run covers");
            }
        };
        let now = (self.source.epoch, self.source.history.clone());
        let of_backup = |(epoch, h): &&(u64, History)| {
            *epoch == b.end.epoch && h.starts_with(&b.history) && state(h, end) == held
        };
        let from = self.left.iter().chain([&now]).find(of_backup);
        assert!(
            end >= b.end.lsn.get(),
            "{at}: ends at {end}, before {:?}",
            b.end
        );
        let from = from.unwrap_or_else(|| panic!("{at}: to {end} holds {held:?}, of no history"));
        let mut history = from.1.clone();
        if !archive {
            assert_eq!(b.end.lsn.get(), end, "{at}");
        }
        if self.rng.below(4) == 0 {
            history.retain(|c| c.lsn < end);
            let (pager, _) = Pager::open(rt.clone(), &options(&name)).unwrap();
            let epoch = pager.position(Lsn::MIN).epoch;
            pager.close();
            self.left.push(now);
            self.source = Source {
                name,
                epoch,
                history,
                taken: BTreeMap::from([(b.target, b.link)]),
            };
            self.reached("went on with a restored file");
        }
    }

    /// Assert the newest backup of the source, when it ends past the start of the archive's last
    /// run, restores through it to the last commit below its end `through`, and to a drawn one
    /// before it.
    fn restore_through(&mut self, rt: &SimRuntime, through: u64, at: &str) {
        let epoch = self.source.epoch;
        let ours = self
            .backups
            .iter()
            .filter(|b| self.source.taken.get(&b.target) == Some(&b.link) && b.end.epoch == epoch);
        let Some(b) = ours.max_by_key(|b| b.end.lsn).cloned() else {
            return;
        };
        let e = b.end.lsn.get();
        let first = last_run(&rt.files(), epoch).first().copied();
        if e - e % SEGMENT >= through || first.is_none_or(|first| e <= first) {
            return;
        }
        let history = self.source.history.clone();
        let (_, end, held) = self
            .restored(rt, &b, true, Point::Latest, at)
            .unwrap_or_else(|e| panic!("{at}: {}: {e:?}", b.target));
        assert_eq!(state(&history, end), held, "{at}: {} to {end}", b.target);
        let below: Vec<u64> = history
            .iter()
            .map(|c| c.lsn)
            .filter(|&l| l < through)
            .collect();
        let sure = below[..below.len() - 1].last();
        assert!(
            sure.is_none_or(|&l| l < end),
            "{at}: ends at {end}, not {through}"
        );
        self.reached("restored through the archive");
        let past: Vec<u64> = below.into_iter().filter(|&l| l >= e && l < end).collect();
        if !past.is_empty() {
            let lsn = Lsn::from_raw(past[self.rng.below(past.len() as u64) as usize]);
            let to = Point::Position(Position { epoch, lsn });
            let (_, _, held) = self.restored(rt, &b, true, to, at).unwrap();
            assert_eq!(state(&history, lsn.get() + 1), held, "{at}: {to:?}");
            self.reached("restored to a position");
        }
    }

    /// Open the source, with an archive or without, change it and take backups of it.
    fn round(&mut self, rt: &SimRuntime, round: usize, at: &str) {
        let options = options(&self.source.name);
        let pager = if self.pages.is_empty() {
            let pager = Pager::create(rt.clone(), &options).unwrap();
            let new = |_| pager.allocate(1, PageKind::HeapSlotted, 7).unwrap();
            self.pages = (0..PAGES).map(new).collect();
            self.source.epoch = pager.position(Lsn::MIN).epoch;
            pager.release_session_log();
            pager
        } else {
            Pager::open(rt.clone(), &options).unwrap().0
        };
        let archiver = (self.rng.below(3) > 0)
            .then(|| Archiver::bounding(&pager, Some(DEST.to_owned())).unwrap());
        if round > 0 {
            storage::recycle_at_open(&pager, archiver.as_deref());
        }
        for _ in 0..=self.rng.below(3) {
            let n = 4 + self.rng.below(24);
            self.churn(&pager, n);
            if self.rng.below(2) == 0 {
                self.back_up(&pager, at);
            }
            let Some(archiver) = &archiver else { continue };
            let durable = pager.durable().get();
            archiver.archive();
            let status = archiver.status();
            assert_eq!(None, status.failure, "{at}");
            let through = status.through.expect("a pass that finished").get();
            assert!(
                through + SEGMENT > durable,
                "{at}: archived through {through}"
            );
            if status.failure_text().is_some() {
                self.reached("archive needs a backup");
            } else {
                self.restore_through(rt, through, at);
            }
        }
        if archiver.is_some() {
            pager.flush_pages(usize::MAX);
            pager.checkpoint();
            pager.recycle_log();
            let kept = segments(&rt.files(), &format!("{}-log", self.source.name));
            assert!(kept.len() <= 3, "{at}: the log keeps {kept:?}");
        }
        pager.close();
    }
}

/// Returns the first LSN of each segment the archive's last run of `epoch` to hold one holds.
fn last_run(files: &Files, epoch: u64) -> Vec<u64> {
    let mut runs: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    for path in files.keys().filter_map(|p| p.strip_prefix(DEST)) {
        let (dir, name) = path.rsplit_once('/').unwrap();
        let run = dir.rsplit('/').next().unwrap();
        let (of, number) = run.split_once('.').unwrap_or((run, "0"));
        if of == format!("{epoch:016x}") {
            let bases = runs.entry(number.parse().unwrap()).or_default();
            bases.extend(
                name.split_once('-')
                    .and_then(|n| u64::from_str_radix(n.0, 16).ok()),
            );
        }
    }
    runs.retain(|_, bases| !bases.is_empty());
    runs.pop_last().map_or(Vec::new(), |(_, bases)| bases)
}

/// Returns the files of `name` among `files`, or those of every other.
fn files_of(files: &Files, name: &str, own: bool) -> Files {
    let log = format!("{name}-log/");
    let of = |p: &String| p == name || p.starts_with(&log);
    let picked = files.iter().filter(|(p, _)| of(p) == own);
    picked.map(|(p, b)| (p.clone(), b.clone())).collect()
}

fn run(seed: u64) -> BTreeMap<&'static str, usize> {
    let mut sim = rooted(seed, DEST);
    let case = RefCell::new(Case {
        rng: Rng::new(seed),
        value: 0,
        pages: Vec::new(),
        source: Source {
            name: "f".to_owned(),
            epoch: 0,
            history: Vec::new(),
            taken: BTreeMap::new(),
        },
        copies: Vec::new(),
        left: Vec::new(),
        backups: Vec::new(),
        restores: 0,
        tally: BTreeMap::new(),
    });
    for round in 0..ROUNDS {
        let at = format!("seed {seed} round {round}");
        process::run(&mut sim, |rt| {
            let mut case = case.borrow_mut();
            case.round(&rt, round, &at);
            if !case.backups.is_empty() {
                case.restore_drawn(&rt, &at);
            }
        });
        let case = &mut *case.borrow_mut();
        let mut files = sim.files();
        files.retain(|p, _| !p.starts_with('r') || p.starts_with(&case.source.name));
        if case.rng.below(2) == 0 {
            let own = files_of(&files, &case.source.name, true);
            case.copies.push((case.source.clone(), own));
        }
        if !case.copies.is_empty() && case.rng.below(3) == 0 {
            let i = case.rng.below(case.copies.len() as u64) as usize;
            let (source, own) = case.copies[i].clone();
            files = files_of(&files, &source.name, false);
            files.extend(own);
            let left = std::mem::replace(&mut case.source, source);
            case.left.push((left.epoch, left.history));
            case.value += 1000;
            case.reached("file put back");
        }
        sim = Sim::with_files(seed ^ (round as u64) << 32, Config::default(), files);
    }
    let mut case = case.into_inner();
    let runs = sim.files().into_keys().filter_map(|p| {
        let run = p.strip_prefix(DEST)?.rsplit('/').nth(1)?.split_once('.')?;
        Some(run.1.to_owned())
    });
    *case.tally.entry("later run").or_default() += runs.collect::<BTreeSet<_>>().len();
    case.tally
}

/// Draw a file's life: opens with the archive and without, backups and links into any chain, the
/// file put back from an earlier copy, and the file gone on with after a restore. A link is taken
/// exactly when the file's own history took the chain's last; every restore holds a state of a
/// history its backup is of; the archive's passes never fail and the log is recycled; and the
/// newest backup restores through the archive to what it holds unless `sys::archive` says not.
#[test]
fn every_backup_link_and_archive_restores_a_state_its_file_committed() {
    let mut tally: BTreeMap<&str, usize> = BTreeMap::new();
    let floors = [
        ("file put back", 8),
        ("link refused", 8),
        ("link taken", 8),
        ("backup no run covers", 3),
        ("restored through the archive", 8),
        ("restored to a position", 4),
        ("archive needs a backup", 8),
        ("went on with a restored file", 4),
        ("later run", 4),
        ("a later run goes on", 4),
    ]
    .map(|(what, floor)| (what, share(SEEDS, floor)));
    sweep_until(SEEDS, &mut |seed| {
        for (what, n) in run(seed) {
            *tally.entry(what).or_default() += n;
        }
        floors
            .iter()
            .any(|(what, floor)| tally.get(what).is_none_or(|n| n < floor))
    });
    println!("{tally:?}");
    for (what, floor) in floors {
        assert_reached(what, tally.get(what).copied().unwrap_or(0), floor);
    }
}

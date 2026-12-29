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
    self, Archiver, BackupError, BackupRun, HEADER_LEN, Life, Lsn, Options, PageKind, Pager, Pid,
    Point, Position,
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
    life: Life,
    pages: Vec<usize>,
}

type History = Vec<Commit>;

/// A database file as the model holds it.
#[derive(Clone)]
struct Source {
    name: String,
    epoch: u64,
    history: History,
    /// The link of each chain, by target, last taken on the history of this file, with its end.
    taken: BTreeMap<String, (usize, Position)>,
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
    /// Every file left.
    left: Vec<Source>,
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
        let life = pager.position(Lsn::from_raw(lsn)).life;
        self.source.history.push(Commit {
            value,
            lsn,
            life,
            pages,
        });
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

    /// Back the source up in full, or into a chain any source began. A link is refused unless the
    /// chain's last was taken on this file's history: of it, of the one it was copied from before
    /// the copy, or of the one it was restored from below the restore's end.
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
            if self.source.taken.get(&target).map(|t| t.0) != Some(link) {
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
        self.source.taken.insert(target.clone(), (link, end));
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

    /// Returns whether two runs that hold the end of `b` go on differently, asserting `latest`, a
    /// restore of it through the archive, is refused for that exactly then.
    fn refused_as_forked(
        &mut self,
        rt: &SimRuntime,
        b: &Backup,
        latest: &Result<(String, u64, Vec<u64>), BackupError>,
        at: &str,
    ) -> bool {
        let refused = matches!(latest, Err(BackupError::Forked { .. }));
        assert_eq!(forked(&rt.files(), b), refused, "{at}: {latest:?}");
        if refused {
            self.reached("runs of two histories hold the backup");
        }
        refused
    }

    /// Restore a drawn backup, its archive given or not: it yields the end of the backup without
    /// one, and with one a state some history of the backup committed at or past there, or a
    /// refusal. One naming the end of a run later ones go on past restores to there. Now and
    /// then go on with the restored file.
    fn restore_drawn(&mut self, rt: &SimRuntime, at: &str) {
        let i = self.rng.below(self.backups.len() as u64) as usize;
        let (b, archive) = (self.backups[i].clone(), self.rng.below(3) > 0);
        let at = format!("{at}: {} link {} archive {archive}", b.target, b.link);
        let latest = self.restored(rt, &b, archive, Point::Latest, &at);
        if archive && self.refused_as_forked(rt, &b, &latest, &at) {
            return;
        }
        let (ends, last) = (ends_of(&rt.files(), &b), last_byte(&b));
        let (name, end, held) = match latest {
            Ok(restored) => {
                let whole = !archive || !ends.iter().any(|&(_, end)| end > last);
                assert!(
                    whole || ends[0].1 > last,
                    "{at}: a run holds more: {ends:?}"
                );
                restored
            }
            Err(BackupError::Superseded { end }) => {
                assert!(archive, "{at}: ends at {end:?}");
                self.reached("a later run goes on");
                let restored = self.restored(rt, &b, true, Point::Position(end), &at);
                let restored = restored.unwrap_or_else(|e| panic!("{at}: {end:?}: {e:?}"));
                assert!(restored.1 <= end.lsn.get(), "{at}: {end:?}");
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
        let now = self.source.clone();
        let of_backup = |s: &&Source| {
            let h = &s.history;
            s.epoch == b.end.epoch && h.starts_with(&b.history) && state(h, end) == held
        };
        let from = self.left.iter().chain([&now]).find(of_backup);
        assert!(
            end >= b.end.lsn.get(),
            "{at}: ends at {end}, before {:?}",
            b.end
        );
        let from = from.unwrap_or_else(|| panic!("{at}: to {end} holds {held:?}, of no history"));
        let mut history = from.history.clone();
        let mut taken = from.taken.clone();
        taken.retain(|_, (_, at)| at.epoch < b.end.epoch || at.lsn.get() <= end);
        taken.insert(b.target.clone(), (b.link, b.end));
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
                taken,
            };
            self.reached("went on with a restored file");
        }
    }

    /// Restore backup `i` through the archive as it was when the last run to begin before the
    /// backup's end had only reached the segment that holds it: a run before it that holds the
    /// segment is the one used, and a restore to its end is refused naming it until asked for.
    fn restore_past_another_run(&mut self, rt: &SimRuntime, i: usize, at: &str) {
        let b = self.backups[i].clone();
        let last = last_byte(&b);
        let ends = ends_of(&rt.files(), &b);
        let Some(own) = ends.iter().map(|e| e.1).find(|&end| end > last) else {
            return;
        };
        if ends[0].1 != last {
            return;
        }
        let at = format!("{at}: {} link {}", b.target, b.link);
        let latest = self.restored(rt, &b, true, Point::Latest, &at);
        if self.refused_as_forked(rt, &b, &latest, &at) {
            return;
        }
        let Err(BackupError::Superseded { end }) = latest else {
            panic!("{at}: {latest:?}, of runs {ends:?}");
        };
        let reached = end.lsn.get();
        assert!(reached <= own && own < reached + SEGMENT, "{at}: {end:?}");
        let got = self.restored(rt, &b, true, Point::Position(end), &at);
        let ends = got.unwrap_or_else(|e| panic!("{at}: {end:?}: {e:?}")).1;
        assert!(ends <= reached && reached < ends + SEGMENT, "{at}: {ends}");
        self.reached("a later run only reaches the backup");
    }

    /// Assert the newest backup of the source, when it ends past the start of the archive's last
    /// run, restores through it to the last commit below its end `through`, and to a drawn one
    /// before it.
    fn restore_through(&mut self, rt: &SimRuntime, through: u64, at: &str) {
        let epoch = self.source.epoch;
        let ours = self.backups.iter().filter(|b| {
            self.source.taken.get(&b.target).map(|t| t.0) == Some(b.link) && b.end.epoch == epoch
        });
        let Some(b) = ours.max_by_key(|b| b.end.lsn).cloned() else {
            return;
        };
        let e = b.end.lsn.get();
        let first = last_run(&rt.files(), epoch).first().copied();
        if e - e % SEGMENT >= through || first.is_none_or(|first| e <= first) {
            return;
        }
        let history = self.source.history.clone();
        let latest = self.restored(rt, &b, true, Point::Latest, at);
        if self.refused_as_forked(rt, &b, &latest, at) {
            return;
        }
        let (_, end, held) = latest.unwrap_or_else(|e| panic!("{at}: {}: {e:?}", b.target));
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
            let life = history.iter().find(|c| c.lsn == lsn.get()).unwrap().life;
            let to = Point::Position(Position { epoch, lsn, life });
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

/// Returns the base of the segment that holds the last byte of the log of `b`.
fn last_byte(b: &Backup) -> u64 {
    let byte = b.end.lsn.get() - 1;
    byte - byte % SEGMENT
}

/// Returns the segments of each run of the archive in the epoch of the end of `b`, by its number.
fn runs_of<'f>(files: &'f Files, b: &Backup) -> BTreeMap<u64, BTreeMap<u64, &'f Vec<u8>>> {
    let mut runs: BTreeMap<u64, BTreeMap<u64, &Vec<u8>>> = BTreeMap::new();
    for (path, bytes) in files.iter().filter(|(p, _)| p.starts_with(DEST)) {
        let (dir, name) = path.rsplit_once('/').unwrap();
        let run = dir.rsplit('/').next().unwrap();
        let (of, number) = run.split_once('.').unwrap_or((run, "0"));
        let base = name
            .split_once('-')
            .and_then(|n| u64::from_str_radix(n.0, 16).ok());
        if let Some(base) = base.filter(|_| of == format!("{:016x}", b.end.epoch)) {
            let number = number.parse().unwrap();
            runs.entry(number).or_default().insert(base, bytes);
        }
    }
    runs
}

/// Returns whether two runs of the archive go on past the end of `b` and hold other bytes of a
/// segment from there on that both hold.
fn forked(files: &Files, b: &Backup) -> bool {
    let (last, runs) = (last_byte(b), runs_of(files, b));
    let past = |n: &u64| runs[n].keys().any(|&base| base + SEGMENT > b.end.lsn.get());
    let on: Vec<u64> = (ends_of(files, b).iter().map(|e| e.0))
        .filter(past)
        .collect();
    on.iter().enumerate().any(|(i, one)| {
        on[..i].iter().any(|two| {
            let held = runs[one].range(last..);
            held.filter_map(|(base, bytes)| Some((bytes, runs[two].get(base)?)))
                .any(|(x, y)| x != y)
        })
    })
}

/// Returns the runs of the archive that start before the end of `b`, reach the segment of its last
/// byte and hold no other byte there than `b`, the last first, each by its number and its end.
fn ends_of(files: &Files, b: &Backup) -> Vec<(u64, u64)> {
    let link = match b.link {
        0 => String::new(),
        n => format!("/increments/{n}"),
    };
    let last = last_byte(b);
    let own = &files[&format!("{}{link}/log/{last:016x}", b.target)];
    let len = (b.end.lsn.get() - last) as usize;
    let runs = runs_of(files, b);
    let covers = |segments: &BTreeMap<u64, &Vec<u8>>| {
        let (first, end) = (
            segments.keys().next()?,
            segments.keys().next_back()? + SEGMENT,
        );
        let same = segments.get(&last).is_none_or(|s| s[..len] == own[..len]);
        (*first < b.end.lsn.get() && end >= last && same).then_some(end)
    };
    let ends = runs.iter().rev();
    ends.filter_map(|(&n, segments)| Some((n, covers(segments)?)))
        .collect()
}

/// Returns `files` with the last run of the archive that has a segment before the last of the log
/// of `b` cut where that begins, and the runs after it gone.
fn cut_back(files: &Files, b: &Backup) -> Files {
    let (last, mut cut) = (last_byte(b), files.clone());
    let Some(&(number, _)) = ends_of(files, b).first() else {
        return cut;
    };
    cut.retain(|path, _| {
        let Some((dir, name)) = path.strip_prefix(DEST).and_then(|p| p.rsplit_once('/')) else {
            return true;
        };
        let run = dir.rsplit('/').next().unwrap();
        let (of, n) = run.split_once('.').unwrap_or((run, "0"));
        let base = name
            .split_once('-')
            .and_then(|n| u64::from_str_radix(n.0, 16).ok());
        let Some(base) = base.filter(|_| of == format!("{:016x}", b.end.epoch)) else {
            return true;
        };
        let n: u64 = n.parse().unwrap();
        n < number || (n == number && base < last)
    });
    cut
}

/// Remove the segment of the last byte of the log of `b` from the one run that holds it, when that
/// starts before it and goes on after. Returns the segment's path less its hash.
fn lose_own(files: &mut Files, b: &Backup) -> Option<String> {
    let last = last_byte(b);
    let ends = ends_of(files, b);
    let own: Vec<_> = ends.iter().filter(|e| e.1 > last).collect();
    let [(number, end)] = own[..] else {
        return None;
    };
    let epoch = format!("/{:016x}", b.end.epoch);
    let run = if *number == 0 {
        epoch
    } else {
        format!("{epoch}.{number}")
    };
    let held = |base: u64| {
        let part = format!("{run}/{base:016x}-");
        files.keys().find(|p| p.contains(&part)).cloned()
    };
    let (path, _) = held(last).zip(last.checked_sub(SEGMENT).and_then(held))?;
    (*end > last + SEGMENT).then(|| {
        files.remove(&path);
        path.rsplit_once('-').unwrap().0.to_owned()
    })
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
        for i in 0..case.backups.len() {
            let files = cut_back(&sim.files(), &case.backups[i]);
            if ends_of(&files, &case.backups[i]).len() > 1 {
                let mut sim = Sim::with_files(seed, Config::default(), files);
                process::run(&mut sim, |rt| case.restore_past_another_run(&rt, i, &at));
                let mut files = sim.files();
                if let Some(part) = lose_own(&mut files, &case.backups[i]) {
                    let mut sim = Sim::with_files(seed, Config::default(), files);
                    let b = case.backups[i].clone();
                    let got = process::run(&mut sim, |rt| {
                        case.restored(&rt, &b, true, Point::Latest, &at)
                    });
                    let lost = Err(BackupError::Damaged { part });
                    assert_eq!(lost, got, "{at}: {}", b.target);
                    case.reached("the run that holds the backup lost its segment");
                }
            }
        }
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
            case.left.push(left);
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
        ("a later run only reaches the backup", 2),
        ("the run that holds the backup lost its segment", 2),
        ("runs of two histories hold the backup", 4),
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

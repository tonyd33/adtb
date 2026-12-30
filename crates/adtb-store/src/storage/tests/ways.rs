//! The ways the files of a database are put back, between histories of one copy, and a crash at each
//! device event of three opens running. The model: a history is the commits a file holds in order,
//! and the pages of a file hold what those of one history, or of a prefix of it, left.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};

use adtb_sim::{Action, Config, Match, Plan, Sim, SimRuntime};
use adtb_testkit::Rng;
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, draw_until, sweep};
use adtb_testkit::search::Files;

use crate::runtime::{IoError, OpKind};
use crate::storage::header::{FileHeader, choose};
use crate::storage::{
    self, Archiver, BackupError, BackupRun, HEADER_LEN, Life, LogFinding, LogProblem, Lsn,
    OpenError, Options, PageKind, Pager, Pid, Point, Position,
};
use crate::test_world::{backup_with, envelope, rooted};
use crate::testing::held_by_nothing;

const SEGMENT: u64 = 1 << 13;
const PAGES: usize = 6;

/// Each commit's value and the pages it wrote it to.
type History = Vec<(u64, Vec<usize>)>;

fn options(name: &str) -> Options {
    Options {
        page_size: 4096,
        segment_size: SEGMENT,
        pool_frames: 14,
        max_pages: 4096,
        checkpoint_every: 24 * 1024,
        ..Options::new(name)
    }
}

fn state(history: &[(u64, Vec<usize>)]) -> Vec<u64> {
    let mut pages = vec![0; PAGES];
    for (value, written) in history {
        written.iter().for_each(|&i| pages[i] = *value);
    }
    pages
}

fn held(pager: &Pager<SimRuntime>, pages: &[Pid]) -> Result<Vec<u64>, storage::PageError> {
    let word = |&pid: &Pid| {
        let page = pager.read(pid)?;
        let bytes = page[HEADER_LEN..HEADER_LEN + 8].try_into();
        Ok(u64::from_le_bytes(bytes.unwrap()))
    };
    pages.iter().map(word).collect()
}

fn commit(pager: &Pager<SimRuntime>, pages: &[Pid], h: &mut History, rng: &mut Rng, run: Run) {
    let value = run.base + h.len() as u64 + 1;
    let written: BTreeSet<usize> = (0..=rng.below(3))
        .map(|_| rng.below(PAGES as u64) as usize)
        .collect();
    let written = Vec::from_iter(written);
    let pids: Vec<Pid> = written.iter().map(|&i| pages[i]).collect();
    let filled = if rng.below(3) == 0 && !run.quiet {
        3000
    } else {
        8
    };
    let committed = pager.commit(value, &pids, |held| {
        for page in held {
            for word in page[HEADER_LEN..HEADER_LEN + filled].as_chunks_mut::<8>().0 {
                *word = value.to_le_bytes();
            }
        }
    });
    committed.expect("the pages are sound");
    h.push((value, written));
    pager.flush_log();
}

/// Go on with `h` for the operations of `run`, each commit writing a value past its base.
fn churn(pager: &Pager<SimRuntime>, pages: &[Pid], h: &mut History, rng: &mut Rng, run: Run) {
    for _ in 0..run.n {
        let kinds = match run {
            Run { quiet: true, .. } => 7,
            Run { recycles: true, .. } => 10,
            _ => 9,
        };
        match rng.below(kinds) {
            0..=6 => commit(pager, pages, h, rng, run),
            7 => drop(pager.flush_pages(2)),
            8 => pager.checkpoint(),
            _ => drop(pager.recycle_log()),
        }
    }
}

/// The files of a database and the history they hold.
#[derive(Clone)]
struct Held {
    files: Files,
    history: History,
}

/// Restores the chain of backups and returns what the pages of the restored file hold.
fn restored(rt: &SimRuntime, pages: &[Pid]) -> Vec<u64> {
    storage::restore_file(rt, "bk", "r", "r-log").expect("a chain just added to restores");
    let (copy, _) = Pager::open(rt.clone(), &options("r")).unwrap();
    let got = held(&copy, pages).expect("a restored page reads");
    copy.close();
    got
}

fn link(pager: &Pager<SimRuntime>) -> Result<(), BackupError> {
    let mut run = BackupRun {
        target: "bk",
        envelope: envelope(),
        visit: &mut |_, _| true,
        name: &|q| format!("{q:?}"),
    };
    pager
        .backup_incremental(&mut run, &held_by_nothing)
        .map(drop)
}

/// How a run goes on with a file.
#[derive(Clone, Copy)]
struct Run {
    n: u64,
    /// The values its commits write are past this.
    base: u64,
    links: bool,
    recycles: bool,
    /// Whether it does nothing but commit a few bytes.
    quiet: bool,
    /// Whether it closes the file, or its files are taken as they stand while it runs.
    closes: bool,
}

/// Open the files of `from` and go on as `run` says.
fn went_on(seed: u64, from: &Held, pages: &[Pid], run: Run) -> Held {
    let mut sim = Sim::with_files(seed, Config::default(), from.files.clone());
    let mut history = from.history.clone();
    let files = process::run(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt.clone(), &options("f")).unwrap();
        pager.release_session_log();
        churn(&pager, pages, &mut history, &mut Rng::new(seed), run);
        if run.links {
            link(&pager).unwrap();
        }
        if run.closes {
            pager.close();
        }
        rt.files()
    });
    Held { files, history }
}

/// A file as it stands and a copy of the database, both holding what `first` held.
struct Pair {
    pages: Vec<Pid>,
    copy: Held,
    stands: Held,
    /// Whether both still write one life.
    one_life: bool,
}

fn first(seed: u64) -> (Held, Vec<Pid>) {
    let mut sim = Sim::new(seed, Config::default());
    let mut rng = Rng::new(seed);
    let mut history = Vec::new();
    let pages = process::run(&mut sim, |rt| {
        let pager = Pager::create(rt, &options("f")).unwrap();
        let new = |_| pager.allocate(1, PageKind::HeapSlotted, 7).unwrap();
        let pages: Vec<Pid> = (0..PAGES).map(new).collect();
        pager.release_session_log();
        let run = Run {
            n: 5 + rng.below(20),
            base: 0,
            links: false,
            recycles: seed.is_multiple_of(2),
            quiet: false,
            closes: true,
        };
        churn(&pager, &pages, &mut history, &mut rng, run);
        backup_with(&pager, "bk", &mut |_, _| true).unwrap();
        pager.close();
        pages
    });
    let files = sim.files();
    (Held { files, history }, pages)
}

fn pair(seed: u64, later: bool, copy_closed: bool, stands_closed: bool) -> Pair {
    let (from, pages) = first(seed);
    let mut rng = Rng::new(seed ^ 0x51);
    let (draws_new_life, few) = (rng.below(3) == 0, rng.below(6));
    let mut draw = |links, closes, base| Run {
        n: 1 + rng.below(30),
        base,
        links,
        quiet: false,
        recycles: seed % 5 > 2,
        closes,
    };
    if later && !copy_closed && !draws_new_life {
        // The copy is taken while the file is in use, which goes on in the same life.
        let one = draw(false, false, 10_000);
        let two = Run {
            n: 1 + few,
            quiet: !seed.is_multiple_of(3),
            ..draw(seed.is_multiple_of(3), stands_closed, 10_000)
        };
        let mut sim = Sim::with_files(seed, Config::default(), from.files);
        let mut history = from.history;
        let (copy, files) = process::run(&mut sim, |rt| {
            let (pager, _) = Pager::open(rt.clone(), &options("f")).unwrap();
            pager.release_session_log();
            let mut rng = Rng::new(seed);
            churn(&pager, &pages, &mut history, &mut rng, one);
            let copy = Held {
                files: rt.files(),
                history: history.clone(),
            };
            churn(&pager, &pages, &mut history, &mut rng, two);
            if two.links {
                link(&pager).unwrap();
            }
            if two.closes {
                pager.close();
            }
            (copy, rt.files())
        });
        let stands = Held { files, history };
        return Pair {
            pages,
            copy,
            stands,
            one_life: true,
        };
    }
    let copy = went_on(seed + 1, &from, &pages, draw(false, copy_closed, 10_000));
    let grown = if later { &copy } else { &from };
    let run = draw(true, !seed.is_multiple_of(3) || stands_closed, 20_000);
    let mut stands = went_on(seed + 2, grown, &pages, run);
    if !seed.is_multiple_of(3) {
        let run = draw(false, stands_closed, 20_000);
        stands = went_on(seed + 3, &stands, &pages, run);
    }
    Pair {
        pages,
        copy,
        stands,
        one_life: false,
    }
}

/// Whether the standing file grew from the copy, and whether the copy and it were closed.
const PAIRS: [(bool, bool, bool); 8] = [
    (false, false, false),
    (true, false, false),
    (false, true, false),
    (true, true, false),
    (false, false, true),
    (true, false, true),
    (false, true, true),
    (true, true, true),
];

const WAYS: [&str; 7] = [
    "directory replaced",
    "copied over",
    "data file alone",
    "log replaced alone",
    "log copied over alone",
    "replaced, a segment missing",
    "copied over, a segment missing",
];

/// Returns the files of `p` put back in the way numbered `way` of [`WAYS`], with the chain of
/// backups the standing file added to last.
fn put_back(p: &Pair, way: usize, rng: &mut Rng) -> Files {
    let part = |from: &Files, data: bool, log: bool| -> Files {
        let own = |path: &str| path == "f" && data || path.starts_with("f-log/") && log;
        let held = from.iter().filter(|(path, _)| own(path));
        held.map(|(path, bytes)| (path.clone(), bytes.clone()))
            .collect()
    };
    let (copy, stands) = (&p.copy.files, &p.stands.files);
    let over = |data| {
        let mut files = part(stands, true, true);
        files.extend(part(copy, data, true));
        files
    };
    let segments = Vec::from_iter(part(copy, false, true).into_keys());
    let gone = &segments[rng.below(segments.len() as u64) as usize];
    let mut files = match way {
        0 | 5 => part(copy, true, true),
        1 | 6 => over(true),
        2 => part(stands, false, true)
            .into_iter()
            .chain(part(copy, true, false))
            .collect(),
        3 => part(copy, false, true)
            .into_iter()
            .chain(part(stands, true, false))
            .collect(),
        _ => over(false),
    };
    if way >= 5 {
        files.remove(gone);
    }
    if way == 6
        && let Some(bytes) = stands.get(gone)
    {
        files.insert(gone.clone(), bytes.clone());
    }
    let chain = stands.iter().filter(|(path, _)| path.starts_with("bk/"));
    files.extend(chain.map(|(path, bytes)| (path.clone(), bytes.clone())));
    files
}

/// Assert `verify` finds nothing when `whole`.
fn assert_sound(pager: &Pager<SimRuntime>, whole: bool, at: &str) {
    let found = pager.verify().findings;
    assert!(found.is_empty() || !whole, "{at}: {found:?}");
}

/// What an open of files put back shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Shows {
    /// Refused, as the log problem named or another.
    Lost,
    OtherLife,
    Refused,
    Copy,
    Stands,
}

/// Returns what the open of `files`, put back of `p`, shows, asserting that its pages hold a prefix
/// of one history whole, that it finds nothing unless parts of the log below its redo point are not
/// the file's, which `whole` denies, that a link it adds to the chain restores to what it
/// holds, and that what it goes on to write reads after another open.
fn judged(p: &Pair, files: Files, whole: bool, at: &str) -> (Shows, Option<bool>) {
    let mut sim = Sim::with_files(3, Config::default(), files.clone());
    let mut history = Vec::new();
    let shown = process::run(&mut sim, |rt| {
        let pager = match Pager::open(rt.clone(), &options("f")) {
            Ok((pager, _)) => pager,
            Err(OpenError::Log(LogFinding { problem, .. })) => {
                return match problem {
                    LogProblem::Lost { .. } => (Shows::Lost, None),
                    LogProblem::OtherLife { .. } => (Shows::OtherLife, None),
                    _ => (Shows::Refused, None),
                };
            }
            Err(e) => panic!("{at}: {e:?}"),
        };
        let got = held(&pager, &p.pages).unwrap_or_else(|e| panic!("{at}: {e:?}"));
        let (copy, stands) = (&p.copy.history, &p.stands.history);
        let shows = if state(stands) == got {
            history.clone_from(stands);
            Shows::Stands
        } else {
            assert_eq!(state(copy), got, "{at}: holds a mix");
            history.clone_from(copy);
            Shows::Copy
        };
        assert_sound(&pager, whole, at);
        pager.release_session_log();
        let linked = match link(&pager) {
            Ok(()) => {
                assert_eq!(got, restored(&rt, &p.pages), "{at}: a link was taken");
                true
            }
            Err(BackupError::Quarantined) if !whole => return (shows, None),
            Err(e) => {
                assert_eq!(BackupError::OtherHistory("bk".to_owned()), e, "{at}");
                false
            }
        };
        if whole {
            let run = Run {
                n: 12,
                base: 30_000,
                links: false,
                recycles: true,
                quiet: false,
                closes: true,
            };
            churn(&pager, &p.pages, &mut history, &mut Rng::new(5), run);
            pager.close();
        }
        (shows, Some(linked))
    });
    if matches!(shown.0, Shows::Lost | Shows::OtherLife | Shows::Refused) {
        assert_eq!(files, sim.files(), "{at}: a refused open wrote");
    }
    if shown.1.is_some() && whole {
        process::run(&mut sim, |rt| {
            let (pager, _) = Pager::open(rt, &options("f")).unwrap();
            let got = held(&pager, &p.pages);
            assert_eq!(Ok(state(&history)), got, "{at}: after another open");
            assert_sound(&pager, whole, at);
            pager.close();
        });
    }
    shown
}

/// Contract: files put back whole hold the copy, and put back in part or over others hold the copy
/// or the standing file, or are refused; only a file in use whose log is replaced by an older one of
/// the same life is short, and none is a mix. A link is taken only on the chain's own history.
///
/// Space: seeds x a standing file grown from the copy or beside it x each closed or in use x the
/// ways of [`WAYS`].
#[test]
fn files_put_back_in_any_way_hold_one_history_or_are_refused() {
    use Shows::{Copy, Lost, OtherLife, Refused, Stands};
    let floors = [
        ("directory replaced", Copy, 20),
        ("copied over", Copy, 3),
        ("copied over", OtherLife, 10),
        ("data file alone", Lost, 2),
        ("data file alone", OtherLife, 10),
        ("data file alone", Stands, 2),
        ("log replaced alone", Lost, 10),
        ("log replaced alone", OtherLife, 2),
        // The one way that leaves a file short.
        ("log replaced alone", Copy, 1),
        ("log copied over alone", Stands, 6),
        ("log copied over alone", OtherLife, 6),
        ("replaced, a segment missing", Lost, 1),
        ("replaced, a segment missing", Copy, 10),
        ("copied over, a segment missing", OtherLife, 10),
    ];
    let mut tally: BTreeMap<(&str, Shows), usize> = BTreeMap::new();
    let mut links = [0; 2];
    draw_until(sweep(0..4), 4..40, &mut |seed| {
        for (case, (later, copy_closed, stands_closed)) in (0..).zip(PAIRS) {
            let p = pair(8 * seed + case, later, copy_closed, stands_closed);
            if state(&p.copy.history) == state(&p.stands.history) {
                continue;
            }
            let mut rng = Rng::new(seed);
            for (way, name) in WAYS.into_iter().enumerate() {
                let at = format!(
                    "seed {seed}: {name}, later {later}, closed {copy_closed} {stands_closed}, one \
                     life {}",
                    p.one_life
                );
                let (shows, link) = judged(&p, put_back(&p, way, &mut rng), way < 4, &at);
                let allowed: &[Shows] = match way {
                    0 => &[Copy],
                    1 | 6 if p.one_life => &[Copy, Stands, Lost, Refused],
                    1 | 5 | 6 => &[Copy, Lost, OtherLife, Refused],
                    2 if p.one_life => &[Stands, Refused],
                    3 if p.one_life && !stands_closed => &[Copy, Lost, Refused],
                    2 | 3 => &[Lost, OtherLife, Refused],
                    _ => &[Stands, Copy, Lost, OtherLife, Refused],
                };
                assert!(allowed.contains(&shows), "{at}: {shows:?}");
                *tally.entry((name, shows)).or_default() += 1;
                if let Some(taken) = link {
                    links[usize::from(taken)] += 1;
                }
            }
        }
        floors
            .iter()
            .any(|&(way, shows, floor)| tally.get(&(way, shows)).is_none_or(|&n| n < floor))
    });
    println!("{tally:?} {links:?}");
    for (way, shows, floor) in floors {
        let n = tally.get(&(way, shows)).copied().unwrap_or(0);
        assert_reached(&format!("{way}: {shows:?}"), n, floor);
    }
    assert_reached("links refused", links[0], 20);
    assert_reached("links taken", links[1], 4);
}

/// What the header of a crash image says of its last life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Named {
    /// The life of the run before the opens.
    Before,
    /// A life that logged nothing.
    Nothing,
    /// A life the log holds a batch of, before a header names a checkpoint of it.
    Begun,
    Checkpointed,
}

fn named(files: &Files, before: Life) -> Named {
    let copy = |n: usize| FileHeader::decode(n as u64, &files["f"][n * 4096..][..4096]);
    let (_, h) = choose(copy(0), copy(1)).expect("a header copy verifies");
    let segment = h.start.get() - h.start.get() % SEGMENT;
    let at = (h.start.get() - segment) as usize;
    let block = files.get(&format!("f-log/{segment:016x}"));
    let life = block.and_then(|b| b.get(at + 24..at + 32)?.try_into().ok());
    let logged = life.is_some_and(|life| u64::from_le_bytes(life) == h.opened.life.get());
    match (h.opened.life == before, h.checkpoint >= h.start, logged) {
        (true, ..) => Named::Before,
        (_, true, _) => Named::Checkpointed,
        (_, _, true) => Named::Begun,
        _ => Named::Nothing,
    }
}

/// Returns the files a crash leaves of an open of `files` at the event numbered `at`, or at a drawn
/// one, with the number of its events.
fn crash_opening(files: Files, at: Option<usize>, rng: &mut Rng) -> (Files, usize) {
    let mut sim = Sim::with_files(rng.next_u64(), Config::default(), files);
    sim.record();
    process::run(&mut sim, |rt| drop(Pager::open(rt, &options("f")).unwrap()));
    let recording = sim.recording();
    let events = recording.len();
    let at = at.unwrap_or_else(|| rng.below(events as u64 + 1) as usize);
    let mut images = recording.images(at, 1, rng.next_u64());
    (images.pop().expect("a crash leaves an image"), events)
}

/// Contract: a crash of an open leaves one history, whole, whatever opens crashed before it, with
/// nothing for `verify` to find, and the file goes on taking links to its chain.
///
/// Space: a file closed or in use x each device event of an open of it, then a drawn event of each of
/// two opens more x one image a crash there may leave.
#[test]
fn a_crash_at_any_event_of_three_opens_running_loses_nothing() {
    let mut reached: BTreeMap<Named, usize> = BTreeMap::new();
    for seed in sweep(0..2) {
        let (from, pages) = first(seed);
        let run = Run {
            n: 12,
            base: 10_000,
            links: false,
            recycles: false,
            quiet: false,
            closes: seed.is_multiple_of(2),
        };
        let from = went_on(seed + 1, &from, &pages, run);
        let copy = |n: usize| FileHeader::decode(n as u64, &from.files["f"][n * 4096..][..4096]);
        let (_, header) = choose(copy(0), copy(1)).unwrap();
        let before = header.opened.life;
        let (mut at, mut events) = (0, 1);
        while at <= events {
            let mut rng = Rng::new(seed << 32 | at as u64);
            let (mut files, n) = crash_opening(from.files.clone(), Some(at), &mut rng);
            events = n;
            for _ in 0..2 {
                *reached.entry(named(&files, before)).or_default() += 1;
                files = crash_opening(files, None, &mut rng).0;
            }
            let at_event = format!("seed {seed} event {at} of {events}");
            let mut history = from.history.clone();
            let mut sim = Sim::with_files(at as u64, Config::default(), files);
            process::run(&mut sim, |rt| {
                let (pager, opening) = Pager::open(rt.clone(), &options("f")).unwrap();
                let log = &opening.recovery().unwrap().log;
                assert!(log.is_empty(), "{at_event}: {log:?}");
                assert_eq!(Ok(state(&history)), held(&pager, &pages), "{at_event}");
                pager.release_session_log();
                let mut rng = Rng::new(7);
                churn(&pager, &pages, &mut history, &mut rng, Run { n: 3, ..run });
                link(&pager).unwrap();
                assert_eq!(state(&history), restored(&rt, &pages), "{at_event}");
                assert_sound(&pager, true, &at_event);
                pager.close();
            });
            at += 1;
        }
    }
    println!("TALLY {reached:?}");
    for named in [
        Named::Before,
        Named::Nothing,
        Named::Begun,
        Named::Checkpointed,
    ] {
        let n = reached.get(&named).copied().unwrap_or(0);
        assert_reached(
            &format!("a crash of an open whose header names {named:?}"),
            n,
            4,
        );
    }
}

/// Contract: a file restored to a commit takes a link only on a chain that holds nothing it lacks,
/// and its history holds the positions of the commits it kept and of no other.
///
/// Space: each commit of a batch of five, restored from a backup before the batch, with a chain whose
/// last link ends past the batch.
#[test]
fn a_restore_that_cuts_a_batch_ends_its_history_at_the_last_commit_kept() {
    let mut sim = rooted(4, "store");
    process::run(&mut sim, |rt| {
        let pager = Pager::create(rt.clone(), &options("f")).unwrap();
        let archiver = Archiver::new(pager.clone(), "store");
        let page = pager.allocate(1, PageKind::HeapSlotted, 7).unwrap();
        for target in ["base", "bk"] {
            backup_with(&pager, target, &mut |_, _| true).unwrap();
        }
        let write = |value: u64| {
            let filled = value.to_le_bytes();
            let write =
                |p: &mut [&mut [u8]]| p[0][HEADER_LEN..HEADER_LEN + 8].copy_from_slice(&filled);
            pager.commit(value, &[page], write).unwrap()
        };
        let batch: Vec<Lsn> = (1..=5).map(write).collect();
        pager.flush_log();
        let end = pager.durable();
        link(&pager).unwrap();
        while pager.durable().get() < end.get() + 2 * SEGMENT {
            write(9);
            pager.flush_log();
        }
        archiver.archive();
        let at = |lsn| pager.position(lsn);
        for (i, &lsn) in batch.iter().enumerate() {
            let (name, log_dir) = (format!("r{i}"), format!("r{i}-log"));
            let to = Point::Position(at(lsn));
            storage::restore_to(&rt, "base", &name, &log_dir, Some("store"), to).unwrap();
            let (copy, _) = Pager::open(rt.clone(), &options(&name)).unwrap();
            assert_eq!(Ok(vec![i as u64 + 1]), held(&copy, &[page]));
            let on: Vec<bool> = (batch.iter())
                .map(|&lsn| copy.on_history(at(lsn)) == Some(true))
                .collect();
            let kept: Vec<bool> = (0..batch.len()).map(|k| k <= i).collect();
            assert_eq!(kept, on, "to commit {i}");
            let refused = BackupError::OtherHistory("bk".to_owned());
            assert_eq!(Err(refused), link(&copy), "to commit {i}");
            let life = copy.position(copy.durable()).life;
            let theirs = Position { life, ..at(lsn) };
            let to = Point::Position(theirs);
            let refused = storage::restore_to(&rt, "base", "not", "not-log", Some("store"), to);
            assert_eq!(Some(BackupError::OtherLife(theirs)), refused.err());
        }
    });
}

/// The device ops a search of an archive pass goes on by.
const STRIDE: usize = 4;

/// Open the file, archive its log, write `value` in one commit, archive again and close it. Returns
/// `None` when the open or the commit failed.
fn archived_once(rt: &SimRuntime, pages: &[Pid], value: u64) -> Option<()> {
    let (pager, _) = Pager::open(rt.clone(), &options("f")).ok()?;
    let archiver = Archiver::new(pager.clone(), "store");
    archiver.archive();
    let write = |held: &mut [&mut [u8]]| {
        held[0][HEADER_LEN..HEADER_LEN + 8].copy_from_slice(&value.to_le_bytes());
    };
    pager.commit(value, &pages[..1], write).ok()?;
    pager.flush_log();
    archiver.archive();
    pager.close();
    Some(())
}

/// Contract: an open, an archive pass and a commit that a crash ends, or that meet a full disk,
/// leave the history whole up to the commit, and the archive of the next
/// open restores what that open holds.
///
/// Space: a file in use x every [`STRIDE`]th device event of the three, one image a crash there may
/// leave, and every [`STRIDE`]th write of them failing as full.
#[test]
fn a_crash_or_a_full_disk_in_an_archive_pass_loses_nothing() {
    let (from, pages) = first(5);
    let run = Run {
        n: 40,
        base: 10_000,
        links: false,
        recycles: false,
        quiet: false,
        closes: false,
    };
    let mut from = went_on(6, &from, &pages, run);
    from.files.insert("store/keep".to_owned(), Vec::new());
    let value = 20_000;
    let mut after = from.history.clone();
    after.push((value, vec![0]));
    let judge = |files: Files, case: String| {
        let mut sim = Sim::with_files(9, Config::default(), files);
        process::run(&mut sim, |rt| {
            let (pager, _) = Pager::open(rt.clone(), &options("f")).unwrap();
            let got = held(&pager, &pages).unwrap_or_else(|e| panic!("{case}: {e:?}"));
            let whole = [state(&from.history), state(&after)];
            assert!(
                whole.contains(&got),
                "{case}: {got:?}, not one of {whole:?}"
            );
            assert_sound(&pager, true, &case);
            backup_with(&pager, "whole", &mut |_, _| true).unwrap();
            let end = pager.durable().get();
            let mut last = 0;
            while pager.durable().get() < end + 2 * SEGMENT {
                last += 1;
                let write = |held: &mut [&mut [u8]]| {
                    held[0][HEADER_LEN..HEADER_LEN + 8].copy_from_slice(&u64::to_le_bytes(last));
                };
                pager.commit(30_000 + last, &pages[1..2], write).unwrap();
                pager.flush_log();
            }
            let archiver = Archiver::new(pager.clone(), "store");
            archiver.archive();
            assert_eq!(None, archiver.status().failure, "{case}");
            pager.close();
            let latest = Point::Latest;
            storage::restore_to(&rt, "whole", "r", "r-log", Some("store"), latest)
                .unwrap_or_else(|e| panic!("{case}: {e:?}"));
            let (copy, _) = Pager::open(rt, &options("r")).unwrap();
            let restored = held(&copy, &pages).unwrap();
            assert_eq!(got[0], restored[0], "{case}");
            assert!((1..=last).contains(&restored[1]), "{case}: {restored:?}");
        });
    };
    let mut sim = Sim::with_files(7, Config::default(), from.files.clone());
    sim.record();
    process::run(&mut sim, |rt| archived_once(&rt, &pages, value).unwrap());
    let recording = sim.recording();
    for at in (0..=recording.len()).step_by(STRIDE) {
        for image in recording.images(at, 1, at as u64) {
            judge(image, format!("a crash at event {at}"));
        }
    }
    let writes = || Match::kind(OpKind::Write);
    let mut stopped = 0;
    for at in (0_u64..).step_by(STRIDE) {
        let mut sim = Sim::with_files(7, Config::default(), from.files.clone());
        let mut made = 0;
        let ended = catch_unwind(AssertUnwindSafe(|| {
            sim.run(|rt| {
                rt.arm(writes());
                rt.plan(Plan::new().at(at, Action::Fail(IoError::Full)));
                archived_once(&rt, &pages, value);
                made = rt.disarm();
            })
        }));
        if ended.is_ok() && made <= at {
            break;
        }
        stopped += usize::from(ended.is_err());
        judge(sim.files(), format!("write {at} met a full disk"));
    }
    assert_reached("a full disk ended the process", stopped, 4);
}

/// Returns the file `from` holds with byte 100 of its header copy `copy` flipped.
fn copy_damaged(from: &Files, copy: u64) -> Files {
    let mut files = from.clone();
    files.get_mut("f").unwrap()[copy as usize * 4096 + 100] ^= 1;
    files
}

/// Contract: an open after a clean close finds the header copy written last damaged, and leaves the
/// older one, which an open that crashed as it began may have torn, to a check that no open runs
/// beside.
///
/// Space: closes after each of 1 to 8 commits and of more until one has done so, those whose last batch enters a segment and so writes
/// a copy past the one of the closing checkpoint among them, x each copy damaged x an open cut off at
/// each device event, with the second copy it writes torn where it had written one.
#[test]
fn an_open_finds_the_newest_header_copy_damaged_wherever_the_close_before_it_ended() {
    let (first, pages) = first(3);
    let (mut entered, mut torn) = (0, 0);
    let found = |files: Files| {
        let mut sim = Sim::with_files(4, Config::default(), files);
        process::run(&mut sim, |rt| {
            let (pager, _) = Pager::open(rt, &options("f")).unwrap();
            let found = pager.repaired_header();
            pager.suspect_header();
            let either = pager.repaired_header();
            pager.close();
            (found, either)
        })
    };
    draw_until(1..=8, 9..200, &mut |n| {
        let run = Run {
            n,
            base: 10_000,
            links: false,
            recycles: false,
            quiet: true,
            closes: true,
        };
        let closed = went_on(n, &first, &pages, run).files;
        let read = |copy: u64| {
            FileHeader::decode(copy, &closed["f"][copy as usize * 4096..]).expect("a whole copy")
        };
        let (newest, header) = choose(Some(read(0)), Some(read(1))).unwrap();
        let older = 1 - newest;
        entered += usize::from(read(older).checkpoint == header.checkpoint);
        let got = found(copy_damaged(&closed, newest));
        assert_eq!((Some(newest), Some(newest)), got, "{n} commits, the newest");
        let got = found(copy_damaged(&closed, older));
        assert_eq!((None, Some(older)), got, "{n} commits, the older");
        assert_eq!((None, None), found(closed.clone()), "{n} commits");
        let mut sim = Sim::with_files(5, Config::default(), closed);
        sim.record();
        process::run(&mut sim, |rt| {
            Pager::open(rt, &options("f")).unwrap().0.close();
        });
        let recording = sim.recording();
        for at in 0..=recording.len() {
            for image in recording.images(at, 1, at as u64) {
                let begun = |copy: u64| {
                    let read = FileHeader::decode(copy, &image["f"][copy as usize * 4096..]);
                    read.expect("a whole copy").opened.life != header.opened.life
                };
                if begun(older) && !begun(newest) {
                    let got = found(copy_damaged(&image, newest));
                    assert_eq!((None, Some(newest)), got, "{n} commits, torn at {at}");
                    torn += 1;
                }
                assert_eq!((None, None), found(image), "{n} commits, a crash at {at}");
            }
        }
        entered == 0
    });
    assert_reached("a close that wrote a copy past its checkpoint", entered, 1);
    assert_reached("an open cut off between its two copies", torn, 8);
}

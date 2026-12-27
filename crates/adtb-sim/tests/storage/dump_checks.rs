//! A dump on an open that could not check the pages it read holds every acknowledged row or is
//! refused: each page a dump reads, put back as a device that lost its last write leaves it,
//! under each read whose failure leaves an open unarmed.

use adtb_store::storage as page;
use std::collections::{BTreeMap, BTreeSet};

use adtb::runtime::OpKind;
use adtb::testing::{Knobs, Object, PageKind, Pid};
use adtb::{CallOptions, Error, FatalReason, Log, OpenOptions};
use adtb_sim::{Config, Match, Outcome, Plan, Sim, SimRuntime, Submitted};
use adtb_simkit::{api, open};
use adtb_testkit::profile::{assert_reached, every_case, spread};
use adtb_testkit::search::Files;
use adtb_testkit::{crash, process};

use super::unarmed::{DATA, FILE, LATE, LOG_DIR, fail, reads_of, storage};

const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Note = { id: Key notes, text: Text }
add relation notes : Note key id generate sequence
";
const NAMES: &str = "from u in users select u.name";
const DATABASE: &str = "the database";
const USERS: &str = "app::users.User";
const NOTES: &str = "app::notes.Note";
const PAGE: usize = 8192;

fn options() -> OpenOptions {
    OpenOptions {
        testing: Knobs::without_background_vacuum().with_segment_size(8192),
        ..open::options(2)
    }
}

/// Insert users and notes numbered `ids`, each acknowledged.
fn insert(db: &adtb::Database<SimRuntime>, ids: std::ops::Range<usize>) {
    let ids: Vec<usize> = ids.collect();
    for chunk in ids.chunks(8) {
        let users = chunk.iter().map(|n| name(*n));
        let users = users.map(|n| format!("insert users {{ name: \"{n}\" }}"));
        api::results(db, &users.collect::<Vec<_>>().join("\n"));
    }
    for n in ids.iter().step_by(16) {
        api::results(db, &format!("insert notes {{ text: \"{}\" }}", text(*n)));
    }
}

fn name(n: usize) -> String {
    format!("u{n}{}", "-".repeat(60))
}

fn text(n: usize) -> String {
    format!("n{n}{}", "x".repeat(5000))
}

const FIRST: usize = 80;
const ALL: usize = 160;

/// A database whose every page is on the device twice over.
struct Made {
    /// The files once the first rows were acknowledged and their pages written.
    before: Files,
    /// The files once every row was, the log since recycled into the page LSN map or not.
    after: Files,
}

fn made(recycled: bool) -> Made {
    let mut sim = Sim::new(7, Config::default());
    let mut session = |ids: std::ops::Range<usize>, recycle: bool| {
        process::run(&mut sim, |rt| {
            let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
            insert(&db, ids);
            api::results(&db, "vacuum users");
            api::results(&db, "vacuum notes");
            // Close the window of query statistics and open none, so the close writes no commit
            // past the recycle.
            api::results(&db, "set setting StatsWindow = { length: 0s }");
            db.testing().flush();
            db.testing().checkpoint();
            if recycle {
                assert!(db.testing().recycle_log() > 0, "the log is recycled");
            }
            db.close().expect("the database closes");
        });
        sim.files()
    };
    Made {
        before: session(0..FIRST, true),
        after: session(FIRST..ALL, recycled),
    }
}

/// What holds a page: the kind of page a dump may read, and what its damage quarantines.
type Place = (&'static str, &'static str);

/// Returns where each page of the data file of `files` lies.
fn places(files: &Files) -> BTreeMap<Pid, Place> {
    let mut sim = Sim::with_files(7, Config::default(), files.clone());
    let owned: BTreeMap<Pid, Place> = process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        let t = db.testing();
        let mut out = BTreeMap::new();
        for (what, relation, ctor) in [(USERS, "app::users", "User"), (NOTES, "app::notes", "Note")]
        {
            let heap = t.owned(t.heap(relation, ctor).unwrap()).unwrap();
            out.extend(heap.into_iter().map(|p| (p, ("heap", what))));
            let large = t.owned(t.large(relation, ctor).unwrap()).unwrap();
            out.extend(large.into_iter().map(|p| (p, ("large", what))));
        }
        for object in t.objects() {
            if matches!(object, Object::Index(_) | Object::HistoryIndex(_)) {
                let pages = t.pages(object).unwrap();
                out.extend(pages.into_iter().map(|p| (p, ("index", ""))));
            }
        }
        out.extend(
            t.root(Object::Sequences)
                .map(|p| (p, ("counters", DATABASE))),
        );
        db.close().expect("the database closes");
        out
    });
    let kind = |p: Pid| PageKind::from_u16(page::kind(DATA.page(files, p)));
    (2..(DATA.bytes(files).len() / PAGE) as u64)
        .map(Pid::from_raw)
        .filter_map(|p| {
            let place = match (owned.get(&p), kind(p)?) {
                (Some(("heap", what)), PageKind::FreeSpaceMap) => ("directory", *what),
                (Some(("heap", what)), PageKind::VisibilityMap) => ("visibility map", *what),
                (Some(place), _) => *place,
                (None, PageKind::CommitLog) => ("commit log", DATABASE),
                (None, PageKind::LsnMap) => ("LSN map", DATABASE),
                (None, PageKind::Quarantine) => ("marks", DATABASE),
                (None, PageKind::DamageList) => ("damage list", DATABASE),
                (None, _) => ("engine", DATABASE),
            };
            Some((p, place))
        })
        .collect()
}

/// A read an open makes, failed as the open arms.
#[derive(Clone, Debug)]
enum Cause {
    /// The op numbered `n` of those `ops` matches in the open.
    Log { ops: Ops, n: u64, op: Submitted },
    /// Every read of this page.
    Page(&'static str, Pid),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Ops {
    Listing,
    LogRead,
}

impl Ops {
    fn matched(self) -> Match {
        match self {
            Ops::Listing => Match::kind(OpKind::List).path(LOG_DIR),
            Ops::LogRead => Match::kind(OpKind::Read).prefixed(&format!("{LOG_DIR}/")),
        }
    }
}

impl Cause {
    fn name(&self) -> String {
        match self {
            Cause::Log { ops, .. } => format!("{ops:?}"),
            Cause::Page(what, _) => (*what).to_owned(),
        }
    }

    /// Return the plan of the open, arming `rt` for it.
    fn plan(&self, rt: &SimRuntime) -> Plan {
        match self {
            Cause::Log { ops, n, .. } => {
                rt.arm(ops.matched());
                Plan::new().at(*n, fail())
            }
            Cause::Page(_, pid) => Plan::new().rule(reads_of(*pid), fail()),
        }
    }

    /// Returns the plan failing the same read for good, and the failure naming it.
    fn lasting(&self) -> (Plan, Error) {
        let (ops, failure) = match self {
            Cause::Page(_, pid) => (
                reads_of(*pid),
                storage(&format!("page {} is unreadable", pid.get())),
            ),
            Cause::Log { ops, op, .. } => {
                let path = op.path().expect("a log op names its path");
                match ops {
                    Ops::Listing => (
                        ops.matched(),
                        storage(&format!(
                            "the log at `{LOG_DIR}` cannot be read: the device refused the operation"
                        )),
                    ),
                    Ops::LogRead => {
                        let at = op.offset().expect("a read has an offset");
                        let base = path
                            .strip_prefix(&format!("{LOG_DIR}/"))
                            .and_then(|name| u64::from_str_radix(name, 16).ok())
                            .expect("a segment's name is its first LSN");
                        (
                            Match::kind(OpKind::Read).path(path).covers(at),
                            storage(&format!(
                                "the log block holding LSN {} cannot be read",
                                base + at
                            )),
                        )
                    }
                }
            }
        };
        (Plan::new().rule(ops, fail()), failure)
    }
}

/// Run `body` on an open of `files` meeting `cause` that the failure leaves unarmed. Returns what
/// it returns and the files after, `None` when the open fails or serves.
fn unarmed<T>(
    files: &Files,
    cause: &Cause,
    body: impl FnOnce(&SimRuntime, &adtb::Database<SimRuntime>) -> T,
) -> Option<(T, Files)> {
    let mut sim = Sim::with_files(7, Config::default(), files.clone());
    let mut out = None;
    let mut opened = false;
    let run = |rt: SimRuntime| {
        rt.plan(cause.plan(&rt));
        let Ok(db) = open::open(&rt, FILE, &Log::new([APP]), &options()) else {
            return;
        };
        opened = true;
        rt.disarm();
        rt.plan(cause.lasting().0);
        let served = db.query_text(NAMES, &[], &CallOptions::default());
        if served.err() == Some(cause.lasting().1) {
            out = Some(body(&rt, &db));
        }
        rt.plan(Plan::new());
        db.close().expect("the database closes");
    };
    let outcome = crash::run_process(&mut sim, Box::new(run));
    assert!(
        outcome == Outcome::Finished || !opened,
        "{cause:?}: the opened process ends {outcome:?}"
    );
    Some((out?, sim.files()))
}

/// Returns, for each kind of read that can leave an open of `files` unarmed, the first one that
/// does and that a retry meets again. An open whose recovery cannot open a segment fails, and
/// every later reader uses the segments it opened.
fn causes(files: &Files, places: &BTreeMap<Pid, Place>) -> Vec<Cause> {
    let mut out = Vec::new();
    for ops in [Ops::Listing, Ops::LogRead] {
        let mut sim = Sim::with_files(7, Config::default(), files.clone());
        let entries = process::run(&mut sim, |rt| {
            let log = rt.logged(ops.matched());
            let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
            let entries = log.entries();
            db.close().expect("the database closes");
            entries
        });
        let entries = (0..).zip(entries);
        let mut each = entries.map(|(n, op)| Cause::Log { ops, n, op });
        out.extend(each.find(|c| unarmed(files, c, |_, _| ()).is_some()));
    }
    for what in ["LSN map", "damage list"] {
        let pages = places.iter().filter(|(_, (kind, _))| *kind == what);
        let mut each = pages.map(|(pid, _)| Cause::Page(what, *pid));
        out.extend(each.find(|c| unarmed(files, c, |_, _| ()).is_some()));
    }
    assert_eq!(
        4,
        out.len(),
        "each kind of read leaves an open unarmed: {out:?}"
    );
    out
}

/// Returns the entries of the dump `files` hold at `d`, but the manifest, by name.
fn dumped(files: &Files) -> BTreeMap<String, Vec<u8>> {
    files
        .iter()
        .filter_map(|(path, bytes)| Some((path.strip_prefix("d/")?.to_owned(), bytes.clone())))
        .filter(|(name, _)| name != "manifest")
        .collect()
}

fn dump(db: &adtb::Database<SimRuntime>) -> Result<(), Error> {
    db.query_text("dump to \"d\"", &[], &CallOptions::default())
        .map(drop)
}

/// Returns the dump of the sound database `files`, which holds every acknowledged row.
fn sound(files: &Files) -> BTreeMap<String, Vec<u8>> {
    let mut sim = Sim::with_files(7, Config::default(), files.clone());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        dump(&db).expect("a sound database dumps");
        db.close().expect("the database closes");
    });
    let out = dumped(&sim.files());
    for (relation, rows) in [
        (USERS, (0..ALL).map(name).collect::<Vec<_>>()),
        (
            NOTES,
            (0..FIRST)
                .step_by(16)
                .chain((FIRST..ALL).step_by(16))
                .map(text)
                .collect(),
        ),
    ] {
        let entry = String::from_utf8(out[&format!("data/{relation}.txt")].clone()).unwrap();
        let held: BTreeSet<&str> = entry.lines().filter_map(|l| l.split('"').nth(1)).collect();
        let rows: BTreeSet<&str> = rows.iter().map(String::as_str).collect();
        assert_eq!(
            rows, held,
            "{relation}: the sound dump holds what was acknowledged"
        );
    }
    out
}

/// Returns the image of page `pid` in `files`, zero past the end of the file.
fn held(files: &Files, pid: Pid) -> Vec<u8> {
    if DATA.bytes(files).len() > DATA.range(pid).start {
        DATA.page(files, pid).to_vec()
    } else {
        vec![0; PAGE]
    }
}

/// Returns the refusal of a call that meets damage of `what`.
fn quarantined(what: &str) -> Error {
    Error::Fatal {
        reason: FatalReason::Quarantined {
            what: what.to_owned(),
        },
    }
}

/// Returns `e` without the note that a mark is held in memory alone since the open read the page
/// `marks` unchecked.
fn unnoted(e: Error, marks: Pid) -> Error {
    let note = format!(
        " (the mark holds only in memory: page {} was loaded with no check of its LSN)",
        marks.get()
    );
    match e {
        Error::Fatal {
            reason: FatalReason::Quarantined { what },
        } => quarantined(what.strip_suffix(&note).unwrap_or(&what)),
        e => e,
    }
}

/// The kinds of page whose lost write a dump must have refused at least once under each cause.
const REFUSED: [&str; 7] = [
    "heap",
    "directory",
    "large",
    "commit log",
    "engine",
    "counters",
    "LSN map",
];

/// A database, each page that lost its last write put back in turn, and its sound dump.
struct World {
    made: Made,
    places: BTreeMap<Pid, Place>,
    whole: BTreeMap<String, Vec<u8>>,
    marks: Pid,
}

impl World {
    fn new(recycled: bool) -> World {
        let made = made(recycled);
        let places = places(&made.after);
        let marks = places.iter().find(|(_, (kind, _))| *kind == "marks");
        World {
            whole: sound(&made.after),
            marks: *marks.expect("the file has a page of marks").0,
            made,
            places,
        }
    }

    /// Returns the pages the second session wrote, by kind, at most `most` of each kind a dump
    /// must refuse and one of each other outside the deep tier.
    fn rewritten(&self, most: u64) -> BTreeMap<&'static str, Vec<Pid>> {
        let mut by_kind: BTreeMap<&str, Vec<Pid>> = BTreeMap::new();
        for (&pid, &(kind, _)) in &self.places {
            if held(&self.made.before, pid) != DATA.page(&self.made.after, pid) {
                by_kind.entry(kind).or_default().push(pid);
            }
        }
        for (kind, pids) in &mut by_kind {
            let most = match (every_case(), REFUSED.contains(kind)) {
                (true, _) => u64::MAX,
                (false, true) => most,
                (false, false) => 1,
            };
            *pids = spread(pids, most);
        }
        by_kind
    }

    /// Returns the files whose device lost the last write of `pid`.
    fn losing(&self, pid: Pid) -> Files {
        let mut files = self.made.after.clone();
        DATA.replace(&mut files, pid, &held(&self.made.before, pid));
        files
    }

    /// Returns the refusal naming what holds `pid`.
    fn refusal(&self, pid: Pid) -> Error {
        quarantined(self.places[&pid].1)
    }

    /// Return whether a dump that answered `made` and left `files` was refused, failing unless it
    /// holds every row or names what holds `pid` and leaves nothing.
    fn refused(&self, pid: Pid, made: Result<(), Error>, files: &Files, case: &str) -> bool {
        let left = dumped(files);
        let Err(e) = made else {
            assert_eq!(self.whole, left, "{case}: a dump lacks a write");
            return false;
        };
        assert_eq!(self.refusal(pid), unnoted(e, self.marks), "{case}");
        assert!(left.is_empty(), "{case}: a refused dump leaves {left:?}");
        true
    }
}

/// Dump the file of `world` that lost `pid` on an open `cause` leaves unarmed, while the read
/// still fails and once it serves, after a `verify` when `warm`. Returns whether the second was
/// refused and whether that `verify` answered, `None` when the open is not left unarmed.
fn dump_unarmed(world: &World, pid: Pid, cause: &Cause, warm: bool) -> Option<(bool, bool)> {
    let case = format!("{} {pid:?}: {cause:?}: warm {warm}", world.places[&pid].0);
    let mut verified = false;
    let (made, left) = unarmed(&world.losing(pid), cause, |rt, db| {
        let failed = unnoted(dump(db).expect_err(&case), world.marks);
        assert!(
            failed == cause.lasting().1 || failed == world.refusal(pid),
            "{case}: still failing: {failed:?}"
        );
        rt.plan(Plan::new());
        assert_eq!(storage(LATE), api::failure(db, NAMES), "{case}");
        if warm {
            let answer = db.query_text("verify", &[], &CallOptions::default());
            verified = answer.is_ok();
        }
        dump(db)
    })?;
    Some((world.refused(pid, made, &left, &case), verified))
}

#[test]
fn a_dump_on_an_unarmed_open_holds_every_acknowledged_row_or_names_what_lost_one() {
    crash::silence_fatal_panics();
    let mut refusals: BTreeMap<(&str, String), usize> = BTreeMap::new();
    let mut resident = 0;
    for recycled in [false, true] {
        let world = World::new(recycled);
        let causes = causes(&world.made.after, &world.places);
        for (kind, pids) in world.rewritten(6) {
            let others = causes.iter().filter(|c| c.name() != kind).count();
            let mut met = BTreeSet::new();
            for pid in pids {
                if !every_case() && met.len() == others {
                    break;
                }
                for (n, cause) in causes.iter().enumerate() {
                    if matches!(cause, Cause::Page(_, p) if *p == pid) {
                        continue;
                    }
                    let warm = (n % 2 == 0) == recycled;
                    let both = [warm, !warm];
                    for &warm in if every_case() { &both[..] } else { &both[..1] } {
                        let ran = dump_unarmed(&world, pid, cause, warm);
                        let (refused, verified) = ran.unwrap_or_default();
                        resident += usize::from(verified);
                        if refused {
                            *refusals.entry((kind, cause.name())).or_default() += 1;
                            met.insert(cause.name());
                        }
                    }
                }
            }
        }
    }
    println!("{refusals:?}, {resident} after a verify");
    for kind in REFUSED {
        // The file has one page of the map, which cannot be lost and unreadable at once.
        for cause in ["Listing", "LogRead", "LSN map", "damage list"] {
            if kind != cause {
                let n = refusals.get(&(kind, cause.to_owned())).copied();
                assert_reached(&format!("{kind} under {cause}"), n.unwrap_or(0), 1);
            }
        }
    }
    assert_reached("a dump after a verify read the pages", resident, 4);
}

/// Returns what a dump on an open of `files`, held quarantined whole, answers and the files after.
fn dump_held(files: Files, marks: Pid, case: &str) -> (Result<(), Error>, Files) {
    let mut sim = Sim::with_files(7, Config::default(), files);
    let made = process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        let refused = unnoted(api::failure(&db, NAMES), marks);
        assert_eq!(
            quarantined(DATABASE),
            refused,
            "{case}: the open is held whole"
        );
        let made = dump(&db);
        db.close().expect("the database closes");
        made
    });
    (made, sim.files())
}

/// A segment of the log gone, which no page this loses a write of last wrote in: the log still
/// proves a least LSN for every other page.
#[test]
fn a_dump_on_an_open_held_for_a_log_gap_checks_what_the_log_still_proves() {
    crash::silence_fatal_panics();
    let world = World::new(false);
    let segments: Vec<&String> = (world.made.after.keys())
        .filter(|path| path.starts_with(&format!("{LOG_DIR}/")))
        .collect();
    let gone = segments[segments.len() / 4];
    let base = gone.strip_prefix(&format!("{LOG_DIR}/")).unwrap();
    let base = u64::from_str_radix(base, 16).expect("a segment's name is its first LSN");
    let without = |mut files: Files| {
        files.remove(gone);
        files
    };
    let (made, left) = dump_held(without(world.made.after.clone()), world.marks, "sound");
    assert_eq!(Ok(()), made, "every page is sound");
    assert_eq!(world.whole, dumped(&left), "every page is sound");
    let mut refusals: BTreeMap<&str, usize> = BTreeMap::new();
    for (kind, pids) in world.rewritten(3) {
        for pid in pids {
            let last = page::lsn(DATA.page(&world.made.after, pid)).get();
            if (base..base + 8192).contains(&last) {
                continue;
            }
            let case = format!("{kind} {pid:?}, {gone} gone");
            let (made, left) = dump_held(without(world.losing(pid)), world.marks, &case);
            if world.refused(pid, made, &left, &case) {
                *refusals.entry(kind).or_default() += 1;
            }
        }
    }
    println!("{refusals:?}");
    for kind in REFUSED {
        assert_reached(kind, refusals.get(kind).copied().unwrap_or(0), 1);
    }
}

#[test]
fn a_dump_on_an_open_held_for_a_damaged_page_of_the_lsn_map_is_refused() {
    crash::silence_fatal_panics();
    let world = World::new(true);
    let maps = world
        .places
        .iter()
        .filter(|(_, (kind, _))| *kind == "LSN map");
    let maps: Vec<Pid> = maps.map(|(pid, _)| *pid).collect();
    assert_reached("a page of the map", maps.len(), 1);
    for pid in maps {
        let mut files = world.made.after.clone();
        DATA.flip(&mut files, pid, PAGE / 2);
        let (made, left) = dump_held(files, world.marks, "the map");
        assert!(world.refused(pid, made, &left, "the map"), "{pid:?}");
    }
}

//! Each API entry with a read the device refuses at each file and page it reads: the caller is
//! told a typed failure naming the page or file, or the entry reports the page as damage.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Mutex;

use adtb_sim::{Action, Config, Match, Plan, Sim, SimRuntime};
use adtb_testkit::damage::DataFile;
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, count, draw_until, every_case, spread};
use adtb_testkit::refused_as;
use adtb_testkit::search::Files;

use adtb::runtime::{IoError, OpKind};
use adtb::testing::{Knobs, Plant};
use adtb::{
    ArchiveTarget, CallOptions, Database, Error, FatalReason, Log, OpenError, OpenOptions,
    RestorePoint, TxnCallOptions, TxnOptions, restore_in,
};
use adtb_simkit::api;
use adtb_simkit::open;
use adtb_store::storage::{BackupError, PageKind, Pid, Quarantine, kind, read_manifest};

const FILE: &str = "entry.adt";
const PAGE: usize = 8192;
const ARCHIVE: &str = "bk";
const SECOND: &str = "bk2";
const COPY: &str = "copy.adt";
const SEED: u64 = 5;
const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
  index (name)
";

/// The reads of each entry a default run fails.
const READS: u64 = 3;

/// The pages the pool holds changed when the last verify began.
static CHANGED: Mutex<BTreeSet<Pid>> = Mutex::new(BTreeSet::new());
/// The pages of the heap of `users` in the file [`seeded`] returns.
static USERS: Mutex<BTreeSet<Pid>> = Mutex::new(BTreeSet::new());

/// A call a client makes that reads a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Entry {
    Open,
    Call,
    Commit,
    Verify,
    Backup,
    Dump,
    /// A dump of the database marked quarantined whole.
    DumpWhole,
    Restore,
}

impl Entry {
    /// Returns every entry, in the order of their declaration.
    fn every() -> Vec<Entry> {
        std::iter::successors(Some(Entry::Open), |e| match e {
            Entry::Open => Some(Entry::Call),
            Entry::Call => Some(Entry::Commit),
            Entry::Commit => Some(Entry::Verify),
            Entry::Verify => Some(Entry::Backup),
            Entry::Backup => Some(Entry::Dump),
            Entry::Dump => Some(Entry::DumpWhole),
            Entry::DumpWhole => Some(Entry::Restore),
            Entry::Restore => None,
        })
        .collect()
    }

    /// Returns the reads of the files the entry is for.
    fn reads(self) -> Match {
        match self {
            Entry::Restore => Match::kind(OpKind::Read).prefixed(ARCHIVE),
            Entry::Open
            | Entry::Call
            | Entry::Commit
            | Entry::Verify
            | Entry::Backup
            | Entry::Dump
            | Entry::DumpWhole => Match::kind(OpKind::Read).path(FILE),
        }
    }
}

/// What a caller was told.
#[derive(Debug, PartialEq)]
enum Told {
    Open(std::io::ErrorKind, String),
    Refused(Error),
}

impl fmt::Display for Told {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Told::Open(_, text) => f.write_str(text),
            Told::Refused(e) => write!(f, "{e}"),
        }
    }
}

/// What an entry that finished reported of the damage it met.
#[derive(Debug, PartialEq)]
enum Reported {
    Nothing,
    /// The `where`, up to its first `;`, of each checksum finding `verify` answered, or of each
    /// structure finding of an open.
    Findings(Vec<String>),
    /// The pages a backup's manifest records as damaged.
    Damaged(Vec<Pid>),
}

fn log() -> Log {
    Log::new([APP])
}

/// Returns the options of an open that starts no work of its own, whose reads in an entry's window
/// would not be the entry's.
fn options() -> OpenOptions {
    OpenOptions {
        create: None,
        testing: Knobs::without_own_work(),
        ..open::options(2)
    }
}

fn insert(id: i64) -> String {
    format!(r#"insert users {{ id: users.key({id}), name: "user {id}" }}"#)
}

/// Returns a file of 40 users, closed cleanly, with a backup of it in [`ARCHIVE`], keeping the
/// pages of the heap of `users` in [`USERS`].
fn seeded() -> Files {
    let mut sim = Sim::new(SEED, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &log(), &open::options(2));
        for id in 0..40 {
            api::results(&db, &insert(id));
        }
        api::results(&db, &format!("backup to \"{ARCHIVE}\""));
        let t = db.testing();
        let heap = t.heap("app::users", "User").unwrap();
        *USERS.lock().unwrap() = t.owned(heap).unwrap().into_iter().collect();
        db.close().unwrap();
    });
    sim.files()
}

/// Returns the `where` of each finding of `db` of constructor `ctor`, up to its first `;`.
fn findings(db: &Database<SimRuntime>, ctor: &str) -> Reported {
    let text = format!("from f in sys::verify_findings.{ctor} select f.where");
    let found = api::query(db, &text).into_iter().map(|f| {
        let f = f.trim_matches('"');
        f.split_once(';').map_or(f, |(f, _)| f).to_owned()
    });
    match Vec::from_iter(found) {
        found if found.is_empty() => Reported::Nothing,
        found => Reported::Findings(found),
    }
}

/// Run `entry` on `rt`, calling `window` with `true` where the entry begins and `false` where it
/// ends. Returns what it reported, or what its caller was told.
fn run(entry: Entry, rt: &SimRuntime, window: &dyn Fn(bool)) -> Result<Reported, Told> {
    let refused = Told::Refused;
    let within = |body: &dyn Fn() -> Result<Reported, Told>| {
        window(true);
        let told = body();
        window(false);
        told
    };
    let call = |db: &Database<SimRuntime>, text: &str| {
        db.query_text(text, &[], &CallOptions::default())
            .map(|_| Reported::Nothing)
            .map_err(refused)
    };
    match entry {
        Entry::Open => {
            window(true);
            let db = match open::open(rt, FILE, &log(), &options()) {
                Ok(db) => db,
                Err(OpenError::Io(e)) => {
                    window(false);
                    return Err(Told::Open(e.kind(), e.to_string()));
                }
                Err(e) => panic!("the open is told {e:?}"),
            };
            window(false);
            call(&db, "from u in users select u.id")?;
            Ok(findings(&db, "Structure"))
        }
        Entry::Call => {
            let db = open::opened(rt, FILE, &log(), &options());
            within(&|| call(&db, &insert(100)))
        }
        Entry::Commit => {
            let db = open::opened(rt, FILE, &log(), &options());
            within(&|| {
                let mut t = db.begin(&TxnOptions::default()).map_err(refused)?;
                t.query_text(&insert(100), &[], &TxnCallOptions::default())
                    .map_err(refused)?;
                t.commit(None).map(|_| Reported::Nothing).map_err(refused)
            })
        }
        Entry::Verify => {
            let db = open::opened(rt, FILE, &log(), &options());
            api::results(&db, &insert(100));
            *CHANGED.lock().unwrap() = db.testing().probe().dirty().into_keys().collect();
            within(&|| db.verify(None).map(|_| Reported::Nothing).map_err(refused))?;
            Ok(findings(&db, "Checksum"))
        }
        Entry::Backup => {
            let db = open::opened(rt, FILE, &log(), &options());
            let made = within(&|| call(&db, &format!("backup to \"{SECOND}\"")));
            let manifest = read_manifest(rt, SECOND).map(|(m, _)| m.damaged);
            match made {
                Err(told) => {
                    let absent = Err(BackupError::Absent(SECOND.to_owned()));
                    assert_eq!(absent, manifest, "a failed backup writes no manifest");
                    Err(told)
                }
                Ok(_) => Ok(Reported::Damaged(manifest.unwrap())),
            }
        }
        Entry::Dump => {
            let db = open::opened(rt, FILE, &log(), &options());
            within(&|| call(&db, "dump to \"d\""))
        }
        Entry::DumpWhole => {
            let db = open::opened(rt, FILE, &log(), &options());
            db.testing()
                .plant(Plant::Mark(Quarantine::Database))
                .unwrap();
            within(&|| call(&db, "dump to \"d\""))
        }
        Entry::Restore => within(&|| {
            let archive = ArchiveTarget::path(ARCHIVE).unwrap();
            restore_in(rt.clone(), &archive, COPY, RestorePoint::Latest, &options())
                .map(|_| Reported::Nothing)
                .map_err(refused)
        }),
    }
}

fn sim(files: &Files) -> Sim {
    Sim::with_files(SEED, Config::default(), files.clone())
}

/// Returns each file and offset `entry` reads between its start and its end.
fn reads_of(files: &Files, entry: Entry) -> Vec<(String, u64)> {
    let mut sim = sim(files);
    let logged = Mutex::new(None);
    let read = Mutex::new(BTreeSet::new());
    process::run(&mut sim, |rt| {
        let window = |open: bool| {
            let mut logged = logged.lock().unwrap();
            if open {
                *logged = Some(rt.logged(entry.reads()));
            } else if let Some(log) = logged.take() {
                let ops = log.entries();
                let ops = ops
                    .iter()
                    .filter_map(|op| Some((op.path()?.to_owned(), op.offset()?)));
                read.lock().unwrap().extend(ops);
            }
        };
        run(entry, &rt, &window).unwrap();
    });
    read.into_inner().unwrap().into_iter().collect()
}

/// Returns what `entry` reported, or what its caller was told, when every read of `path` covering
/// `at` fails between its start and its end.
fn failed_at(files: &Files, entry: Entry, path: &str, at: u64) -> Result<Reported, Told> {
    let mut sim = sim(files);
    process::run(&mut sim, |rt| {
        let window = |open: bool| {
            let mut plan = Plan::new();
            if open {
                let refused = Match::kind(OpKind::Read).path(path).covers(at);
                plan = plan.rule(refused, Action::Fail(IoError::Failed));
            }
            rt.plan(plan);
        };
        run(entry, &rt, &window)
    })
}

/// Returns the kind of page `pid` of [`FILE`] in `files`.
fn kind_of(files: &Files, pid: Pid) -> Option<PageKind> {
    let data = DataFile::new(FILE, PAGE);
    data.bytes(files)
        .get(data.range(pid))
        .and_then(|page| PageKind::from_u16(kind(page)))
}

fn storage(detail: String) -> (Told, String) {
    let reason = format!("fatal: storage failure: {detail}");
    let told = Told::Refused(Error::Fatal {
        reason: FatalReason::Storage { detail },
    });
    (told, reason)
}

/// Returns the failure the caller of `entry` is told when the read of `path` at `at`, a page of
/// kind `kind`, fails, and its text. An open past an unreadable damage list page reads pages it
/// cannot check: a call on it, arming once the page reads, is refused until the next open.
fn expected(entry: Entry, path: &str, at: u64, kind: Option<PageKind>) -> (Told, String) {
    let page = at / PAGE as u64;
    let unreadable = format!("page {page} is unreadable");
    match entry {
        Entry::Open if kind == Some(PageKind::DamageList) => storage(
            "this open read pages it could not check, so the database must be reopened".to_owned(),
        ),
        Entry::Open => (
            Told::Open(std::io::ErrorKind::Other, unreadable.clone()),
            unreadable,
        ),
        Entry::Restore => storage(format!("`{path}`: the device refused the operation")),
        Entry::Call
        | Entry::Commit
        | Entry::Verify
        | Entry::Backup
        | Entry::Dump
        | Entry::DumpWhole => storage(unreadable),
    }
}

/// Returns what `entry` reports when it finishes past an unreadable page `on`, with its kind, or
/// past a read of no page.
fn reported(entry: Entry, on: Option<(Pid, PageKind)>) -> Reported {
    let pid = on.map(|(pid, _)| pid);
    match entry {
        Entry::Open if on.is_some_and(|(_, kind)| kind == PageKind::Lives) => Reported::Findings(
            Vec::from_iter(pid.map(|pid| format!("page {} is unreadable", pid.get()))),
        ),
        Entry::Backup => Reported::Damaged(pid.into_iter().collect()),
        Entry::Open
        | Entry::Call
        | Entry::Commit
        | Entry::Verify
        | Entry::Dump
        | Entry::DumpWhole
        | Entry::Restore => Reported::Nothing,
    }
}

/// Returns whether `entry` may finish past an unreadable page of kind `kind`: a backup copies
/// damaged a page of a kind a relation holds that no walk of what holds a page
/// reads, whose damage quarantines only that relation in the copy, and one of the list of the log's
/// lives, whose damage quarantines nothing, and the rest go on past a
/// header copy the other copy stands in for, a free space or visibility map page, and an
/// allocation bitmap page, whose pages count as allocated. An open also goes on past a page of the
/// list of the log's lives.
fn finishes_past(entry: Entry, kind: Option<PageKind>) -> bool {
    match entry {
        Entry::Backup => matches!(
            kind,
            None | Some(
                PageKind::HeapFixed
                    | PageKind::HeapSlotted
                    | PageKind::IndexLeaf
                    | PageKind::HashBucket
                    | PageKind::Lives
            )
        ),
        Entry::Open if kind == Some(PageKind::Lives) => true,
        Entry::Open
        | Entry::Call
        | Entry::Commit
        | Entry::Verify
        | Entry::Dump
        | Entry::DumpWhole => matches!(
            kind,
            None | Some(
                PageKind::FreeSpaceMap | PageKind::VisibilityMap | PageKind::AllocationBitmap
            )
        ),
        Entry::Restore => false,
    }
}

#[test]
fn every_entry_refused_a_read_is_told_a_typed_failure_naming_the_page_or_reports_it() {
    let files = seeded();
    let (mut whole, mut walked, mut changed) = (0, 0, 0);
    let mut unexpected = Vec::new();
    for entry in Entry::every() {
        let read = reads_of(&files, entry);
        let every: Vec<usize> = (0..read.len()).collect();
        let of_pages = |keep: &dyn Fn(Pid) -> bool| -> Vec<usize> {
            let pid = |i: usize| Pid::from_raw(read[i].1 / PAGE as u64);
            (every.iter().copied())
                .filter(|&i| read[i].0 == FILE && keep(pid(i)))
                .collect()
        };
        let walk = of_pages(&|p| entry == Entry::Backup && walk_reads(kind_of(&files, p)));
        let users = USERS.lock().unwrap().clone();
        let past = of_pages(&|p| entry == Entry::Backup && users.contains(&p));
        let dirty = CHANGED.lock().unwrap().clone();
        let of_dirty = of_pages(&|p| entry == Entry::Verify && dirty.contains(&p));
        let picked = |most: u64| -> BTreeSet<usize> {
            if every_case() {
                every.iter().copied().collect()
            } else {
                (spread(&every, most).into_iter())
                    .chain(spread(&walk, most))
                    .chain(spread(&past, most))
                    .chain(spread(&of_dirty, most))
                    .collect()
            }
        };
        let kept = picked(count(READS));
        let more: Vec<usize> = picked(READS).difference(&kept).copied().collect();
        let by_finish = finishes_past(entry, Some(PageKind::HeapSlotted));
        let mut named = 0;
        draw_until(kept, more, &mut |i| {
            let (path, at) = &read[i];
            let pid = Pid::from_raw(at / PAGE as u64);
            let what = format!("{entry:?} failing the read of {path} at {at}");
            let page = (path == FILE).then(|| kind_of(&files, pid)).flatten();
            match failed_at(&files, entry, path, *at) {
                Ok(got) => {
                    if !finishes_past(entry, page) {
                        unexpected.push(format!("{what}: finished past {page:?}"));
                    }
                    let want = reported(entry, page.map(|kind| (pid, kind)));
                    if want != got {
                        unexpected.push(format!("{what}, page {page:?}: {got:?}, not {want:?}"));
                    }
                    named += usize::from(by_finish);
                }
                told => {
                    let (want, reason) = expected(entry, path, *at, page);
                    if told.as_ref().err() == Some(&want) {
                        refused_as(told, &want, &reason);
                        named += usize::from(!by_finish);
                        changed += usize::from(of_dirty.contains(&i));
                        if entry == Entry::Backup {
                            whole += 1;
                            walked += usize::from(walk_reads(page));
                        }
                    } else {
                        unexpected.push(format!("{what}: {told:?}"));
                    }
                }
            }
            named == 0
                || entry == Entry::Backup && (whole == 0 || walked == 0)
                || entry == Entry::Verify && changed < 2
        });
        assert_eq!(Vec::<String>::new(), unexpected);
        assert_reached(
            &format!("{entry:?} told or reporting a failed read by name"),
            named,
            1,
        );
    }
    assert_reached(
        "a backup refused a page the copy's open would quarantine it by",
        whole,
        1,
    );
    assert_reached(
        "a backup refused a page of a relation that the walk of its holders reads",
        walked,
        1,
    );
    assert_reached(
        "a verify refused the read of a page held changed",
        changed,
        2,
    );
}

/// Returns whether a page of kind `kind` is one a relation holds that the walk of what holds a
/// page reads: a heap's directory and visibility map, and an index's inner node.
fn walk_reads(kind: Option<PageKind>) -> bool {
    matches!(
        kind,
        Some(PageKind::FreeSpaceMap | PageKind::VisibilityMap | PageKind::IndexInner)
    )
}

/// Returns what `entry` reported, or what its caller was told, when every listing of the log's
/// directory fails between its start and its end, and how many listings failed.
fn unlisted(files: &Files, entry: Entry) -> (Result<Reported, Told>, usize) {
    let mut sim = sim(files);
    let failed = Mutex::new(None);
    let told = process::run(&mut sim, |rt| {
        let window = |open: bool| {
            let mut plan = Plan::new();
            if open {
                let lists = Match::kind(OpKind::List).path(&format!("{FILE}-log"));
                *failed.lock().unwrap() = Some(rt.logged(lists.clone()));
                plan = plan.rule(lists, Action::Fail(IoError::Failed));
            }
            rt.plan(plan);
        };
        run(entry, &rt, &window)
    });
    let failed = failed.into_inner().unwrap().map_or(0, |log| log.len());
    (told, failed)
}

#[test]
fn every_entry_refused_the_listing_of_the_log_is_told_a_failure_naming_its_directory() {
    let files = seeded();
    let dir = format!("{FILE}-log");
    let named = format!("the log at `{dir}` cannot be read: the device refused the operation");
    let mut listed = BTreeSet::new();
    for entry in Entry::every() {
        let (told, failed) = unlisted(&files, entry);
        if failed == 0 {
            assert_eq!(Ok(reported(entry, None)), told, "{entry:?} lists no log");
            continue;
        }
        listed.insert(entry);
        let (want, reason) = match entry {
            Entry::Open => (
                Told::Open(std::io::ErrorKind::Other, named.clone()),
                named.clone(),
            ),
            Entry::Backup => storage(format!("`{dir}`: the device refused the operation")),
            Entry::Call
            | Entry::Commit
            | Entry::Verify
            | Entry::Dump
            | Entry::DumpWhole
            | Entry::Restore => storage(named.clone()),
        };
        refused_as(told, &want, &reason);
    }
    let every = BTreeSet::from([Entry::Open, Entry::Verify, Entry::Backup]);
    assert!(
        listed.is_superset(&every),
        "the entries that list the log: {listed:?}"
    );
}

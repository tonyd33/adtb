//! The background scrub: one thread per engine that reads every page of the file over each
//! `ScrubInterval`, without a call touching them.

use adtb::testing::{
    Knobs, Object, PageKind, Pid, Plant, Quarantine, Site, page::FIRST_EDITABLE, page::HEADER_LEN,
};
use adtb_testkit::process;
use adtb_testkit::process::finished;
use adtb_testkit::scratch::Scratch;
use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use adtb::runtime::{Clock, IoError, OpKind, Runtime, Threads};
use adtb::{
    CreateOptions, Database, Error, FatalReason, Log, OpenOptions, RejectReason, RetryReason,
};
use adtb_sim::{Action, Config, Match, OpLog, Outcome, Plan, Sim, SimRuntime, Submitted};
use adtb_simkit::api;
use adtb_simkit::open;
use adtb_testkit::common;
use adtb_testkit::damage::DataFile;
use adtb_testkit::profile;

const FILE: &str = "scrub.adt";
const PAGE: usize = 8192;
const DATA: DataFile = DataFile::new(FILE, PAGE);
const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Other = { id: Key others }
add relation others : Other key id generate sequence
";
const USERS: &str = "from u in users select u.id";
const OTHERS: &str = "from o in others select o.id";
const FINDINGS: &str = "from f in sys::verify_findings select f";
const JOBS: &str = "from j in sys::jobs select j";

type Files = BTreeMap<String, Vec<u8>>;

fn app() -> Log {
    Log::new([APP])
}

fn unvacuumed() -> OpenOptions {
    OpenOptions {
        testing: Knobs::without_background_vacuum(),
        ..open::options(2)
    }
}

fn nap(rt: &SimRuntime, d: Duration) {
    common::sleep(rt, d);
}

fn set_interval(db: &Database<SimRuntime>, every: &str) {
    api::results(
        db,
        &format!("set setting ScrubInterval = {{ every: {every} }}"),
    );
}

fn set_io(db: &Database<SimRuntime>, io: &str) {
    api::results(
        db,
        &format!("set setting VacuumBudget = {{ io: {io}, cpu: 1.0 }}"),
    );
}

fn insert(db: &Database<SimRuntime>, from: i64, to: i64) {
    for i in from..to {
        api::results(
            db,
            &format!(r#"insert users {{ id: users.key({i}), name: "user" }}"#),
        );
    }
}

fn users_page<R: Runtime>(db: &Database<R>) -> Pid {
    let t = db.testing();
    let pages = t
        .pages(t.heap("app::users", "User").expect("the heap"))
        .expect("its pages");
    *pages.last().expect("a heap has a page")
}

fn last_page(rt: &SimRuntime) -> Pid {
    let mut io = rt.io();
    let (_, len) = common::open(rt, &mut io, FILE, false).expect("the file");
    Pid::from_raw(len / PAGE as u64 - 1)
}

/// Flip a byte of the file's copy of `page`, as the device might, with no call of the engine.
fn rot(rt: &SimRuntime, page: Pid) {
    let mut io = rt.io();
    let (file, _) = common::open(rt, &mut io, FILE, false).expect("the file");
    let at = DATA.range(page).start as u64;
    let mut bytes = common::read(rt, &mut io, file, at, PAGE).expect("the page");
    bytes[300] ^= 0x10;
    common::write(rt, &mut io, file, at, &bytes).expect("the write");
}

fn flush<R: Runtime>(db: &Database<R>) {
    db.testing().flush();
    db.testing().checkpoint();
}

fn found(db: &Database<SimRuntime>) -> Vec<String> {
    api::sorted(api::result(db, FINDINGS))
}

/// Returns the findings but the row naming the mark of `users`, failing unless that row is there
/// and alone among the rows naming a mark.
fn found_marking_users(db: &Database<SimRuntime>) -> Vec<String> {
    let (marks, rows) = marks_apart(found(db));
    assert_eq!(vec![USERS_MARKED], marks, "{rows:?}");
    rows
}

/// Fail unless `rows` are the findings of rot on `page` of `users`: one `Checksum` row naming the
/// page and the row naming the mark of `users`.
fn users_rot(rows: Vec<String>, page: Pid) {
    let (marks, rest) = marks_apart(rows);
    assert_eq!(vec![USERS_MARKED], marks, "{rest:?}");
    let [row] = &rest[..] else { panic!("{rest:?}") };
    assert!(
        row.starts_with("Checksum {") && row.contains(&format!("page {}", page.get())),
        "{row}"
    );
}

/// Returns the `where` of each row of `rows` an open keeps for an object quarantined, and the
/// other rows.
pub(super) fn marks_apart(rows: Vec<String>) -> (Vec<String>, Vec<String>) {
    let marked = |r: &String| r.starts_with("Structure {") && r.ends_with(" is quarantined\" }");
    let (marks, rest): (Vec<_>, Vec<_>) = rows.into_iter().partition(marked);
    let at = |r: &String| {
        r.split_once("where: \"")
            .map(|(_, w)| w.replace("\" }", ""))
    };
    (marks.iter().filter_map(at).collect(), rest)
}

/// The `where` of the row an open keeps for the mark of `users`.
const USERS_MARKED: &str = "app::users.User is quarantined";

fn quarantined<T: std::fmt::Debug>(got: Result<T, Error>) -> String {
    match got {
        Err(Error::Fatal {
            reason: FatalReason::Quarantined { what },
        }) => what,
        other => panic!("not Quarantined: {other:?}"),
    }
}

fn reads(db: &Database<SimRuntime>, text: &str) -> Result<Vec<adtb::DynRows>, Error> {
    db.query_text(text, &[], &adtb::CallOptions::default())
        .map(|r| r.items)
}

/// Returns a closed database file with `users` rows and the given settings, and a page of `users`.
fn seeded(seed: u64, users: i64, settings: &[(&str, &str)]) -> (Files, Pid) {
    let mut sim = Sim::new(seed, Config::default());
    let mut page = None;
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        for (every, io) in settings {
            set_interval(&db, every);
            set_io(&db, io);
        }
        insert(&db, 0, users);
        page = Some(users_page(&db));
        db.close().expect("the close");
    });
    (sim.files(), page.expect("the page"))
}

#[test]
fn rot_is_found_and_marked_within_an_interval_with_no_call_touching_it() {
    let mut sim = Sim::new(1, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        set_interval(&db, "Some { value: 1h }");
        insert(&db, 0, 5);
        flush(&db);
        let page = users_page(&db);
        rot(&rt, page);
        assert_eq!(Vec::<String>::new(), found(&db), "no pass has run yet");
        nap(&rt, Duration::from_secs(3600 + 60));
        users_rot(found(&db), page);
        assert!(quarantined(reads(&db, USERS)).contains("users"));
        reads(&db, OTHERS).expect("what does not hold the page still reads");
    });
}

#[test]
fn rot_on_a_page_the_pool_holds_is_found_from_the_file() {
    let mut sim = Sim::new(2, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        set_interval(&db, "Some { value: 1h }");
        insert(&db, 0, 5);
        flush(&db);
        api::query(&db, USERS);
        let page = users_page(&db);
        rot(&rt, page);
        api::query(&db, USERS);
        nap(&rt, Duration::from_secs(3600 + 60));
        users_rot(found(&db), page);
    });
}

#[test]
fn a_lost_write_is_a_stale_page_finding() {
    let (older, page) = seeded(3, 3, &[("Some { value: 1h }", "0.1")]);
    let mut sim = Sim::with_files(3, Config::default(), older.clone());
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        api::results(
            &db,
            r#"update u in users where key u == users.key(1) set User { u with name: "newer" }"#,
        );
        db.close().expect("the close");
    });
    let mut files = sim.files();
    DATA.replace(&mut files, page, DATA.page(&older, page));
    let mut sim = Sim::with_files(3, Config::default(), files);
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        nap(&rt, Duration::from_secs(3600 + 60));
        let rows = found(&db);
        assert!(rows.iter().any(|r| r.starts_with("StalePage")), "{rows:?}");
    });
}

/// A read a pass of the scrub makes: of the data file at an offset, of a segment of the log at
/// an offset, or the listing of the log's directory.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ScrubRead {
    Data(u64),
    Log(String, u64),
    Listing,
}

impl ScrubRead {
    /// Returns every op of this read.
    fn ops(&self) -> Match {
        match self {
            ScrubRead::Data(at) => Match::kind(OpKind::Read).path(FILE).covers(*at),
            ScrubRead::Log(path, at) => Match::kind(OpKind::Read).path(path).covers(*at),
            ScrubRead::Listing => Match::kind(OpKind::List).path(&format!("{FILE}-log")),
        }
    }
}

/// Returns each read `ops` holds of the data file, the log and its directory.
fn scrub_reads(ops: &OpLog) -> BTreeSet<ScrubRead> {
    let segment = format!("{FILE}-log/");
    let read = |op: &Submitted| match (op.kind(), op.path(), op.offset()) {
        (OpKind::List, _, _) => Some(ScrubRead::Listing),
        (OpKind::Read, Some(FILE), Some(at)) => Some(ScrubRead::Data(at)),
        (OpKind::Read, Some(p), Some(at)) if p.starts_with(&segment) => {
            Some(ScrubRead::Log(p.to_owned(), at))
        }
        _ => None,
    };
    ops.entries().iter().filter_map(read).collect()
}

/// What a database saw of a pass whose reads of one target the device failed: the reads of that
/// pass, how many ops failed, the rows of `sys::verify_findings` and the marks after it and after
/// the next pass, and how many reads of the target the next pass made.
struct Failed {
    reads: BTreeSet<ScrubRead>,
    failed: usize,
    after: (Vec<String>, BTreeSet<Quarantine>),
    next: (Vec<String>, BTreeSet<Quarantine>),
    again: usize,
}

/// Run on `files` the pass of the scrub after the one due at open, every op of `failed` failing
/// in it, and one more pass.
fn scrubbed_failing(files: &Files, failed: Option<&ScrubRead>) -> Failed {
    let mut sim = Sim::with_files(61, Config::default(), files.clone());
    let mut out = None;
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        let seen = |db: &Database<SimRuntime>| (found(db), db.testing().probe().marks());
        nap(&rt, Duration::from_secs(3700));
        assert_eq!(
            Some(None),
            db.testing().scrub(),
            "the pass due at open ended"
        );
        let ops = Match::any_of([
            Match::kind(OpKind::Read).path(FILE),
            Match::kind(OpKind::Read).prefixed(&format!("{FILE}-log/")),
            Match::kind(OpKind::List).path(&format!("{FILE}-log")),
        ]);
        let pass = rt.logged(ops);
        let refused = failed.map(|f| rt.logged(f.ops()));
        if let Some(f) = failed {
            rt.plan(Plan::new().rule(f.ops(), Action::Fail(IoError::Failed)));
        }
        nap(&rt, Duration::from_secs(3700));
        rt.plan(Plan::new());
        let reads = scrub_reads(&pass);
        let after = seen(&db);
        let again = failed.map(|f| rt.logged(f.ops()));
        nap(&rt, Duration::from_secs(3700));
        let again = again.map_or(0, |r| r.len());
        out = Some(Failed {
            reads,
            failed: refused.map_or(0, |r| r.len()),
            after,
            next: seen(&db),
            again,
        });
        db.close().expect("the close");
    });
    out.expect("the run")
}

/// Returns what `read` reads: a data page, a block of the log or the listing of its directory.
fn read_kind(read: &ScrubRead) -> &'static str {
    match read {
        ScrubRead::Data(_) => "a data page",
        ScrubRead::Log(..) => "a block of the log",
        ScrubRead::Listing => "the listing of the log",
    }
}

/// A read the device fails in a pass of the scrub, of a data page, a block of the log or the
/// listing of its directory, is no finding and marks nothing, and the next pass reads it again.
/// Space: every read of a pass after the first under `deep`, else the ends and middle of the reads
/// of each kind.
#[test]
fn a_read_the_device_fails_in_a_scrub_is_no_finding_marks_nothing_and_is_read_again_next_pass() {
    let (files, _) = seeded(61, 5, &[("Some { value: 1h }", "1.0")]);
    let clean = scrubbed_failing(&files, None);
    let none = (Vec::<String>::new(), BTreeSet::new());
    assert_eq!((&none, &none), (&clean.after, &clean.next), "a sound file");
    let mut kinds: BTreeMap<&str, Vec<&ScrubRead>> = BTreeMap::new();
    for read in &clean.reads {
        kinds.entry(read_kind(read)).or_default().push(read);
    }
    for (kind, all) in &kinds {
        let picked = if profile::every_case() {
            all.clone()
        } else {
            profile::spread(all, profile::count(3))
        };
        let mut struck = 0;
        for read in picked {
            let got = scrubbed_failing(&files, Some(read));
            assert_eq!((&none, &none), (&got.after, &got.next), "{read:?}");
            assert!(got.again > 0, "{read:?} read again by the next pass");
            struck += usize::from(got.failed > 0);
        }
        println!("{kind}: {} reads, {struck} failed", all.len());
        profile::assert_reached(&format!("a failed read of {kind}"), struck, 1);
    }
    let every = [
        "a data page",
        "a block of the log",
        "the listing of the log",
    ];
    for kind in every {
        assert!(kinds.contains_key(kind), "{kind} among {:?}", kinds.keys());
    }
}

#[test]
fn a_second_pass_duplicates_no_row_and_a_healed_scope_is_left_to_its_own_run() {
    let mut sim = Sim::new(4, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        set_interval(&db, "Some { value: 10min }");
        insert(&db, 0, 5);
        flush(&db);
        rot(&rt, users_page(&db));
        nap(&rt, Duration::from_secs(660));
        let once = found(&db);
        assert_eq!(1, found_marking_users(&db).len(), "{once:?}");
        nap(&rt, Duration::from_secs(1800));
        assert_eq!(once, found(&db), "later passes keep the row as it is");
        let by_verify = api::printed(db.verify(None).expect("the run"));
        assert!(!by_verify.is_empty());
        nap(&rt, Duration::from_secs(1800));
        let rows = found(&db);
        assert_eq!(
            once.len() + by_verify.len(),
            rows.len(),
            "each run replaces only its own scope: {rows:?}"
        );
        api::printed(db.verify(None).expect("the run"));
        assert_eq!(once.len() + by_verify.len(), found(&db).len());
    });
}

#[test]
fn findings_of_a_scrub_are_kept_across_a_reopen_with_no_second_row() {
    let (files, page) = seeded(5, 5, &[("Some { value: 10min }", "0.1")]);
    let mut sim = Sim::with_files(5, Config::default(), files);
    let mut before = Vec::new();
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        rot(&rt, page);
        nap(&rt, Duration::from_secs(660));
        before = found_marking_users(&db);
        assert_eq!(1, before.len(), "{before:?}");
        db.close().expect("the close");
    });
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        let marked = (vec![USERS_MARKED.to_owned()], before.clone());
        assert_eq!(marked, marks_apart(found(&db)), "the row is kept");
        nap(&rt, Duration::from_secs(1800));
        let after = marks_apart(found(&db));
        assert_eq!(marked, after, "the pass after a reopen adds no row");
    });
}

#[test]
fn a_full_pass_drops_a_row_it_no_longer_finds() {
    let (files, page) = seeded(16, 5, &[("Some { value: 10min }", "1.0")]);
    let clean = files.clone();
    let mut sim = Sim::with_files(16, Config::default(), files);
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        rot(&rt, page);
        nap(&rt, Duration::from_secs(660));
        assert_eq!(1, found_marking_users(&db).len());
        db.close().expect("the close");
    });
    let mut sim = Sim::with_files(16, Config::default(), sim.files());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        let (marks, rows) = marks_apart(found(&db));
        assert_eq!(vec![USERS_MARKED], marks);
        assert_eq!(1, rows.len(), "the row outlives the reopen");
        let t = db.testing();
        let from = t
            .plant(Plant::Orphan {
                kind: PageKind::HeapSlotted,
                owner: 0,
            })
            .unwrap()
            .page()
            .unwrap();
        t.plant(Plant::Write {
            page: from,
            at: FIRST_EDITABLE,
            bytes: DATA.page(&clean, page)[FIRST_EDITABLE..].to_vec(),
        })
        .unwrap();
        t.plant(Plant::Replace { page, from }).unwrap();
        nap(&rt, Duration::from_secs(660));
        let marked = (vec![USERS_MARKED.to_owned()], Vec::new());
        assert_eq!(marked, marks_apart(found(&db)), "the page reads clean now");
    });
}

#[test]
fn a_pass_resumed_after_a_restart_keeps_what_its_first_part_found() {
    let (mut rotted, page) = seeded(17, 5, &[("Some { value: 1h }", "0.00001")]);
    DATA.flip(&mut rotted, page, 300 - HEADER_LEN);
    let crash = time_cursor_passes(17, &rotted, page) + Duration::from_secs(1);
    let mut sim = Sim::with_files(17, Config::default(), rotted);
    sim.crash_at(adtb::runtime::Instant::from_nanos(crash.as_nanos() as u64));
    let outcome = sim.run(|rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        loop {
            nap(&rt, Duration::from_secs(60));
            db.testing().scrub();
        }
    });
    assert_eq!(Outcome::Crashed, outcome);
    let mut sim = Sim::with_files(17, Config::default(), sim.files());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        let (marks, before) = marks_apart(found(&db));
        assert_eq!(vec![USERS_MARKED], marks);
        assert_eq!(1, before.len(), "the row was kept: {before:?}");
        let resumed = db.testing().scrub().flatten().expect("an unfinished pass");
        assert!(resumed > page, "the page lies behind the cursor");
        set_io(&db, "1.0");
        nap(&rt, Duration::from_secs(30));
        assert_eq!(None, db.testing().scrub().flatten(), "the pass has ended");
        let after = marks_apart(found(&db)).1;
        assert_eq!(before, after, "the rest of the pass does not drop it");
    });
}

#[test]
fn a_database_marked_whole_writes_nothing_past_the_mark() {
    let mut sim = Sim::new(6, Config::default());
    let mut marks_page = None;
    let mut status_page = None;
    let mut held = 0;
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        set_interval(&db, "Some { value: 10min }");
        insert(&db, 0, 3);
        let status = db
            .testing()
            .plant(Plant::Orphan {
                kind: PageKind::HeapSlotted,
                owner: 7,
            })
            .expect("a page no relation holds")
            .page()
            .unwrap();
        flush(&db);
        marks_page = Some(db.testing().root(Object::Marks).unwrap());
        status_page = Some(status);
        rot(&rt, status);
        nap(&rt, Duration::from_secs(660));
        assert!(
            db.testing().probe().marked(Quarantine::Database),
            "the page no relation holds marks the database"
        );
        held = db.testing().held_findings().len();
        assert_eq!(
            1, held,
            "the finding alone, held in memory with no failed write"
        );
    });
    let marked = sim.files();
    let status = status_page.expect("the page");
    let mut users = None;
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        users = Some(users_page(&db));
        let probe = db.testing().probe();
        let commits = probe.logged_commits();
        let marks_before = probe.marks();
        rot(&rt, users_page(&db));
        nap(&rt, Duration::from_secs(3600));
        assert!(
            db.testing().held_findings().len() >= 2,
            "another pass finds them both"
        );
        assert_eq!(
            BTreeSet::from([Quarantine::Database]),
            marks_before,
            "the whole mark"
        );
        assert_eq!(marks_before, probe.marks(), "no mark past the whole mark");
        assert_eq!(
            commits,
            probe.logged_commits(),
            "no log batch past the mark"
        );
    });
    let later = sim.files();
    let rotted = [status.get(), users.expect("the page").get()];
    let marks = marks_page.expect("the page");
    for (n, (a, b)) in marked[FILE]
        .chunks(PAGE)
        .zip(later[FILE].chunks(PAGE))
        .enumerate()
    {
        if n > 1 && !rotted.contains(&(n as u64)) {
            assert!(
                a == b,
                "page {n} changed past the mark, the marks are {marks:?}"
            );
        }
    }
}

/// Returns the simulated time at which a pass over `files` first saves a cursor past `page`.
fn time_cursor_passes(seed: u64, files: &Files, page: Pid) -> Duration {
    let mut sim = Sim::with_files(seed, Config::default(), files.clone());
    let mut at = None;
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        while at.is_none() {
            nap(&rt, Duration::from_secs(60));
            if db.testing().scrub().flatten().is_some_and(|p| p > page) {
                at = Some(rt.now());
            }
        }
    });
    Duration::from_nanos(at.expect("the cursor passed it").as_nanos())
}

/// Returns `files` with users from `from` to `to` added, a hundred to a transaction, and the
/// first page of their heap with the last page of the file.
fn grown(seed: u64, files: Files, from: i64, to: i64) -> (Files, Pid, Pid) {
    let mut sim = Sim::with_files(seed, Config::default(), files);
    let mut out = None;
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        for chunk in (from..to).collect::<Vec<_>>().chunks(100) {
            let text: String = chunk
                .iter()
                .map(|i| format!("insert users {{ id: users.key({i}), name: \"user\" }}\n"))
                .collect();
            api::results(&db, &text);
        }
        let t = db.testing();
        let pages = t.pages(t.heap("app::users", "User").unwrap()).unwrap();
        db.close().expect("the close");
        out = Some((pages[0], last_page(&rt)));
    });
    let (page, last) = out.expect("the file");
    (sim.files(), page, last)
}

#[test]
fn a_restart_in_the_middle_of_a_pass_resumes_at_or_before_and_finds_rot_behind_it() {
    let (files, _) = seeded(7, 5, &[("Some { value: 1h }", "0.0001")]);
    let (files, page, last) = grown(7, files, 5, 4000);
    assert!(
        last.get() - page.get() >= 30,
        "{page:?} lies well inside a file ending at {last:?}"
    );
    let crash = time_cursor_passes(7, &files, page) + Duration::from_secs(1);
    let mut sim = Sim::with_files(7, Config::default(), files);
    let mut saved = None;
    sim.crash_at(adtb::runtime::Instant::from_nanos(crash.as_nanos() as u64));
    let outcome = sim.run(|rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        loop {
            nap(&rt, Duration::from_secs(60));
            saved = db.testing().scrub().flatten().or(saved);
        }
    });
    assert_eq!(Outcome::Crashed, outcome);
    let saved = saved.expect("a long pass saves its cursor while it runs");
    let mut files = sim.files();
    DATA.flip(&mut files, page, 300 - HEADER_LEN);
    let mut sim = Sim::with_files(7, Config::default(), files);
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        let resumed = db
            .testing()
            .scrub()
            .expect("the cursor is in the file")
            .expect("the pass is unfinished");
        assert!(
            resumed >= saved,
            "a cursor saved stays saved: {resumed:?} {saved:?}"
        );
        assert!(resumed > page, "the rot lies behind the cursor");
        set_io(&db, "1.0");
        nap(&rt, Duration::from_secs(10));
        assert_eq!(
            Vec::<String>::new(),
            marks_apart(found(&db)).1,
            "this pass is past the page"
        );
        nap(&rt, Duration::from_secs(3700));
        let rows = found(&db);
        assert!(
            rows.iter()
                .any(|r| r.contains(&format!("page {}", page.get()))),
            "the next pass finds it: {rows:?}"
        );
    });
}

#[test]
fn short_opens_complete_a_pass() {
    let (files, _) = seeded(8, 5, &[("Some { value: 1h }", "0.1")]);
    let mut sim = Sim::with_files(8, Config::default(), files);
    finished(&mut sim, |rt| nap(&rt, Duration::from_secs(3700)));
    let mut seen = Vec::new();
    while !seen.iter().any(Option::is_none) {
        assert!(seen.len() < 30, "no pass ended: {seen:?}");
        finished(&mut sim, |rt| {
            let db = open::opened(&rt, FILE, &app(), &unvacuumed());
            nap(&rt, Duration::from_secs(1));
            db.close().expect("the close");
        });
        finished(&mut sim, |rt| {
            let db = open::opened(&rt, FILE, &app(), &unvacuumed());
            seen.push(db.testing().scrub().flatten());
            db.close().expect("the close");
        });
    }
    assert!(
        seen.len() > 1,
        "one open does not finish the pass: {seen:?}"
    );
    let moving: Vec<Pid> = seen.iter().flatten().copied().collect();
    assert!(moving.is_sorted(), "the cursor moves on: {moving:?}");
}

/// A pass due when the file opens checks its pages against what the open read of the retained
/// log: from the open's end to the pass's end the log is read no more.
#[test]
fn a_pass_due_at_open_reads_no_log_past_the_opens_reading() {
    let (files, _) = seeded(13, 5, &[("Some { value: 1h }", "0")]);
    let mut sim = Sim::with_files(13, Config::default(), files);
    finished(&mut sim, |rt| {
        nap(&rt, Duration::from_secs(3700));
        let log = rt.logged(Match::kind(OpKind::Read).prefixed(&format!("{FILE}-log/")));
        let data = rt.logged(Match::kind(OpKind::Read).path(FILE));
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        assert_eq!(None, db.testing().scrub(), "no pass ran before");
        let (opened, read) = (log.len(), data.len());
        set_io(&db, "1.0");
        for _ in 0..120 {
            if db.testing().scrub() == Some(None) {
                break;
            }
            nap(&rt, Duration::from_secs(60));
        }
        assert_eq!(Some(None), db.testing().scrub(), "the pass ended");
        assert_eq!(opened, log.len(), "reads of the log since the open");
        let pages = data.len() - read;
        profile::assert_reached("data pages the pass read", pages, 1);
        db.close().expect("the close");
    });
}

#[test]
fn a_scrub_set_to_none_reads_nothing_until_it_is_set_again() {
    let mut sim = Sim::new(9, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        set_interval(&db, "None");
        insert(&db, 0, 5);
        flush(&db);
        rot(&rt, users_page(&db));
        nap(&rt, Duration::from_secs(30 * 24 * 3600));
        assert_eq!(Vec::<String>::new(), found(&db), "no scrub runs under None");
        set_interval(&db, "Some { value: 1min }");
        nap(&rt, Duration::from_secs(120));
        assert_eq!(1, found_marking_users(&db).len(), "back on with no reopen");
        set_interval(&db, "None");
        nap(&rt, Duration::from_secs(10));
        assert_eq!(Vec::<String>::new(), api::query(&db, JOBS));
    });
}

#[test]
fn a_file_opened_under_none_starts_no_worker_until_the_setting_changes() {
    let (files, page) = seeded(10, 5, &[("None", "0.1")]);
    let mut sim = Sim::with_files(10, Config::default(), files);
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        rot(&rt, page);
        nap(&rt, Duration::from_secs(3600));
        assert_eq!(Vec::<String>::new(), found(&db));
        set_interval(&db, "Some { value: 1s }");
        nap(&rt, Duration::from_secs(60));
        assert_eq!(1, found_marking_users(&db).len());
    });
}

#[test]
fn a_shorter_interval_wakes_a_sleeping_worker() {
    let mut sim = Sim::new(11, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        insert(&db, 0, 5);
        flush(&db);
        rot(&rt, users_page(&db));
        nap(&rt, Duration::from_secs(60));
        assert_eq!(
            Vec::<String>::new(),
            found(&db),
            "seven days have not passed"
        );
        set_interval(&db, "Some { value: 1s }");
        nap(&rt, Duration::from_secs(60));
        assert_eq!(1, found_marking_users(&db).len());
    });
}

#[test]
fn a_job_row_shows_only_while_a_pass_runs() {
    let mut sim = Sim::new(12, Config::default());
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        set_io(&db, "0.001");
        set_interval(&db, "Some { value: 1h }");
        assert_eq!(
            Vec::<String>::new(),
            api::query(&db, JOBS),
            "between passes"
        );
        nap(&rt, Duration::from_secs(3600 + 1));
        let rows = api::query(&db, JOBS);
        assert_eq!(1, rows.len(), "{rows:?}");
        assert!(rows[0].contains("Verify"), "{rows:?}");
        assert!(rows[0].contains("scrub"), "{rows:?}");
        set_io(&db, "1.0");
        nap(&rt, Duration::from_secs(1800));
        assert_eq!(
            Vec::<String>::new(),
            api::query(&db, JOBS),
            "after the pass"
        );
    });
}

/// Returns the wall instant, in microseconds, the running job started at, if one runs.
fn job_started(db: &Database<SimRuntime>) -> Option<i64> {
    let mut rows = api::result(db, "from j in sys::jobs select j.started");
    rows.next().map(|v| match v.expect("a row") {
        adtb::Value::Instant(us) => us,
        other => panic!("started is an instant: {other:?}"),
    })
}

/// Returns the time a pass of the file of `seeded` takes at budget `io`, from its job's start to
/// the end of the job, and how many pages the file has.
fn pass_time(io: &str) -> (Duration, u64) {
    let (files, _) = seeded(13, 5, &[("Some { value: 1h }", io)]);
    let mut sim = Sim::with_files(13, Config::default(), files);
    let mut out = None;
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        nap(&rt, Duration::from_secs(3599));
        let started = loop {
            if let Some(us) = job_started(&db) {
                break us;
            }
            nap(&rt, Duration::from_millis(20));
        };
        while job_started(&db).is_some() {
            nap(&rt, Duration::from_millis(1));
        }
        let ended = rt.wall().duration_since(std::time::UNIX_EPOCH).unwrap();
        out = Some((
            ended - Duration::from_micros(started as u64),
            last_page(&rt).get() + 1 - Pid::FIRST_DATA.get(),
        ));
    });
    out.expect("the pass ended")
}

#[test]
fn the_budget_holds_on_the_simulated_clock() {
    let (fast, pages) = pass_time("1.0");
    let (slow, _) = pass_time("0.05");
    assert!(
        slow.as_secs_f64() >= fast.as_secs_f64() * 15.0,
        "reading {pages} pages: {slow:?} at 5% and {fast:?} at 100%"
    );
    assert!(
        slow.as_secs_f64() <= fast.as_secs_f64() * 30.0,
        "the pace follows the time spent reading: {slow:?} at 5% and {fast:?} at 100%"
    );
}

#[test]
fn a_process_ending_with_the_worker_asleep_does_not_move_the_clock() {
    let mut sim = Sim::new(14, Config::default());
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        nap(&rt, Duration::from_secs(1));
        db.close().expect("the close");
    });
    assert!(
        sim.now().as_nanos() < Duration::from_secs(3600).as_nanos() as u64,
        "{:?}",
        sim.now()
    );
}

#[test]
fn a_saved_cursor_of_an_idle_database_writes_nothing_on_close() {
    let (files, _) = seeded(15, 2, &[]);
    let mut sim = Sim::with_files(15, Config::default(), files);
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        assert_eq!(None, db.testing().scrub());
        db.close().expect("the close");
    });
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        assert_eq!(None, db.testing().scrub(), "nothing has run to save");
        db.close().expect("the close");
    });
}

fn scratch(name: &str) -> Scratch {
    Scratch::new("scrub", name)
}

fn host_options() -> OpenOptions {
    OpenOptions {
        create: Some(CreateOptions::default()),
        workers: Some(2),
        testing: Knobs::without_background_vacuum(),
        ..OpenOptions::default()
    }
}

fn text(db: &Database, query: &str) -> Vec<String> {
    let mut out = db
        .query_text(query, &[], &adtb::CallOptions::default())
        .unwrap_or_else(|e| panic!("`{query}` fails: {e:?}"));
    if out.items.is_empty() {
        return Vec::new();
    }
    let rows = out.items.remove(0);
    let form = rows.form().clone();
    rows.map(|r| adtb_lang::textual::print(&r.expect("a row"), &form).expect("a row prints"))
        .collect()
}

/// How long a test on a real file sleeps between looks at the background worker.
const WORKER_POLL: Duration = Duration::from_millis(5);

/// How many looks a test on a real file takes at the background worker before it fails: a
/// minute of sleep at the least.
const WORKER_LOOKS: u32 = 12_000;

/// Returns the first value `poll` gives, sleeping [`WORKER_POLL`] between looks. Fail naming
/// `what` after [`WORKER_LOOKS`] looks.
fn awaited<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    for _ in 0..WORKER_LOOKS {
        if let Some(v) = poll() {
            return v;
        }
        std::thread::sleep(WORKER_POLL);
    }
    panic!("{what} within {WORKER_LOOKS} looks {WORKER_POLL:?} apart");
}

#[test]
fn a_real_file_rots_and_the_worker_finds_it() {
    let dir = scratch("rot");
    let path = dir.join("db");
    let db = Database::open(&path, &app(), &host_options()).expect("the file opens");
    text(&db, r#"insert users { id: users.key(1), name: "a" }"#);
    text(&db, "set setting VacuumBudget = { io: 1.0, cpu: 1.0 }");
    flush(&db);
    let page = users_page(&db);
    let at = DATA.range(page).start;
    let mut bytes = std::fs::read(&path).expect("the file");
    bytes[at + 300] ^= 0x10;
    std::fs::write(&path, &bytes).expect("the rot");
    text(
        &db,
        "set setting ScrubInterval = { every: Some { value: 1ms } }",
    );
    let rows = awaited("the worker keeps a row beside the mark", || {
        let rows = text(&db, FINDINGS);
        (rows.len() > 1).then_some(rows)
    });
    users_rot(rows, page);
}

#[test]
fn a_dropped_database_releases_a_real_file_while_the_worker_runs() {
    let dir = scratch("drop");
    let path = dir.join("db");
    for round in 0..profile::deep(2) {
        let db = Database::open(&path, &app(), &host_options())
            .unwrap_or_else(|e| panic!("round {round}: {e:?}"));
        text(
            &db,
            "set setting ScrubInterval = { every: Some { value: 0s } }",
        );
        text(&db, "set setting VacuumBudget = { io: 1.0, cpu: 1.0 }");
        std::thread::sleep(Duration::from_millis(2));
        drop(db);
    }
}

/// Run `query` on `db`, counting it in `done` when it succeeds. Assert that it fails only to
/// serialize, or with `refused`.
fn attempt(db: &Database, query: &str, refused: Option<&Error>, done: &AtomicU64) {
    match db.query_text(query, &[], &adtb::CallOptions::default()) {
        Ok(_) => {
            done.fetch_add(1, Ordering::Relaxed);
        }
        Err(Error::Retry {
            reason: RetryReason::Serialization { .. },
        }) => {}
        Err(e) => assert_eq!(refused, Some(&e), "`{query}` fails"),
    }
}

/// The flag the writers watch, set when dropped, a failed assertion's unwinding included.
struct Stopping<'a>(&'a AtomicBool);

impl Drop for Stopping<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[test]
fn scrubbing_under_real_writers_finds_nothing() {
    let dir = scratch("stress");
    let path = dir.join("db");
    let small_pool = OpenOptions {
        pool_bytes: Some(32 * PAGE as u64),
        ..host_options()
    };
    let db = Database::open(&path, &app(), &small_pool).expect("the file opens");
    text(&db, "set setting VacuumBudget = { io: 1.0, cpu: 1.0 }");
    text(
        &db,
        "set setting ScrubInterval = { every: Some { value: 0s } }",
    );
    let stop = AtomicBool::new(false);
    let writes = AtomicU64::new(0);
    std::thread::scope(|scope| {
        let stopping = Stopping(&stop);
        for w in 0..3i64 {
            let (db, stop, writes) = (&db, &stop, &writes);
            scope.spawn(move || {
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    let key = w * 1_000_000 + i % 100;
                    let name = "x".repeat(usize::try_from(i % 40).expect("small") * 100);
                    let taken = Error::Rejected {
                        reason: RejectReason::KeyViolation {
                            relation: "app::users".to_owned(),
                            key: format!("users.key({key})"),
                        },
                    };
                    attempt(
                        db,
                        &format!(r#"insert users {{ id: users.key({key}), name: "{name}" }}"#),
                        Some(&taken),
                        writes,
                    );
                    attempt(
                        db,
                        &format!(
                            r#"update u in users where key u == users.key({key}) set User {{ u with name: "y" }}"#
                        ),
                        None,
                        writes,
                    );
                    if i % 3 == 0 {
                        attempt(
                            db,
                            &format!("delete u in users where key u == users.key({key})"),
                            None,
                            writes,
                        );
                    }
                    i += 1;
                }
            });
        }
        let mut round = 0;
        while round < profile::deep(8) || writes.load(Ordering::Relaxed) < profile::deep(101) {
            attempt(&db, "vacuum users", None, &writes);
            attempt(&db, "reindex users", None, &writes);
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(Vec::<String>::new(), text(&db, FINDINGS), "round {round}");
            round += 1;
        }
        drop(stopping);
    });
    let writes = usize::try_from(writes.load(Ordering::Relaxed)).expect("a count of writes");
    profile::assert_reached(
        "a write beside the scrub",
        writes,
        profile::deep(101) as usize,
    );
    awaited("the worker ends a pass", || db.testing().scrub());
    assert_eq!(Vec::<String>::new(), text(&db, FINDINGS));
}

#[test]
#[should_panic(expected = "deadlock")]
fn a_parked_thread_beside_an_open_database_is_a_deadlock() {
    let mut sim = Sim::new(40, Config::default());
    sim.run(|rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        rt.park();
        drop(db);
    });
}

#[test]
fn a_database_never_closed_does_not_move_the_clock_at_the_end() {
    let mut sim = Sim::new(41, Config::default());
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        nap(&rt, Duration::from_secs(1));
        std::mem::forget(db);
    });
    assert!(
        sim.now().as_nanos() < Duration::from_secs(3600).as_nanos() as u64,
        "{:?}",
        sim.now()
    );
}

/// Returns whether a pass is running.
fn in_pass(db: &Database<SimRuntime>) -> bool {
    !api::sorted(api::result(db, JOBS)).is_empty()
}

#[test]
fn a_pass_reading_an_old_log_does_not_refuse_a_page_healed_since() {
    let key = |db: &Database<SimRuntime>| {
        let t = db.testing();
        t.root(t.index("app::users", "key id").expect("the key index"))
            .unwrap()
    };
    let mut root = None;
    let mut sim = Sim::new(42, Config::default());
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        set_interval(&db, "None");
        insert(&db, 0, 3);
        root = Some(key(&db));
        db.close().expect("the close");
    });
    let root = root.expect("the root");
    let older = sim.files();
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        insert(&db, 3, 4);
        db.close().expect("the close");
    });
    let mut files = sim.files();
    DATA.replace(&mut files, root, DATA.page(&older, root));
    let mut sim = Sim::with_files(42, Config::default(), files);
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        let refused = api::failure(&db, r#"insert users { id: users.key(4), name: "user" }"#);
        let what = "app::users key id".to_owned();
        let reason = FatalReason::Quarantined { what };
        assert_eq!(Error::Fatal { reason }, refused);
        flush(&db);
        set_io(&db, "0.00001");
        set_interval(&db, "Some { value: 0s }");
        while !in_pass(&db) {
            nap(&rt, Duration::from_millis(1));
        }
        api::results(&db, "verify");
        assert!(
            found(&db).iter().any(|r| r.starts_with("StalePage")),
            "verify finds the lost write"
        );
        assert!(!db.testing().probe().marks().is_empty(), "the mark");
        api::results(&db, "reindex users");
        for _ in 0..1000 {
            if db.testing().probe().marks().is_empty() {
                break;
            }
            nap(&rt, Duration::from_millis(10));
        }
        assert_eq!(
            BTreeSet::new(),
            db.testing().probe().marks(),
            "the rebuild released the index"
        );
        assert!(
            db.testing().scrub().flatten().is_none_or(|p| p <= root),
            "the pass has not passed the root yet"
        );
        set_interval(&db, "Some { value: 1h }");
        set_io(&db, "1.0");
        nap(&rt, Duration::from_secs(10));
        assert_eq!(Some(None), db.testing().scrub(), "the pass reached its end");
        assert_eq!(
            BTreeSet::new(),
            db.testing().probe().marks(),
            "no pass marks the page reindex healed"
        );
        assert!(!db.testing().probe().refusals().contains_key(&root));
        api::results(&db, "verify");
        assert_eq!(Vec::<String>::new(), found(&db));
    });
}

#[test]
fn rot_on_a_free_page_is_no_finding() {
    let mut sim = Sim::new(43, Config::default());
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        set_interval(&db, "Some { value: 10min }");
        let t = db.testing();
        let page = t
            .plant(Plant::Orphan {
                kind: PageKind::HeapSlotted,
                owner: 7,
            })
            .expect("a page")
            .page()
            .unwrap();
        t.plant(Plant::Free(page)).expect("the free");
        flush(&db);
        rot(&rt, page);
        nap(&rt, Duration::from_secs(1300));
        assert_eq!(Vec::<String>::new(), db.testing().held_findings());
        assert_eq!(BTreeSet::new(), t.probe().marks());
    });
}

#[test]
fn rot_on_a_free_page_then_reused_is_no_finding_and_no_mark() {
    for seed in 44..48 {
        let mut sim = Sim::new(seed, Config::default());
        finished(&mut sim, |rt| {
            let db = open::opened(&rt, FILE, &app(), &unvacuumed());
            set_interval(&db, "None");
            let t = db.testing();
            let page = t
                .plant(Plant::Orphan {
                    kind: PageKind::HeapSlotted,
                    owner: 7,
                })
                .expect("a page")
                .page()
                .unwrap();
            t.plant(Plant::Free(page)).expect("the free");
            flush(&db);
            rot(&rt, page);
            let mut next = 0;
            while !t.allocated().expect("the bitmap").contains(&page) {
                insert(&db, next, next + 1);
                next += 1;
                assert!(next < 1000, "seed {seed}: no insert reused page {page:?}");
            }
            set_interval(&db, "Some { value: 0s }");
            set_io(&db, "1.0");
            nap(&rt, Duration::from_secs(1));
            assert_eq!(
                Vec::<String>::new(),
                db.testing().held_findings(),
                "seed {seed}"
            );
            assert_eq!(BTreeSet::new(), t.probe().marks(), "seed {seed}");
            assert_eq!(
                next,
                api::sorted(api::result(&db, USERS)).len() as i64,
                "seed {seed}"
            );
        });
    }
}

#[test]
fn a_budget_too_small_to_compute_waits_and_rechecks() {
    for (seed, io) in [(48, "1e-300"), (52, "1e-20")] {
        let mut sim = Sim::new(seed, Config::default());
        finished(&mut sim, |rt| {
            let db = open::opened(&rt, FILE, &app(), &unvacuumed());
            insert(&db, 0, 3);
            set_interval(&db, "Some { value: 1min }");
            set_io(&db, io);
            nap(&rt, Duration::from_secs(600));
            assert_eq!(
                3,
                api::sorted(api::result(&db, USERS)).len(),
                "{io}: the engine runs"
            );
            let held = db.testing().held_findings();
            assert_eq!(Vec::<String>::new(), held, "{io}: {:?}", found(&db));
            set_io(&db, "1.0");
            nap(&rt, Duration::from_secs(120));
            assert_eq!(
                Some(None),
                db.testing().scrub(),
                "{io}: a larger budget finishes the pass"
            );
        });
    }
}

#[test]
fn a_budget_too_small_to_compute_reads_little() {
    let mut sim = Sim::new(49, Config::default());
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        set_io(&db, "1e-300");
        set_interval(&db, "Some { value: 1h }");
        nap(&rt, Duration::from_secs(3 * 3600 + 600));
        let saved = db.testing().scrub().flatten();
        assert!(
            saved.is_none_or(|p| p.get() <= Pid::FIRST_DATA.get() + 3),
            "one page each hour: {saved:?}"
        );
    });
}

#[test]
fn a_panic_in_the_workers_read_ends_the_run_with_no_call_after_it() {
    let mut sim = Sim::new(50, Config::default());
    let after = AtomicBool::new(false);
    let run = catch_unwind(AssertUnwindSafe(|| {
        sim.run(|rt| {
            let db = open::opened(&rt, FILE, &app(), &unvacuumed());
            insert(&db, 0, 3);
            set_interval(&db, "Some { value: 0s }");
            db.testing()
                .plant(Plant::Panic {
                    site: Site::BackgroundRead,
                    message: "boom".into(),
                })
                .unwrap();
            nap(&rt, Duration::from_secs(1));
            after.store(true, Ordering::Relaxed);
        })
    }));
    let payload = run.expect_err("the panic ends the run");
    assert_eq!(
        Some("boom".to_owned()),
        adtb::testing::panic_text(&*payload)
    );
    assert!(!after.load(Ordering::Relaxed), "a call ran past the panic");
}

/// A panic in the worker's write of a finding, after the mark its page sets holds in the file,
/// ends the run with no call after it, and the next open has a finding naming the mark.
#[test]
fn a_panic_between_a_mark_and_its_finding_ends_the_run_and_the_next_open_names_the_mark() {
    let mut sim = Sim::new(53, Config::default());
    let after = AtomicBool::new(false);
    let run = catch_unwind(AssertUnwindSafe(|| {
        sim.run(|rt| {
            let db = open::opened(&rt, FILE, &app(), &unvacuumed());
            set_interval(&db, "Some { value: 1h }");
            insert(&db, 0, 3);
            flush(&db);
            rot(&rt, users_page(&db));
            db.testing()
                .plant(Plant::Panic {
                    site: Site::KeptWrite,
                    message: "halfway".into(),
                })
                .unwrap();
            nap(&rt, Duration::from_secs(24 * 3600));
            after.store(true, Ordering::Relaxed);
        })
    }));
    let payload = run.expect_err("the panic ends the run");
    assert_eq!(
        Some("halfway".to_owned()),
        adtb::testing::panic_text(&*payload)
    );
    assert!(!after.load(Ordering::Relaxed), "a call ran past the panic");
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &app(), &unvacuumed());
        let marked = (vec![USERS_MARKED.to_owned()], Vec::new());
        let open = "the open names the mark the panic left with no row";
        assert_eq!(marked, marks_apart(found(&db)), "{open}");
        nap(&rt, Duration::from_secs(3600 + 60));
        let pass = "recovery restored the page, so the pass finds nothing";
        assert_eq!(marked, marks_apart(found(&db)), "{pass}");
        assert!(quarantined(reads(&db, USERS)).contains("users"));
        reads(&db, OTHERS).expect("what the mark does not cover still reads");
    });
}

#[test]
fn a_real_file_scrubs_under_a_tiny_budget_and_serves_calls() {
    let dir = scratch("survive");
    let path = dir.join("db");
    let db = Database::open(&path, &app(), &host_options()).expect("the file opens");
    text(&db, "set setting VacuumBudget = { io: 1e-300, cpu: 1.0 }");
    text(
        &db,
        "set setting ScrubInterval = { every: Some { value: 0s } }",
    );
    while text(&db, JOBS).is_empty() {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(Vec::<String>::new(), text(&db, FINDINGS));
    text(&db, r#"insert users { id: users.key(1), name: "n" }"#);
    db.close().expect("the close");
}

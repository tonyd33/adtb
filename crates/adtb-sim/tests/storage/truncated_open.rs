//! Opening a file cut short: open returns on every length, and what the lost pages held is refused.

use adtb_testkit::scratch::Scratch;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use adtb::key::Tid;
use adtb::runtime::{Clock, Runtime, Threads};
use adtb::testing::{Failed, Pid, Plant, Quarantine, page::HEADER_LEN};
use adtb::{CallOptions, CreateOptions, Database, Error, FatalReason, Log, OpenError, OpenOptions};
use adtb_sim::{Config, Outcome, Sim, SimRuntime};
use adtb_simkit::api;
use adtb_simkit::open;
use adtb_testkit::common;
use adtb_testkit::damage::{DataFile, Files};
use adtb_testkit::process::finished;
use adtb_testkit::profile::{assert_reached, deep, every_case, sweep};

const FILE: &str = "truncated_open.adt";
const PAGE: usize = 8192;
const SECTOR: usize = 512;
const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Note = { id: I64 }
add relation notes : Note key id
";
const SELECT: &str = "from u in users select u.id";
const INSERT: &str = r#"insert users { id: users.key(9), name: "x" }"#;
const ROW: &str = "users.key(1)";

const DATA: DataFile = DataFile::new(FILE, PAGE);

struct Seeded {
    files: Files,
    roles: Pid,
    users: Pid,
}

#[derive(Debug)]
struct Opened {
    marks: BTreeSet<Quarantine>,
    select: Result<Vec<String>, Error>,
    verify: Vec<String>,
    insert: Result<(), Error>,
}

fn seeded() -> Seeded {
    let mut sim = Sim::new(1, Config::default());
    let mut pages = None;
    finished(&mut sim, |rt| {
        let db = open::open(&rt, FILE, &Log::new([APP]), &open::options(2)).unwrap();
        // A commit to `notes`, and the seal of its ledger entry within the second after, give the
        // heap of `Commit` rows and the ledger's heaps their first pages before the users'.
        api::results(&db, "insert notes { id: 1 }");
        common::sleep(&rt, &mut rt.io(), Duration::from_millis(1100));
        api::results(&db, r#"insert users { id: users.key(1), name: "a" }"#);
        let t = db.testing();
        let first = |relation, ctor| t.pages(t.heap(relation, ctor).unwrap()).unwrap()[0];
        pages = Some((first("catalog::roles", "Role"), first("app::users", "User")));
        db.close().unwrap();
    });
    let (roles, users) = pages.unwrap();
    Seeded {
        files: sim.files(),
        roles,
        users,
    }
}

/// Returns a copy of `files` that `change` has changed.
fn changed(files: &Files, change: impl FnOnce(&mut Files)) -> Files {
    let mut files = files.clone();
    change(&mut files);
    files
}

fn call(db: &Database<SimRuntime>) -> Opened {
    let none = CallOptions::default();
    let select = db
        .query_text(SELECT, &[], &none)
        .map(|mut r| api::printed(r.items.remove(0)));
    let insert = if select.is_ok() {
        Ok(())
    } else {
        db.query_text(INSERT, &[], &none).map(drop)
    };
    Opened {
        marks: db.testing().probe().marks(),
        select,
        verify: api::printed(db.verify(None).unwrap()),
        insert,
    }
}

/// Returns what open and calls on the opened database answer, each of `rounds` opens over the
/// files the one before left.
fn outcomes(files: Files, rounds: usize) -> Vec<Result<Opened, OpenError>> {
    let mut sim = Sim::with_files(1, Config::default(), files);
    let mut got = Vec::new();
    for _ in 0..rounds {
        finished(&mut sim, |rt| {
            got.push(
                open::open(&rt, FILE, &Log::new([APP]), &open::options(2)).map(|db| {
                    let opened = call(&db);
                    db.close().unwrap();
                    opened
                }),
            );
        });
    }
    got
}

fn assert_refused(got: &Result<(), Error>, expected: &str, what: &str) {
    match got {
        Err(Error::Fatal {
            reason: FatalReason::Quarantined { what: said },
        }) => assert_eq!(expected, said, "{what}"),
        other => panic!("{what}: not Quarantined: {other:?}"),
    }
}

fn assert_refused_rows(got: &Result<Vec<String>, Error>, expected: &str, what: &str) {
    assert_refused(
        &got.as_ref().map(drop).map_err(Clone::clone),
        expected,
        what,
    );
}

fn assert_for_verify_only(got: &Result<Opened, OpenError>, finding: &str, what: &str) {
    let opened = got
        .as_ref()
        .unwrap_or_else(|e| panic!("{what}: did not open: {e:?}"));
    assert!(opened.marks.contains(&Quarantine::Database), "{what}");
    assert_refused_rows(&opened.select, "the database", what);
    assert_refused(&opened.insert, "the database", what);
    assert!(
        opened.verify.iter().any(|f| f.starts_with(finding)),
        "{what}: {:?}",
        opened.verify
    );
}

/// Assert open refused, or whatever calls run see the row: none of it is lost without a report.
/// Returns whether the open succeeded.
#[must_use]
fn assert_nothing_silently_lost(got: &Result<Opened, OpenError>, what: &str) -> bool {
    let Ok(opened) = got else {
        return false;
    };
    match &opened.select {
        Ok(rows) => assert_eq!(vec![ROW.to_string()], *rows, "{what}"),
        Err(Error::Fatal {
            reason: FatalReason::Quarantined { .. },
        }) => assert!(!opened.marks.is_empty(), "{what}"),
        Err(e) => panic!("{what}: {e:?}"),
    }
    true
}

#[test]
fn a_file_cut_before_the_first_roles_page_opens_for_verify() {
    let s = seeded();
    let files = changed(&s.files, |f| DATA.truncate(f, s.roles.get() as usize));
    for (round, got) in outcomes(files, 2).iter().enumerate() {
        assert_for_verify_only(got, "Checksum", &format!("round {round}"));
    }
}

#[test]
fn a_file_cut_inside_the_first_roles_page_opens_for_verify() {
    let s = seeded();
    let files = changed(&s.files, |f| DATA.cut(f, DATA.range(s.roles).start + 100));
    assert_for_verify_only(&outcomes(files, 1)[0], "Checksum", "cut in roles");
}

#[test]
fn a_file_cut_before_its_first_bitmap_page_opens_for_verify() {
    let s = seeded();
    let files = changed(&s.files, |f| DATA.truncate(f, 2));
    assert_for_verify_only(&outcomes(files, 1)[0], "Checksum", "cut at bitmap");
}

#[test]
fn a_file_cut_before_a_relations_first_page_quarantines_that_relation() {
    let s = seeded();
    let files = changed(&s.files, |f| DATA.truncate(f, s.users.get() as usize));
    for (round, got) in outcomes(files, 2).iter().enumerate() {
        let what = format!("round {round}");
        let opened = got
            .as_ref()
            .unwrap_or_else(|e| panic!("{what}: did not open: {e:?}"));
        assert!(!opened.marks.contains(&Quarantine::Database), "{what}");
        assert_refused_rows(&opened.select, "app::users.User", &what);
        assert_refused(&opened.insert, "app::users.User", &what);
    }
}

#[test]
fn a_zeroed_roles_page_opens_for_verify() {
    let s = seeded();
    let files = changed(&s.files, |f| DATA.zero(f, s.roles));
    assert_for_verify_only(&outcomes(files, 1)[0], "StalePage", "zeroed roles");
}

#[test]
fn a_write_to_a_zeroed_page_of_a_relation_is_refused() {
    let s = seeded();
    let files = changed(&s.files, |f| DATA.zero(f, s.users));
    let got = {
        let mut sim = Sim::with_files(1, Config::default(), files);
        let mut got = None;
        finished(&mut sim, |rt| {
            let db = open::open(&rt, FILE, &Log::new([APP]), &open::options(2)).unwrap();
            let none = CallOptions::default();
            got = Some(db.query_text(INSERT, &[], &none).map(drop));
            db.close().unwrap();
        });
        got.unwrap()
    };
    assert_refused(&got, "app::users.User", "insert");
}

#[test]
fn open_returns_on_a_file_cut_at_sectors_across_each_of_its_first_pages() {
    let s = seeded();
    let per_page = PAGE / SECTOR;
    let cuts: Vec<usize> = (1..=4 * per_page)
        .filter(|n| every_case() || [0, 1, per_page / 2, per_page - 1].contains(&(n % per_page)))
        .collect();
    let mut opens = 0;
    for sectors in &cuts {
        let len = sectors * SECTOR;
        let what = format!("cut at {len} bytes");
        let got = outcomes(changed(&s.files, |f| DATA.cut(f, len)), 1);
        opens += usize::from(assert_nothing_silently_lost(&got[0], &what));
    }
    let floor = if every_case() { 28 } else { 7 };
    assert_reached("a cut file that opened", opens, floor);
}

#[test]
fn open_returns_on_a_file_cut_at_pages_across_it() {
    let s = seeded();
    let pages = s.files[FILE].len() / PAGE;
    let lengths = 0..deep(64);
    let stride = pages.div_ceil(lengths.end as usize);
    let mut opens = 0;
    for i in lengths {
        let kept = (i as usize * stride + 1).min(pages);
        let len = DATA.range(Pid::from_raw(kept as u64)).start;
        let what = format!("cut at {len} bytes");
        let got = outcomes(changed(&s.files, |f| DATA.cut(f, len)), 1);
        opens += usize::from(assert_nothing_silently_lost(&got[0], &what));
    }
    assert_reached("a cut file that opened", opens, deep(32) as usize);
}

#[test]
fn open_returns_on_a_file_cut_at_each_of_its_last_pages() {
    let s = seeded();
    let pages = s.files[FILE].len() / PAGE;
    let mut opens = 0;
    for page in s.roles.get() as usize..pages {
        let what = format!("cut at page {page}");
        let got = outcomes(changed(&s.files, |f| DATA.truncate(f, page)), 1);
        opens += usize::from(assert_nothing_silently_lost(&got[0], &what));
    }
    assert_reached("a cut file that opened", opens, 1);
}

fn select_answer(db: &Database<SimRuntime>, text: &str) -> Result<Vec<String>, Error> {
    db.query_text(text, &[], &CallOptions::default())
        .map(|mut r| api::printed(r.items.remove(0)))
}

type Round = (Result<Vec<String>, Error>, BTreeSet<Quarantine>, Quarantine);

/// Returns, for each of two opens of `files`, how `text` ends, the marks after it, and the mark of
/// the users heap.
fn selected_twice(files: Files, text: &'static str) -> Vec<Round> {
    let mut sim = Sim::with_files(1, Config::default(), files);
    let mut got = Vec::new();
    for _ in 0..2 {
        finished(&mut sim, |rt| {
            let db = open::open(&rt, FILE, &Log::new([APP]), &open::options(2)).unwrap();
            let t = db.testing();
            let users = t.own_mark(t.heap("app::users", "User").unwrap()).unwrap();
            got.push((
                select_answer(&db, text),
                db.testing().probe().marks(),
                users,
            ));
            db.close().unwrap();
        });
    }
    got
}

fn assert_select_refused(files: Files, text: &'static str, what: &'static str) {
    let got = selected_twice(files, text);
    for (round, (answer, marks, _)) in got.iter().enumerate() {
        let what = format!("{what}, round {round}");
        assert_refused_rows(answer, "app::users.User", &what);
        assert_eq!(1, marks.len(), "{what}: {marks:?}");
        assert!(!marks.contains(&Quarantine::Database), "{what}: {marks:?}");
    }
}

#[test]
fn a_select_over_a_zeroed_page_is_refused_and_marks_the_heap() {
    let s = seeded();
    assert_select_refused(changed(&s.files, |f| DATA.zero(f, s.users)), SELECT, "scan");
}

#[test]
fn a_select_by_key_over_a_zeroed_page_is_refused_and_marks_the_heap() {
    let s = seeded();
    assert_select_refused(
        changed(&s.files, |f| DATA.zero(f, s.users)),
        "from u in users where key u == users.key(1) select u.id",
        "probe",
    );
}

const TWO: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Other = { id: Key others, name: Text }
add relation others : Other key id generate sequence
";

fn two_db(rt: SimRuntime) -> Database<SimRuntime> {
    open::open(&rt, FILE, &Log::new([TWO]), &open::options(2)).unwrap()
}

#[test]
fn a_cut_page_ordinary_writes_grew_the_file_over_stays_refused() {
    let mut sim = Sim::new(1, Config::default());
    let mut last = None;
    finished(&mut sim, |rt| {
        let db = two_db(rt.clone());
        api::results(&db, "set setting StatsWindow = { length: 0s }");
        let name = "x".repeat(1000);
        let insert = |i: usize| {
            api::results(
                &db,
                &format!(r#"insert users {{ id: users.key({i}), name: "{name}" }}"#),
            );
        };
        (0..400).for_each(insert);
        // The ledger seals the entries so far, and the users' heap grows past the pages of the
        // seal and of the `Commit` rows, so its last page is the file's.
        common::sleep(&rt, &mut rt.io(), Duration::from_millis(1100));
        (400..424).for_each(insert);
        let t = db.testing();
        let pages = t.pages(t.heap("app::users", "User").unwrap()).unwrap();
        last = pages.last().copied();
        db.close().unwrap();
    });
    let last = last.unwrap();
    let pages = sim.files()[FILE].len() / PAGE;
    assert_eq!(
        pages - 1,
        last.get() as usize,
        "the users' last page is the file's"
    );
    let mut sim = Sim::with_files(
        1,
        Config::default(),
        changed(&sim.files(), |f| DATA.truncate(f, last.get() as usize)),
    );
    finished(&mut sim, |rt| {
        let db = two_db(rt);
        let name = "y".repeat(1000);
        for i in 0..400 {
            api::results(
                &db,
                &format!(r#"insert others {{ id: others.key({i}), name: "{name}" }}"#),
            );
        }
        db.close().unwrap();
    });
    let files = sim.files();
    assert!(
        DATA.page(&files, last).iter().all(|&b| b == 0),
        "the file grew over the cut page"
    );
    let mut sim = Sim::with_files(1, Config::default(), files);
    finished(&mut sim, |rt| {
        let db = two_db(rt);
        let answer = select_answer(&db, SELECT);
        assert_refused_rows(&answer, "app::users.User", "after growth");
        assert!(!db.testing().probe().marks().is_empty());
        db.close().unwrap();
    });
}

#[test]
fn a_cut_that_loses_a_later_bitmap_group_refuses_the_select() {
    adtb_heap_cap::raise_cap(4 << 30);
    let mut sim = Sim::new(1, Config::default());
    let span = (PAGE - HEADER_LEN) * 8;
    let mut high = None;
    finished(&mut sim, |rt| {
        let db = open::open(&rt, FILE, &Log::new([APP]), &open::options(2)).unwrap();
        db.testing()
            .plant(Plant::Write {
                page: Pid::FIRST_DATA,
                at: HEADER_LEN,
                bytes: vec![0xff; PAGE - HEADER_LEN],
            })
            .unwrap();
        let name = "x".repeat(2500);
        for i in 0..40 {
            api::results(
                &db,
                &format!(r#"insert users {{ id: users.key({i}), name: "{name}" }}"#),
            );
        }
        let t = db.testing();
        high = t
            .pages(t.heap("app::users", "User").unwrap())
            .unwrap()
            .last()
            .copied();
        db.close().unwrap();
    });
    assert!(
        high.unwrap().get() > span as u64,
        "a page in the second group"
    );
    let files = changed(&sim.files(), |f| DATA.truncate(f, span - 100));
    let got = selected_twice(files, SELECT);
    for (round, (answer, marks, users)) in got.iter().enumerate() {
        let what = format!("lost group, round {round}");
        assert_refused_rows(answer, "the database", &what);
        assert_eq!(
            BTreeSet::from([Quarantine::Database, *users]),
            *marks,
            "{what}"
        );
    }
}

#[test]
fn a_zeroed_large_value_page_refuses_the_select() {
    let mut sim = Sim::new(1, Config::default());
    let mut page = None;
    finished(&mut sim, |rt| {
        let db = open::open(&rt, FILE, &Log::new([APP]), &open::options(2)).unwrap();
        let name = "x".repeat(4 * PAGE);
        api::results(
            &db,
            &format!(r#"insert users {{ id: users.key(1), name: "{name}" }}"#),
        );
        let t = db.testing();
        page = t
            .pages(t.large("app::users", "User").unwrap())
            .unwrap()
            .first()
            .copied();
        db.close().unwrap();
    });
    let files = changed(&sim.files(), |f| DATA.zero(f, page.unwrap()));
    let got = {
        let mut sim = Sim::with_files(1, Config::default(), files);
        let mut got = None;
        finished(&mut sim, |rt| {
            let db = open::open(&rt, FILE, &Log::new([APP]), &open::options(2)).unwrap();
            got = Some(select_answer(&db, "from u in users select u.name"));
            db.close().unwrap();
        });
        got.unwrap()
    };
    assert_refused_rows(&got, "app::users.User", "large");
}

#[test]
fn a_zeroed_directory_page_refuses_the_select() {
    let s = seeded();
    let mut sim = Sim::with_files(1, Config::default(), s.files);
    let mut node = None;
    finished(&mut sim, |rt| {
        let db = open::open(&rt, FILE, &Log::new([APP]), &open::options(2)).unwrap();
        let t = db.testing();
        let owned = t.owned(t.heap("app::users", "User").unwrap()).unwrap();
        node = owned.first().copied();
        db.close().unwrap();
    });
    assert_select_refused(
        changed(&sim.files(), |f| DATA.zero(f, node.unwrap())),
        SELECT,
        "directory",
    );
}

fn small_db(rt: SimRuntime) -> Database<SimRuntime> {
    let options = OpenOptions {
        pool_bytes: Some(64 * PAGE as u64),
        ..open::options(2)
    };
    open::open(&rt, FILE, &Log::new([APP]), &options).unwrap()
}

fn stressed_config() -> Config {
    Config {
        switch_rate: 0.3,
        ..Config::default()
    }
}

fn assert_not_refused<T: std::fmt::Debug>(got: &Result<T, Error>, what: &str) {
    assert!(
        !matches!(
            got,
            Err(Error::Fatal {
                reason: FatalReason::Quarantined { .. }
            })
        ),
        "{what}: {got:?}"
    );
}

/// Grow pages, free them and read them back from a pool the writes overrun: new pages named
/// before their first write out, pages vacuum frees under a scan's listing.
fn churn(rt: &SimRuntime, db: &Database<SimRuntime>, what: &str) {
    let none = CallOptions::default();
    let stop = Arc::new(AtomicBool::new(false));
    let scans = {
        let (db, stop, what, probe) = (db.clone(), stop.clone(), what.to_owned(), rt.clone());
        rt.spawn("scans", move || {
            let none = CallOptions::default();
            while !stop.load(Ordering::Relaxed) {
                for text in [
                    SELECT,
                    "from u in users where key u == users.key(3) select u.id",
                ] {
                    assert_not_refused(&db.query_text(text, &[], &none), &what);
                }
                common::sleep(&probe, &mut probe.io(), Duration::from_millis(1));
            }
        })
    };
    let name = "x".repeat(900);
    for round in 0..3i64 {
        let low = round * 100;
        let inserts: String = (low..low + 40)
            .map(|i| format!("insert users {{ id: users.key({i}), name: \"{name}\" }}\n"))
            .collect();
        assert_not_refused(&db.query_text(&inserts, &[], &none), what);
        let gone = format!(
            "delete u in users where key u >= users.key({low}) and key u < users.key({})",
            low + 40
        );
        assert_not_refused(&db.query_text(&gone, &[], &none), what);
        assert_not_refused(&db.query_text("vacuum users", &[], &none), what);
    }
    stop.store(true, Ordering::Relaxed);
    rt.join(scans);
    assert_eq!(BTreeSet::new(), db.testing().probe().marks(), "{what}");
}

/// Returns each set of keys of `users` a statement of [`churn`] can leave committed.
fn churned_states() -> Vec<BTreeSet<String>> {
    let rounds = (0..3i64).map(|round| round * 100);
    rounds
        .flat_map(|low| {
            (0..=40).map(move |n| (low..low + n).map(|i| format!("users.key({i})")).collect())
        })
        .collect()
}

/// Assert a reopen of `files` reads without a refusal or a mark, the rows of `users` those of
/// [`churn`] run whole when `whole`, or of a prefix of it.
fn no_refusal_after_reopening(seed: u64, files: Files, what: &str, whole: bool) {
    let mut sim = Sim::with_files(seed, Config::default(), files);
    finished(&mut sim, |rt| {
        let db = small_db(rt);
        let got: BTreeSet<String> = select_answer(&db, SELECT)
            .unwrap_or_else(|e| panic!("{what}: {e:?}"))
            .into_iter()
            .collect();
        if whole {
            assert_eq!(BTreeSet::new(), got, "{what}");
        } else {
            assert!(churned_states().contains(&got), "{what}: {got:?}");
        }
        assert_eq!(BTreeSet::new(), db.testing().probe().marks(), "{what}");
        db.close().unwrap();
    });
}

#[test]
fn no_healthy_page_reads_zero_through_writers_vacuum_frees_and_crashes() {
    for seed in sweep(0..1) {
        let mut sim = Sim::new(seed, stressed_config());
        let mut took = None;
        finished(&mut sim, |rt| {
            let db = small_db(rt.clone());
            let began = rt.now();
            churn(&rt, &db, &format!("seed {seed}"));
            took = Some((began, rt.now()));
            db.close().unwrap();
        });
        no_refusal_after_reopening(seed, sim.files(), &format!("seed {seed}"), true);
        let (began, ended) = took.unwrap();
        let (began, ended) = (began.as_nanos(), ended.as_nanos());
        for step in 1..8u64 {
            let at = began + (ended - began) / 8 * step;
            let what = format!("seed {seed} crash at step {step}");
            let mut sim = Sim::new(seed, stressed_config());
            sim.crash_at(adtb::runtime::Instant::from_nanos(at));
            let outcome = sim.run(|rt| {
                let db = small_db(rt.clone());
                churn(&rt, &db, &what);
                db.close().unwrap();
            });
            assert_eq!(Outcome::Crashed, outcome, "{what}");
            no_refusal_after_reopening(seed, sim.files(), &what, false);
        }
    }
}

#[test]
fn a_scan_of_a_listing_skips_the_pages_vacuum_freed_since() {
    let mut sim = Sim::new(1, Config::default());
    finished(&mut sim, |rt| {
        let db = small_db(rt);
        api::results(&db, INSERT);
        let t = db.testing();
        let heap = t.heap("app::users", "User").unwrap();
        let listing = t.pages(heap).unwrap();
        api::results(&db, "delete u in users");
        api::results(&db, "vacuum users");
        assert!(t.is_free(listing[0]).unwrap(), "vacuum freed the page");
        assert_eq!(0, t.versions(heap, Some(&listing)).unwrap().len());
        assert_eq!(BTreeSet::new(), db.testing().probe().marks());
        db.close().unwrap();
    });
}

fn refused_on_zeroed_users(text: &'static str) {
    let s = seeded();
    let files = changed(&s.files, |f| DATA.zero(f, s.users));
    let got = {
        let mut sim = Sim::with_files(1, Config::default(), files);
        let mut got = None;
        finished(&mut sim, |rt| {
            let db = open::open(&rt, FILE, &Log::new([APP]), &open::options(2)).unwrap();
            got = Some(db.query_text(text, &[], &CallOptions::default()).map(drop));
            db.close().unwrap();
        });
        got.unwrap()
    };
    assert_refused(&got, "app::users.User", text);
}

#[test]
fn a_vacuum_over_a_zeroed_page_is_refused() {
    refused_on_zeroed_users("vacuum users");
}

#[test]
fn a_reindex_over_a_zeroed_page_is_refused() {
    const INDEXED: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
  index (name)
";
    let indexed_db = |rt| open::open(&rt, FILE, &Log::new([INDEXED]), &open::options(2)).unwrap();
    let mut sim = Sim::new(1, Config::default());
    let mut page = None;
    finished(&mut sim, |rt| {
        let db = indexed_db(rt);
        api::results(&db, INSERT);
        let t = db.testing();
        page = t
            .pages(t.heap("app::users", "User").unwrap())
            .unwrap()
            .first()
            .copied();
        db.close().unwrap();
    });
    let mut sim = Sim::with_files(
        1,
        Config::default(),
        changed(&sim.files(), |f| DATA.zero(f, page.unwrap())),
    );
    finished(&mut sim, |rt| {
        let rt2 = rt.clone();
        let db = indexed_db(rt);
        api::results(&db, "reindex users");
        let marked = (0..600).any(|_| {
            common::sleep(&rt2, &mut rt2.io(), Duration::from_millis(100));
            !db.testing().probe().marks().is_empty()
        });
        assert!(marked, "the rebuild marked what it could not read");
        let got = select_answer(&db, SELECT);
        assert_refused_rows(&got, "app::users.User", "reindex");
        db.close().unwrap();
    });
}

#[test]
fn a_read_of_a_version_on_a_zeroed_page_is_refused() {
    let s = seeded();
    let mut sim = Sim::with_files(
        1,
        Config::default(),
        changed(&s.files, |f| DATA.zero(f, s.users)),
    );
    finished(&mut sim, |rt| {
        let db = open::open(&rt, FILE, &Log::new([APP]), &open::options(2)).unwrap();
        let t = db.testing();
        let heap = t.heap("app::users", "User").unwrap();
        match t.read(heap, Tid::new(s.users.get(), 0).unwrap()) {
            Err(Failed::Page(e)) => assert_eq!(s.users, e.pid),
            other => panic!("not refused: {other:?}"),
        }
        db.close().unwrap();
    });
}

#[test]
fn a_large_value_write_over_a_zeroed_page_of_the_store_is_refused() {
    let mut sim = Sim::new(1, Config::default());
    let mut page = None;
    finished(&mut sim, |rt| {
        let db = open::open(&rt, FILE, &Log::new([APP]), &open::options(2)).unwrap();
        let name = "x".repeat(PAGE / 3);
        api::results(
            &db,
            &format!(r#"insert users {{ id: users.key(1), name: "{name}" }}"#),
        );
        let t = db.testing();
        page = t
            .pages(t.large("app::users", "User").unwrap())
            .unwrap()
            .last()
            .copied();
        db.close().unwrap();
    });
    let files = changed(&sim.files(), |f| DATA.zero(f, page.unwrap()));
    let got = {
        let mut sim = Sim::with_files(1, Config::default(), files);
        let mut got = None;
        finished(&mut sim, |rt| {
            let db = open::open(&rt, FILE, &Log::new([APP]), &open::options(2)).unwrap();
            let name = "y".repeat(PAGE / 3);
            let text = format!(r#"insert users {{ id: users.key(2), name: "{name}" }}"#);
            got = Some(db.query_text(&text, &[], &CallOptions::default()).map(drop));
            db.close().unwrap();
        });
        got.unwrap()
    };
    assert_refused(&got, "app::users.User", "large insert");
}

const LOG_PRESENT: &str = "the log directory holds a log that no file here wrote";
const NO_HEADER: &str = "neither copy of the file header verifies";
const HEADER_COPY: usize = 4096;

fn with_create(create: bool) -> OpenOptions {
    OpenOptions {
        create: create.then(CreateOptions::default),
        ..open::options(2)
    }
}

fn refusal(got: &Result<(), OpenError>) -> Option<&str> {
    match got {
        Err(OpenError::Corrupt { detail }) => Some(detail),
        _ => None,
    }
}

/// Cut the file to each length up to and past both header copies with its log kept, and open
/// with and without `create`. While no header copy is whole open refuses, an empty file as one
/// whose log is no create's, and no file or directory changes, appears or goes.
#[test]
fn a_file_cut_short_beside_its_log_never_opens_as_a_new_database() {
    let s = seeded();
    let mut lengths = vec![0, 1, PAGE, PAGE + 1, 2 * PAGE];
    if every_case() {
        lengths.extend(
            (0..=2 * PAGE + SECTOR)
                .step_by(SECTOR)
                .flat_map(|n| [n, n + 1]),
        );
    }
    let (mut logs, mut headers, mut opens) = (0, 0, 0);
    for len in lengths {
        for create in [true, false] {
            let what = format!("cut at {len} bytes, create {create}");
            let files = changed(&s.files, |f| DATA.cut(f, len));
            let mut sim = Sim::with_files(1, Config::default(), files.clone());
            let dirs = sim.dirs();
            let mut got = None;
            finished(&mut sim, |rt| {
                let opened = Database::open_in(rt, FILE, &Log::new([APP]), &with_create(create));
                got = Some(opened.map(|db| db.close().unwrap()));
            });
            let got = got.unwrap();
            let expected = match (len, create) {
                (0, _) => Some(LOG_PRESENT),
                (..HEADER_COPY, _) => Some(NO_HEADER),
                _ => None,
            };
            assert_eq!(expected, refusal(&got), "{what}: {got:?}");
            match expected {
                Some(LOG_PRESENT) => logs += 1,
                Some(_) => headers += 1,
                None => opens += 1,
            }
            if expected.is_some() {
                assert_eq!(files, sim.files(), "{what}");
                assert_eq!(dirs, sim.dirs(), "{what}");
            } else {
                got.unwrap_or_else(|e| panic!("{what}: {e:?}"));
            }
        }
    }
    assert_reached("an empty file refused for its log", logs, 2);
    assert_reached("a file refused for its header", headers, 2);
    assert_reached("a file with a header copy that opened", opens, 2);
}

/// On the host, a file cut to nothing beside its log refuses with and without `create`, and no
/// file or directory changes, appears or goes.
#[test]
fn a_real_file_cut_to_nothing_beside_its_log_refuses() {
    let files = changed(&seeded().files, |f| DATA.cut(f, 0));
    for create in [true, false] {
        let dir = Scratch::new("truncated_open", &format!("create-{create}"));
        for (path, bytes) in &files {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        let got = Database::open(dir.join(FILE), &Log::new([APP]), &with_create(create)).map(drop);
        assert_eq!(Some(LOG_PRESENT), refusal(&got), "create {create}: {got:?}");
        assert_eq!(files, read_tree(&dir, &dir), "create {create}");
    }
}

/// Returns every entry under `at` by its path from `root`: a file's bytes, a directory's empty.
fn read_tree(root: &std::path::Path, at: &std::path::Path) -> Files {
    let mut out = Files::new();
    for entry in std::fs::read_dir(at).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(read_tree(root, &path));
        } else {
            let name = path
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            out.insert(name, std::fs::read(&path).unwrap());
        }
    }
    out
}

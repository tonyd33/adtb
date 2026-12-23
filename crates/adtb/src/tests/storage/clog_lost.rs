//! A status page that lost the write of a logged commit: the open settles the id from its commit
//! record in the retained log, aborts only an id the log holds no commit record of, and writes
//! nothing when the log it needs is not whole.

use crate::testing::{Knobs, Object, Plant};
use adtb_testkit::process;
use std::collections::{BTreeMap, BTreeSet};

use crate::key::{Entry, Tid, Value};
use crate::mvcc::{Status, Xid};
use crate::runtime::Runtime;
use crate::test_world as harness;
use crate::test_world::api;
use crate::test_world::open;
use crate::{Database, Error, FatalReason, Log};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_store::storage::{
    self, Damage, Finding, HEADER_LEN, Lsn, PageError, PageKind, Pager, Pid, Quarantine,
};
use adtb_testkit::common;
use adtb_testkit::damage::{DataFile, Files};
use adtb_testkit::profile::assert_reached;

const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
";
const DB_PAGE: usize = 8192;
const DB: DataFile = DataFile::new(harness::NAME, DB_PAGE);
/// Returns the last status page of the commit log of `db`.
fn last_status(db: &Database<SimRuntime>) -> Pid {
    *db.testing()
        .commit_log()
        .status()
        .values()
        .next_back()
        .unwrap()
}

const FRAMES: usize = 6;

/// Returns `files` without the log segment starting at `base`.
fn without_segment(mut files: Files, base: u64) -> Files {
    let path = format!("{}/{base:016x}", harness::options(FRAMES).log_dir());
    assert!(files.remove(&path).is_some(), "{path} is a segment");
    files
}

/// Returns `files` with page `pid` of `data` set to its bytes in `from`.
fn reverted(mut files: Files, from: &Files, pid: Pid, data: DataFile) -> Files {
    data.replace(&mut files, pid, data.page(from, pid));
    files
}

/// Returns the status of each of `ids` in the commit log of `db`.
fn statuses(db: &Database<SimRuntime>, ids: &[Xid]) -> Vec<Status> {
    ids.iter()
        .map(|&x| db.testing().status(x).unwrap())
        .collect()
}

/// Flip every byte past the header of `page`, as one logged change.
fn bump(db: &Database<SimRuntime>, page: Pid) {
    let t = db.testing();
    let bytes = t.probe().page(page).unwrap()[HEADER_LEN..]
        .iter()
        .map(|b| b ^ 1)
        .collect();
    t.plant(Plant::Write {
        page,
        at: HEADER_LEN,
        bytes,
    })
    .unwrap();
}

/// Insert a user named `name` in one process. Returns the last status page and the ids the
/// process committed.
fn insert(sim: &mut Sim, name: &str) -> (Pid, Vec<Xid>) {
    process::run(sim, |rt| {
        let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &open::options(2));
        let first = db.testing().next_xid();
        api::results(&db, &format!("insert users {{ name: \"{name}\" }}"));
        let ids: Vec<Xid> = (first.get()..db.testing().next_xid().get())
            .map(Xid::from_raw)
            .collect();
        let done = statuses(&db, &ids);
        let committed = ids.into_iter().zip(done);
        let committed = committed.filter_map(|(x, s)| (s == Status::Committed).then_some(x));
        let page = last_status(&db);
        let out = (page, committed.collect());
        db.close().unwrap();
        out
    })
}

fn quarantined() -> Error {
    Error::Fatal {
        reason: FatalReason::Quarantined {
            what: "the database".to_owned(),
        },
    }
}

/// Returns the constructor and place of each row of a `verify`.
fn findings(rows: Vec<String>) -> Vec<(String, String)> {
    let row = |r: String| {
        let (ctor, rest) = r.split_once(" {").unwrap();
        let (_, at) = rest.split_once("where: ").unwrap();
        (ctor.to_owned(), at.trim_end_matches(" }").to_owned())
    };
    rows.into_iter().map(row).collect()
}

/// Returns the constructor and place of a row of a `verify` a task answers in its debug form.
fn task_finding(row: &str) -> (String, String) {
    const CTORS: [&str; 7] = [
        "Checksum",
        "StalePage",
        "Order",
        "Orphan",
        "Missing",
        "Violation",
        "Structure",
    ];
    let (ctor, rest) = row["Ctor(".len()..].split_once(", ").unwrap();
    let (_, at) = rest.rsplit_once("Text(").unwrap();
    let at = at.strip_suffix(")])").unwrap();
    (
        CTORS[ctor.parse::<usize>().unwrap()].to_owned(),
        at.to_owned(),
    )
}

/// Returns a simulation whose last status page lost the write of a logged commit, the ids of that
/// commit, read committed so far, and the findings of a verify of the file.
fn lost_write() -> (Sim, Vec<Xid>, Vec<(String, String)>) {
    lost_write_in(Sim::new(1, Config::default()))
}

/// Returns what [`lost_write`] does, from `sim`.
fn lost_write_in(mut sim: Sim) -> (Sim, Vec<Xid>, Vec<(String, String)>) {
    insert(&mut sim, "ann");
    let before = sim.files();
    let (page, bo) = insert(&mut sim, "bo");
    assert!(!bo.is_empty(), "the insert commits");
    let lsn = |f: &Files| storage::lsn(DB.page(f, page));
    let (expected, found) = (lsn(&sim.files()), lsn(&before));
    let lost = reverted(sim.files(), &before, page, DB);
    assert_ne!(lost, sim.files(), "the revert loses a write");
    let mut sim = Sim::with_files(1, Config::default(), lost);
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &open::options(2));
        let names = api::query(&db, "from u in app::users select u.name");
        assert_eq!(vec!["\"ann\"", "\"bo\""], names);
        assert_eq!(vec![Status::Committed; bo.len()], statuses(&db, &bo));
        db.close().unwrap();
    });
    let settled = format!(
        "\"page {} lost its write at LSN {} and was settled from the log at LSN {}\"",
        page.get(),
        expected.get(),
        found.get()
    );
    let want = [("StalePage", settled.as_str())];
    let want = want.map(|(c, a)| (c.to_owned(), a.to_owned())).into();
    (sim, bo, want)
}

#[test]
fn a_settled_status_page_whose_log_is_recycled_is_a_finding_of_verify_that_marks_nothing() {
    let segment = 1 << 16;
    let options = storage::Options {
        page_size: DB_PAGE as u32,
        segment_size: segment,
        threads: 2,
        ..storage::Options::new(harness::NAME)
    };
    let mut sim = Sim::new(1, Config::default());
    process::run(&mut sim, |rt| Pager::create(rt, &options).unwrap().close());
    let (mut sim, bo, _) = lost_write_in(sim);
    let settled = process::run(&mut sim, |rt| {
        let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &open::options(2));
        let probe = db.testing().probe();
        let recorded = probe.records().pages().clone();
        let settled = recorded
            .into_iter()
            .find(|(_, d)| matches!(d, Damage::Settled { .. }));
        let name = "x".repeat(2000);
        let (start, mut n) = (probe.appended(), 0);
        while probe.appended().get() - start.get() <= 3 * segment {
            api::results(&db, &format!("insert users {{ name: \"{name}{n}\" }}"));
            n += 1;
        }
        assert_eq!(BTreeSet::new(), probe.marks(), "the open and the commits");
        db.close().unwrap();
        settled
    });
    let recycled = process::run(&mut sim, |rt| {
        let (pager, _) = Pager::open(rt, &options).unwrap();
        let recycled = pager.recycle_log();
        pager.close();
        recycled
    });
    assert_reached("segments recycled", recycled, 1);
    let Some((page, damage)) = settled else {
        panic!("the open settles a status page");
    };
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &open::options(2));
        assert_eq!(vec![Status::Committed; bo.len()], statuses(&db, &bo));
        let rows = findings(api::sorted(db.verify(None).unwrap()));
        let of_page = format!("\"page {} ", page.get());
        let rows: Vec<_> = rows
            .into_iter()
            .filter(|(_, a)| a.starts_with(&of_page))
            .collect();
        let Damage::Settled { expected, found } = damage else {
            panic!("the open settles page {page:?} as {damage:?}");
        };
        let text = format!(
            "lost its write at LSN {} and was settled from the log at LSN {}",
            expected.get(),
            found.get()
        );
        let want = ("StalePage".to_owned(), format!("{of_page}{text}\""));
        assert_eq!(vec![want], rows);
        assert_eq!(BTreeSet::new(), db.testing().probe().marks());
        db.close().unwrap();
    });
}

/// Assert a reopen of `sim` reads `bo` committed and refuses a query as quarantined whole.
/// Assert a reopen of `sim` reads `bo` committed, keeps `marks` and serves the relation.
fn served_after_restart(sim: &mut Sim, bo: &[Xid], marks: &BTreeSet<Quarantine>) {
    process::run(sim, |rt| {
        let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &open::options(2));
        assert_eq!(vec![Status::Committed; bo.len()], statuses(&db, bo));
        assert_eq!(*marks, db.testing().probe().marks());
        let names = api::query(&db, "from u in app::users select u.name");
        assert_eq!(vec!["\"ann\"", "\"bo\""], names);
    });
}

#[test]
fn a_lost_write_verify_finds_on_a_settled_status_page_at_other_lsns_marks_the_database() {
    let (mut sim, _, _) = lost_write();
    let quiet = crate::OpenOptions {
        testing: Knobs::without_background_vacuum(),
        ..open::options(2)
    };
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &quiet);
        let t = db.testing();
        let recorded = t.probe().records().pages().clone();
        let settled = recorded
            .into_iter()
            .find(|(_, d)| matches!(d, Damage::Settled { .. }));
        let (page, _) = settled.expect("the open settles a status page");
        let mut io = rt.io();
        let (file, _) = common::open(&rt, &mut io, harness::NAME, false).unwrap();
        let at = DB.range(page).start as u64;
        t.flush();
        t.checkpoint();
        let mut copies = Vec::new();
        for name in ["cy", "dee"] {
            api::results(&db, &format!("insert users {{ name: \"{name}\" }}"));
            t.flush();
            copies.push(common::read(&rt, &mut io, file, at, DB_PAGE).unwrap());
        }
        let (found, expected) = (storage::lsn(&copies[0]), storage::lsn(&copies[1]));
        assert!(
            found < expected,
            "the second insert rewrites the status page"
        );
        // A vacuum read of the planted copy records the page stale in place of settled.
        let vacuum = t.hold_vacuum();
        let seals = db.hold_seals();
        common::write(&rt, &mut io, file, at, &copies[0]).unwrap();
        common::sync(&rt, &mut io, file).unwrap();
        for p in 0..4096 {
            t.probe()
                .page(Pid::from_raw(1 << 16 | p))
                .expect("a page never written");
        }
        let stale = Damage::Stale { expected, found };
        assert!(matches!(
            t.probe().records().pages()[&page],
            Damage::Settled { .. }
        ));
        let finding = Finding::Page {
            pid: page,
            damage: stale,
        };
        assert_eq!(Ok(vec![finding]), t.check_page(page));
        drop((vacuum, seals));
        let of_page = format!("\"page {} ", page.get());
        let rows: Vec<_> = findings(api::sorted(db.verify(None).unwrap()))
            .into_iter()
            .filter(|(_, a)| a.starts_with(&of_page))
            .collect();
        let text = format!(
            "is stale: it holds LSN {}, not the {} the log expects",
            found.get(),
            expected.get()
        );
        let row = ("StalePage".to_owned(), format!("{of_page}{text}\""));
        assert_eq!(vec![row], rows);
        let database = BTreeSet::from([Quarantine::Database]);
        assert_eq!(database, t.probe().marks());
        let names = api::failure(&db, "from u in app::users select u.name");
        assert_eq!(quarantined(), names);
        db.close().unwrap();
    });
}

/// A call that meets a database whose status page settled a lost write at open.
#[derive(Clone, Copy, Debug)]
enum Beside {
    /// A `verify` of the whole database.
    Verify,
    /// A `verify` of the relation `app::users`.
    VerifyRelation,
    /// A `verify` of the whole database as a task of a session.
    Task,
    /// A `verify` of `app::users` after an orphan entry is planted in its index.
    IndexFinding,
}

/// Space: a database whose status page settled a lost write, met by a `verify` of the whole
/// database, in process and as a task, a `verify` of one relation, and one that finds an index
/// orphan; then a reopen.
#[test]
fn a_settled_status_page_is_reported_once_by_verify_and_marks_only_what_verify_marks() {
    let (sim, bo, settled) = lost_write();
    let files = sim.files();
    let mut reached = 0;
    for beside in [
        Beside::Verify,
        Beside::VerifyRelation,
        Beside::Task,
        Beside::IndexFinding,
    ] {
        let mut sim = Sim::with_files(1, Config::default(), files.clone());
        let marks = process::run(&mut sim, |rt| {
            let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &open::options(2));
            let t = db.testing();
            let (found, want, marks) = match beside {
                Beside::Verify => (
                    findings(api::sorted(db.verify(None).unwrap())),
                    settled.clone(),
                    BTreeSet::new(),
                ),
                Beside::VerifyRelation => (
                    findings(api::sorted(db.verify(Some("app::users")).unwrap())),
                    Vec::new(),
                    BTreeSet::new(),
                ),
                Beside::Task => {
                    let owner = db.role_authority().session("owner").unwrap();
                    let rows = api::task_rows(&rt, &owner, "verify").unwrap();
                    api::task(&rt, &owner, "app::users").unwrap();
                    let found = rows.iter().map(|r| task_finding(r)).collect();
                    (found, settled.clone(), BTreeSet::new())
                }
                Beside::IndexFinding => {
                    let ix = t.index("app::users", "key id").unwrap();
                    let page = t.pages(t.heap("app::users", "User").unwrap()).unwrap()[0];
                    let orphan = Entry {
                        key: vec![Value::I64(1000)],
                        ctor: *t.ctors(ix).unwrap().iter().next().unwrap(),
                        tid: Tid::new(page.get(), 400).unwrap(),
                    };
                    t.plant(Plant::AddEntry {
                        index: ix,
                        entry: orphan,
                    })
                    .unwrap();
                    let at = format!(
                        "\"page {} slot 400: holds no version of the entry's key\"",
                        page.get()
                    );
                    (
                        findings(api::sorted(db.verify(Some("app::users")).unwrap())),
                        vec![("Orphan".to_owned(), at)],
                        BTreeSet::from([t.own_mark(ix).unwrap()]),
                    )
                }
            };
            assert_eq!(want, found, "{beside:?}");
            assert_eq!(marks, t.probe().marks(), "{beside:?}");
            db.close().unwrap();
            marks
        });
        served_after_restart(&mut sim, &bo, &marks);
        reached += 1;
    }
    assert_eq!(4, reached);
}

#[test]
fn a_dump_is_refused_once_the_log_cannot_prove_a_status_page_that_lost_its_writes() {
    let quiet = crate::OpenOptions {
        testing: Knobs::without_background_vacuum(),
        ..open::options(2)
    };
    let app_db = |rt: &SimRuntime| open::open(rt, harness::NAME, &Log::new([APP]), &quiet).unwrap();
    let mut sim = Sim::new(3, Config::default());
    let page = process::run(&mut sim, |rt| {
        let db = app_db(&rt);
        let page = last_status(&db);
        db.close().unwrap();
        page
    });
    let before = sim.files();
    let layout = storage::Options::new(harness::NAME);
    let segment = layout.segment_size;
    process::run(&mut sim, |rt| {
        let db = app_db(&rt);
        let t = db.testing();
        let scratch = t
            .plant(Plant::Orphan {
                kind: PageKind::HeapSlotted,
                owner: 7,
            })
            .unwrap()
            .page()
            .unwrap();
        let pad = |to: u64| {
            while t.probe().appended().get() < to {
                bump(&db, scratch);
                t.flush_log();
            }
        };
        pad(segment);
        api::results(&db, "insert users { name: \"bo\" }");
        pad(2 * segment);
        db.close().unwrap();
    });
    let lost = reverted(sim.files(), &before, page, DB);
    let block = layout.log_block;
    let first = &lost[&format!("{}/{segment:016x}", harness::options(FRAMES).log_dir())];
    let at = u64::from_le_bytes(first[0..8].try_into().unwrap());
    assert_eq!(
        segment, at,
        "the segment's first block is written for its own LSN"
    );
    let index = u32::from_le_bytes(first[20..24].try_into().unwrap());
    let straddling = Lsn::from_raw(segment - u64::from(index * block));
    let mut sim = Sim::with_files(3, Config::default(), without_segment(lost, segment));
    process::run(&mut sim, |rt| {
        let db = app_db(&rt);
        let unproven = PageError {
            pid: page,
            damage: Damage::LogUnproven { at: straddling },
        };
        assert_eq!(Some(unproven), db.testing().commit_log_damage());
        db.close().unwrap();
    });
    let names = |sim: &Sim| sim.files().into_keys().collect::<Vec<_>>();
    let before = names(&sim);
    process::run(&mut sim, |rt| {
        let db = app_db(&rt);
        assert_eq!(quarantined(), api::failure(&db, "dump to \"d\""));
        db.close().unwrap();
    });
    assert_eq!(before, names(&sim));
}

/// Returns what each page of the commit log, the sequence counters, the roots heap and
/// `app::users` is, and the mark its damage takes.
fn kinds(db: &Database<SimRuntime>) -> BTreeMap<Pid, (&'static str, Quarantine)> {
    let t = db.testing();
    let clog = t.commit_log();
    let mut kinds = BTreeMap::new();
    kinds.insert(clog.root(), ("root", Quarantine::Database));
    let counters = t.root(Object::Sequences).unwrap();
    kinds.insert(counters, ("counters", Quarantine::Database));
    for &p in clog.status().values() {
        kinds.insert(p, ("status", Quarantine::Database));
    }
    for &p in clog.directory() {
        kinds.insert(p, ("directory", Quarantine::Database));
    }
    for p in t.owned(Object::CatalogRows).unwrap() {
        kinds.insert(p, ("roots", Quarantine::Database));
    }
    let heap = t.heap("app::users", "User").unwrap();
    for p in t.owned(heap).unwrap() {
        kinds.insert(p, ("heap", t.own_mark(heap).unwrap()));
    }
    let index = t.index("app::users", "key id").unwrap();
    for p in t.pages(index).unwrap() {
        kinds.insert(p, ("index", t.own_mark(index).unwrap()));
    }
    kinds
}

/// Revert each page `work` changes in the files of `sim`, and assert its next read is refused
/// and the first verify reports it and marks its holder. A status page is settled by the open of
/// the commit log, read after it, reported settled and marks nothing. Returns how many pages of
/// each kind it reverted.
fn each_lost_write_refused(
    sim: &mut Sim,
    work: impl FnOnce(&Database<SimRuntime>),
) -> BTreeMap<&'static str, usize> {
    let before = sim.files();
    let kinds = process::run(sim, |rt| {
        let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &open::options(2));
        work(&db);
        let kinds = kinds(&db);
        db.close().unwrap();
        kinds
    });
    let after = sim.files();
    let bytes = |f: &Files, p: Pid| DB.page(f, p).to_vec();
    let lsn = |f: &Files, p: Pid| storage::lsn(&bytes(f, p));
    let pages = (before[harness::NAME].len() / DB_PAGE) as u64;
    let changed = (Pid::FIRST_DATA.get()..pages).map(Pid::from_raw);
    let changed = changed.filter(|&p| lsn(&before, p) != lsn(&after, p));
    let mut reached = BTreeMap::new();
    for page in changed {
        let by_kind = match storage::kind(&bytes(&after, page)) {
            k if k == PageKind::AllocationBitmap as u16 => "bitmap",
            k if k == PageKind::Quarantine as u16 => "marks",
            _ => "other",
        };
        let (kind, mark) = *kinds.get(&page).unwrap_or(&(by_kind, Quarantine::Database));
        *reached.entry(kind).or_insert(0) += 1;
        let lost = reverted(after.clone(), &before, page, DB);
        let settled = kind == "status";
        let (expected, found) = (lsn(&after, page).get(), lsn(&before, page).get());
        let stale = if settled {
            format!(
                "\"page {} lost its write at LSN {expected} and was settled from the log at LSN {found}\"",
                page.get()
            )
        } else {
            format!(
                "\"page {} is stale: it holds LSN {found}, not the {expected} the log expects\"",
                page.get()
            )
        };
        let damage = Damage::Stale {
            expected: lsn(&after, page),
            found: lsn(&before, page),
        };
        let read = process::run(
            &mut Sim::with_files(2, Config::default(), lost.clone()),
            |rt| {
                let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &open::options(2));
                let read = db.testing().probe().page(page).map(drop);
                db.close().unwrap();
                read
            },
        );
        let refused = if kind == "status" {
            Ok(())
        } else {
            Err(PageError { pid: page, damage })
        };
        assert_eq!(refused, read, "{kind} page {page:?}");
        process::run(&mut Sim::with_files(2, Config::default(), lost), |rt| {
            let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &open::options(2));
            let found = findings(api::sorted(db.verify(None).unwrap()));
            let want = ("StalePage".to_owned(), stale.clone());
            assert!(found.contains(&want), "{kind} page {page:?}: {found:?}");
            let marks = db.testing().probe().marks();
            let want = if settled {
                BTreeSet::new()
            } else {
                BTreeSet::from([mark])
            };
            assert_eq!(want, marks, "{kind} page {page:?}");
            db.close().unwrap();
        });
    }
    reached
}

#[test]
fn a_lost_write_of_each_page_an_insert_changes_is_refused_on_read_and_reported_by_verify() {
    let mut sim = Sim::new(2, Config::default());
    insert(&mut sim, "ann");
    let reached = each_lost_write_refused(&mut sim, |db| {
        api::results(db, r#"insert users { name: "bo" }"#);
    });
    let want = [
        ("counters", 1),
        ("heap", 2),
        ("index", 1),
        ("other", 7),
        ("root", 1),
        ("roots", 2),
        ("status", 1),
    ];
    assert_eq!(BTreeMap::from(want), reached);
}

/// A file whose last status page lost its writes past a segment its log no longer holds.
struct Unprovable {
    /// The file with the status page reverted and the segment gone.
    lost: Files,
    /// The file before either change, and the segment gone from `lost`.
    after: Files,
    gap: String,
    /// The status page, its LSN in the file and the base of the segment gone.
    page: Pid,
    old: Lsn,
    base: u64,
}

fn unprovable_options() -> crate::OpenOptions {
    crate::OpenOptions {
        create: Some(crate::CreateOptions::default()),
        testing: Knobs::default().with_segment_size(64 << 10),
        ..open::options(2)
    }
}

fn unprovable() -> Unprovable {
    let options = unprovable_options();
    let app_db =
        |rt: SimRuntime| open::open(&rt, harness::NAME, &Log::new([APP]), &options).unwrap();
    let mut sim = Sim::new(6, Config::default());
    let page = process::run(&mut sim, |rt| {
        let db = app_db(rt);
        api::results(&db, r#"insert users { name: "ann" }"#);
        let page = last_status(&db);
        db.close().unwrap();
        page
    });
    let before = sim.files();
    process::run(&mut sim, |rt| {
        let db = app_db(rt);
        for i in 0..400 {
            api::results(&db, &format!(r#"insert users {{ name: "{i}" }}"#));
        }
        db.close().unwrap();
    });
    let after = sim.files();
    let old = storage::lsn(DB.page(&before, page));
    let segments: Vec<(&String, u64)> = after
        .keys()
        .filter_map(|k| Some((k, u64::from_str_radix(k.rsplit_once('/')?.1, 16).ok()?)))
        .collect();
    let (gap, base) = segments[..segments.len() - 1]
        .iter()
        .find(|(_, base)| *base > old.get())
        .copied()
        .expect("a segment after the status page's old write and before the last");
    let gap = gap.clone();
    let mut lost = reverted(after.clone(), &before, page, DB);
    lost.remove(&gap).unwrap();
    Unprovable {
        lost,
        after,
        gap,
        page,
        old,
        base,
    }
}

#[test]
fn an_open_whose_log_cannot_settle_a_status_page_writes_no_mark() {
    let options = unprovable_options();
    let app_db =
        |rt: SimRuntime| open::open(&rt, harness::NAME, &Log::new([APP]), &options).unwrap();
    let Unprovable {
        lost,
        after,
        gap,
        page,
        old,
        base,
        ..
    } = unprovable();
    let gap = &gap;
    let mut sim = Sim::with_files(6, Config::default(), lost);
    process::run(&mut sim, |rt| {
        let db = app_db(rt);
        let found = db
            .testing()
            .commit_log_damage()
            .expect("the commit log is quarantined");
        assert_eq!(page, found.pid);
        let Damage::LogUnproven { at } = found.damage else {
            panic!("{found:?}");
        };
        assert!(
            old < at && at.get() <= base,
            "{at:?} between {old:?} and {base}"
        );
        assert_eq!(
            BTreeSet::from([Quarantine::Database]),
            db.testing().probe().marks()
        );
        db.close().unwrap();
    });
    let mut restored = reverted(sim.files(), &after, page, DB);
    restored.insert(gap.clone(), after[gap].clone());
    let mut sim = Sim::with_files(6, Config::default(), restored);
    let marks = process::run(&mut sim, |rt| {
        let db = app_db(rt);
        let marks = db.testing().probe().marks();
        db.close().unwrap();
        marks
    });
    assert_eq!(BTreeSet::new(), marks);
}

const ARCHIVE: &str = "store";

/// How the second process of [`resolved_then_lost`] resolves its id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Resolve {
    Commit,
    Abort,
}

/// A database whose last status page lost the write of an id the log resolved.
struct Lost {
    files: Files,
    page: Pid,
    ids: Vec<Xid>,
    stale: Damage,
}

fn engine_options(archived: bool) -> crate::OpenOptions {
    crate::OpenOptions {
        create: Some(crate::CreateOptions::default()),
        log_archive: archived.then(|| ARCHIVE.into()),
        testing: Knobs::without_background_vacuum().with_segment_size(64 << 10),
        ..open::options(2)
    }
}

/// Returns the base of each log segment of `files`.
fn segment_bases(files: &Files) -> Vec<u64> {
    let dir = format!("{}/", storage::Options::new(harness::NAME).log_dir());
    let names = files.keys().filter_map(|k| k.strip_prefix(&dir));
    names.map(|n| u64::from_str_radix(n, 16).unwrap()).collect()
}

/// Returns a database whose first process inserts a row, whose second resolves ids as `resolve`
/// says, inserting a row for a commit, then logs past three segments, and, when `recycled`, whose
/// third open recycles the log of the second; with every write of the last status page after the
/// first process lost, and an archive set when `archived`.
fn resolved_then_lost(resolve: Resolve, recycled: bool, archived: bool) -> Lost {
    let options = engine_options(archived);
    let app_db =
        |rt: SimRuntime| open::open(&rt, harness::NAME, &Log::new([APP]), &options).unwrap();
    let root = Files::from([(format!("{ARCHIVE}/keep"), Vec::new())]);
    let mut sim = Sim::with_files(7, Config::default(), root);
    let page = process::run(&mut sim, |rt| {
        let db = app_db(rt);
        api::results(&db, r#"insert users { name: "ann" }"#);
        let page = last_status(&db);
        db.close().unwrap();
        page
    });
    let before = sim.files();
    let (ids, resolved) = process::run(&mut sim, |rt| {
        let db = app_db(rt);
        let t = db.testing();
        let ids = match resolve {
            Resolve::Commit => {
                let first = t.next_xid();
                api::results(&db, r#"insert users { name: "bo" }"#);
                let ids: Vec<Xid> = (first.get()..t.next_xid().get())
                    .map(Xid::from_raw)
                    .collect();
                let done = statuses(&db, &ids).into_iter().zip(ids);
                done.filter_map(|(s, x)| (s == Status::Committed).then_some(x))
                    .collect()
            }
            Resolve::Abort => vec![t.take_xid().unwrap()],
        };
        let resolved = t.probe().appended();
        let segment = 64 << 10;
        let scratch = t
            .plant(Plant::Orphan {
                kind: PageKind::HeapSlotted,
                owner: 7,
            })
            .unwrap()
            .page()
            .unwrap();
        while t.probe().appended().get() < resolved.get() + 3 * segment {
            bump(&db, scratch);
            t.flush_log();
        }
        db.close().unwrap();
        (ids, resolved)
    });
    assert!(
        !ids.is_empty(),
        "{resolve:?}: the second process resolves an id"
    );
    if recycled {
        process::run(&mut sim, |rt| app_db(rt).close().unwrap());
        let first = segment_bases(&sim.files())[0];
        assert!(
            first >= resolved.get(),
            "{resolve:?}, archived {archived}: the recycle removes the resolution, first segment {first}"
        );
    }
    let lsn = |f: &Files| storage::lsn(DB.page(f, page));
    let stale = Damage::Stale {
        expected: lsn(&sim.files()),
        found: lsn(&before),
    };
    let files = reverted(sim.files(), &before, page, DB);
    Lost {
        files,
        page,
        ids,
        stale,
    }
}

/// Space: a status page that lost the write of a commit or an abort, whose record the log
/// retains, recycled, or recycled past an archive; two opens of each.
#[test]
fn a_status_page_that_lost_a_resolution_settles_from_its_record_or_quarantines_without_it() {
    let rows = [
        (Resolve::Commit, false, false),
        (Resolve::Commit, true, false),
        (Resolve::Commit, true, true),
        (Resolve::Abort, true, false),
    ];
    let mut got = Vec::new();
    let mut want = Vec::new();
    for (resolve, recycled, archived) in rows {
        let lost = resolved_then_lost(resolve, recycled, archived);
        let options = engine_options(archived);
        let Damage::Stale { expected, found } = lost.stale else {
            panic!("{:?} is a lost write", lost.stale);
        };
        let mut sim = Sim::with_files(7, Config::default(), lost.files);
        for open in 0..2 {
            process::run(&mut sim, |rt| {
                let db = Database::open_in(rt, harness::NAME, &Log::new([APP]), &options).unwrap();
                let t = db.testing();
                let names = db.query_text(
                    "from u in app::users select u.name",
                    &[],
                    &crate::CallOptions::default(),
                );
                let names = names.map(|mut r| api::sorted(r.items.remove(0)));
                got.push((
                    (resolve, recycled, archived, open),
                    t.commit_log_damage(),
                    t.probe().records().pages().get(&lost.page).copied(),
                    t.probe().marks(),
                    names,
                ));
                if !recycled {
                    let committed = vec![Status::Committed; lost.ids.len()];
                    assert_eq!(committed, statuses(&db, &lost.ids), "{resolve:?}");
                }
                db.close().unwrap();
            });
            want.push(if recycled {
                let damage = PageError {
                    pid: lost.page,
                    damage: lost.stale,
                };
                (
                    (resolve, recycled, archived, open),
                    Some(damage),
                    Some(lost.stale),
                    BTreeSet::from([Quarantine::Database]),
                    Err(quarantined()),
                )
            } else {
                let names = vec!["\"ann\"".to_owned(), "\"bo\"".to_owned()];
                (
                    (resolve, recycled, archived, open),
                    None,
                    Some(Damage::Settled { expected, found }),
                    BTreeSet::new(),
                    Ok(names),
                )
            });
        }
    }
    assert_eq!(8, got.len());
    assert_eq!(want, got);
}

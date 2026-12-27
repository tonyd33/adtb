//! A status page the open settled from the log, which then loses another write under a running
//! database: a `verify` reports it and marks the database.

use crate::testing::Knobs;
use adtb_testkit::process;
use std::collections::BTreeSet;

use crate::mvcc::{Status, Xid};
use crate::runtime::Runtime;
use crate::test_world as harness;
use crate::test_world::api;
use crate::test_world::open;
use crate::{Database, Error, FatalReason, Log};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_store::storage::{self, Damage, Finding, Pid, Quarantine};
use adtb_testkit::common;
use adtb_testkit::damage::{DataFile, Files};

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
        .transactions()
        .commit_log()
        .status_pages()
        .values()
        .next_back()
        .unwrap()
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

/// Insert a user named `name` in one process. Returns the last status page and the ids the
/// process committed.
fn insert(sim: &mut Sim, name: &str) -> (Pid, Vec<Xid>) {
    process::run(sim, |rt| {
        let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &open::options(2));
        let first = db.testing().transactions().next();
        api::results(&db, &format!("insert users {{ name: \"{name}\" }}"));
        let ids: Vec<Xid> = (first.get()..db.testing().transactions().next().get())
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
        assert_eq!(Ok(vec![finding]), {
            let pager = db.tested_pager();
            pager.check_page(page, &pager.read_log(true))
        });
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

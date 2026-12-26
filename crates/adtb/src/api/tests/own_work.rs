//! Whole-file checks of a sound file while the threads of the database that checks it have work due:
//! the proof of a backup, and `verify` over a file its process crashed on.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use adtb_store::daemon::Role;

use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::profile::{assert_reached, share, sweep};
use adtb_testkit::search::Files;
use adtb_testkit::{common, process};

use crate::api::verify::HELD_OFF;
use crate::runtime::Threads;
use crate::test_world::{api, open};
use crate::testing::Knobs;
use crate::{ArchiveTarget, Database, Log, OpenOptions, Proof, TxnOptions, prove_in};

const FILE: &str = "backup.adt";
const TARGET: &str = "bk";
const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
";

const SETTINGS: [&str; 3] = [
    "set setting ScrubInterval = { every: Some { value: 1s } }",
    "set setting StatsWindow = { length: 1s }",
    "set setting TransactionLimit = { limit: Some { value: 1s } }",
];
const SEEDS: std::ops::Range<u64> = 0..16;

fn options() -> OpenOptions {
    open::options(2)
}

fn no_create() -> OpenOptions {
    OpenOptions {
        create: None,
        ..open::options(2)
    }
}

fn insert_text(id: i64) -> String {
    format!(r#"insert users {{ id: users.key({id}), name: "user {id}" }}"#)
}

fn insert(db: &Database<SimRuntime>, ids: std::ops::Range<i64>) {
    for id in ids {
        api::results(db, &insert_text(id));
    }
}

fn archive() -> ArchiveTarget {
    ArchiveTarget::path(TARGET).unwrap()
}

/// Returns a file with commits no block of the ledger seals, as a crash left it, and a backup of
/// it.
fn owing_work() -> Files {
    let mut sim = Sim::new(1, Config::default());
    let outcome = sim.run(|rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options());
        for text in SETTINGS {
            api::results(&db, text);
        }
        insert(&db, 0..3);
        api::results(&db, &format!("backup to \"{TARGET}\""));
        rt.crash_after(Duration::ZERO);
        loop {
            rt.yield_now();
        }
    });
    assert_eq!(adtb_sim::Outcome::Crashed, outcome);
    sim.files()
}

/// Run `check` over `base` once for each seed, the longest a scheduling step takes spread over
/// `steps`, in microseconds. Returns how many runs held off a daemon of each role that had woken.
fn searched(
    base: &Files,
    steps: std::ops::Range<u64>,
    check: &dyn Fn(SimRuntime),
) -> BTreeMap<&'static str, usize> {
    let mut reached = BTreeMap::new();
    let seeds = sweep(SEEDS);
    let count = seeds.end - seeds.start;
    for seed in seeds {
        let jitter = steps.start + (steps.end - steps.start) * (2 * seed + 1) / (2 * count);
        let config = Config {
            jitter: Duration::from_micros(jitter),
            switch_rate: 0.3,
            ..Config::default()
        };
        let mut sim = Sim::with_files(seed, config, base.clone());
        process::run(&mut sim, check);
        let held = std::mem::take(&mut *HELD_OFF.lock().unwrap());
        for role in held.iter().map(|r| r.name()).collect::<BTreeSet<_>>() {
            *reached.entry(role).or_default() += 1;
        }
    }
    reached
}

/// Assert that enough runs of `reached` held off each of `roles` with work due.
fn assert_held_off(reached: &BTreeMap<&'static str, usize>, roles: &[Role]) {
    for role in roles {
        let runs = reached.get(role.name()).copied().unwrap_or(0);
        let what = format!("the {} held off with work due", role.name());
        assert_reached(&what, runs, share(SEEDS, 4));
    }
}

#[test]
fn a_sound_backup_proves_while_each_thread_of_its_test_database_has_work_due() {
    let reached = searched(&owing_work(), 290..430, &|rt| {
        let got = prove_in(rt, &archive(), &Log::new([APP]), &no_create());
        assert_eq!(Ok(Proof::Proven), got);
    });
    let own = [Role::Ledger, Role::Windows, Role::Vacuum, Role::Background];
    assert_held_off(&reached, &own);
}

#[test]
fn a_sound_file_verifies_clean_while_each_thread_of_its_database_has_work_due() {
    let reached = searched(&owing_work(), 210..280, &|rt| {
        let db = open::open(&rt, FILE, &Log::new([APP]), &no_create()).unwrap();
        let read = TxnOptions {
            read_only: true,
            ..TxnOptions::default()
        };
        let watched = db.begin(&read).unwrap();
        let found = api::printed(db.testing().verify_holding().unwrap());
        assert_eq!(Vec::<String>::new(), found);
        drop(watched);
        db.close().unwrap();
    });
    let changing = Role::ALL
        .iter()
        .filter(|r| r.daemon() && r.changes_the_file());
    assert_held_off(&reached, &changing.copied().collect::<Vec<_>>());
}

#[test]
fn a_hold_asked_for_amid_a_scrub_pass_at_the_whole_budget_waits_for_one_page_at_most() {
    const SEEDS: std::ops::Range<u64> = 0..8;
    let unvacuumed = OpenOptions {
        testing: Knobs::without_background_vacuum(),
        ..options()
    };
    let mut reading = 0;
    for seed in sweep(SEEDS) {
        let mut sim = Sim::new(seed, Config::default());
        reading += process::run(&mut sim, |rt| {
            let db = open::opened(&rt, FILE, &Log::new([APP]), &unvacuumed);
            let users: Vec<String> = (0..200).map(insert_text).collect();
            api::results(&db, &users.join("\n"));
            api::results(&db, "set setting VacuumBudget = { io: 1.0, cpu: 1.0 }");
            let every = ["1s", "0s"][seed as usize % 2];
            api::results(
                &db,
                &format!("set setting ScrubInterval = {{ every: Some {{ value: {every} }} }}"),
            );
            let read = || db.testing().charged().steps;
            while read() < 3 + seed {
                common::sleep(&rt, Duration::from_micros(20));
            }
            let asked = read();
            let still = db.tested_db().txns().standstill().hold(&rt);
            let held = read();
            assert!(
                held - asked <= 1,
                "seed {seed}: the hold waited for {} pages",
                held - asked
            );
            let phase = "from j in sys::jobs select j.phase";
            let under_way = api::query(&db, phase);
            assert_eq!(vec!["\"scrub\""], under_way, "seed {seed}");
            common::sleep(&rt, Duration::from_millis(20));
            assert_eq!(held, read(), "seed {seed}: the scrub read on while held");
            drop(still);
            common::sleep(&rt, Duration::from_millis(20));
            assert!(read() > held, "seed {seed}: the scrub never went on");
            db.close().unwrap();
            usize::from(held > asked)
        });
    }
    let what = "a hold asked for while the scrub read a page";
    assert_reached(what, reading, share(SEEDS, 4));
}

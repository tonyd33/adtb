//! Whole-file checks of a sound file while the threads of the database that checks it have work due:
//! the proof of a backup, and `verify` over a file its process crashed on.

use std::collections::BTreeMap;
use std::time::Duration;

use adtb_store::daemon::Role;

use super::*;
use crate::api::verify::HELD_OFF;

const SETTINGS: [&str; 3] = [
    "set setting ScrubInterval = { every: Some { value: 1s } }",
    "set setting StatsWindow = { length: 1s }",
    "set setting TransactionLimit = { limit: Some { value: 1s } }",
];
const SEEDS: std::ops::Range<u64> = 0..16;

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
        backup_text(&db).unwrap();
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

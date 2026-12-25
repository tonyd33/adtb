//! `reindex`: its job row, rebuilds under writers and across crashes, and the release of a
//! quarantined index.

use crate::catalog_root::changing;
use adtb_testkit::refused_as;
use adtb_testkit::scratch::Scratch;
use adtb_testkit::{common, process};
use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb::key::{Entry, Value};
use adtb::runtime::{Clock, FatalIo, IoError, OpKind, Threads};
use adtb::testing::{Damage, Pid, Plant, Quarantine, Reindex, page::HEADER_LEN, panic_text};
use adtb::{CallOptions, Database, Error, FatalReason, Log, OpenOptions};
use adtb_sim::{Action, Config, Match, Outcome, Plan, Sim, SimRuntime};
use adtb_simkit::api;
use adtb_simkit::open;
use adtb_simkit::steps;
use adtb_testkit::damage::{DataFile, Files};
use adtb_testkit::{crash, seeds};

const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Identity { id: Key identities, user: Key users }
  = EmailPass { email: Text }
  | Google    { gid: Text }
  | Apple     { sub: Text }
add relation identities : Identity key id generate sequence
  unique (email) in EmailPass
  unique (gid) in Google
  unique (sub) in Apple
  index (user) in (Google | Apple)
";

const FILE: &str = "reindex.adt";
const API_PAGE: usize = 8192;
const USER_INDEX: &str = "index (user) in (Google | Apple)";
const GID_INDEX: &str = "unique (gid) in Google";
const USER_REINDEX: &str = "reindex identities index (user) in (Google | Apple)";
const PHASES: [Reindex; 5] = [
    Reindex::Scan,
    Reindex::Build,
    Reindex::CatchUp,
    Reindex::Swap,
    Reindex::Reclaim,
];

fn app_db(rt: SimRuntime) -> Database<SimRuntime> {
    open::open(&rt, FILE, &Log::new([APP]), &open::options(2)).expect("the database opens")
}

fn user_text(i: u32) -> String {
    format!(
        r#"insert users {{ id: users.key({i}), name: "n{i}" }}
               insert identities.EmailPass {{ id: identities.key({}), user: users.key({i}), email: "e{i}" }}
               insert identities.Google {{ id: identities.key({}), user: users.key({i}), gid: "g{i}" }}
               insert identities.Apple {{ id: identities.key({}), user: users.key({i}), sub: "a{i}" }}"#,
        i * 10,
        i * 10 + 1,
        i * 10 + 2,
    )
}

fn insert_user(db: &Database<SimRuntime>, i: u32) {
    api::results(db, &user_text(i));
}

fn seed_rows(db: &Database<SimRuntime>, rows: u32) {
    for i in 1..=rows {
        insert_user(db, i);
    }
}

fn wait_for_jobs(rt: &SimRuntime, db: &Database<SimRuntime>) {
    while !api::printed(api::result(db, "from j in sys::jobs select j.id")).is_empty() {
        for _ in 0..256 {
            rt.yield_now();
        }
    }
}

fn verified(db: &Database<SimRuntime>) -> Vec<String> {
    api::printed(db.testing().verify_holding().expect("verify runs"))
}

fn verified_live(db: &Database<SimRuntime>) -> Vec<String> {
    api::printed(db.verify(None).expect("verify runs"))
}

fn findings(db: &Database<SimRuntime>) -> Vec<String> {
    api::printed(api::result(db, "from f in sys::verify_findings select f"))
}

fn marks(db: &Database<SimRuntime>) -> BTreeSet<Quarantine> {
    db.testing().probe().marks()
}

fn user_mark(db: &Database<SimRuntime>) -> Quarantine {
    let t = db.testing();
    t.own_mark(t.index("app::identities", USER_INDEX).unwrap())
        .unwrap()
}

fn user_index_pages(db: &Database<SimRuntime>) -> Vec<Pid> {
    let t = db.testing();
    t.pages(t.index("app::identities", USER_INDEX).unwrap())
        .unwrap()
}

/// Returns the entries `index` of `identities` holds, from a walk of the tree.
fn entries(db: &Database<SimRuntime>, clause: &str) -> Vec<Entry> {
    let t = db.testing();
    t.all_entries(t.index("app::identities", clause).unwrap())
        .unwrap()
}

/// Assert that a probe of the user index finds the Google and Apple rows of each of `users`.
fn assert_every_row_found(db: &Database<SimRuntime>, users: impl Iterator<Item = u32>, what: &str) {
    for i in users {
        let got = api::query(
            db,
            &format!("from g in identities.Google where g.user == users.key({i}) select g.gid"),
        );
        assert_eq!(vec![format!(r#""g{i}""#)], got, "{what}: user {i}");
        let held = entries(db, USER_INDEX)
            .iter()
            .filter(|e| e.key == vec![Value::I64(i64::from(i))])
            .count();
        assert!(held >= 2, "{what}: user {i} has {held} entries");
    }
}

#[test]
fn the_result_names_the_job_and_the_row_shows_its_phase_while_it_runs() {
    process::once(1, |rt| {
        let db = app_db(rt.clone());
        seed_rows(&db, 3);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (shown, reader, hooked) = (seen.clone(), db.clone(), rt.clone());
        steps::on_reindex(&db, move |phase| {
            if phase == Reindex::Build {
                *shown.lock().unwrap() = steps::apart(
                    &hooked,
                    &reader,
                    Box::new(|db| {
                        api::printed(api::result(
                            db,
                            "from j in sys::jobs select { k: j.kind, t: j.target, p: j.phase, d: j.done }",
                        ))
                    }),
                );
            }
        });
        let got = api::printed(api::results(&db, USER_REINDEX).remove(0));
        assert_eq!(1, got.len(), "{got:?}");
        assert!(got[0].starts_with("{ job: "), "{got:?}");
        assert_eq!(
            1,
            api::printed(api::result(&db, "from j in sys::jobs select j.id")).len(),
            "the row is there when the result returns"
        );
        wait_for_jobs(&rt, &db);
        let row = seen.lock().unwrap().clone();
        assert_eq!(1, row.len(), "{row:?}");
        for part in ["Reindex", "identities", "build"] {
            assert!(row[0].contains(part), "{row:?}");
        }
        db.close().unwrap();
    });
}

#[test]
fn a_panic_in_each_phase_of_the_job_ends_the_run_and_the_next_open_keeps_every_row() {
    for phase in PHASES {
        let mut sim = Sim::new(2, Config::default());
        let after = AtomicBool::new(false);
        let during = Arc::new(Mutex::new(None));
        let run = catch_unwind(AssertUnwindSafe(|| {
            sim.run(|rt| {
                let db = app_db(rt.clone());
                seed_rows(&db, 3);
                let (hooked, seen) = (db.clone(), during.clone());
                steps::on_reindex(&db, move |p| {
                    if p == phase {
                        *seen.lock().unwrap() = Some(changing(&hooked));
                        panic!("the injected failure at {phase:?}");
                    }
                });
                api::results(&db, USER_REINDEX);
                wait_for_jobs(&rt, &db);
                after.store(true, Ordering::Relaxed);
            })
        }));
        let payload = run.expect_err("the panic ends the run");
        assert_eq!(
            Some(format!("the injected failure at {phase:?}")),
            panic_text(&*payload)
        );
        assert!(
            !after.load(Ordering::Relaxed),
            "{phase:?}: a call ran past the panic"
        );
        assert_eq!(
            Some("change Reindexing".to_owned()),
            during.lock().unwrap().take(),
            "{phase:?}: the root during the phase"
        );
        process::run(&mut sim, |rt| {
            let db = app_db(rt);
            assert_every_row_found(&db, 1..=3, &format!("{phase:?}"));
            assert_eq!(Vec::<String>::new(), verified(&db), "{phase:?}");
            assert_eq!(Vec::<String>::new(), findings(&db), "{phase:?}");
            assert_eq!("change None", changing(&db), "{phase:?}");
            db.close().unwrap();
        });
    }
}

#[test]
fn a_rebuild_under_writers_loses_no_row() {
    for seed in seeds::sweep(0..1) {
        process::once(seed, |rt| {
            let db = app_db(rt.clone());
            seed_rows(&db, 80);
            let stop = Arc::new(AtomicBool::new(false));
            let (writer, stopping) = (db.clone(), stop.clone());
            let last = Arc::new(Mutex::new(80));
            let wrote = last.clone();
            let write = rt.spawn("writer", move || {
                let mut i = 81;
                while !stopping.load(Ordering::Relaxed) && i < 200 {
                    insert_user(&writer, i);
                    *wrote.lock().unwrap() = i;
                    i += 1;
                }
            });
            api::results(&db, "reindex identities");
            wait_for_jobs(&rt, &db);
            stop.store(true, Ordering::Relaxed);
            rt.join(write);
            let last = *last.lock().unwrap();
            assert_every_row_found(&db, 1..=last, &format!("seed {seed}"));
            assert_eq!(Vec::<String>::new(), verified_live(&db), "seed {seed}");
            db.close().unwrap();
        });
    }
}

#[test]
fn a_write_keeps_its_uniqueness_check_across_a_rebuild() {
    process::once(4, |rt| {
        let db = app_db(rt.clone());
        seed_rows(&db, 5);
        let refused = Arc::new(Mutex::new(Vec::new()));
        let (writer, out, hooked) = (db.clone(), refused.clone(), rt.clone());
        steps::on_reindex(&db, move |phase| {
            let e = steps::apart(
                &hooked,
                &writer,
                Box::new(|db| {
                    api::failure(
                        db,
                        r#"insert identities.Google { id: identities.key(9000), user: users.key(1), gid: "g1" }"#,
                    )
                }),
            );
            out.lock().unwrap().push(format!("{phase:?}: {e:?}"));
        });
        api::results(&db, "reindex identities index (gid) in Google");
        wait_for_jobs(&rt, &db);
        assert!(refused.lock().unwrap().len() >= 4, "{refused:?}");
        db.close().unwrap();
    });
}

/// Returns the instant the run of seed `seed` reaches each phase.
fn phase_times(seed: u64) -> Vec<(Reindex, adtb::runtime::Instant)> {
    let times = Arc::new(Mutex::new(Vec::new()));
    let out = times.clone();
    let mut sim = Sim::new(seed, Config::default());
    process::run(&mut sim, move |rt| {
        let db = crash_body(&rt);
        let (clock, seen) = (rt.clone(), out);
        let flushing = db.clone();
        steps::on_reindex(&db, move |phase| {
            seen.lock().unwrap().push((phase, clock.now()));
            flushing.testing().flush_log();
        });
        api::results(&db, USER_REINDEX);
        wait_for_jobs(&rt, &db);
        db.close().unwrap();
    });
    times.lock().unwrap().clone()
}

fn crash_body(rt: &SimRuntime) -> Database<SimRuntime> {
    let db = app_db(rt.clone());
    seed_rows(&db, 40);
    steps::on_reindex(&db, |_| {});
    db
}

#[test]
fn a_crash_at_each_stage_keeps_an_index_that_finds_every_row_and_leaks_nothing() {
    adtb_heap_cap::raise_cap(3 << 30);
    for seed in seeds::sweep(0..1) {
        let times = phase_times(seed);
        assert!(times.len() >= 4, "seed {seed}: {times:?}");
        crash::silence_fatal_panics();
        for (phase, at) in times {
            let mut sim = Sim::new(seed, Config::default());
            sim.crash_at(at);
            let ran = sim.run(|rt| {
                let db = crash_body(&rt);
                let flushing = db.clone();
                steps::on_reindex(&db, move |_| {
                    flushing.testing().flush_log();
                });
                api::results(&db, USER_REINDEX);
                wait_for_jobs(&rt, &db);
                db.close().unwrap();
            });
            assert_eq!(Outcome::Crashed, ran, "seed {seed} phase {phase:?}");
            process::run(&mut sim, |rt| {
                let db = app_db(rt);
                assert_every_row_found(&db, 1..=40, &format!("seed {seed} phase {phase:?}"));
                assert_eq!(
                    Vec::<String>::new(),
                    verified(&db),
                    "seed {seed} phase {phase:?}"
                );
                db.close().unwrap();
            });
        }
    }
}

/// Returns a simulator over a seeded file with the last page of the user index flipped on disk.
fn with_damaged_user_index(seed: u64, top: bool) -> Sim {
    let mut sim = Sim::new(seed, Config::default());
    let page = process::run(&mut sim, |rt| {
        let db = app_db(rt);
        seed_rows(&db, 300);
        let pages = user_index_pages(&db);
        assert!(pages.len() > 1, "{pages:?}");
        let page = if top {
            pages[0]
        } else {
            *pages.last().unwrap()
        };
        db.close().unwrap();
        page
    });
    let mut files = sim.files();
    DataFile::new(FILE, API_PAGE).flip(&mut files, page, 300 - HEADER_LEN);
    Sim::with_files(seed, Config::default(), files)
}

fn quarantine_user_index(db: &Database<SimRuntime>) {
    api::failure(
        db,
        "from g in identities.Google where g.user == users.key(300) select g.gid",
    );
    assert_eq!(BTreeSet::from([user_mark(db)]), marks(db));
}

fn both_examples_run(db: &Database<SimRuntime>, id: u32) {
    let probe = "from g in identities.Google where g.user == users.key(3) select g.gid";
    let before = api::query(db, probe);
    assert!(before.contains(&r#""g3""#.to_owned()), "{before:?}");
    api::results(
        db,
        &format!(
            r#"insert identities.Google {{ id: identities.key({id}), user: users.key(3), gid: "g-{id}" }}"#
        ),
    );
    assert_eq!(before.len() + 1, api::query(db, probe).len());
}

#[test]
fn a_quarantined_index_is_restored_whichever_page_is_damaged() {
    for (seed, top) in [(5, false), (6, true)] {
        let mut sim = with_damaged_user_index(seed, top);
        process::run(&mut sim, |rt| {
            let db = app_db(rt.clone());
            quarantine_user_index(&db);
            api::results(&db, USER_REINDEX);
            wait_for_jobs(&rt, &db);
            assert_eq!(BTreeSet::new(), marks(&db), "top {top}");
            both_examples_run(&db, 9000);
            assert_every_row_found(&db, 1..=2, "restored");
            assert_eq!(Vec::<String>::new(), verified(&db), "top {top}");
            db.close().unwrap();
        });
        process::run(&mut sim, |rt| {
            let db = app_db(rt);
            assert_eq!(BTreeSet::new(), marks(&db), "the release survives restart");
            assert_every_row_found(&db, 1..=2, "after restart");
            both_examples_run(&db, 9001);
            assert_eq!(Vec::<String>::new(), verified(&db), "top {top}");
            db.close().unwrap();
        });
    }
}

/// Seed a file, damage the root of the user index with its records still in the log, restore it
/// and return the instant the rebuild reclaims, if `report` is given.
fn restore_damaged_root(
    rt: &SimRuntime,
    report: Option<Arc<Mutex<Option<adtb::runtime::Instant>>>>,
) {
    let db = app_db(rt.clone());
    seed_rows(&db, 5);
    let root = user_index_pages(&db)[0];
    db.testing()
        .plant(Plant::Refuse {
            page: root,
            damage: Damage::Checksum,
        })
        .unwrap();
    api::failure(
        &db,
        "from g in identities.Google where g.user == users.key(3) select g.gid",
    );
    assert_eq!(BTreeSet::from([user_mark(&db)]), marks(&db));
    let clock = rt.clone();
    steps::on_reindex(&db, move |phase| {
        if phase == Reindex::Reclaim
            && let Some(at) = &report
        {
            *at.lock().unwrap() = Some(clock.now());
        }
    });
    api::results(&db, USER_REINDEX);
    wait_for_jobs(rt, &db);
    db.close().unwrap();
}

#[test]
fn a_crash_after_overwriting_a_damaged_root_replays_its_image() {
    let at = Arc::new(Mutex::new(None));
    let mut sim = Sim::new(19, Config::default());
    let report = at.clone();
    process::run(&mut sim, move |rt| restore_damaged_root(&rt, Some(report)));
    let at = at.lock().unwrap().expect("the rebuild reclaims");
    crash::silence_fatal_panics();
    let mut sim = Sim::new(19, Config::default());
    sim.crash_at(at);
    assert_eq!(
        Outcome::Crashed,
        sim.run(|rt| restore_damaged_root(&rt, Some(Arc::new(Mutex::new(None)))))
    );
    process::run(&mut sim, |rt| {
        let db = app_db(rt);
        assert_eq!(BTreeSet::new(), marks(&db));
        assert_every_row_found(&db, 1..=5, "after the crash");
        assert_eq!(Vec::<String>::new(), verified(&db));
        db.close().unwrap();
    });
}

#[test]
fn the_mark_of_a_verify_finding_is_released_by_a_rebuild() {
    process::once(7, |rt| {
        let db = app_db(rt.clone());
        seed_rows(&db, 10);
        let t = db.testing();
        let index = t.index("app::identities", USER_INDEX).unwrap();
        let entry = entries(&db, USER_INDEX).remove(0);
        let gone = entry.clone();
        t.plant(Plant::DropEntry { index, entry: gone }).unwrap();
        let found = api::printed(db.verify(None).unwrap());
        assert!(found.iter().any(|f| f.contains("Missing")), "{found:?}");
        assert_eq!(BTreeSet::from([user_mark(&db)]), marks(&db));
        api::results(&db, "reindex identities");
        wait_for_jobs(&rt, &db);
        assert_eq!(BTreeSet::new(), marks(&db));
        assert!(entries(&db, USER_INDEX).contains(&entry));
        assert_eq!(Vec::<String>::new(), verified_live(&db));
        db.close().unwrap();
    });
}

#[test]
fn a_crash_at_each_stage_of_a_release_leaves_the_mark_and_old_index_or_neither() {
    let files = {
        let sim = with_damaged_user_index(8, false);
        sim.files()
    };
    let times = Arc::new(Mutex::new(Vec::new()));
    let seen = times.clone();
    let mut sim = Sim::with_files(8, Config::default(), files.clone());
    process::run(&mut sim, move |rt| {
        let db = app_db(rt.clone());
        quarantine_user_index(&db);
        let clock = rt.clone();
        steps::on_reindex(&db, move |phase| {
            seen.lock().unwrap().push((phase, clock.now()));
        });
        api::results(&db, USER_REINDEX);
        wait_for_jobs(&rt, &db);
        db.close().unwrap();
    });
    let times = times.lock().unwrap().clone();
    assert!(
        times.iter().any(|(p, _)| *p == Reindex::Reclaim),
        "{times:?}"
    );
    crash::silence_fatal_panics();
    for (phase, at) in times {
        let mut sim = Sim::with_files(8, Config::default(), files.clone());
        sim.crash_at(at);
        let ran = sim.run(|rt| {
            let db = app_db(rt.clone());
            quarantine_user_index(&db);
            steps::on_reindex(&db, |_| {});
            api::results(&db, USER_REINDEX);
            wait_for_jobs(&rt, &db);
            db.close().unwrap();
        });
        assert_eq!(Outcome::Crashed, ran, "phase {phase:?}");
        process::run(&mut sim, |rt| {
            let db = app_db(rt.clone());
            if marks(&db).is_empty() {
                assert!(
                    [Reindex::Sweep, Reindex::Reclaim].contains(&phase),
                    "the swap had not run at {phase:?}"
                );
                assert_every_row_found(&db, 1..=2, &format!("{phase:?}"));
            } else {
                assert_eq!(BTreeSet::from([user_mark(&db)]), marks(&db), "{phase:?}");
                api::results(&db, USER_REINDEX);
                wait_for_jobs(&rt, &db);
                assert_eq!(BTreeSet::new(), marks(&db), "{phase:?}");
                assert_every_row_found(&db, 1..=2, &format!("{phase:?}"));
            }
            db.close().unwrap();
        });
        process::run(&mut sim, |rt| {
            let db = app_db(rt);
            assert_eq!(BTreeSet::new(), marks(&db), "{phase:?}");
            assert_eq!(Vec::<String>::new(), verified(&db), "{phase:?}");
            db.close().unwrap();
        });
    }
}

#[test]
fn a_page_of_the_old_index_damaged_during_the_build_does_not_stop_it() {
    process::once(9, |rt| {
        let db = app_db(rt.clone());
        seed_rows(&db, 300);
        let page = *user_index_pages(&db).last().unwrap();
        let hit = db.clone();
        steps::on_reindex(&db, move |phase| {
            if phase == Reindex::Build {
                hit.testing()
                    .plant(Plant::Refuse {
                        page,
                        damage: Damage::Checksum,
                    })
                    .unwrap();
            }
        });
        api::results(&db, USER_REINDEX);
        wait_for_jobs(&rt, &db);
        assert_eq!(Vec::<String>::new(), findings(&db));
        assert_every_row_found(&db, (1..=300).step_by(20), "after the build");
        assert_eq!(Vec::<String>::new(), verified(&db));
        db.close().unwrap();
    });
}

/// Commit a second Google row with `gid` by a raw write to the heap, past the unique index.
fn raw_duplicate(db: &Database<SimRuntime>, gid: &str) {
    let t = db.testing();
    let heap = t.heap("app::identities", "Google").unwrap();
    let row = vec![Value::I64(7777), Value::I64(1), Value::Text(gid.to_owned())];
    t.plant(Plant::Insert {
        heap,
        rows: vec![row],
    })
    .unwrap();
}

#[test]
fn a_unique_duplicate_fails_the_rebuild_keeping_the_old_index_mark_and_no_new_page() {
    process::once(10, |rt| {
        let db = app_db(rt.clone());
        seed_rows(&db, 5);
        raw_duplicate(&db, "g1");
        let t = db.testing();
        let mark = t
            .own_mark(t.index("app::identities", GID_INDEX).unwrap())
            .unwrap();
        t.plant(Plant::Mark(mark)).unwrap();
        let before = entries(&db, GID_INDEX);
        let allocated = t.allocated().unwrap();
        api::results(&db, "reindex identities index (gid) in Google");
        wait_for_jobs(&rt, &db);
        assert_eq!(before, entries(&db, GID_INDEX));
        assert_eq!(BTreeSet::from([mark]), marks(&db));
        assert!(
            allocated.len() + 2 >= t.allocated().unwrap().len(),
            "the new pages are freed"
        );
        let (marks, got) = crate::scrub::marks_apart(findings(&db));
        assert_eq!(
            vec![format!("app::identities {GID_INDEX} is quarantined")],
            marks
        );
        assert_eq!(1, got.len(), "{got:?}");
        for part in ["Structure", "app::identities", GID_INDEX, "duplicate"] {
            assert!(got[0].contains(part), "{part}: {got:?}");
        }
        db.close().unwrap();
    });
}

#[test]
fn a_deleted_row_and_a_new_one_of_one_key_are_no_duplicate() {
    process::once(11, |rt| {
        let db = app_db(rt.clone());
        seed_rows(&db, 3);
        api::results(
            &db,
            "delete g in identities.Google where key g == identities.key(11)",
        );
        api::results(
            &db,
            r#"insert identities.Google { id: identities.key(5000), user: users.key(1), gid: "g1" }"#,
        );
        api::results(&db, "reindex identities");
        wait_for_jobs(&rt, &db);
        assert_eq!(Vec::<String>::new(), findings(&db));
        assert_eq!(Vec::<String>::new(), verified_live(&db));
        db.close().unwrap();
    });
}

/// Returns the findings of a rebuild of the key index of 1000 users under a grant of 32768
/// bytes and `spill` bytes of spill space, the engine's bound with `None`, and the name of user
/// 500 the key index then finds.
fn rebuilt_past_its_grant(spill: Option<usize>) -> (Vec<String>, Vec<String>) {
    process::once(13, |rt| {
        let db = app_db(rt.clone());
        api::results(
            &db,
            r#"insert users from (
                 from a in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9], b in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
                      c in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]
                 select { id: users.key(a * 100 + b * 10 + c + 1),
                          name: "n" ++ print(a * 100 + b * 10 + c + 1) })"#,
        );
        db.close().unwrap();
        let options = OpenOptions {
            query_memory: adtb::QueryMemory::default()
                .with_budget(Some(32768))
                .with_per_query(Some(32768)),
            testing: adtb::testing::Knobs::default().with_spill_bytes(spill),
            ..open::options(2)
        };
        let db = open::open(&rt, FILE, &Log::new([APP]), &options).expect("the database opens");
        api::results(&db, "reindex users");
        while !api::query(&db, "from j in sys::jobs select j.id").is_empty() {
            for _ in 0..256 {
                rt.yield_now();
            }
        }
        let found = api::query(
            &db,
            "from u in users where key u == users.key(500) select u.name",
        );
        let got = (findings(&db), found);
        db.close().unwrap();
        got
    })
}

#[test]
fn a_rebuild_past_its_memory_grant_spills_its_entries_and_is_refused_with_no_spill_space() {
    let (findings, found) = rebuilt_past_its_grant(None);
    assert_eq!(Vec::<String>::new(), findings);
    assert_eq!(vec![r#""n500""#.to_owned()], found);
    let (findings, found) = rebuilt_past_its_grant(Some(0));
    let stated: Vec<&str> = findings
        .iter()
        .filter_map(|f| f.split_once("where: ").map(|(_, w)| w))
        .collect();
    let refused = r#""reindex of app::users key id: the build needs more than its memory grant of 32768 bytes and its spill bound of 0 bytes" }"#;
    assert_eq!(vec![refused], stated);
    assert_eq!(vec![r#""n500""#.to_owned()], found);
}

/// Returns whether a write of a row and of a row's name went through during the rebuild.
/// Under the default budget of four grants, four vacuums waiting for the vacuum lock a rebuild of
/// several indexes holds take every grant the rebuild does not, and the rebuild, whose grant
/// serves each index, still ends, and each vacuum then runs.
#[test]
fn vacuums_waiting_on_a_rebuild_leave_it_a_grant_for_each_index() {
    process::once(15, |rt| {
        let db = app_db(rt.clone());
        seed_rows(&db, 5);
        let vacuums = Arc::new(Mutex::new(Vec::new()));
        let during = Arc::new(Mutex::new(None));
        let (spawned, saw, clock, inner) =
            (vacuums.clone(), during.clone(), rt.clone(), db.clone());
        steps::on_reindex(&db, move |phase| {
            if phase != Reindex::Build || saw.lock().unwrap().is_some() {
                return;
            }
            for n in 0..4 {
                let v = inner.clone();
                spawned
                    .lock()
                    .unwrap()
                    .push(clock.spawn(&format!("vacuum {n}"), move || {
                        api::results(&v, "vacuum identities");
                    }));
            }
            for _ in 0..2000 {
                clock.yield_now();
            }
            *saw.lock().unwrap() = Some(inner.testing().granted_and_waiting());
        });
        api::results(&db, "reindex identities");
        wait_for_jobs(&rt, &db);
        let full = during
            .lock()
            .unwrap()
            .map(|(granted, waiting)| (granted, waiting > 0));
        assert_eq!(
            Some((4 << 26, true)),
            full,
            "the budget is full while the rebuild runs"
        );
        for t in vacuums.lock().unwrap().drain(..) {
            rt.join(t);
        }
        assert_eq!(Vec::<String>::new(), verified_live(&db));
        db.close().unwrap();
    });
}

fn writes_during(seed: u64, how: &str) -> bool {
    process::once(seed, |rt| {
        let db = app_db(rt.clone());
        seed_rows(&db, 5);
        let done = Arc::new(AtomicBool::new(false));
        let thread = Arc::new(Mutex::new(None));
        let (writer, finished, clock, held) =
            (db.clone(), done.clone(), rt.clone(), thread.clone());
        let during = Arc::new(Mutex::new(None));
        let saw = during.clone();
        steps::on_reindex(&db, move |phase| {
            if phase == Reindex::Build {
                let (w, f) = (writer.clone(), finished.clone());
                *held.lock().unwrap() = Some(clock.spawn("writer", move || {
                    api::results(
                        &w,
                        "delete g in identities.Google where key g == identities.key(21)",
                    );
                    f.store(true, Ordering::Release);
                }));
                for _ in 0..2000 {
                    clock.yield_now();
                }
                *saw.lock().unwrap() = Some(finished.load(Ordering::Acquire));
            }
        });
        api::results(&db, &format!("{USER_REINDEX} {how}"));
        wait_for_jobs(&rt, &db);
        let joined = thread.lock().unwrap().take().unwrap();
        rt.join(joined);
        assert!(
            done.load(Ordering::Acquire),
            "the write ends after the rebuild"
        );
        assert_eq!(Vec::<String>::new(), verified_live(&db));
        db.close().unwrap();
        during.lock().unwrap().unwrap()
    })
}

#[test]
fn offline_blocks_writes_until_the_rebuild_ends() {
    assert!(!writes_during(12, "offline"));
}

#[test]
fn online_does_not_block_writes() {
    assert!(writes_during(13, "online"));
}

#[test]
fn reindex_of_a_relation_rebuilds_its_key_index_too() {
    process::once(14, |rt| {
        let db = app_db(rt.clone());
        seed_rows(&db, 5);
        let t = db.testing();
        let mark = t
            .own_mark(t.index("app::identities", "key id").unwrap())
            .unwrap();
        t.plant(Plant::Mark(mark)).unwrap();
        api::results(&db, "reindex identities");
        wait_for_jobs(&rt, &db);
        assert_eq!(BTreeSet::new(), marks(&db));
        insert_user(&db, 99);
        assert_eq!(Vec::<String>::new(), verified_live(&db));
        db.close().unwrap();
    });
}

#[test]
fn a_clause_with_no_in_names_the_one_index_of_those_fields() {
    process::once(15, |rt| {
        let db = app_db(rt.clone());
        seed_rows(&db, 3);
        api::results(&db, "reindex identities index (user)");
        wait_for_jobs(&rt, &db);
        assert_eq!(Vec::<String>::new(), findings(&db));
        assert_every_row_found(&db, 1..=3, "rebuilt by fields");
        db.close().unwrap();
    });
}

const AMBIGUOUS: &str = r"module app
add module app
add type T = { id: Key ts, a: I64 }
add relation ts : T key id generate sequence
  index (a)
  unique (a)
";

#[test]
fn a_clause_with_no_in_over_several_indexes_is_invalid_and_names_in() {
    process::once(16, |rt| {
        let db = Database::open_in(
            rt,
            "ambiguous.adt",
            &Log::new([AMBIGUOUS]),
            &open::options(2),
        )
        .expect("the database opens");
        let e = api::failure(&db, "reindex ts index (a)");
        assert!(api::is_invalid(&e), "{e:?}");
        assert!(format!("{e:?}").contains("`in`"), "{e:?}");
        db.close().unwrap();
    });
}

#[test]
fn a_quarantined_heap_fails_reindex_and_a_database_mark_stays() {
    process::once(17, |rt| {
        let db = app_db(rt);
        seed_rows(&db, 3);
        let t = db.testing();
        let mark = t
            .own_mark(t.heap("app::identities", "Apple").unwrap())
            .unwrap();
        t.plant(Plant::Mark(mark)).unwrap();
        let e = api::failure(&db, "reindex identities");
        assert!(format!("{e:?}").contains("Quarantined"), "{e:?}");
        assert_eq!(
            Vec::<String>::new(),
            api::printed(api::result(&db, "from j in sys::jobs select j.id"))
        );
        t.plant(Plant::Unmark(mark)).unwrap();
        t.plant(Plant::Mark(Quarantine::Database)).unwrap();
        let e = api::failure(&db, "reindex identities");
        assert!(format!("{e:?}").contains("Quarantined"), "{e:?}");
        assert_eq!(BTreeSet::from([Quarantine::Database]), marks(&db));
    });
}

#[test]
fn a_close_stops_a_running_job_before_its_swap_and_the_old_index_stays() {
    let mut sim = Sim::new(18, Config::default());
    process::run(&mut sim, |rt| {
        let db = app_db(rt.clone());
        seed_rows(&db, 5);
        let phases = Arc::new(Mutex::new(Vec::new()));
        let (seen, clock) = (phases.clone(), rt.clone());
        let started = Arc::new(AtomicBool::new(false));
        let scanning = started.clone();
        steps::on_reindex(&db, move |phase| {
            seen.lock().unwrap().push(phase);
            if phase == Reindex::Scan {
                scanning.store(true, Ordering::Release);
                for _ in 0..2000 {
                    clock.yield_now();
                }
            }
        });
        api::results(&db, USER_REINDEX);
        while !started.load(Ordering::Acquire) {
            rt.yield_now();
        }
        db.close().unwrap();
        let phases = phases.lock().unwrap().clone();
        assert!(!phases.contains(&Reindex::Swap), "{phases:?}");
    });
    process::run(&mut sim, |rt| {
        let db = app_db(rt);
        assert_every_row_found(&db, 1..=5, "after the close");
        assert_eq!(Vec::<String>::new(), verified(&db));
        db.close().unwrap();
    });
}

fn scratch(name: &str) -> Scratch {
    Scratch::new("reindex", name)
}

fn real_options() -> OpenOptions {
    open::options(2)
}

#[test]
fn a_real_file_restores_a_damaged_index_and_keeps_it_across_a_reopen() {
    let dir = scratch("damaged");
    let path = dir.join("app.adt");
    let path = path.to_str().unwrap().to_owned();
    let log = Log::new([APP]);
    let db = Database::open(&path, &log, &real_options()).unwrap();
    let run =
        |db: &Database, text: &str| db.query_text(text, &[], &CallOptions::default()).unwrap();
    for i in 1..=5 {
        run(
            &db,
            &format!(
                "insert users {{ id: users.key({i}), name: \"n{i}\" }}\ninsert identities.Google {{ id: identities.key({i}), user: users.key({i}), gid: \"g{i}\" }}\ninsert identities.Apple {{ id: identities.key({}), user: users.key({i}), sub: \"a{i}\" }}",
                i + 1000
            ),
        );
    }
    let (page, page_size) = {
        let t = db.testing();
        let index = t.index("app::identities", USER_INDEX).unwrap();
        (
            *t.pages(index).unwrap().last().unwrap(),
            t.probe().page_size(),
        )
    };
    db.close().unwrap();
    let mut files = Files::from([("file".to_owned(), std::fs::read(&path).unwrap())]);
    DataFile::new("file", page_size).flip(&mut files, page, 300 - HEADER_LEN);
    std::fs::write(&path, &files["file"]).unwrap();
    let db = Database::open(&path, &log, &real_options()).unwrap();
    let probe = "from g in identities.Google where g.user == users.key(5) select g.gid";
    refused_as(
        db.query_text(probe, &[], &CallOptions::default()),
        &Error::Fatal {
            reason: FatalReason::Quarantined {
                what: "app::identities index (user) in (Google | Apple)".to_owned(),
            },
        },
        "fatal: app::identities index (user) in (Google | Apple) is quarantined",
    );
    assert_eq!(1, db.testing().probe().marks().len());
    run(&db, USER_REINDEX);
    let idle = |db: &Database| {
        let rows = run(db, "from j in sys::jobs select j.id").items.remove(0);
        rows.count() == 0
    };
    while !idle(&db) {
        std::thread::yield_now();
    }
    assert!(db.testing().probe().marks().is_empty());
    run(
        &db,
        r#"insert identities.Google { id: identities.key(100001), user: users.key(5), gid: "gnew" }"#,
    );
    db.close().unwrap();
    let db = Database::open(&path, &log, &real_options()).unwrap();
    assert!(db.testing().probe().marks().is_empty());
    run(&db, probe);
    db.close().unwrap();
}

#[test]
fn a_grant_runs_while_a_set_setting_waits_for_a_rebuild_holding_the_vacuum_lock() {
    process::once(18, |rt| {
        let db = app_db(rt.clone());
        seed_rows(&db, 3);
        db.role_authority().create_role("ann").unwrap();
        let (open, building) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let (gate, reached, clock) = (open.clone(), building.clone(), rt.clone());
        steps::on_reindex(&db, move |phase| {
            if phase == Reindex::Build {
                reached.store(true, Ordering::Release);
                while !gate.load(Ordering::Acquire) {
                    common::sleep(&clock, Duration::from_millis(1));
                }
            }
        });
        api::results(&db, USER_REINDEX);
        while !building.load(Ordering::Acquire) {
            common::sleep(&rt, Duration::from_millis(1));
        }
        let paused = db.testing().rebuild_waits();
        let setter = db.clone();
        let set = rt.spawn("set setting", move || {
            api::results(
                &setter,
                "explain from u in users select u\nset setting RetentionWindow = { length: 2h }",
            );
        });
        while db.testing().rebuild_waits() == paused {
            common::sleep(&rt, Duration::from_millis(1));
        }
        let granted = Arc::new(AtomicBool::new(false));
        let (granter, done) = (db.clone(), granted.clone());
        let grant = rt.spawn("grant", move || {
            let authority = granter.role_authority();
            let owner = authority.session("owner").unwrap();
            authority
                .grant(&owner, "grant read catalog::settings to ann")
                .unwrap();
            done.store(true, Ordering::Release);
        });
        for _ in 0..5000 {
            if granted.load(Ordering::Acquire) {
                break;
            }
            common::sleep(&rt, Duration::from_millis(1));
        }
        let ran = granted.load(Ordering::Acquire);
        open.store(true, Ordering::Release);
        rt.join(grant);
        rt.join(set);
        wait_for_jobs(&rt, &db);
        assert!(ran, "the grant waited for the rebuild");
        assert_eq!(
            vec!["2h".to_owned()],
            api::query(
                &db,
                "from s in catalog::settings.RetentionWindow select s.length"
            )
        );
        db.close().unwrap();
    });
}

/// Returns the text of the fatal I/O failure `run` raised, or what it returned or raised instead.
fn fatal_of<T: std::fmt::Debug>(run: impl FnOnce() -> T) -> String {
    match catch_unwind(AssertUnwindSafe(run)) {
        Ok(got) => format!("returned {got:?}"),
        Err(p) => p
            .downcast_ref::<FatalIo>()
            .map_or_else(|| "another panic".to_owned(), ToString::to_string),
    }
}

/// Every kind of op that changes a file or a directory.
fn changes() -> Match {
    Match::kinds([
        OpKind::Write,
        OpKind::Sync,
        OpKind::SyncDir,
        OpKind::Allocate,
        OpKind::CreateNew,
        OpKind::CreateDir,
        OpKind::Remove,
        OpKind::RemoveDir,
        OpKind::Rename,
    ])
}

#[test]
fn a_rebuild_under_way_at_each_phase_when_a_fatal_io_failure_lands_changes_no_file_after_it() {
    let failed = "fatal I/O error: write: Failed".to_owned();
    for phase in PHASES {
        let mut sim = Sim::new(2, Config::default());
        let mut seen = None;
        let outcome = sim.run(|rt| {
            let db = app_db(rt.clone());
            seed_rows(&db, 3);
            let (held, go, resumed) = (
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            );
            let (hook_rt, h, g, r) = (rt.clone(), held.clone(), go.clone(), resumed.clone());
            steps::on_reindex(&db, move |p| {
                if p == phase {
                    h.store(true, Ordering::SeqCst);
                    while !g.load(Ordering::SeqCst) {
                        hook_rt.yield_now();
                    }
                    r.store(true, Ordering::SeqCst);
                }
            });
            api::results(&db, USER_REINDEX);
            for _ in 0..10_000 {
                if held.load(Ordering::SeqCst) {
                    break;
                }
                rt.yield_now();
            }
            let reached = held.load(Ordering::SeqCst);
            rt.arm(
                Match::kinds([OpKind::Write, OpKind::Sync])
                    .prefixed(FILE)
                    .containing("-log/"),
            );
            rt.plan(Plan::new().at(0, Action::Fail(IoError::Failed)));
            let fatal = fatal_of(|| {
                db.query_text(&user_text(9), &[], &CallOptions::default())
                    .map(|rows| rows.items.len())
            });
            rt.disarm();
            rt.arm(changes().prefixed(FILE));
            let before = rt.numbered().kinds().len();
            go.store(true, Ordering::SeqCst);
            for _ in 0..10_000 {
                if resumed.load(Ordering::SeqCst) {
                    break;
                }
                rt.yield_now();
            }
            let ran_past = resumed.load(Ordering::SeqCst);
            common::sleep(&rt, Duration::from_millis(100));
            let dropped = fatal_of(move || drop(db));
            let after = rt.numbered().kinds()[before..].to_vec();
            seen = Some((reached, fatal, ran_past, dropped, after));
        });
        assert_eq!(Outcome::Finished, outcome, "{phase:?}");
        assert_eq!(
            Some((true, failed.clone(), true, failed.clone(), vec![])),
            seen,
            "{phase:?}"
        );
    }
}

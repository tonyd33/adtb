//! A crash under live writers, page flushes and checkpoints: every acknowledged commit is kept.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::runtime::{Runtime, Threads};
use adtb_sim::{Config, Outcome, Sim};
use adtb_sys::runtime::Faults;

const USERS: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
";

fn commit_user<R: Runtime>(db: &crate::Database<R>, id: i64) {
    let text = format!(r#"insert users {{ id: users.key({id}), name: "user {id}" }}"#);
    let mut t = db.begin(&crate::TxnOptions::default()).unwrap();
    t.query_text(&text, &[], &crate::TxnCallOptions::default())
        .unwrap();
    t.commit(None).unwrap();
}

/// Keep every commit acknowledged under checkpoints and page flushes of other threads across a
/// crash.
#[test]
fn first_checkpoint_under_live_writers_keeps_every_acked_commit() {
    use crate::test_world::open;
    let log = || crate::Log::new([USERS]);
    let file = "checkpointed.adt";
    for seed in adtb_testkit::profile::sweep(40..42) {
        let acked: Arc<Mutex<Vec<i64>>> = Arc::default();
        let checkpoints: Arc<Mutex<Vec<usize>>> = Arc::default();
        let torn = Faults {
            torn_p: 0.5,
            ..Faults::none(512)
        };
        let mut sim = Sim::new(
            seed,
            Config {
                faults: torn,
                ..Config::default()
            },
        );
        adtb_testkit::process::run(&mut sim, |rt| {
            open::opened(&rt, file, &log(), &open::options(2))
                .close()
                .unwrap();
        });
        let (shared, taken) = (acked.clone(), checkpoints.clone());
        let outcome = sim.run(move |rt| {
            let db = open::opened(&rt, file, &log(), &open::options(2));
            rt.crash_after(Duration::from_millis(20));
            for w in 0..2 {
                let (db, acked) = (db.clone(), shared.clone());
                rt.spawn("writer", move || {
                    for id in (w..).step_by(2) {
                        commit_user(&db, id);
                        acked.lock().unwrap().push(id);
                    }
                });
            }
            let other = db.clone();
            rt.spawn("flusher", move || {
                loop {
                    other.testing().flush_pages(usize::MAX);
                }
            });
            while shared.lock().unwrap().is_empty() {
                rt.yield_now();
            }
            loop {
                db.testing().flush_pages(usize::MAX);
                db.testing().checkpoint();
                taken.lock().unwrap().push(shared.lock().unwrap().len());
                rt.yield_now();
            }
        });
        assert_eq!(Outcome::Crashed, outcome, "seed {seed}");
        let acked: BTreeSet<i64> = acked.lock().unwrap().iter().copied().collect();
        let first = checkpoints.lock().unwrap().first().copied();
        let after = first.expect("a checkpoint completed before the crash");
        assert!(
            acked.len() > after,
            "seed {seed}: no commit acknowledged after the first checkpoint"
        );
        adtb_testkit::process::run(&mut sim, |rt| {
            let none = crate::OpenOptions {
                create: None,
                ..open::options(2)
            };
            let db = open::open(&rt, file, &log(), &none).unwrap();
            let rows = crate::test_world::api::query(&db, "from u in users select u.id");
            let rows: BTreeSet<i64> = rows
                .iter()
                .map(|r| {
                    r.trim_start_matches("users.key(")
                        .trim_end_matches(')')
                        .parse()
                        .unwrap()
                })
                .collect();
            assert!(
                acked.is_subset(&rows),
                "seed {seed}: {:?} lost",
                acked.difference(&rows)
            );
            let holding = db.testing().verify_holding().unwrap().count();
            assert_eq!(0, holding, "seed {seed}");
            db.close().unwrap();
        });
    }
}

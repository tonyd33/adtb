//! A run of `verify` beside writers of hot chains, some rolled back, finds nothing.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::runtime::Threads;
use crate::{CallOptions, Database, Log};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::process;

use crate::test_world::api;
use crate::test_world::open;

const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
  index (name)
add type Identity { id: Key identities, user: Key users }
  = EmailPass { email: Text }
  | Google    { gid: Text }
add relation identities : Identity key id generate sequence
  index (user) in Google
  index (user)
add constraint named =
  from u in users
  where scalar_len(u.name) == 0
  select u
";

const NAME: &str = "verify.adt";
const PAGE_SIZE: usize = 8192;

fn seed_app(db: &Database<SimRuntime>) {
    for i in 1..=20 {
        api::results(
            db,
            &format!(
                r#"insert users {{ id: users.key({i}), name: "n{i}" }}
                   insert identities.Google {{ id: identities.key({i}), user: users.key({i}), gid: "g{i}" }}"#
            ),
        );
    }
}

fn verified(db: &Database<SimRuntime>, relation: Option<&str>) -> Vec<String> {
    api::printed(db.verify(relation).expect("verify runs"))
}

#[test]
fn a_run_finds_nothing_under_writers_of_hot_chains_some_rolled_back() {
    for seed in adtb_testkit::seeds::sweep(0..1) {
        stressed(seed, |rt| {
            let db = stressed_db(rt.clone());
            seed_app(&db);
            let stop = Arc::new(AtomicBool::new(false));
            let workers: Vec<_> = (1..=3i64)
                .map(|row| {
                    let (rt2, db, stop) = (rt.clone(), db.clone(), stop.clone());
                    rt.spawn(&format!("writer {row}"), move || {
                        let text = format!(
                            r#"update i in identities where key i == identities.key({row})
                               set Google {{ i with gid: "hot" }}"#
                        );
                        let mut n = 0;
                        while !stop.load(Ordering::Relaxed) {
                            let mut t = db.begin(&crate::TxnOptions::default()).unwrap();
                            let run = |t: &mut crate::AdHocTransaction<'_, SimRuntime>| {
                                t.query_text(&text, &[], &crate::TxnCallOptions::default())
                                    .is_ok()
                            };
                            if run(&mut t) && run(&mut t) && n % 2 == 0 {
                                t.commit(None).ok();
                            } else {
                                t.rollback().ok();
                            }
                            db.query_text("vacuum identities", &[], &CallOptions::default())
                                .expect("a writer vacuums");
                            n += 1;
                            rt2.yield_now();
                        }
                    })
                })
                .collect();
            let got = verified(&db, None);
            assert_eq!(Vec::<String>::new(), got, "seed {seed} under writers");
            stop.store(true, Ordering::Relaxed);
            for t in workers {
                rt.join(t);
            }
            let mut t = db.begin(&crate::TxnOptions::default()).unwrap();
            api::in_txn_results(
                &mut t,
                r#"update i in identities where key i == identities.key(1)
                   set Google { i with gid: "rolled back" }"#,
            );
            t.rollback().unwrap();
            run_text(&db, "vacuum identities");
            assert_eq!(Vec::<String>::new(), verified(&db, None), "seed {seed}");
            let got = api::printed(db.testing().verify_holding().unwrap());
            assert_eq!(Vec::<String>::new(), got, "seed {seed}");
        });
    }
}

/// Run `body` as the one process of a simulation that switches threads often inside page memory.
fn stressed(seed: u64, body: impl FnOnce(SimRuntime)) {
    let config = Config {
        switch_rate: 0.3,
        ..Config::default()
    };
    let mut sim = Sim::new(seed, config);
    process::run(&mut sim, body);
}

/// Open the database over a pool small enough that the checks of a run read from the file.
fn stressed_db(rt: SimRuntime) -> Database<SimRuntime> {
    let options = crate::OpenOptions {
        pool_bytes: Some(64 * PAGE_SIZE as u64),
        ..open::options(2)
    };
    open::open(&rt, NAME, &Log::new([APP]), &options).expect("the database opens")
}

fn run_text(db: &Database<SimRuntime>, text: &str) {
    db.query_text(text, &[], &CallOptions::default())
        .unwrap_or_else(|e| panic!("`{text}`: {e}"));
}

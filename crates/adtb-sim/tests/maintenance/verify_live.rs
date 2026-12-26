//! A run of `verify` beside writers of hot chains, some rolled back, finds nothing, and the relation
//! it is given is one name.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use adtb::runtime::Threads;
use adtb::{CallOptions, Error, RejectReason};
use adtb_sim::SimRuntime;

use adtb_simkit::api;
use adtb_simkit::verify::{run_text, seed_app, stressed, stressed_db, verified};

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
                            let mut t = db.begin(&adtb::TxnOptions::default()).unwrap();
                            let run = |t: &mut adtb::AdHocTransaction<'_, SimRuntime>| {
                                t.query_text(&text, &[], &adtb::TxnCallOptions::default())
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
            let mut t = db.begin(&adtb::TxnOptions::default()).unwrap();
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

/// A relation given to `verify` is one name: whatever else it holds is part of the name, which
/// then names no relation.
#[test]
fn a_relation_given_to_verify_is_read_as_a_name_and_nothing_else() {
    let refused = [
        ("users; vacuum users", "no `users; vacuum users` in scope"),
        ("users\nvacuum users", "no `users\nvacuum users` in scope"),
        (
            "users\napply migrations",
            "no `users\napply migrations` in scope",
        ),
        (
            "users\nfinalize upgrade",
            "no `users\nfinalize upgrade` in scope",
        ),
        ("users vacuum users", "no `users vacuum users` in scope"),
        ("users // note", "no `users // note` in scope"),
        ("\"users\"", "no `\"users\"` in scope"),
        ("users.Ctor", "no `users.Ctor` in scope"),
        ("Users", "no `Users` in scope"),
        ("", "no `` in scope"),
        ("app::users::x", "module `app` declares no `users::x`"),
        ("app::", "module `app` declares no ``"),
        ("::users", "no module ``"),
    ];
    stressed(0, |rt| {
        let db = stressed_db(rt);
        seed_app(&db);
        let before = verified(&db, Some("users"));
        for (name, detail) in refused {
            let expected = Error::Rejected {
                reason: RejectReason::Invalid {
                    detail: detail.to_owned(),
                },
            };
            adtb_testkit::refused_as(db.verify(Some(name)), &expected, detail);
        }
        assert_eq!(before, verified(&db, Some("users")));
        assert_eq!(before, verified(&db, Some("app::users")));
        run_text(&db, "verify users");
    });
}

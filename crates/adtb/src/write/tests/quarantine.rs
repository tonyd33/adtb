use crate::testing::{Object, Plant};
use adtb_testkit::process;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::runtime::{Clock, Threads};
use crate::{CallOptions, TxnCallOptions, TxnOptions};
use adtb_sim::{Config, Sim};
use adtb_store::storage::{Damage, PageError, Quarantine};

use crate::test_world::api;
use crate::test_world::quarantine::{app_db, churn_lists, marks, quarantined, real_lists, seed};
use adtb_sys::os::OsRuntime;
use adtb_testkit::scratch::Scratch;

/// Yield until `limit` passes.
fn wait(rt: &OsRuntime, limit: Duration) {
    let deadline = rt.now() + limit;
    while rt.now() < deadline {
        rt.yield_now();
    }
}

#[test]
fn mapping_a_damaged_heap_page_never_marks_an_index_that_is_changing() {
    let dir = Scratch::new("quarantine", "engine");
    let (rt, db) = real_lists(dir.path());
    db.query_text(
        r#"insert us { id: us.key(1), name: "a" }"#,
        &[],
        &CallOptions::default(),
    )
    .unwrap();
    let t = db.testing();
    let page = t.pages(t.heap("app::us", "U").unwrap()).unwrap()[0];
    let heap = t.own_mark(t.heap("app::us", "U").unwrap()).unwrap();
    db.testing()
        .plant(Plant::Refuse {
            page,
            damage: Damage::Checksum,
        })
        .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..3)
        .map(|writer| {
            let (db, stop) = (db.clone(), stop.clone());
            rt.spawn(&format!("writer {writer}"), move || {
                churn_lists(&db, writer, &stop);
            })
        })
        .collect();
    let mappers: Vec<_> = (0..48)
        .map(|i| {
            let (db, stop) = (db.clone(), stop.clone());
            rt.spawn(&format!("mapper {i}"), move || {
                while !stop.load(Ordering::Relaxed) {
                    let met = PageError {
                        pid: page,
                        damage: Damage::Checksum,
                    };
                    let planted = db.testing().plant(Plant::FailOn(met)).unwrap();
                    let e = planted.refused().expect("a page error is refused");
                    assert_eq!(
                        &crate::write::Error::Quarantined {
                            objects: BTreeMap::from([(heap, None)]),
                            by: crate::write::By::Met,
                        },
                        e.error()
                    );
                }
            })
        })
        .collect();
    wait(&rt, Duration::from_millis(1100));
    stop.store(true, Ordering::Relaxed);
    for t in writers.into_iter().chain(mappers) {
        rt.join(t);
    }
    assert_eq!(BTreeSet::from([heap]), marks(&db));
}

#[test]
fn a_checkpoint_meeting_a_damaged_list_page_marks_nothing_until_the_next_commit_maps_it() {
    let mut sim = Sim::new(100, Config::default());
    process::run(&mut sim, |rt| {
        let db = app_db(rt);
        seed(&db);
        let t = db.testing();
        let list = t.root(Object::DamageList).unwrap();
        let mut tx = db.begin(&TxnOptions::default()).unwrap();
        let insert = r#"insert users { id: users.key(99), name: "x" }"#;
        tx.query_text(insert, &[], &TxnCallOptions::default())
            .unwrap();
        let damage = Damage::Checksum;
        t.plant(Plant::Refuse { page: list, damage }).unwrap();
        t.checkpoint();
        assert_eq!(None, db.tested_pager().to_fold(), "the fold is refused");
        assert_eq!(BTreeSet::new(), marks(&db), "the checkpoint");
        assert_eq!(
            (Some(&damage), None),
            (
                t.probe().records().pages().get(&list),
                t.probe().mapped_to(list)
            ),
            "the checkpoint"
        );
        let refused = tx.commit(None).expect_err("the commit maps the record");
        assert_eq!("the database", quarantined(&refused));
        assert_eq!(
            Some(BTreeSet::from([Quarantine::Database])),
            t.probe().mapped_to(list)
        );
        assert_eq!(BTreeSet::from([Quarantine::Database]), marks(&db));
        db.close().unwrap();
    });
}

#[test]
fn a_checkpoint_meeting_an_unreadable_list_page_leaves_the_database_writable_and_unmarked() {
    let mut sim = Sim::new(101, Config::default());
    process::run(&mut sim, |rt| {
        let db = app_db(rt);
        seed(&db);
        let t = db.testing();
        let list = t.root(Object::DamageList).unwrap();
        let damage = Damage::Unreadable;
        t.plant(Plant::Refuse { page: list, damage }).unwrap();
        t.plant(Plant::RefuseKeptStore).unwrap();
        assert_eq!(Some(list), db.tested_pager().to_fold(), "a record to fold");
        t.checkpoint();
        assert_eq!(
            None,
            db.tested_pager().to_fold(),
            "the fold took the record"
        );
        assert_ne!(list, t.root(Object::DamageList).unwrap(), "the list moved");
        api::results(&db, r#"insert users { id: users.key(99), name: "x" }"#);
        assert_eq!(BTreeSet::new(), marks(&db));
        assert_eq!(None, t.probe().mapped_to(list));
        let pages = t.pages(Object::CatalogRows).unwrap();
        api::close_meeting_one_of(db, &pages);
    });
}

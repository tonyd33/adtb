use adtb::testing::{Damage, Failed, Object, Pid, Plant, Quarantine};
use adtb_testkit::scratch::Scratch;
use adtb_testkit::{process, profile};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb::Value as Val;
use adtb::key::{Entry, Tid, Value};
use adtb::runtime::{Clock, OpKind, Runtime, Threads};
use adtb::{
    CallOptions, Database, Error, FatalReason, Log, OpenOptions, Pins, Registration, RejectReason,
    TaskOptions, TxnCallOptions, TxnOptions,
};
use adtb_sim::{Config, Match, Sim, SimRuntime};

use adtb_simkit::api;
use adtb_simkit::open;
use adtb_sys::os::{Backend, OsRuntime};
use adtb_testkit::damage::DataFile;

const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Identity { id: Key identities, user: Key users }
  = EmailPass { email: Text }
  | Google    { gid: Text }
  | Apple     { sub: Text }
add relation identities : Identity key id generate sequence
  index (user) in (Google | Apple)
  index (gid) in Google
add type Note = { id: Key notes, about: Key users }
add relation notes : Note key id generate sequence
  index (about)
add type Label = { id: Key tags, owner: Key users }
add relation tags : Label key id generate sequence
  index (owner)
add constraint no_apple_tags =
  from t in tags
  from a in identities.Apple
  where a.user == t.owner
  select t
";

const FILE: &str = "quarantine.adt";
const API_PAGE: usize = 8192;
const DATA: DataFile = DataFile::new(FILE, API_PAGE);
const ALL: &str = "from i in identities select i.id";
const BY_USER: &str = "from i in identities.Google where i.user == users.key(3) select i.gid";
const ROWS: &str = "from i in identities select i";
const USER_INDEX: &str = "index (user) in (Google | Apple)";

fn reads() -> Registration {
    Registration::new(
        "reads",
        "import app
query by_key (k: Key identities) -> Set (Key identities) =
  from i in identities where i.id == k select i.id
query by_gid (g: Text) -> Set (Key identities) =
  from i in identities.Google where i.gid == g select i.id
query google_of (u: Key users) -> Set Text =
  from i in identities.Google where i.user == u select i.gid
fn every_id () -> Set (Key identities) = from i in identities select i.id
query through_fn () -> Set (Key identities) = every_id()
",
    )
}

fn open_app(rt: SimRuntime) -> Database<SimRuntime> {
    let options = OpenOptions {
        registrations: vec![reads()],
        ..open::options(2)
    };
    Database::open_in(rt, FILE, &Log::new([APP]), &options).expect("the database opens")
}

fn seed(db: &Database<SimRuntime>) {
    for i in 1..=6 {
        api::results(
            db,
            &format!(
                r#"insert users {{ id: users.key({i}), name: "n{i}" }}
                   insert identities.EmailPass {{ id: identities.key({}), user: users.key({i}), email: "e{i}" }}
                   insert identities.Google {{ id: identities.key({}), user: users.key({i}), gid: "g{i}" }}
                   insert identities.Apple {{ id: identities.key({}), user: users.key({i}), sub: "a{i}" }}"#,
                i * 10,
                i * 10 + 1,
                i * 10 + 2,
            ),
        );
    }
}

fn heap_page(db: &Database<SimRuntime>, relation: &str, ctor: &str) -> Pid {
    let t = db.testing();
    t.pages(t.heap(relation, ctor).unwrap()).unwrap()[0]
}

fn index_page(db: &Database<SimRuntime>, relation: &str, clause: &str) -> Pid {
    let t = db.testing();
    *t.pages(t.index(relation, clause).unwrap())
        .unwrap()
        .last()
        .unwrap()
}

fn apple(db: &Database<SimRuntime>) -> Pid {
    heap_page(db, "app::identities", "Apple")
}

fn google(db: &Database<SimRuntime>) -> Pid {
    heap_page(db, "app::identities", "Google")
}

fn user_index(db: &Database<SimRuntime>) -> Pid {
    index_page(db, "app::identities", USER_INDEX)
}

fn quarantined(e: &Error) -> &str {
    match e {
        Error::Fatal {
            reason: FatalReason::Quarantined { what },
        } => what,
        other => panic!("not Quarantined: {other:?}"),
    }
}

fn failed_on(db: &Database<SimRuntime>, text: &str) -> String {
    quarantined(&api::failure(db, text)).to_owned()
}

fn marks<R: Runtime>(db: &Database<R>) -> BTreeSet<Quarantine> {
    db.testing().probe().marks()
}

fn apple_mark(db: &Database<SimRuntime>) -> Quarantine {
    let t = db.testing();
    t.own_mark(t.heap("app::identities", "Apple").unwrap())
        .unwrap()
}

fn user_index_mark(db: &Database<SimRuntime>) -> Quarantine {
    let t = db.testing();
    t.own_mark(t.index("app::identities", USER_INDEX).unwrap())
        .unwrap()
}

#[test]
fn an_io_failure_sets_no_mark_and_stays_a_storage_failure() {
    let mut sim = Sim::new(17, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        db.testing()
            .plant(Plant::Refuse {
                page: apple(&db),
                damage: Damage::Unreadable,
            })
            .unwrap();
        assert!(
            matches!(
                api::failure(&db, ALL),
                Error::Fatal {
                    reason: FatalReason::Storage { .. }
                }
            ),
            "{:?}",
            api::failure(&db, ALL)
        );
        assert!(marks(&db).is_empty());
        let unread = Error::Fatal {
            reason: FatalReason::Storage {
                detail: format!("page {} is unreadable", apple(&db).0),
            },
        };
        assert_eq!(Some(unread), db.verify(Some("identities")).err());
        assert!(marks(&db).is_empty(), "verify marks no I/O failure");
    });
}

#[test]
fn concurrent_readers_of_one_damaged_page_set_one_mark() {
    for seed_no in adtb_testkit::seeds::sweep(20..22) {
        let mut sim = Sim::new(seed_no, Config::default());
        process::run(&mut sim, |rt| {
            let db = open_app(rt.clone());
            seed(&db);
            db.testing()
                .plant(Plant::Refuse {
                    page: apple(&db),
                    damage: Damage::Checksum,
                })
                .unwrap();
            let before = db.testing().probe().durable();
            let readers: Vec<_> = (0..4)
                .map(|i| {
                    let db = db.clone();
                    rt.spawn(&format!("reader {i}"), move || {
                        assert_eq!("app::identities.Apple", failed_on(&db, ALL));
                    })
                })
                .collect();
            for r in readers {
                rt.join(r);
            }
            assert_eq!(
                BTreeSet::from([apple_mark(&db)]),
                marks(&db),
                "seed {seed_no}"
            );
            assert!(db.testing().probe().durable() > before, "seed {seed_no}");
            let once = db.testing().probe().durable();
            db.testing().plant(Plant::Mark(apple_mark(&db))).unwrap();
            assert_eq!(once, db.testing().probe().durable(), "seed {seed_no}");
        });
    }
}

#[test]
fn verify_findings_mark_the_index_they_name() {
    let mut sim = Sim::new(33, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        let t = db.testing();
        let ix = t.index("app::identities", USER_INDEX).unwrap();
        let gone = t.entries(ix, &[Value::I64(5)]).unwrap().remove(0);
        t.plant(Plant::DropEntry {
            index: ix,
            entry: gone,
        })
        .unwrap();
        let found = api::printed(db.verify(Some("identities")).unwrap());
        assert!(found[0].starts_with("Missing"), "{found:?}");
        assert_eq!(BTreeSet::from([user_index_mark(&db)]), marks(&db));
        assert_eq!(1, api::query(&db, BY_USER).len());
    });
    let mut sim = Sim::new(34, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        let t = db.testing();
        let heap = t.heap("app::identities", "Google").unwrap();
        let page = t.pages(heap).unwrap()[0];
        let ix = t.index("app::identities", USER_INDEX).unwrap();
        let ctor = *t.ctors(ix).unwrap().iter().next().unwrap();
        let orphan = Entry {
            key: vec![Value::I64(1000)],
            ctor,
            tid: Tid::new(page.0, 400).unwrap(),
        };
        t.plant(Plant::AddEntry {
            index: ix,
            entry: orphan,
        })
        .unwrap();
        let found = api::printed(db.verify(None).unwrap());
        assert!(found.iter().any(|r| r.starts_with("Orphan")), "{found:?}");
        assert_eq!(BTreeSet::from([user_index_mark(&db)]), marks(&db));
    });
}

#[test]
fn a_failed_mark_does_not_hide_the_damage() {
    let mut sim = Sim::new(37, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        let marks_page = db.testing().root(Object::Marks).unwrap();
        db.testing()
            .plant(Plant::Refuse {
                page: marks_page,
                damage: Damage::Checksum,
            })
            .unwrap();
        db.testing()
            .plant(Plant::Refuse {
                page: apple(&db),
                damage: Damage::Checksum,
            })
            .unwrap();
        let what = failed_on(&db, ALL);
        assert!(what.starts_with("app::identities.Apple"), "{what}");
        assert!(what.contains("only in memory"), "{what}");
        let apple = apple_mark(&db);
        assert_eq!(BTreeSet::from([apple, Quarantine::Database]), marks(&db));
        assert_eq!("the database", failed_on(&db, ALL));
    });
}

fn seed_many(db: &Database<SimRuntime>, n: i64) {
    let mut text = String::new();
    for i in 100..100 + n {
        text.push_str(&format!(
            "insert users {{ id: users.key({i}), name: \"n{i}\" }}\n insert identities.Google {{ id: identities.key({i}), user: users.key({i}), gid: \"g{i}\" }}\n"
        ));
        if i % 50 == 0 {
            api::results(db, &text);
            text.clear();
        }
    }
    if !text.is_empty() {
        api::results(db, &text);
    }
}

fn index_pages(db: &Database<SimRuntime>) -> (Pid, Vec<Pid>) {
    let t = db.testing();
    let index = t.index("app::identities", USER_INDEX).unwrap();
    let pages = t.pages(index).unwrap();
    assert!(pages.len() >= 3, "{pages:?}");
    (t.root(index).unwrap(), pages)
}

#[test]
fn two_finders_of_different_objects_keep_both_marks() {
    for s in adtb_testkit::seeds::sweep(0..6) {
        let mut sim = Sim::new(s, Config::default());
        process::run(&mut sim, |rt| {
            let db = open_app(rt.clone());
            let finders: Vec<_> = (0..2u32)
                .map(|i| {
                    let db = db.clone();
                    rt.spawn(&format!("marker {i}"), move || {
                        let t = db.testing();
                        t.plant(Plant::Mark(Quarantine::Heap(1000 + i))).unwrap();
                    })
                })
                .collect();
            for t in finders {
                rt.join(t);
            }
            assert_eq!(2, marks(&db).len(), "seed {s}: {:?}", marks(&db));
            db.close().unwrap();
        });
        process::run(&mut sim, |rt| {
            let db = open_app(rt);
            assert_eq!(2, marks(&db).len(), "seed {s}: {:?}", marks(&db));
        });
    }
}

#[test]
fn a_second_finder_of_one_object_returns_with_the_mark_durable() {
    for s in adtb_testkit::seeds::sweep(0..6) {
        let mut sim = Sim::new(s, Config::default());
        process::run(&mut sim, |rt| {
            let db = open_app(rt.clone());
            let finders: Vec<_> = (0..3u32)
                .map(|i| {
                    let db = db.clone();
                    rt.spawn(&format!("marker {i}"), move || {
                        let t = db.testing();
                        t.plant(Plant::Mark(Quarantine::Heap(1000))).unwrap();
                        let marks_page = t.root(Object::Marks).unwrap();
                        let at = adtb::testing::page::lsn(&t.probe().page(marks_page).unwrap());
                        assert!(t.probe().durable() > at, "seed {s} marker {i}");
                    })
                })
                .collect();
            for t in finders {
                rt.join(t);
            }
        });
    }
}

#[test]
fn two_damaged_pages_of_one_index_mark_the_index() {
    let mut sim = Sim::new(50, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        seed_many(&db, 900);
        let (_, pages) = index_pages(&db);
        db.testing()
            .plant(Plant::Refuse {
                page: pages[pages.len() - 1],
                damage: Damage::Checksum,
            })
            .unwrap();
        db.testing()
            .plant(Plant::Refuse {
                page: pages[pages.len() - 2],
                damage: Damage::Checksum,
            })
            .unwrap();
        db.verify(Some("identities")).unwrap();
        assert_eq!(BTreeSet::from([user_index_mark(&db)]), marks(&db));
    });
}

#[test]
fn a_damaged_root_and_leaf_of_one_index_mark_the_index() {
    let mut sim = Sim::new(62, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        seed_many(&db, 900);
        let (root, pages) = index_pages(&db);
        let leaf = *pages.iter().rev().find(|p| **p != root).unwrap();
        db.testing()
            .plant(Plant::Refuse {
                page: root,
                damage: Damage::Checksum,
            })
            .unwrap();
        db.testing()
            .plant(Plant::Refuse {
                page: leaf,
                damage: Damage::Checksum,
            })
            .unwrap();
        db.verify(None).unwrap();
        assert_eq!(BTreeSet::from([user_index_mark(&db)]), marks(&db));
    });
}

#[test]
fn an_io_failure_in_the_walk_marks_nothing() {
    let mut sim = Sim::new(64, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        let t = db.testing();
        let heap = t.heap("app::identities", "Apple").unwrap();
        let unheld = t
            .plant(Plant::Orphan {
                kind: adtb::testing::PageKind::Quarantine,
                owner: 0,
            })
            .unwrap()
            .page()
            .unwrap();
        let root = t.owned(heap).unwrap()[0];
        db.testing()
            .plant(Plant::Refuse {
                page: root,
                damage: Damage::Unreadable,
            })
            .unwrap();
        db.testing()
            .plant(Plant::Refuse {
                page: unheld,
                damage: Damage::Checksum,
            })
            .unwrap();
        let unread = Error::Fatal {
            reason: FatalReason::Storage {
                detail: format!("page {} is unreadable", root.0),
            },
        };
        assert_eq!(Some(unread), db.verify(None).err());
        assert!(marks(&db).is_empty(), "{:?}", marks(&db));
    });
}

#[test]
fn rot_on_a_free_page_marks_nothing() {
    let mut sim = Sim::new(51, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        let t = db.testing();
        let pid = t
            .plant(Plant::Orphan {
                kind: adtb::testing::PageKind::Quarantine,
                owner: 0,
            })
            .unwrap()
            .page()
            .unwrap();
        t.plant(Plant::Free(pid)).unwrap();
        db.testing()
            .plant(Plant::Refuse {
                page: pid,
                damage: Damage::Checksum,
            })
            .unwrap();
        let found = api::printed(db.verify(None).unwrap());
        assert!(found.iter().any(|r| r.starts_with("Checksum")), "{found:?}");
        assert_eq!(BTreeSet::new(), marks(&db));
    });
}

#[test]
fn an_allocated_page_every_walk_misses_marks_the_database() {
    let mut sim = Sim::new(53, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        let pid = db
            .testing()
            .plant(Plant::Orphan {
                kind: adtb::testing::PageKind::Quarantine,
                owner: 0,
            })
            .unwrap()
            .page()
            .unwrap();
        db.testing()
            .plant(Plant::Refuse {
                page: pid,
                damage: Damage::Checksum,
            })
            .unwrap();
        db.verify(None).unwrap();
        assert_eq!(BTreeSet::from([Quarantine::Database]), marks(&db));
    });
}

#[test]
fn rot_in_the_kept_store_is_a_finding_with_no_mark() {
    let mut sim = Sim::new(54, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        db.testing().plant(Plant::RefuseKeptStore).unwrap();
        let found = api::printed(db.verify(None).unwrap());
        assert!(found.iter().any(|r| r.starts_with("Checksum")), "{found:?}");
        assert_eq!(BTreeSet::new(), marks(&db));
    });
}

#[test]
fn an_io_failure_on_the_marks_page_fails_the_load_and_marks_nothing() {
    let mut sim = Sim::new(83, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        let t = db.testing();
        let page = t.root(Object::Marks).unwrap();
        t.plant(Plant::Mark(Quarantine::Index(5))).unwrap();
        db.testing()
            .plant(Plant::Refuse {
                page,
                damage: Damage::Unreadable,
            })
            .unwrap();
        let e = match t.plant(Plant::LoadMarks(page)) {
            Err(Failed::Page(e)) => e,
            other => panic!("the page cannot be read: {other:?}"),
        };
        assert_eq!(Damage::Unreadable, e.damage);
        assert_eq!(BTreeSet::from([Quarantine::Index(5)]), t.probe().marks());
    });
}

const SAPP: &str = r"module app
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
";

#[test]
fn writers_and_vacuum_under_verify_set_no_false_mark() {
    for s in adtb_testkit::seeds::sweep(0..1) {
        let mut sim = Sim::new(
            s,
            Config {
                switch_rate: 0.3,
                ..Config::default()
            },
        );
        process::run(&mut sim, |rt| {
            let options = OpenOptions {
                pool_bytes: Some(64 * 8192),
                ..open::options(2)
            };
            let db = Database::open_in(rt.clone(), "s.adt", &Log::new([SAPP]), &options).unwrap();
            for i in 1..=5 {
                api::results(
                    &db,
                    &format!(
                        r#"insert users {{ id: users.key({i}), name: "n{i}" }}
                           insert identities.Google {{ id: identities.key({i}), user: users.key({i}), gid: "g{i}" }}"#
                    ),
                );
            }
            let stop = Arc::new(AtomicBool::new(false));
            let writers: Vec<_> = (0..2i64)
                .map(|w| {
                    let (db, stop, rt2) = (db.clone(), stop.clone(), rt.clone());
                    rt.spawn(&format!("writer {w}"), move || {
                        let mut n = 0i64;
                        while !stop.load(Ordering::Relaxed) {
                            let row = 1000 + w * 100_000 + n;
                            for t in [
                                format!(
                                    r#"insert users {{ id: users.key({row}), name: "w{row}" }}
                                       insert identities.Google {{ id: identities.key({row}), user: users.key({row}), gid: "g" }}"#
                                ),
                                format!(
                                    r#"update u in users where key u == users.key({row}) set User {{ u with name: "r{row}" }}"#
                                ),
                                format!("delete i in identities where key i == identities.key({row})"),
                                "vacuum identities".to_owned(),
                            ] {
                                if let Err(e) = db.query_text(&t, &[], &CallOptions::default()) {
                                    assert!(e.is_serialization(), "seed {s}: {t}: {e:?}");
                                }
                            }
                            n += 1;
                            rt2.yield_now();
                        }
                    })
                })
                .collect();
            let got = api::printed(db.verify(None).unwrap());
            assert_eq!(Vec::<String>::new(), got, "seed {s}");
            stop.store(true, Ordering::Relaxed);
            for t in writers {
                rt.join(t);
            }
            assert_eq!(BTreeSet::new(), db.testing().probe().marks(), "seed {s}");
        });
    }
}

/// Returns a new scratch directory for a test on real threads.
fn scratch(name: &str) -> Scratch {
    Scratch::new("quarantine", name)
}

const LISTS: &str = r"module app
add module app
add type U = { id: Key us, name: Text }
add relation us : U key id generate sequence
add type L = { id: Key ls, s: Text }
add relation ls : L key id generate sequence
  index (s)
";

/// Insert and delete rows of `ls`, by `writer`, and vacuum `ls`, until `stop`. Fail on any error
/// but a serialization failure.
fn churn_lists(db: &Database, writer: i64, stop: &AtomicBool) {
    let run = |text: &str| match db.query_text(text, &[], &CallOptions::default()) {
        Ok(_) => {}
        Err(e) if e.is_serialization() => {}
        Err(e) => panic!("{text:.60}: {e:?}"),
    };
    let mut round = 0;
    while !stop.load(Ordering::Relaxed) {
        round += 1;
        let keys = (0..50).map(|i| writer * 1_000_000 + round * 1000 + i);
        let pad = "x".repeat(1500);
        let mut insert = String::new();
        let mut delete = String::new();
        for k in keys {
            insert.push_str(&format!(
                "insert ls {{ id: ls.key({k}), s: \"{k:08}{pad}\" }}\n"
            ));
            delete.push_str(&format!("delete l in ls where key l == ls.key({k})\n"));
        }
        run(&insert);
        run(&delete);
        run("vacuum ls");
    }
}

fn real_lists(name: &str) -> (Scratch, OsRuntime, Database) {
    let dir = scratch(name);
    let rt = OsRuntime::new(dir.to_path_buf(), Backend::Pool { threads: 4 });
    let options = OpenOptions {
        create: Some(adtb::CreateOptions::default()),
        workers: Some(2),
        ..OpenOptions::default()
    };
    let db = Database::open_in(rt.clone(), "f.adt", &Log::new([LISTS]), &options).unwrap();
    (dir, rt, db)
}

#[test]
fn verify_of_indexes_that_are_changing_finds_and_marks_nothing() {
    let (_dir, rt, db) = real_lists("verify");
    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..3)
        .map(|writer| {
            let (db, stop) = (db.clone(), stop.clone());
            rt.spawn(&format!("writer {writer}"), move || {
                churn_lists(&db, writer, &stop);
            })
        })
        .collect();
    let deadline = rt.now() + Duration::from_millis(800);
    let mut runs = 0;
    while rt.now() < deadline {
        let found = api::printed(db.verify(None).unwrap());
        assert_eq!(Vec::<String>::new(), found, "run {runs}");
        runs += 1;
    }
    stop.store(true, Ordering::Relaxed);
    for t in writers {
        rt.join(t);
    }
    assert!(runs > 0);
    assert_eq!(BTreeSet::new(), marks(&db));
}

#[test]
fn a_large_value_page_fails_as_storage_unmarked_while_its_store_walk_stops_then_maps_to_its_constructor()
 {
    let mut sim = Sim::new(64, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        let long = "x".repeat(40_000);
        api::results(
            &db,
            &format!(
                r#"insert users {{ id: users.key(1), name: "n" }}
                   insert identities.Apple {{ id: identities.key(1), user: users.key(1), sub: "{long}" }}"#
            ),
        );
        let t = db.testing();
        let large = t.large("app::identities", "Apple").unwrap();
        let page = *t.owned(large).unwrap().last().unwrap();
        db.testing()
            .plant(Plant::Refuse {
                page,
                damage: Damage::Checksum,
            })
            .unwrap();
        let flip = || {
            t.plant(Plant::FlipOwner(t.root(large).unwrap())).unwrap();
        };
        flip();
        for attempt in 0..2 {
            let e = api::failure(&db, ROWS);
            let failed = Error::Fatal {
                reason: FatalReason::Storage {
                    detail: format!("page {} fails its checksum", page.0),
                },
            };
            assert_eq!(failed, e, "attempt {attempt}");
            assert_eq!(BTreeSet::new(), marks(&db), "attempt {attempt}");
        }
        flip();
        assert_eq!("app::identities.Apple", failed_on(&db, ROWS));
        let apple = mark_named(&db, "app::identities", "Apple");
        assert_eq!(BTreeSet::from([apple]), marks(&db));
    });
}

const GOOGLE_901: &str =
    r#"insert identities.Google { id: identities.key(901), user: users.key(1), gid: "g901" }"#;
const GOOGLE_901_IDS: &str = "from i in identities.Google where i.gid == \"g901\" select i.id";

fn mark_named(db: &Database<SimRuntime>, relation: &str, ctor: &str) -> Quarantine {
    let t = db.testing();
    t.own_mark(t.heap(relation, ctor).unwrap()).unwrap()
}

/// Commit a transaction that runs `write`, with `mark` set after the write. Returns what the
/// commit fails with.
#[must_use]
fn refused_commit(db: &Database<SimRuntime>, write: &str, mark: Quarantine) -> String {
    let mut t = db.begin(&TxnOptions::default()).unwrap();
    api::in_txn_results(&mut t, write);
    db.testing().plant(Plant::Mark(mark)).unwrap();
    quarantined(&t.commit(None).unwrap_err()).to_owned()
}

#[test]
fn a_commit_after_a_mark_on_its_heap_or_a_sibling_heap_fails_and_leaves_nothing() {
    for ctor in ["Google", "Apple", "EmailPass"] {
        let mut sim = Sim::new(91, Config::default());
        process::run(&mut sim, |rt| {
            let db = open_app(rt);
            seed(&db);
            let mark = mark_named(&db, "app::identities", ctor);
            let what = refused_commit(&db, GOOGLE_901, mark);
            assert_eq!(format!("app::identities.{ctor}"), what);
            db.testing().plant(Plant::Unmark(mark)).unwrap();
            assert!(api::query(&db, GOOGLE_901_IDS).is_empty(), "{ctor}");
        });
    }
}

#[test]
fn a_commit_after_a_mark_its_write_checks_read_fails() {
    let mut sim = Sim::new(92, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        let note = "insert notes { id: notes.key(901), about: users.key(1) }";
        let mark = mark_named(&db, "app::users", "User");
        assert_eq!("app::users.User", refused_commit(&db, note, mark));
        db.testing().plant(Plant::Unmark(mark)).unwrap();
        let tag = r#"insert users { id: users.key(99), name: "n" }
                     insert tags { id: tags.key(901), owner: users.key(99) }"#;
        let mark = apple_mark(&db);
        assert_eq!(
            "app::identities.Apple",
            refused_commit(&db, tag, mark),
            "a constraint reads Apple"
        );
    });
}

#[test]
fn a_mark_on_a_constructor_a_constraint_does_not_read_leaves_its_check_to_judge_the_write() {
    for ctor in ["Google", "EmailPass"] {
        let mut sim = Sim::new(94, Config::default());
        process::run(&mut sim, |rt| {
            let db = open_app(rt);
            seed(&db);
            api::results(&db, r#"insert users { id: users.key(99), name: "n" }"#);
            let mark = mark_named(&db, "app::identities", ctor);
            db.testing().plant(Plant::Mark(mark)).unwrap();
            let violated = Error::Rejected {
                reason: RejectReason::Violated {
                    constraint: "app::no_apple_tags".to_owned(),
                    report: adtb::Report::of_rows(vec![Val::ctor(
                        0,
                        vec![Val::Int(901), Val::Int(1)],
                    )]),
                    redacted: 0,
                },
            };
            assert_eq!(
                violated,
                api::failure(
                    &db,
                    "insert tags { id: tags.key(901), owner: users.key(1) }"
                ),
                "{ctor}"
            );
            api::results(
                &db,
                "insert tags { id: tags.key(902), owner: users.key(99) }",
            );
            let mut t = db.begin(&TxnOptions::default()).unwrap();
            api::in_txn_results(
                &mut t,
                "insert tags { id: tags.key(903), owner: users.key(99) }",
            );
            t.commit(None).unwrap();
            assert_eq!(
                vec!["tags.key(902)", "tags.key(903)"],
                api::query(&db, "from t in tags select key t"),
                "{ctor}"
            );
        });
    }
}

#[test]
fn a_transaction_that_only_read_commits_under_a_mark_on_what_it_read() {
    let mut sim = Sim::new(94, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        let read_only = TxnOptions {
            read_only: true,
            ..TxnOptions::default()
        };
        for opts in [read_only, TxnOptions::default()] {
            let mut t = db.begin(&opts).unwrap();
            assert_eq!(18, api::in_txn(&mut t, ALL).len());
            let mark = apple_mark(&db);
            db.testing().plant(Plant::Mark(mark)).unwrap();
            t.commit(None).unwrap();
            db.testing().plant(Plant::Unmark(mark)).unwrap();
        }
    });
}

#[test]
fn transact_fails_once_when_a_mark_lands_before_its_commit() {
    let mut sim = Sim::new(96, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        let mut attempts = 0;
        let got = db.transact(&TxnOptions::default(), 3, |t| {
            attempts += 1;
            api::in_txn_results(t, GOOGLE_901);
            db.testing()
                .plant(Plant::Mark(user_index_mark(&db)))
                .unwrap();
            Ok(())
        });
        assert!(quarantined(&got.err().unwrap()).contains(USER_INDEX));
        assert_eq!(1, attempts);
        assert!(api::query(&db, GOOGLE_901_IDS).is_empty());
    });
}

#[test]
#[expect(clippy::too_many_lines, reason = "split it below the threshold")]
fn a_mark_lsn_follows_every_commit_kept_before_it_and_refuses_every_commit_after() {
    let seeds = adtb_testkit::seeds::sweep(0..2);
    let mut refusing = 0;
    for seed_no in seeds.clone() {
        let config = Config {
            switch_rate: 0.5,
            ..Config::default()
        };
        let mut sim = Sim::new(seed_no, config);
        process::run(&mut sim, |rt| {
            let db = open_app(rt.clone());
            seed(&db);
            let kept = Arc::new(Mutex::new(Vec::new()));
            let (between, refused) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
            let writers: Vec<_> = (0..4)
                .map(|w| {
                    let (db, clock, kept, between, refused) = (
                        db.clone(),
                        rt.clone(),
                        kept.clone(),
                        between.clone(),
                        refused.clone(),
                    );
                    rt.spawn(&format!("writer {w}"), move || {
                        while marks(&db).is_empty() {
                            let mut t = db.begin(&TxnOptions::default()).unwrap();
                            let write = "insert notes { about: users.key(1) }";
                            if t.query_text(write, &[], &TxnCallOptions::default())
                                .is_err()
                            {
                                continue;
                            }
                            between.fetch_add(1, Ordering::AcqRel);
                            let wait = adtb_testkit::entropy::below(&clock, 4) as u64;
                            let until = clock.now() + Duration::from_millis(wait);
                            while clock.now() < until {
                                clock.yield_now();
                            }
                            let got = t.commit(None);
                            between.fetch_sub(1, Ordering::AcqRel);
                            match got {
                                Ok(at) => kept.lock().unwrap().push(at.lsn),
                                Err(e) => {
                                    assert_eq!(
                                        "app::notes index (about)",
                                        quarantined(&e),
                                        "seed {seed_no}"
                                    );
                                    refused.fetch_add(1, Ordering::AcqRel);
                                }
                            }
                        }
                    })
                })
                .collect();
            let marker = {
                let (db, rt, kept) = (db.clone(), rt.clone(), kept.clone());
                rt.clone().spawn("marker", move || {
                    for _ in 0..4000 {
                        if kept.lock().unwrap().len() >= 8 && between.load(Ordering::Acquire) > 0 {
                            break;
                        }
                        rt.yield_now();
                    }
                    let page = index_page(&db, "app::notes", "index (about)");
                    db.testing()
                        .plant(Plant::Refuse {
                            page,
                            damage: Damage::Checksum,
                        })
                        .unwrap();
                    while marks(&db).is_empty() {
                        drop(db.verify(Some("notes")));
                    }
                })
            };
            for w in writers {
                rt.join(w);
            }
            rt.join(marker);
            let t = db.testing();
            let marks_page = t.root(Object::Marks).unwrap();
            let marked = adtb::testing::page::lsn(&t.probe().page(marks_page).unwrap());
            let kept = kept.lock().unwrap();
            for &at in kept.iter() {
                assert!(
                    at < marked.0,
                    "seed {seed_no}: commit at {at}, mark at {marked:?}"
                );
            }
            assert_eq!(
                kept.len(),
                api::query(&db, "from n in notes select n").len(),
                "seed {seed_no}: the notes are the kept commits"
            );
            adtb_testkit::seeds::assert_reached(
                &format!("seed {seed_no}: commits before the mark"),
                kept.len(),
                8,
            );
            if refused.load(Ordering::Acquire) > 0 {
                refusing += 1;
            }
        });
    }
    adtb_testkit::seeds::assert_reached(
        "seeds refusing a commit after the mark",
        refusing,
        seeds.count().div_ceil(2),
    );
}

#[test]
fn a_commit_waits_for_a_mark_being_set_and_is_refused() {
    let mut sim = Sim::new(100, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt.clone());
        seed(&db);
        let (wrote, go, done) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let committer = {
            let (db, rt, wrote, go, done) = (
                db.clone(),
                rt.clone(),
                wrote.clone(),
                go.clone(),
                done.clone(),
            );
            rt.clone().spawn("committer", move || {
                let mut t = db.begin(&TxnOptions::default()).unwrap();
                api::in_txn_results(&mut t, GOOGLE_901);
                wrote.store(true, Ordering::Release);
                while !go.load(Ordering::Acquire) {
                    rt.yield_now();
                }
                let got = t.commit(None);
                done.store(true, Ordering::Release);
                assert!(quarantined(&got.unwrap_err()).contains(USER_INDEX));
            })
        };
        while !wrote.load(Ordering::Acquire) {
            rt.yield_now();
        }
        db.testing()
            .plant(Plant::Refuse {
                page: user_index(&db),
                damage: Damage::Checksum,
            })
            .unwrap();
        let pause = |rt: &SimRuntime| {
            let until = rt.now() + Duration::from_millis(50);
            while rt.now() < until {
                rt.yield_now();
            }
        };
        let t = db.testing();
        let held = t.hold_page(t.root(Object::Marks).unwrap()).unwrap();
        let finder = {
            let db = db.clone();
            rt.spawn("finder", move || {
                failed_on(&db, BY_USER);
            })
        };
        pause(&rt);
        go.store(true, Ordering::Release);
        pause(&rt);
        assert!(
            !done.load(Ordering::Acquire),
            "the commit passed a mark being set"
        );
        drop(held);
        rt.join(finder);
        rt.join(committer);
    });
}

#[test]
fn a_commit_writing_a_heap_whose_damage_is_recorded_and_not_yet_mapped_is_refused() {
    let mut sim = Sim::new(96, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        let mut t = db.begin(&TxnOptions::default()).unwrap();
        api::in_txn_results(&mut t, GOOGLE_901);
        db.testing()
            .plant(Plant::Refuse {
                page: google(&db),
                damage: Damage::Checksum,
            })
            .unwrap();
        assert_eq!(BTreeSet::new(), marks(&db));
        let what = quarantined(&t.commit(None).unwrap_err()).to_owned();
        assert_eq!("app::identities.Google", what);
        let google = mark_named(&db, "app::identities", "Google");
        assert_eq!(BTreeSet::from([google]), marks(&db));
    });
}

#[test]
fn a_commit_whose_record_of_the_retention_window_is_damaged_is_refused_naming_the_database() {
    let mut sim = Sim::new(97, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt.clone());
        seed(&db);
        api::results(&db, "set setting RetentionWindow = { length: 1h }");
        api::results(&db, GOOGLE_901);
        let past = db.testing().root(Object::CommitTimes).unwrap();
        db.testing().flush();
        let mut io = rt.io();
        let (file, _) = adtb_testkit::common::open(&rt, &mut io, FILE, false).unwrap();
        let at = DATA.range(past).start as u64;
        let mut page = adtb_testkit::common::read(&rt, &mut io, file, at, API_PAGE).unwrap();
        page[300] ^= 0x10;
        adtb_testkit::common::write(&rt, &mut io, file, at, &page).unwrap();
        adtb_testkit::common::sync(&rt, &mut io, file).unwrap();
        for p in 0..4096 {
            db.testing()
                .probe()
                .page(Pid(1 << 16 | p))
                .expect("a page never written");
        }
        let mut t = db.begin(&TxnOptions::default()).unwrap();
        api::in_txn_results(&mut t, r#"insert users { name: "zed" }"#);
        assert_eq!(
            None,
            db.testing().probe().records().pages().get(&past),
            "nothing read the page yet"
        );
        let what = quarantined(&t.commit(None).unwrap_err()).to_owned();
        assert_eq!(
            Some(&Damage::Checksum),
            db.testing().probe().records().pages().get(&past)
        );
        assert_eq!("the database", what);
        assert_eq!(BTreeSet::from([Quarantine::Database]), marks(&db));
    });
}

/// The steps of the nap before another thread records damage, each its square times 40
/// microseconds.
const NAP_STEPS: [u64; 9] = [0, 10, 20, 30, 40, 45, 50, 55, 56];

#[test]
fn damage_another_thread_records_on_a_page_the_commits_walk_reads_marks_only_its_index() {
    let mut during = 0;
    for step in profile::spread(&NAP_STEPS, profile::deep(3)) {
        let mut sim = Sim::new(0, Config::default());
        process::run(&mut sim, |rt| {
            let db = open_app(rt.clone());
            seed(&db);
            let (google_page, leaf) = (google(&db), user_index(&db));
            let google = mark_named(&db, "app::identities", "Google");
            let mut t = db.begin(&TxnOptions::default()).unwrap();
            api::in_txn_results(&mut t, GOOGLE_901);
            db.testing().flush();
            for p in 0..4096 {
                db.testing()
                    .probe()
                    .page(Pid(1 << 16 | p))
                    .expect("a page never written");
            }
            db.testing()
                .plant(Plant::Refuse {
                    page: google_page,
                    damage: Damage::Checksum,
                })
                .unwrap();
            let before = db.testing().probe().walks();
            let walked_then = Arc::new(Mutex::new(None));
            let (other, rt2, then) = (db.clone(), rt.clone(), walked_then.clone());
            let detecting = rt.spawn("detecting", move || {
                let nap = Duration::from_micros(step * step * 40);
                adtb_testkit::common::sleep(&rt2, &mut rt2.io(), nap);
                *then.lock().unwrap() = Some(other.testing().probe().walks());
                other
                    .testing()
                    .plant(Plant::Refuse {
                        page: leaf,
                        damage: Damage::Checksum,
                    })
                    .unwrap();
            });
            let what = quarantined(&t.commit(None).unwrap_err()).to_owned();
            rt.join(detecting);
            let then = walked_then.lock().unwrap().expect("the thread ran");
            if then == before + 1 {
                during += 1;
            }
            assert_ne!("the database", what, "step {step}");
            let index = user_index_mark(&db);
            assert_eq!(BTreeSet::from([google, index]), marks(&db), "step {step}");
            assert_eq!(
                Some(BTreeSet::from([index])),
                db.testing().probe().mapped_to(leaf),
                "step {step}"
            );
        });
    }
    adtb_testkit::seeds::assert_reached("a record appended during the commit's walk", during, 1);
}

#[test]
fn a_record_whose_last_mapping_was_incomplete_is_walked_at_each_call_end_and_by_no_commit() {
    let mut sim = Sim::new(65, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        let t = db.testing();
        let unheld = t
            .plant(Plant::Orphan {
                kind: adtb::testing::PageKind::Quarantine,
                owner: 0,
            })
            .unwrap()
            .page()
            .unwrap();
        let root = t
            .owned(t.heap("app::identities", "Apple").unwrap())
            .unwrap()[0];
        db.testing()
            .plant(Plant::Refuse {
                page: root,
                damage: Damage::Unreadable,
            })
            .unwrap();
        db.testing()
            .plant(Plant::Refuse {
                page: unheld,
                damage: Damage::Checksum,
            })
            .unwrap();
        let mut walked = vec![t.probe().walks()];
        for i in 0..3 {
            api::results(&db, &format!(r#"insert users {{ name: "w{i}" }}"#));
            walked.push(t.probe().walks());
        }
        assert_eq!(None, t.probe().mapped_to(unheld));
        assert_eq!(BTreeSet::new(), marks(&db));
        let w0 = walked[0];
        assert_eq!(
            vec![w0, w0 + 2, w0 + 3, w0 + 4],
            walked,
            "the first commit walks it, each call's end walks it again, and no later commit does"
        );
        let detail = format!("page {} is unreadable", root.0);
        let failed = Error::Fatal {
            reason: FatalReason::Storage { detail },
        };
        assert_eq!(failed, api::failure(&db, ALL));
        assert_eq!(
            w0 + 6,
            t.probe().walks(),
            "a failing call walks it at its failure and at its end"
        );
    });
}

#[test]
fn a_mark_a_crash_loses_before_it_is_written_is_set_again_by_the_next_open() {
    let mut sim = Sim::new(99, Config::default());
    let (pid, google) = process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        let pid = google(&db);
        let mark = mark_named(&db, "app::identities", "Google");
        db.close().unwrap();
        (pid, mark)
    });
    adtb_testkit::common::run_then_crash(
        &mut sim,
        Box::new(|rt, _| {
            let db = open_app(rt.clone());
            db.testing()
                .plant(Plant::Refuse {
                    page: pid,
                    damage: Damage::Checksum,
                })
                .unwrap();
            assert_eq!(BTreeSet::new(), marks(&db));
        }),
    );
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        assert_eq!(BTreeSet::from([google]), marks(&db));
        db.close().unwrap();
    });
}

#[test]
fn an_insert_probes_again_when_its_orphan_entry_gives_way_to_a_row_of_its_key() {
    let mut sim = Sim::new(102, Config::default());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed(&db);
        let t = db.testing();
        let key = t.index("app::identities", "key id").unwrap();
        let google = t.entries(key, &[Value::I64(11)]).unwrap().remove(0);
        let orphan = Entry {
            key: vec![Value::I64(800)],
            ctor: google.ctor,
            tid: Tid::new(google.tid.page(), 400).unwrap(),
        };
        t.plant(Plant::AddEntry {
            index: key,
            entry: orphan.clone(),
        })
        .unwrap();
        let replaced = Arc::new(AtomicBool::new(false));
        let (other, done) = (db.clone(), replaced.clone());
        t.before_next_refusal(move || {
            other
                .testing()
                .plant(Plant::DropEntry {
                    index: key,
                    entry: orphan,
                })
                .unwrap();
            api::results(
                &other,
                r#"insert identities.Google { id: identities.key(800), user: users.key(2), gid: "y" }"#,
            );
            done.store(true, Ordering::Release);
        });
        let got = db.query_text(
            r#"insert identities.Google { id: identities.key(800), user: users.key(1), gid: "x" }"#,
            &[],
            &CallOptions::default(),
        );
        adtb_testkit::refused_as(
            got,
            &Error::Rejected {
                reason: RejectReason::KeyViolation {
                    relation: "app::identities".to_owned(),
                    key: "identities.key(800)".to_owned(),
                },
            },
            "`app::identities` would hold two rows with key `identities.key(800)`",
        );
        assert!(replaced.load(Ordering::Acquire), "the refusal ran");
        assert_eq!(
            vec![r#""y""#.to_owned()],
            api::query(
                &db,
                "from i in identities.Google where i.id == identities.key(800) select i.gid"
            )
        );
        assert_eq!(BTreeSet::new(), marks(&db));
    });
}

type Call<'a> = dyn Fn() -> Result<(), Error> + 'a;

/// Every call but `verify` and `dump` on a database quarantined whole fails with `Quarantined`
/// naming the database before its thread reads the device: the mark is held in memory, so the
/// refusal needs no read, while a record whose mapping stays incomplete would have every mapping
/// at a call's end walk every structure again, through a pool too small to hold them.
#[test]
fn a_call_on_a_database_quarantined_whole_is_refused_with_no_read() {
    let mut sim = Sim::new(66, Config::default());
    process::run(&mut sim, |rt| {
        let options = OpenOptions {
            registrations: vec![reads()],
            pool_bytes: Some(1),
            ..open::options(2)
        };
        let db = Database::open_in(rt.clone(), FILE, &Log::new([APP]), &options)
            .expect("the database opens");
        seed(&db);
        let t = db.testing();
        let unheld = t
            .plant(Plant::Orphan {
                kind: adtb::testing::PageKind::Quarantine,
                owner: 0,
            })
            .unwrap()
            .page()
            .unwrap();
        let root = t
            .owned(t.heap("app::identities", "Apple").unwrap())
            .unwrap()[0];
        t.plant(Plant::Refuse {
            page: root,
            damage: Damage::Unreadable,
        })
        .unwrap();
        t.plant(Plant::Refuse {
            page: unheld,
            damage: Damage::Checksum,
        })
        .unwrap();
        t.plant(Plant::Mark(Quarantine::Database)).unwrap();
        let refused = Error::Fatal {
            reason: FatalReason::Quarantined {
                what: "the database".to_owned(),
            },
        };
        let opts = CallOptions::default();
        let registered = db.registered("reads").unwrap();
        let authority = db.role_authority();
        let owner = authority.session("owner").unwrap();
        let bound = authority.bind(&owner, "reads", &Pins::default()).unwrap();
        let calls: [(&str, &Call<'_>); 6] = [
            ("a read", &|| db.query_text(ALL, &[], &opts).map(drop)),
            ("a write", &|| {
                let insert = r#"insert users { name: "w" }"#;
                db.query_text(insert, &[], &opts).map(drop)
            }),
            ("a transaction", &|| {
                db.begin(&TxnOptions::default()).map(drop)
            }),
            ("a backup", &|| {
                db.query_text("backup to \"b\"", &[], &opts).map(drop)
            }),
            ("a registered query", &|| {
                registered.call(4, &[], &opts).map(drop)
            }),
            ("a task", &|| {
                bound
                    .submit(4, Vec::new(), TaskOptions::default())
                    .map(drop)
            }),
        ];
        for (what, call) in calls {
            let reads = rt.counted(Match::kind(OpKind::Read).on_thread("main"));
            assert_eq!(Err(refused.clone()), call(), "{what}");
            assert_eq!(0, reads.get(), "{what} reads the device");
        }
    });
}

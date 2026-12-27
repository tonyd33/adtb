//! The marks of damaged structures: what sets each, what maps a damaged page to its holder, and what
//! a restart and a release leave of them.

use adtb::testing::{Object, Plant};
use adtb_store::storage::MapPoint;
use adtb_testkit::process;
use adtb_testkit::process::finished;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use adtb::key::Value;
use adtb::runtime::{Runtime, Threads};
use adtb::{Database, Error, FatalReason};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_store::btree::{self, BTree};
use adtb_store::mvcc::Serializer;
use adtb_store::storage::{
    Damage, Fault, HEADER_LEN, Holder, Mark, MarkFailure, Options, PageError, Pager, Phase, Pid,
    Quarantine, Stopped, Walk,
};
use adtb_testkit::profile::{assert_reached, every_case};

use adtb::test_world::quarantine::{ALL, API_PAGE, FILE, app_db, failed_on, heap_page, seed};
use adtb_simkit::api;
use adtb_simkit::verify::marked_names;
use adtb_sys::os::{Backend, OsRuntime};
use adtb_testkit::damage::DataFile;
use adtb_testkit::scratch::Scratch;

use adtb_store::test_world::{NAME, PAGE};

const DATA: DataFile = DataFile::new(FILE, API_PAGE);

fn options() -> Options {
    Options {
        segment_size: 64 * 1024,
        max_pages: 1024,
        ..adtb_store::test_world::options(16)
    }
}

fn create(sim: &mut Sim) {
    finished(sim, |rt| {
        Pager::create(rt, &options()).unwrap();
    });
}

fn with_pager<T>(sim: &mut Sim, body: impl FnOnce(&Pager<SimRuntime>) -> T) -> T {
    let mut out = None;
    finished(sim, |rt| {
        let (p, _) = Pager::open(rt, &options()).unwrap();
        out = Some(body(&p));
    });
    out.unwrap()
}

#[test]
fn marks_survive_a_restart_until_released() {
    let mut sim = Sim::new(2, Config::default());
    create(&mut sim);
    with_pager(&mut sim, |p| {
        p.quarantine(Quarantine::Heap(7), &Serializer::default().ordered())
            .unwrap();
        p.quarantine(Quarantine::Index(3), &Serializer::default().ordered())
            .unwrap();
        p.quarantine(Quarantine::Heap(7), &Serializer::default().ordered())
            .unwrap();
        assert!(p.is_quarantined(Quarantine::Heap(7)));
        assert!(
            !p.is_quarantined(Quarantine::Heap(3)),
            "heap and index ids are apart"
        );
    });
    with_pager(&mut sim, |p| {
        assert_eq!(
            BTreeSet::from([Quarantine::Heap(7), Quarantine::Index(3)]),
            p.quarantined()
        );
        p.release(Quarantine::Heap(7)).unwrap();
    });
    with_pager(&mut sim, |p| {
        assert_eq!(BTreeSet::from([Quarantine::Index(3)]), p.quarantined());
        assert!(p.verify().findings.is_empty());
    });
}

/// Returns a closed file of `sim` holding two heap pages, the second written with 9, whose marks
/// page fails its checksum, and the pages.
fn with_damaged_marks_page(sim: &mut Sim) -> (Sim, [Pid; 2]) {
    create(sim);
    let pages = with_pager(sim, |p| {
        let kind = adtb_store::storage::PageKind::HeapSlotted;
        let pages = [
            p.allocate(1, kind, 7).unwrap(),
            p.allocate(1, kind, 7).unwrap(),
        ];
        p.update(&[pages[1]], |page| page[0][HEADER_LEN] = 9)
            .unwrap();
        p.close();
        pages
    });
    let page = with_pager(sim, Pager::quarantine_page);
    let mut files = sim.files();
    DataFile::new(NAME, PAGE).flip(&mut files, page, 200 - HEADER_LEN);
    (Sim::with_files(4, Config::default(), files), pages)
}

#[test]
fn a_mark_failing_on_a_damaged_marks_page_leaves_its_record_unmapped() {
    let (mut sim, [pid, _]) = with_damaged_marks_page(&mut Sim::new(4, Config::default()));
    with_pager(&mut sim, |p| {
        let page = p.quarantine_page();
        let heap = Holder::Relation {
            object: Quarantine::Heap(7),
            engine_module: false,
        };
        p.damage_tested(pid, Damage::Checksum);
        let failed = p.map_at(
            &MapPoint::pass(),
            |pids| {
                pids.iter()
                    .map(|&p| (p, Some(BTreeSet::from([heap]))))
                    .collect()
            },
            &Serializer::default().ordered(),
        );
        let refused = MarkFailure::Page(PageError {
            pid: page,
            damage: Damage::Checksum,
        });
        assert_eq!(BTreeMap::from([(Quarantine::Heap(7), refused)]), failed);
        assert_eq!(None, p.mapped_to(pid));
        assert_eq!(
            Some(BTreeSet::from([Quarantine::Heap(7)])),
            p.marked_to(pid)
        );
    });
}

#[test]
fn a_damaged_mark_page_quarantines_the_database() {
    let mut sim = Sim::new(4, Config::default());
    create(&mut sim);
    let page = with_pager(&mut sim, |p| {
        p.quarantine(Quarantine::Index(5), &Serializer::default().ordered())
            .unwrap();
        p.quarantine_page()
    });
    with_pager(&mut sim, |_| ());
    let mut files = sim.files();
    DataFile::new(NAME, PAGE).flip(&mut files, page, 200 - HEADER_LEN);
    let mut sim = Sim::with_files(4, Config::default(), files);
    with_pager(&mut sim, |p| {
        assert!(p.is_quarantined(Quarantine::Database));
        assert_eq!(
            Err(MarkFailure::Page(PageError {
                pid: page,
                damage: Damage::Checksum,
            })),
            p.quarantine(Quarantine::Heap(1), &Serializer::default().ordered())
        );
    });
}

#[test]
fn a_page_vacuum_frees_during_the_walk_marks_nothing() {
    let mut sim = Sim::new(52, Config::default());
    create(&mut sim);
    with_pager(&mut sim, |p| {
        let pid = p
            .allocate(1, adtb_store::storage::PageKind::Quarantine, 0)
            .unwrap();
        let held = marked(
            p.holders_meeting(&BTreeSet::from([pid]), Phase::Running, |_| {
                p.free(pid).unwrap();
            })
            .remove(&pid)
            .flatten(),
        );
        assert_eq!(Some(BTreeSet::new()), held);
    });
}

const BOUNDED: &str = "from i in identities where i.id == identities.key(11) select i.user";

fn key_index_marked(db: &Database<SimRuntime>) -> Object {
    let t = db.testing();
    let key = t.index("app::identities", "key id").unwrap();
    t.plant(Plant::Mark(t.own_mark(key).unwrap())).unwrap();
    key
}

#[test]
fn a_probe_from_the_heaps_stops_on_the_check_of_its_call() {
    let mut sim = Sim::new(79, Config::default());
    process::run(&mut sim, |rt| {
        let db = app_db(rt);
        seed(&db);
        let before = api::query(&db, BOUNDED);
        let key = key_index_marked(&db);
        assert_eq!(before, api::query(&db, BOUNDED));
        let got = db.testing().probe_heaps(key, &[], 1 << 30, true).unwrap();
        assert_eq!(Err(adtb_exec::exec::Error::Cancelled), got);
    });
}

#[test]
fn a_probe_from_the_heaps_charges_the_versions_it_scans_to_the_grant() {
    let mut sim = Sim::new(80, Config::default());
    process::run(&mut sim, |rt| {
        let db = app_db(rt);
        seed(&db);
        let key = key_index_marked(&db);
        let got = db
            .testing()
            .probe_heaps(key, &[Value::I64(i64::MAX)], 8, false)
            .unwrap();
        let exceeded = adtb_exec::exec::Exceeded::Memory { limit: 8 };
        assert_eq!(Err(adtb_exec::exec::Error::StatementLimit(exceeded)), got);
    });
}

fn entry(i: u32) -> Vec<u8> {
    let mut v = i.to_be_bytes().to_vec();
    v.resize(500, 7);
    v
}

/// Returns a scratch directory labelled `name`, a pager on real threads over it and three trees
/// of it. The pager must not outlive the directory.
fn real_trees(name: &str) -> (Scratch, OsRuntime, Arc<Pager<OsRuntime>>, [BTree; 3]) {
    let dir = Scratch::new("quarantine", name);
    let rt = OsRuntime::new(dir.path(), Backend::Pool { threads: 4 });
    let mut o = Options::new("w.adt");
    o.threads = 70;
    o.pool_frames = 8192;
    o.page_size = 4096;
    let pager = Arc::new(Pager::create(rt.clone(), &o).unwrap());
    let trees = [41, 42, 43].map(|owner| BTree::create(&*pager, owner).unwrap());
    (dir, rt, pager, trees)
}

/// The steps of [`churn_tree`] that empty the tree and fill it.
const CHURN: u64 = 21;

/// Run `map` on 64 threads, at least `maps` times, until another thread has run `change` at least
/// `changes` times, each count its first, or its second under the deep profile. Returns each
/// mapping `map` answered, with how many times.
fn mapped_under_churn<T: std::fmt::Debug>(
    rt: &OsRuntime,
    maps: [u64; 2],
    changes: [u64; 2],
    mut change: impl FnMut() + Send + 'static,
    map: impl Fn() -> T + Send + Sync + 'static,
) -> BTreeMap<String, u64> {
    let map = Arc::new(map);
    let [most, changes] = [maps, changes].map(|n| n[usize::from(every_case())]);
    let [asked, changed, ended] = [(); 3].map(|()| Arc::new(AtomicU64::new(0)));
    let got = Arc::new(Mutex::new(BTreeMap::new()));
    let mappers: Vec<_> = (0..64)
        .map(|i| {
            let (map, got) = (map.clone(), got.clone());
            let (asked, changed, ended) = (asked.clone(), changed.clone(), ended.clone());
            rt.spawn(&format!("mapper {i}"), move || {
                while asked.fetch_add(1, Ordering::Relaxed) < most
                    || changed.load(Ordering::Relaxed) < changes
                {
                    let held = map();
                    *got.lock()
                        .unwrap()
                        .entry(format!("{held:?}"))
                        .or_insert(0u64) += 1;
                }
                ended.fetch_add(1, Ordering::Relaxed);
            })
        })
        .collect();
    let changer = rt.spawn("changer", move || {
        while ended.load(Ordering::Relaxed) < 64 {
            change();
            changed.fetch_add(1, Ordering::Relaxed);
        }
    });
    for m in mappers {
        rt.join(m);
    }
    rt.join(changer);
    Arc::try_unwrap(got).unwrap().into_inner().unwrap()
}

#[test]
fn mapping_a_page_of_one_tree_never_marks_a_tree_changing_beside_it() {
    let (_dir, rt, pager, [a, b, c]) = real_trees("beside");
    for i in 0..400 {
        a.insert(&*pager, &entry(i)).unwrap();
        c.insert(&*pager, &entry(i)).unwrap();
    }
    let damaged = *c.pages(&*pager).unwrap().last().unwrap();
    pager.damage_tested(damaged, Damage::Checksum);
    let mutate = churn_tree(&pager, a, b);
    let got = {
        let p = pager;
        mapped_under_churn(
            &rt,
            [10_000, 40_000],
            [CHURN, 10 * CHURN],
            mutate,
            move || {
                marked(
                    p.holders_meeting(&BTreeSet::from([damaged]), Phase::Running, |h| {
                        h.walk(relation(Quarantine::Index(41)), || a.walk(&*p));
                        h.walk(relation(Quarantine::Index(43)), || c.walk(&*p));
                    })
                    .remove(&damaged)
                    .flatten(),
                )
            },
        )
    };
    assert_eq!(1, got.len(), "{got:?}");
    assert!(got.contains_key("Some({Index(43)})"), "{got:?}");
}

/// Returns a step of deleting the entries of `a`, twenty in a pass, with `b` taking the pages
/// freed, then inserting them all again.
fn churn_tree(p: &Arc<Pager<OsRuntime>>, a: BTree, b: BTree) -> impl FnMut() + Send + 'static {
    let p = p.clone();
    let (mut first, mut n) = (0, 0);
    move || {
        if first == 400 {
            for i in 0..400 {
                a.insert(&*p, &entry(i)).unwrap();
            }
            first = 0;
            return;
        }
        let run: BTreeSet<_> = (first..first + 20).map(entry).collect();
        let walk = a.retain(&*p, |e| !run.contains(e), &mut || true);
        assert_eq!(walk, Ok(Walk::Done(20)));
        for _ in 0..10 {
            b.insert(&*p, &entry(n)).unwrap();
            n += 1;
        }
        first += 20;
    }
}

#[test]
fn a_walk_of_a_changing_tree_never_stops_on_damage() {
    let (_dir, rt, pager, [a, b, _]) = real_trees("walk");
    for i in 0..400 {
        a.insert(&*pager, &entry(i)).unwrap();
    }
    let mutate = churn_tree(&pager, a, b);
    let got = {
        let p = pager;
        mapped_under_churn(
            &rt,
            [10_000, 200_000],
            [CHURN, 10 * CHURN],
            mutate,
            move || a.walk(&*p).map(|_| ()),
        )
    };
    assert!(!got.contains_key("Err(Damage)"), "{got:?}");
}

#[test]
fn mapping_a_page_of_a_changing_tree_finds_that_tree_or_nothing() {
    let (_dir, rt, pager, [a, _, _]) = real_trees("within");
    for i in 0..400 {
        a.insert(&*pager, &entry(i)).unwrap();
    }
    let pages = a.pages(&*pager).unwrap();
    let damaged = pages[pages.len() - pages.len() / 2];
    pager.damage_tested(damaged, Damage::Checksum);
    let mutate = {
        let p = pager.clone();
        move || {
            match a.retain(&*p, |_| false, &mut || true) {
                Ok(_) | Err(btree::Error::Page(_)) => {}
                Err(e) => panic!("retain: {e:?}"),
            }
            for i in 0..400 {
                match a.insert(&*p, &entry(i)) {
                    Ok(_) | Err(btree::Error::Page(_)) => {}
                    Err(e) => panic!("insert {i}: {e:?}"),
                }
            }
        }
    };
    let got = {
        let p = pager;
        mapped_under_churn(&rt, [10_000, 40_000], [4, 40], mutate, move || {
            marked(
                p.holders_meeting(&BTreeSet::from([damaged]), Phase::Running, |h| {
                    h.walk(relation(Quarantine::Index(41)), || a.walk(&*p));
                })
                .remove(&damaged)
                .flatten(),
            )
        })
    };
    assert!(!got.contains_key("Some({Database})"), "{got:?}");
    assert!(got.contains_key("Some({Index(41)})"), "{got:?}");
}

/// Run `body` with a page of a fresh pager that no walk holds.
fn with_unheld_page(seed_no: u64, body: impl FnOnce(&Pager<SimRuntime>, Pid)) {
    let mut sim = Sim::new(seed_no, Config::default());
    create(&mut sim);
    with_pager(&mut sim, |p| {
        let pid = p
            .allocate(1, adtb_store::storage::PageKind::Quarantine, 0)
            .unwrap();
        body(p, pid);
    });
}

/// Returns what holds `pid` when one walk of `object` gives each of `script` in turn, its last
/// again and again, and how many walks ran.
fn scripted(
    p: &Pager<SimRuntime>,
    pid: Pid,
    script: &[Result<Vec<Pid>, Stopped>],
) -> (Option<BTreeSet<Quarantine>>, usize) {
    let mut walks = 0;
    let held = p
        .holders_meeting(&BTreeSet::from([pid]), Phase::Running, |h| {
            h.walk(relation(Quarantine::Index(7)), || {
                walks += 1;
                script[(walks - 1).min(script.len() - 1)].clone()
            });
        })
        .remove(&pid)
        .flatten();
    (marked(held), walks)
}

/// What one run of a walk gives.
#[derive(Clone, Copy, Debug)]
enum Run {
    Holds,
    HoldsNothing,
    Shape,
    Damage,
    Io,
}

/// Returns what holds a page when the walk of index 7 gives each run of `script` in turn, its
/// last again and again, as the mapping states: a run that holds the page or not decides, damage
/// on two runs in a row marks the index, an I/O failure leaves the page unmapped, and a shape runs
/// the walk again. `None` for the walks when only the bound on runs decides.
fn stated_walks(script: &[Run]) -> (Option<BTreeSet<Quarantine>>, Option<usize>) {
    let index = Some(BTreeSet::from([Quarantine::Index(7)]));
    let mut damaged = false;
    for (walks, run) in (1..=script.len()).zip(script.iter().copied()) {
        match run {
            Run::Holds => return (index, Some(walks)),
            Run::HoldsNothing => {
                return (Some(BTreeSet::from([Quarantine::Database])), Some(walks));
            }
            Run::Io => return (None, Some(walks)),
            Run::Damage if damaged => return (index, Some(walks)),
            Run::Damage => damaged = true,
            Run::Shape => damaged = false,
        }
    }
    match (script.last(), damaged) {
        (Some(Run::Damage), true) => (index, Some(script.len() + 1)),
        _ => (None, None),
    }
}

/// Run every walk script of one to four runs drawn from holding the page, holding nothing, a shape,
/// damage and an I/O failure: the mapping finds what the walks state, after the walks they state,
/// and a walk that only ever stops on a shape runs a bounded number of times. A walk of an object
/// whose damage marks nothing, stopped by damage, leaves the page unmapped.
#[test]
fn every_walk_script_maps_its_page_as_the_walks_state() {
    with_unheld_page(60, |p, pid| {
        let runs = [
            Run::Holds,
            Run::HoldsNothing,
            Run::Shape,
            Run::Damage,
            Run::Io,
        ];
        let mut scripts: Vec<Vec<Run>> = vec![Vec::new()];
        let mut checked = 0;
        for _ in 0..4 {
            scripts = scripts
                .iter()
                .flat_map(|s| runs.iter().map(move |r| [s.clone(), vec![*r]].concat()))
                .collect();
            for script in &scripts {
                let given: Vec<Result<Vec<Pid>, Stopped>> = script
                    .iter()
                    .map(|run| match run {
                        Run::Holds => Ok(vec![pid]),
                        Run::HoldsNothing => Ok(Vec::new()),
                        Run::Shape => Err(Stopped::Shape),
                        Run::Damage => Err(Stopped::Damage(pid)),
                        Run::Io => Err(Stopped::Io),
                    })
                    .collect();
                let (held, walks) = scripted(p, pid, &given);
                match stated_walks(script) {
                    (want, Some(n)) => assert_eq!((want, n), (held, walks), "{script:?}"),
                    (want, None) => {
                        assert_eq!(want, held, "{script:?}");
                        assert!((script.len()..=64).contains(&walks), "{script:?}: {walks}");
                    }
                }
                checked += 1;
            }
        }
        assert_reached("a walk script", checked, 5 + 25 + 125 + 625);
        let other = Pid::from_raw(pid.get() + 1);
        let held = p
            .holders_meeting(&BTreeSet::from([pid]), Phase::Running, |h| {
                h.walk(Holder::Retired, || Err(Stopped::Damage(other)));
            })
            .remove(&pid)
            .flatten();
        assert_eq!(None, held);
    });
}

/// Returns the marks a page fault on `held` sets once the database runs.
fn marked(held: Option<BTreeSet<Holder>>) -> Option<BTreeSet<Quarantine>> {
    held.map(|h| {
        let marks = adtb_store::storage::marks(Fault::Page(Damage::Checksum), h, Phase::Running);
        marks.iter().filter_map(Mark::durable).collect()
    })
}

fn relation(object: Quarantine) -> Holder {
    Holder::Relation {
        object,
        engine_module: false,
    }
}

type Files = BTreeMap<String, Vec<u8>>;

/// Returns `files` after a pager writing pages whole opens them and writes a byte of `pid`, then
/// a close, or a crash once its log is durable.
fn written_whole(files: Files, pid: Pid, crash: bool) -> Files {
    let mut sim = Sim::with_files(98, Config::default(), files);
    let body = |rt: SimRuntime| {
        let options = Options {
            page_size: API_PAGE as u32,
            threads: 2,
            atomic_page_writes: true,
            ..Options::new(FILE)
        };
        let (p, _) = Pager::open(rt, &options).unwrap();
        p.update(&[pid], |pages| pages[0][API_PAGE / 2] ^= 1)
            .unwrap();
        p.flush_log();
        p
    };
    if crash {
        adtb_testkit::common::run_then_crash(&mut sim, Box::new(|rt, _| drop(body(rt.clone()))));
    } else {
        finished(&mut sim, |rt| body(rt).close());
    }
    sim.files()
}

#[test]
fn a_lost_write_recovery_finds_is_marked_by_an_open_that_succeeds_and_refuses_the_next() {
    let mut sim = Sim::new(98, Config::default());
    let pid = process::run(&mut sim, |rt| {
        let db = app_db(rt);
        seed(&db);
        let pid = heap_page(&db, "app::users", "User");
        db.close().unwrap();
        pid
    });
    let first = sim.files();
    let written = written_whole(first.clone(), pid, false);
    let mut lost = written_whole(written.clone(), pid, true);
    DATA.replace(&mut lost, pid, DATA.page(&first, pid));
    let stale = Damage::Stale {
        expected: adtb_store::storage::lsn(DATA.page(&written, pid)),
        found: adtb_store::storage::lsn(DATA.page(&first, pid)),
    };
    let mut sim = Sim::with_files(98, Config::default(), lost);
    process::run(&mut sim, |rt| {
        let db = app_db(rt);
        assert_eq!(
            Some(&stale),
            db.testing().probe().records().pages().get(&pid),
            "recovery records the lost write"
        );
        assert_eq!(vec!["app::users.User"], marked_names(&db));
        db.close().unwrap();
    });
    process::run(&mut sim, |rt| {
        let db = app_db(rt);
        assert_eq!(vec!["app::users.User"], marked_names(&db));
        assert_eq!(
            "app::users.User",
            failed_on(&db, "from u in users select u.id")
        );
        db.close().unwrap();
    });
}

#[test]
fn an_unreadable_commit_times_page_leaves_every_mapping_of_its_running_walk_incomplete() {
    let mut sim = Sim::new(99, Config::default());
    process::run(&mut sim, |rt| {
        let db = app_db(rt);
        seed(&db);
        api::results(&db, "set setting RetentionWindow = { length: 1h }");
        api::results(&db, r#"insert users { id: users.key(9), name: "n9" }"#);
        let t = db.testing();
        let times = t.root(Object::CommitTimes).unwrap();
        let orphan = t
            .plant(Plant::Orphan {
                kind: adtb_store::storage::PageKind::HeapSlotted,
                owner: 7,
            })
            .unwrap()
            .page()
            .unwrap();
        for (page, damage) in [(times, Damage::Unreadable), (orphan, Damage::Checksum)] {
            t.plant(Plant::Refuse { page, damage }).unwrap();
        }
        let walked = t.probe().walks();
        api::results(&db, "from u in users select u.id");
        assert!(
            t.probe().walks() > walked,
            "the call's end maps the records"
        );
        assert_eq!(Vec::<String>::new(), marked_names(&db));
        assert_eq!(None, t.probe().mapped_to(times), "the unreadable page");
        assert_eq!(None, t.probe().mapped_to(orphan), "the page no walk holds");
        let damaged = format!(
            "the record of the retention window is damaged: page {} is unreadable",
            times.get()
        );
        assert_eq!(
            Err(Error::Fatal {
                reason: FatalReason::Storage {
                    detail: format!(
                        "the windows of sys::query_windows were not written: {damaged}"
                    ),
                },
            }),
            db.close(),
            "the close's write of the open window meets the page"
        );
    });
}

const TAGS_INDEX: &str = "index (owner)";

/// Returns the leaf of tags' index once a seeded file holds a tag in it, after `damage` rewrote
/// the file's copy from the copy it held before the next tag, given the leaf, with the page out
/// of the cache.
fn damaged_tags_leaf(
    db: &Database<SimRuntime>,
    rt: &SimRuntime,
    damage: impl FnOnce(Pid, Vec<u8>) -> Vec<u8>,
) -> (Pid, Damage) {
    seed(db);
    api::results(db, r#"insert users { id: users.key(7), name: "n7" }"#);
    api::results(db, "insert tags { id: tags.key(1), owner: users.key(7) }");
    let t = db.testing();
    let leaf = *t
        .pages(t.index("app::tags", TAGS_INDEX).unwrap())
        .unwrap()
        .last()
        .unwrap();
    t.flush();
    let mut io = rt.io();
    let (file, _) = adtb_testkit::common::open(rt, &mut io, FILE, false).unwrap();
    let at = DATA.range(leaf).start as u64;
    let before = adtb_testkit::common::read(rt, &mut io, file, at, API_PAGE).unwrap();
    api::results(db, "insert tags { id: tags.key(2), owner: users.key(7) }");
    t.flush();
    let after = adtb_testkit::common::read(rt, &mut io, file, at, API_PAGE).unwrap();
    let damaged = damage(leaf, before);
    let stale = Damage::Stale {
        expected: adtb_store::storage::lsn(&after),
        found: adtb_store::storage::lsn(&damaged),
    };
    adtb_testkit::common::write(rt, &mut io, file, at, &damaged).unwrap();
    adtb_testkit::common::sync(rt, &mut io, file).unwrap();
    for p in 0..4096 {
        t.probe()
            .page(Pid::from_raw(1 << 16 | p))
            .expect("a page never written");
    }
    (leaf, stale)
}

/// Record checksum damage on a page no structure holds, for the next commit to map.
fn record_unheld_damage(db: &Database<SimRuntime>) {
    let t = db.testing();
    let kind = adtb_store::storage::PageKind::HeapSlotted;
    let page = t.plant(Plant::Orphan { kind, owner: 7 }).unwrap();
    let page = page.page().unwrap();
    let damage = Damage::Checksum;
    t.plant(Plant::Refuse { page, damage }).unwrap();
}

#[test]
fn a_stale_page_a_commits_walk_meets_marks_only_the_structure_whose_walk_met_it() {
    let mut sim = Sim::new(103, Config::default());
    process::run(&mut sim, |rt| {
        let db = app_db(rt.clone());
        let (leaf, stale) = damaged_tags_leaf(&db, &rt, |_, before| before);
        let t = db.testing();
        let tags = t
            .own_mark(t.index("app::tags", TAGS_INDEX).unwrap())
            .unwrap();
        record_unheld_damage(&db);
        assert_eq!(
            None,
            t.probe().records().pages().get(&leaf),
            "nothing read the leaf"
        );
        api::results(&db, r#"insert users { id: users.key(8), name: "n8" }"#);
        assert_eq!(
            Some(&stale),
            t.probe().records().pages().get(&leaf),
            "the commit's walk records the lost write"
        );
        assert_eq!(vec!["app::tags index (owner)"], marked_names(&db));
        assert_eq!(
            Some(BTreeSet::from([tags])),
            t.probe().mapped_to(leaf),
            "the call's end maps the met page's record"
        );
        assert_eq!(8, api::query(&db, "from u in users select u.id").len());
        assert_eq!(18, api::query(&db, ALL).len());
        assert_eq!(
            "app::tags index (owner)",
            failed_on(&db, "insert tags { id: tags.key(3), owner: users.key(8) }")
        );
        assert_eq!(Some(BTreeSet::from([tags])), t.probe().mapped_to(leaf));
        assert_eq!(vec!["app::tags index (owner)"], marked_names(&db));
        db.close().unwrap();
    });
}

#[test]
fn a_stale_page_whose_header_names_another_structure_marks_only_the_structure_whose_walk_met_it() {
    let mut sim = Sim::new(107, Config::default());
    process::run(&mut sim, |rt| {
        let db = app_db(rt.clone());
        let t = db.testing();
        let users_heap = t.heap("app::users", "User").unwrap();
        let users_owner = t.owner(users_heap).unwrap();
        let (leaf, stale) = damaged_tags_leaf(&db, &rt, |leaf, mut before| {
            let kind = adtb_store::storage::PageKind::HeapSlotted;
            let format = adtb_store::storage::format(&before);
            let flags = adtb_store::storage::flags(&before);
            let edit = adtb_store::storage::header_edit(format, kind, users_owner, flags);
            let at = adtb_store::storage::FIRST_EDITABLE;
            before[at..at + edit.len()].copy_from_slice(&edit);
            adtb_store::storage::seal(leaf, &mut before);
            before
        });
        let tags = t
            .own_mark(t.index("app::tags", TAGS_INDEX).unwrap())
            .unwrap();
        record_unheld_damage(&db);
        api::results(&db, r#"insert users { id: users.key(8), name: "n8" }"#);
        assert_eq!(
            Some(&stale),
            t.probe().records().pages().get(&leaf),
            "the commit's walk records the lost write"
        );
        assert_eq!(vec!["app::tags index (owner)"], marked_names(&db));
        assert_eq!(
            Some(BTreeSet::from([tags])),
            t.probe().mapped_to(leaf),
            "the call's end maps the met page's record"
        );
        db.close().unwrap();
    });
}

#[test]
fn the_page_of_marks_is_held_as_the_marks_page_in_either_phase() {
    let mut sim = Sim::new(1, Config::default());
    create(&mut sim);
    with_pager(&mut sim, |p| {
        p.quarantine(Quarantine::Heap(7), &Serializer::default().ordered())
            .unwrap();
        p.close();
    });
    let files = sim.files();
    let file = DataFile::new(NAME, PAGE);
    let pages = file.bytes(&files).len() / PAGE;
    let marks: Vec<Pid> = (0..pages as u64)
        .filter(|&i| {
            adtb_store::storage::kind(file.page(&files, i))
                == adtb_store::storage::PageKind::Quarantine as u16
        })
        .map(Pid::from_raw)
        .collect();
    assert_eq!(1, marks.len(), "the file holds one page of marks");
    with_pager(&mut sim, |p| {
        for phase in [Phase::Opening, Phase::Running] {
            assert_eq!(
                Some(BTreeSet::from([Holder::MarksPage])),
                p.holders_meeting(&BTreeSet::from([marks[0]]), phase, |_| {})
                    .remove(&marks[0])
                    .flatten(),
                "{phase:?}"
            );
        }
    });
}

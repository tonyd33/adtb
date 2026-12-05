use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use adtb::key::{CtorId, Entry, Tid, Value};
use adtb::runtime::Threads;
use adtb::testing::{
    Damage, Failed, Flags, HeapError, Knobs, Object, PageError, PageKind, Pid, Plant, Quarantine,
    page::HEADER_LEN, page::lsn, panic_text,
};
use adtb::{CallOptions, Capability, Database, Fault, Log, RejectReason};
use adtb_sim::{Config, Outcome, Sim, SimRuntime};
use adtb_testkit::process;

use adtb_simkit::api;
use adtb_simkit::open;
use adtb_sys::runtime::Faults;
use adtb_testkit::crash;
use adtb_testkit::damage::DataFile;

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
const DATA: DataFile = DataFile::new(NAME, PAGE_SIZE);

fn open_app(rt: SimRuntime) -> Database<SimRuntime> {
    Database::open_in(rt, NAME, &Log::new([APP]), &open::options(2)).expect("the database opens")
}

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

fn findings(db: &Database<SimRuntime>) -> Vec<String> {
    api::sorted(api::result(db, "from f in sys::verify_findings select f"))
}

/// Returns the index of `relation` of `clause`.
fn index(db: &Database<SimRuntime>, relation: &str, clause: &str) -> Object {
    db.testing()
        .index(relation, clause)
        .expect("the index exists")
}

/// Returns the entry of `index` of key `key`.
fn entry(db: &Database<SimRuntime>, index: Object, key: Value) -> Entry {
    db.testing().entries(index, &[key]).unwrap().remove(0)
}

/// Add an entry of key 1000 to `relation`'s key index, naming a slot that holds nothing.
fn plant_orphan(db: &Database<SimRuntime>, relation: &str, ctor: &str) -> Entry {
    let t = db.testing();
    let page = t.pages(t.heap(relation, ctor).unwrap()).unwrap()[0];
    let key_index = index(db, relation, "key id");
    let ctor = *t.ctors(key_index).unwrap().iter().next().unwrap();
    let orphan = Entry {
        key: vec![Value::I64(1000)],
        ctor,
        tid: Tid::new(page.0, 400).unwrap(),
    };
    t.plant(Plant::AddEntry {
        index: key_index,
        entry: orphan.clone(),
    })
    .unwrap();
    orphan
}

/// Commit `rows` into `heap` beneath the checks of the write path, as one transaction. Returns
/// where each landed.
fn beneath(db: &Database<SimRuntime>, heap: Object, rows: Vec<Vec<Value>>) -> Vec<Tid> {
    let planted = db.testing().plant(Plant::Insert { heap, rows }).unwrap();
    planted.tids().expect("an insert answers its tids")
}

/// Returns the first page of the heap of `users`.
fn users_page(db: &Database<SimRuntime>) -> Pid {
    let t = db.testing();
    t.pages(t.heap("app::users", "User").unwrap()).unwrap()[0]
}

#[test]
fn a_planted_insert_that_fails_leaves_nothing_of_its_transaction() {
    process::once(64, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        let t = db.testing();
        let heap = t.heap("app::users", "User").unwrap();
        let page = users_page(&db);
        let damage = Damage::Checksum;
        t.plant(Plant::Refuse { page, damage }).unwrap();
        let before = t.waits_running();
        let rows = vec![vec![Value::I64(99), Value::Text(String::new())]];
        let got = t.plant(Plant::Insert { heap, rows });
        let refused = Failed::Heap(HeapError::Page(PageError { pid: page, damage }));
        assert_eq!(Err(refused), got.map(drop));
        assert_eq!(
            (0, before),
            (t.tracked(), t.waits_running()),
            "serializer, waits"
        );
        assert_eq!(
            1,
            t.take_ends_by_drop(),
            "the insert's transaction ended by drop"
        );
    });
}

#[test]
fn a_clean_database_has_no_findings() {
    process::once(40, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        api::results(
            &db,
            r#"update u in users where key u == users.key(1) set User { u with name: "renamed" }"#,
        );
        api::results(
            &db,
            "delete i in identities where key i == identities.key(3)",
        );
        api::results(
            &db,
            r#"update i in identities.Google where key i == identities.key(4)
               set Google { i with gid: "hot" }"#,
        );
        assert_eq!(Vec::<String>::new(), verified(&db, None));
        assert_eq!(Vec::<String>::new(), verified(&db, Some("users")));
        assert_eq!(Vec::<String>::new(), findings(&db));
    });
}

#[test]
fn a_retag_and_a_removed_constructor_leave_no_finding() {
    let add = "module app\nadd constructor Identity.Apple { sub: Text }\nenable identities.Apple\n";
    let deprecate = "module app\ndeprecate identities.Apple\n";
    let remove = "module app\nremove constructor Identity.Apple\n";
    process::once(41, |rt| {
        let db = Database::open_in(
            rt,
            NAME,
            &Log::new([APP, add, deprecate, remove]),
            &open::options(2),
        )
        .expect("the database opens");
        seed_app(&db);
        api::results(
            &db,
            r"update i in identities.Google where key i == identities.key(2)
               set EmailPass { i with email: i.gid }",
        );
        assert_eq!(Vec::<String>::new(), verified(&db, None));
    });
}

#[test]
fn a_flipped_page_is_a_checksum_finding() {
    let mut sim = Sim::new(42, Config::default());
    let page = process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        let page = users_page(&db);
        db.close().unwrap();
        page
    });
    let mut files = sim.files();
    DATA.flip(&mut files, page, 300 - HEADER_LEN);
    let mut sim = Sim::with_files(42, Config::default(), files);
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        let got = verified(&db, None);
        assert_eq!(1, got.len(), "{got:?}");
        assert!(got[0].starts_with("Checksum"), "{got:?}");
    });
}

/// Returns the files of a database whose first users page lost its last write, that page and the
/// damage its read gives.
fn lost_users_write() -> (BTreeMap<String, Vec<u8>>, Pid, Damage) {
    let mut sim = Sim::new(43, Config::default());
    let page = process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        let page = users_page(&db);
        db.close().unwrap();
        page
    });
    let before = sim.files();
    let mut sim = Sim::with_files(43, Config::default(), before.clone());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        api::results(
            &db,
            r#"update u in users where key u == users.key(1) set User { u with name: "later" }"#,
        );
        db.close().unwrap();
    });
    let mut files = sim.files();
    let old = DATA.page(&before, page).to_vec();
    let stale = Damage::Stale {
        expected: lsn(DATA.page(&files, page)),
        found: lsn(&old),
    };
    DATA.replace(&mut files, page, &old);
    (files, page, stale)
}

#[test]
fn a_lost_write_is_a_stale_page_finding() {
    let (files, _, _) = lost_users_write();
    let mut sim = Sim::with_files(43, Config::default(), files);
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        let got = verified(&db, None);
        assert_eq!(1, got.len(), "{got:?}");
        assert!(got[0].starts_with("StalePage"), "{got:?}");
    });
}

#[test]
fn a_heap_page_that_lost_a_write_is_refused_on_its_first_read_and_marks_its_heap() {
    let (files, page, stale) = lost_users_write();
    let mut sim = Sim::with_files(43, Config::default(), files);
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        let refused = api::failure(&db, "from u in app::users select u.name");
        let what = "app::users.User".to_owned();
        let want = adtb::Error::Fatal {
            reason: adtb::FatalReason::Quarantined { what },
        };
        assert_eq!(want, refused);
        let t = db.testing();
        let heap = t.own_mark(t.heap("app::users", "User").unwrap()).unwrap();
        assert_eq!(
            BTreeMap::from([(page, stale)]),
            db.testing().probe().refusals()
        );
        assert_eq!(BTreeSet::from([heap]), db.testing().probe().marks());
    });
}

#[test]
fn a_directory_page_that_lost_the_write_freeing_a_page_is_refused_on_its_first_read() {
    let quiet = adtb::OpenOptions {
        testing: Knobs::without_background_vacuum(),
        ..open::options(2)
    };
    let open = |rt| Database::open_in(rt, NAME, &Log::new([APP]), &quiet).unwrap();
    let pages = |db: &Database<SimRuntime>| {
        let t = db.testing();
        t.pages(t.heap("app::users", "User").unwrap()).unwrap()
    };
    let mut sim = Sim::new(47, Config::default());
    let held = process::run(&mut sim, |rt| {
        let db = open(rt);
        for i in 1..=12 {
            let name = format!("{i}{}", "n".repeat(1500));
            api::results(
                &db,
                &format!(r#"insert users {{ id: users.key({i}), name: "{name}" }}"#),
            );
        }
        api::results(&db, "delete u in users where u.id != users.key(12)");
        let held = pages(&db);
        db.close().unwrap();
        held
    });
    let before = sim.files();
    let kept = process::run(&mut sim, |rt| {
        let db = open(rt);
        api::query(&db, "vacuum users");
        let kept = pages(&db);
        db.close().unwrap();
        kept
    });
    let after = sim.files();
    let freed: Vec<Pid> = held.iter().filter(|p| !kept.contains(p)).copied().collect();
    assert!(!freed.is_empty(), "{held:?} {kept:?}");
    let leaves: Vec<Pid> = (Pid::FIRST_DATA.0..(after[NAME].len() / PAGE_SIZE) as u64)
        .map(Pid)
        .filter(|&p| DATA.page(&after, p) != DATA.page(&before, p))
        .filter(|&p| {
            adtb::testing::page::kind(DATA.page(&after, p)) == PageKind::FreeSpaceMap as u16
        })
        .collect();
    assert_eq!(1, leaves.len(), "{leaves:?}");
    let leaf = leaves[0];
    let mut lost = after.clone();
    DATA.replace(&mut lost, leaf, DATA.page(&before, leaf));
    let damage = Damage::Stale {
        expected: lsn(DATA.page(&after, leaf)),
        found: lsn(DATA.page(&before, leaf)),
    };
    process::run(&mut Sim::with_files(47, Config::default(), lost), |rt| {
        let db = open(rt);
        let read = db.testing().probe().page(leaf).map(drop);
        assert_eq!(Err(PageError { pid: leaf, damage }), read);
    });
}

#[test]
fn a_page_past_the_log_end_is_an_unlogged_finding_of_its_relation() {
    let mut sim = Sim::new(45, Config::default());
    let page = process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        let page = users_page(&db);
        db.close().unwrap();
        page
    });
    let mut files = sim.files();
    let bytes = DATA.page_mut(&mut files, page);
    bytes[..8].copy_from_slice(&(1u64 << 40).to_le_bytes());
    adtb::testing::page::seal(page, bytes);
    let mut sim = Sim::with_files(45, Config::default(), files);
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        let problem = format!(
            "page {} holds LSN {}, which no record the log retains past LSN",
            page.0,
            1u64 << 40
        );
        let stale = format!("page {} is stale: it holds LSN", page.0);
        let got = verified(&db, Some("users"));
        assert_eq!(2, got.len(), "{got:?}");
        assert!(got[0].starts_with("StalePage"), "{got:?}");
        assert!(got[0].contains(&stale), "{got:?}");
        assert!(got[1].starts_with("Structure"), "{got:?}");
        assert!(got[1].contains(&problem), "{got:?}");
        assert_eq!(Vec::<String>::new(), verified(&db, Some("identities")));
    });
}

#[test]
fn a_misordered_leaf_is_an_order_finding() {
    process::once(44, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        let index = index(&db, "app::users", "index (name)");
        let t = db.testing();
        let leaf = *t.pages(index).unwrap().last().unwrap();
        t.plant(Plant::MisorderLeaf { index, page: leaf }).unwrap();
        let got = verified(&db, None);
        assert_eq!(1, got.len(), "{got:?}");
        assert!(got[0].starts_with("Order"), "{got:?}");
    });
}

#[test]
fn a_dropped_entry_is_a_missing_finding() {
    process::once(45, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        let ix = index(&db, "app::identities", "index (user)");
        let gone = entry(&db, ix, Value::I64(5));
        db.testing()
            .plant(Plant::DropEntry {
                index: ix,
                entry: gone,
            })
            .unwrap();
        let got = verified(&db, None);
        assert_eq!(1, got.len(), "{got:?}");
        assert!(got[0].starts_with("Missing"), "{got:?}");
    });
}

#[test]
fn an_entry_of_a_constructor_outside_its_set_is_an_orphan_finding() {
    process::once(46, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        let ix = index(&db, "app::identities", "index (user) in Google");
        let mut stray = entry(&db, ix, Value::I64(5));
        stray.ctor = CtorId(u32::MAX >> 4);
        db.testing()
            .plant(Plant::AddRawEntry {
                index: ix,
                entry: stray,
            })
            .unwrap();
        let got = verified(&db, None);
        assert_eq!(1, got.len(), "{got:?}");
        assert!(got[0].starts_with("Orphan"), "{got:?}");
    });
}

#[test]
fn a_constraint_meeting_an_orphan_entry_is_a_structure_finding() {
    let probed = "module app\nadd constraint probed =\n  from u in users\n  where u.id == users.key(1000)\n  select u\n";
    process::once(50, |rt| {
        let db = Database::open_in(rt, NAME, &Log::new([APP, probed]), &open::options(2))
            .expect("the database opens");
        seed_app(&db);
        plant_orphan(&db, "app::users", "User");
        let got = verified(&db, None);
        assert_eq!(2, got.len(), "{got:?}");
        let t = db.testing();
        let key_index = index(&db, "app::users", "key id");
        let Object::Index(id) = key_index else {
            panic!("{key_index:?} is an index");
        };
        let orphan = format!(
            r#"Orphan {{ id: verify_findings.key(1), run: RunId(1), at: 2026-01-01T00:00:00.046573Z, index: indexes.key({}), ctor: constructors.key(1025), where: "page 557 slot 400: holds no version of the entry's key" }}"#,
            id.0
        );
        assert_eq!(orphan, got[0]);
        let met = r#"Structure { id: verify_findings.key(2), run: RunId(1), at: 2026-01-01T00:00:00.046573Z, where: "constraint 1025: an entry of app::users key id names no version" }"#;
        assert_eq!(met, got[1]);
        assert_eq!(
            BTreeSet::from([t.own_mark(key_index).unwrap()]),
            t.probe().marks()
        );
    });
}

/// Returns the TIDs of the versions of keys `a` and `b` of `users`, on one page, the first in the
/// later slot.
fn stray_ends(db: &Database<SimRuntime>, a: i64, b: i64) -> (Entry, Tid) {
    let ix = index(db, "app::users", "key id");
    let from = entry(db, ix, Value::I64(a));
    let to = entry(db, ix, Value::I64(b));
    assert_eq!(from.tid.page(), to.tid.page());
    assert!(from.tid.slot() > to.tid.slot());
    (from, to.tid)
}

#[test]
fn a_stray_next_to_a_version_that_is_not_heap_only_is_reported_with_no_false_missing() {
    process::once(146, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        let (from, to) = stray_ends(&db, 9, 2);
        let t = db.testing();
        let heap = t.heap("app::users", "User").unwrap();
        let at = from.tid;
        t.plant(Plant::NextTid { heap, at, next: to }).unwrap();
        let got = verified(&db, None);
        assert_eq!(1, got.len(), "{got:?}");
        assert!(got[0].starts_with("Structure"), "{got:?}");
        assert!(got[0].contains("hot-updated"), "{got:?}");
    });
}

#[test]
fn a_stray_next_lets_no_orphan_pass_on_the_row_it_names() {
    process::once(147, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        let (from, to) = stray_ends(&db, 9, 2);
        let t = db.testing();
        let heap = t.heap("app::users", "User").unwrap();
        let at = from.tid;
        t.plant(Plant::NextTid { heap, at, next: to }).unwrap();
        let orphan = Entry {
            key: vec![Value::I64(2)],
            ..from
        };
        t.plant(Plant::AddEntry {
            index: index(&db, "app::users", "key id"),
            entry: orphan,
        })
        .unwrap();
        let got = verified(&db, None);
        assert_eq!(2, got.len(), "{got:?}");
        assert!(got.iter().any(|r| r.starts_with("Structure")), "{got:?}");
        assert!(got.iter().any(|r| r.starts_with("Orphan")), "{got:?}");
    });
}

/// Plant in the version of identity `from` a stray `next` to the heap-only successor of identity
/// 5, and expect verify to report it and nothing else.
fn stray_into_a_chain(seed: u64, from: i64) {
    process::once(seed, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        api::results(
            &db,
            r#"update i in identities where key i == identities.key(5)
               set Google { i with gid: "hot" }"#,
        );
        let t = db.testing();
        let heap = t.heap("app::identities", "Google").unwrap();
        let mut heap_only = None;
        for v in t.versions(heap, None).unwrap() {
            if v.flags.contains(Flags::HEAP_ONLY) {
                heap_only = Some(v.tid);
            }
        }
        let heap_only = heap_only.expect("the update is heap-only");
        let from = entry(
            &db,
            index(&db, "app::identities", "key id"),
            Value::I64(from),
        );
        assert_eq!(from.tid.page(), heap_only.page());
        let at = from.tid;
        t.plant(Plant::NextTid {
            heap,
            at,
            next: heap_only,
        })
        .unwrap();
        let got = verified(&db, None);
        assert_eq!(1, got.len(), "{got:?}");
        assert!(got[0].starts_with("Structure"), "{got:?}");
    });
}

#[test]
fn a_stray_next_into_a_later_chain_is_reported_with_no_false_missing() {
    stray_into_a_chain(148, 1);
}

#[test]
fn a_stray_next_into_an_earlier_chain_is_reported_with_no_false_missing() {
    stray_into_a_chain(149, 9);
}

/// Run the hot update of identity 5 and `other`, on identity 6, in one transaction. Then plant in
/// the version of identity 6 a stray `next` to the heap-only successor of identity 5.
fn stray_under_one_writer(db: &Database<SimRuntime>, other: &str) {
    let mut t = db.begin(&adtb::TxnOptions::default()).unwrap();
    api::in_txn_results(
        &mut t,
        r#"update i in identities where key i == identities.key(5)
           set Google { i with gid: "hot" }"#,
    );
    api::in_txn_results(&mut t, other);
    t.commit(None).unwrap();
    let t = db.testing();
    let heap = t.heap("app::identities", "Google").unwrap();
    let ix = index(db, "app::identities", "key id");
    let root = entry(db, ix, Value::I64(5)).tid;
    let mut successor = None;
    for v in t.versions(heap, None).unwrap() {
        if v.tid == root {
            successor = v.header.next;
        }
    }
    let successor = successor.expect("the update is heap-only");
    let from = entry(db, ix, Value::I64(6)).tid;
    assert_eq!(from.page(), successor.page());
    t.plant(Plant::NextTid {
        heap,
        at: from,
        next: successor,
    })
    .unwrap();
}

#[test]
fn a_stray_next_from_a_version_its_writer_deleted_is_reported_once() {
    process::once(150, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        stray_under_one_writer(
            &db,
            "delete i in identities where key i == identities.key(6)",
        );
        for got in [
            verified(&db, None),
            api::printed(db.testing().verify_holding().unwrap()),
        ] {
            assert_eq!(1, got.len(), "{got:?}");
            assert!(got[0].starts_with("Structure"), "{got:?}");
            assert!(got[0].contains("more than one slot"), "{got:?}");
        }
    });
}

#[test]
fn a_stray_next_from_a_version_its_writer_updated_is_reported_with_the_row_it_cuts_off() {
    process::once(151, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        stray_under_one_writer(
            &db,
            r#"update i in identities where key i == identities.key(6)
               set Google { i with gid: "hot" }"#,
        );
        for got in [
            verified(&db, None),
            api::printed(db.testing().verify_holding().unwrap()),
        ] {
            let (structure, missing): (Vec<_>, Vec<_>) =
                got.iter().partition(|r| r.starts_with("Structure"));
            assert_eq!(1, structure.len(), "{got:?}");
            assert!(structure[0].contains("more than one slot"), "{got:?}");
            assert!(!missing.is_empty(), "{got:?}");
            assert!(missing.iter().all(|r| r.starts_with("Missing")), "{got:?}");
        }
    });
}

#[test]
fn a_holding_run_reports_a_stray_across_writers_once() {
    process::once(152, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        let (from, to) = stray_ends(&db, 9, 2);
        let t = db.testing();
        let heap = t.heap("app::users", "User").unwrap();
        let at = from.tid;
        t.plant(Plant::NextTid { heap, at, next: to }).unwrap();
        let got = api::printed(db.testing().verify_holding().unwrap());
        assert_eq!(1, got.len(), "{got:?}");
        assert!(got[0].starts_with("Structure"), "{got:?}");
        assert!(got[0].contains("hot-updated"), "{got:?}");
    });
}

#[test]
fn an_entry_naming_an_empty_slot_is_an_orphan_finding() {
    process::once(47, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        plant_orphan(&db, "app::users", "User");
        let got = verified(&db, None);
        assert_eq!(1, got.len(), "{got:?}");
        assert!(got[0].starts_with("Orphan"), "{got:?}");
    });
}

#[test]
fn verify_is_refused_and_audited_for_a_role_when_a_violation_holds_a_witness() {
    process::once(49, |rt| {
        let db = open_app(rt.clone());
        seed_app(&db);
        let authority = db.role_authority();
        authority.create_role("dba").unwrap();
        for capability in [Capability::Adhoc, Capability::Maintain] {
            authority
                .grant_capability("dba", capability, false)
                .unwrap();
        }
        let dba = authority.session("dba").unwrap();
        api::task(&rt, &dba, "verify").expect("a sound database verifies");
        let t = db.testing();
        let heap = t.heap("app::users", "User").unwrap();
        let ix = index(&db, "app::users", "key id");
        let id = entry(&db, ix, Value::I64(1)).ctor;
        let tid = beneath(
            &db,
            heap,
            vec![vec![Value::I64(99), Value::Text(String::new())]],
        )[0];
        let by_id = Entry {
            key: vec![Value::I64(99)],
            ctor: id,
            tid,
        };
        t.plant(Plant::AddEntry {
            index: ix,
            entry: by_id,
        })
        .unwrap();
        let got = api::task(&rt, &dba, "verify");
        assert!(format!("{got:?}").contains("Denied"), "{got:?}");
        assert!(!format!("{got:?}").contains("key(99)"), "{got:?}");
        assert_eq!(
            1,
            api::query(&db, "from a in catalog::audit.Denied select a.seq").len()
        );
        assert_eq!(
            1,
            api::query(&db, "from a in catalog::audit.Call select a.seq").len(),
            "the first verify succeeded; the refused one has only its Denied row"
        );
    });
}

#[test]
fn a_role_reading_what_the_constraint_reads_sees_the_witness() {
    process::once(65, |rt| {
        let grant = "module app\ngrant read users to dba\n";
        let db = open_app(rt.clone());
        let authority = db.role_authority();
        authority.create_role("dba").unwrap();
        for capability in [Capability::Adhoc, Capability::Maintain] {
            authority
                .grant_capability("dba", capability, false)
                .unwrap();
        }
        db.close().unwrap();
        let db = Database::open_in(rt.clone(), NAME, &Log::new([APP, grant]), &open::options(2))
            .expect("the database opens");
        seed_app(&db);
        let t = db.testing();
        let heap = t.heap("app::users", "User").unwrap();
        let ix = index(&db, "app::users", "key id");
        let id = entry(&db, ix, Value::I64(1)).ctor;
        let tid = beneath(
            &db,
            heap,
            vec![vec![Value::I64(99), Value::Text(String::new())]],
        )[0];
        let by_id = Entry {
            key: vec![Value::I64(99)],
            ctor: id,
            tid,
        };
        t.plant(Plant::AddEntry {
            index: ix,
            entry: by_id,
        })
        .unwrap();
        let dba = db.role_authority().session("dba").unwrap();
        let shown = api::task_rows(&rt, &dba, "verify").expect("the witness is its to read");
        assert!(shown.iter().any(|row| row.contains("99")), "{shown:?}");
    });
}

#[test]
fn a_role_reading_what_a_check_reads_sees_its_witness() {
    process::once(66, |rt| {
        let app = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add check named on users (scalar_len(name) > 0)
";
        let grant = "module app\ngrant read users to dba\n";
        let db = Database::open_in(rt.clone(), NAME, &Log::new([app]), &open::options(2))
            .expect("the database opens");
        let authority = db.role_authority();
        authority.create_role("dba").unwrap();
        for capability in [Capability::Adhoc, Capability::Maintain] {
            authority
                .grant_capability("dba", capability, false)
                .unwrap();
        }
        db.close().unwrap();
        let db = Database::open_in(rt.clone(), NAME, &Log::new([app, grant]), &open::options(2))
            .expect("the database opens");
        api::results(&db, r#"insert users { id: users.key(1), name: "n1" }"#);
        let t = db.testing();
        let heap = t.heap("app::users", "User").unwrap();
        let ix = index(&db, "app::users", "key id");
        let id = entry(&db, ix, Value::I64(1)).ctor;
        let tid = beneath(
            &db,
            heap,
            vec![vec![Value::I64(99), Value::Text(String::new())]],
        )[0];
        t.plant(Plant::AddEntry {
            index: ix,
            entry: Entry {
                key: vec![Value::I64(99)],
                ctor: id,
                tid,
            },
        })
        .unwrap();
        let dba = db.role_authority().session("dba").unwrap();
        let shown = api::task_rows(&rt, &dba, "verify").expect("the witness is its to read");
        let [row] = shown.as_slice() else {
            panic!("one finding: {shown:?}")
        };
        let (head, at) = row
            .split_once("Instant(")
            .expect("a finding holds its instant");
        let (_, tail) = at.split_once("), ").expect("a field follows the instant");
        assert_eq!(
            r#"Ctor(5, [Int(1), Int(1), Int(1024), Text("User { id: users.key(99), name: \"\" }")])"#,
            format!("{head}{tail}"),
            "{row}"
        );
    });
}

#[test]
fn a_witness_refused_on_a_marked_database_is_denied_with_no_audit_row() {
    process::once(64, |rt| {
        let db = open_app(rt.clone());
        seed_app(&db);
        let authority = db.role_authority();
        authority.create_role("dba").unwrap();
        for capability in [Capability::Adhoc, Capability::Maintain] {
            authority
                .grant_capability("dba", capability, false)
                .unwrap();
        }
        let dba = authority.session("dba").unwrap();
        let t = db.testing();
        let heap = t.heap("app::users", "User").unwrap();
        let ix = index(&db, "app::users", "key id");
        let id = entry(&db, ix, Value::I64(1)).ctor;
        let tid = beneath(
            &db,
            heap,
            vec![vec![Value::I64(99), Value::Text(String::new())]],
        )[0];
        let by_id = Entry {
            key: vec![Value::I64(99)],
            ctor: id,
            tid,
        };
        t.plant(Plant::AddEntry {
            index: ix,
            entry: by_id,
        })
        .unwrap();
        t.plant(Plant::Mark(Quarantine::Database)).unwrap();
        let got = api::task(&rt, &dba, "verify");
        assert!(format!("{got:?}").contains("Denied"), "{got:?}");
        assert!(!format!("{got:?}").contains("recording"), "{got:?}");
    });
}

#[test]
fn a_row_beneath_the_constraint_check_is_a_violation_with_it_as_witness() {
    process::once(48, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        let t = db.testing();
        let heap = t.heap("app::users", "User").unwrap();
        let ix = index(&db, "app::users", "key id");
        let names = index(&db, "app::users", "index (name)");
        let id = entry(&db, ix, Value::I64(1)).ctor;
        let tid = beneath(
            &db,
            heap,
            vec![vec![Value::I64(99), Value::Text(String::new())]],
        )[0];
        let by_id = Entry {
            key: vec![Value::I64(99)],
            ctor: id,
            tid,
        };
        t.plant(Plant::AddEntry {
            index: ix,
            entry: by_id,
        })
        .unwrap();
        let by_name = Entry {
            key: vec![Value::Text(String::new())],
            ctor: *t.ctors(names).unwrap().iter().next().unwrap(),
            tid,
        };
        t.plant(Plant::AddEntry {
            index: names,
            entry: by_name,
        })
        .unwrap();
        let got = verified(&db, None);
        assert_eq!(1, got.len(), "{got:?}");
        assert!(got[0].starts_with("Violation"), "{got:?}");
        assert!(got[0].contains("users.key(99)"), "{got:?}");
    });
}

#[test]
fn a_leaked_page_is_a_structure_finding_only_where_no_writer_can_exist() {
    process::once(49, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        db.testing()
            .plant(Plant::Orphan {
                kind: PageKind::HeapSlotted,
                owner: 3,
            })
            .unwrap()
            .page()
            .unwrap();
        assert_eq!(Vec::<String>::new(), verified(&db, None));
        let got = api::printed(db.testing().verify_holding().unwrap());
        assert_eq!(1, got.len(), "{got:?}");
        assert!(got[0].starts_with("Structure"), "{got:?}");
        assert!(
            got[0].contains("is allocated and nothing refers to it"),
            "{got:?}"
        );
    });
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
fn open_stressed(rt: SimRuntime) -> Database<SimRuntime> {
    let options = adtb::OpenOptions {
        pool_bytes: Some(64 * PAGE_SIZE as u64),
        ..open::options(2)
    };
    Database::open_in(rt, NAME, &Log::new([APP]), &options).expect("the database opens")
}

/// Returns whether `text` ran, or `false` when a finding of a run quarantined what it writes.
fn writes(db: &Database<SimRuntime>, text: &str) -> bool {
    match db.query_text(text, &[], &CallOptions::default()) {
        Ok(_) => true,
        Err(adtb::Error::Fatal {
            reason: adtb::FatalReason::Quarantined { .. },
        }) => false,
        Err(e) => panic!("a writer runs `{text}`: {e:?}"),
    }
}

/// Run writers on `db`, and `body` once as many of their statements as there are writers have
/// ended, until `body` ends or a finding stops them. Each updates, inserts, retags and deletes its
/// own rows. Returns how many of their statements ended while `body` ran.
fn with_writers(rt: &SimRuntime, db: &Database<SimRuntime>, body: impl FnOnce()) -> usize {
    let stop = Arc::new(AtomicBool::new(false));
    let ran = Arc::new(AtomicUsize::new(0));
    let workers: Vec<_> = (0..3i64)
        .map(|w| {
            let (rt2, db, stop, ran) = (rt.clone(), db.clone(), stop.clone(), ran.clone());
            rt.spawn(&format!("writer {w}"), move || {
                let mut n = 0i64;
                while !stop.load(Ordering::Relaxed) {
                    let row = (w + 1) * 1000 + n;
                    let text = format!(
                        r#"insert users {{ id: users.key({row}), name: "w{row}" }}
                           insert identities.Google {{ id: identities.key({row}), user: users.key({row}), gid: "g" }}"#
                    );
                    if !writes(&db, &text) {
                        return;
                    }
                    ran.fetch_add(1, Ordering::Relaxed);
                    let renamed = format!(
                        r#"update u in users where key u == users.key({row}) set User {{ u with name: "r{row}" }}"#
                    );
                    if !writes(&db, &renamed) {
                        return;
                    }
                    ran.fetch_add(1, Ordering::Relaxed);
                    if n % 3 == 0 {
                        let gone = format!("delete i in identities where key i == identities.key({row})");
                        if !writes(&db, &gone) || !writes(&db, "vacuum identities") {
                            return;
                        }
                        ran.fetch_add(2, Ordering::Relaxed);
                    }
                    n += 1;
                    rt2.yield_now();
                }
            })
        })
        .collect();
    while ran.load(Ordering::Relaxed) < workers.len() {
        rt.yield_now();
    }
    let before = ran.load(Ordering::Relaxed);
    body();
    let during = ran.load(Ordering::Relaxed) - before;
    stop.store(true, Ordering::Relaxed);
    for t in workers {
        rt.join(t);
    }
    during
}

#[test]
fn a_run_under_concurrent_writers_finds_nothing_when_nothing_is_wrong() {
    let mut during = 0;
    for seed in adtb_testkit::seeds::sweep(0..1) {
        stressed(seed, |rt| {
            let db = open_stressed(rt.clone());
            seed_app(&db);
            during += with_writers(&rt, &db, || {
                let got = verified(&db, None);
                assert_eq!(Vec::<String>::new(), got, "seed {seed}");
            });
            let marks = db.testing().probe().marks();
            assert!(marks.is_empty(), "seed {seed}: {marks:?}");
        });
    }
    let floor = adtb_testkit::profile::deep(1) as usize;
    adtb_testkit::seeds::assert_reached("a write during a run", during, floor);
}

#[test]
fn a_run_under_concurrent_writers_finds_exactly_the_one_fault_planted() {
    let mut during = 0;
    for seed in adtb_testkit::seeds::sweep(100..103) {
        stressed(seed, |rt| {
            let db = open_stressed(rt.clone());
            seed_app(&db);
            during += with_writers(&rt, &db, || {
                plant_orphan(&db, "app::users", "User");
                let got = verified(&db, None);
                assert_eq!(1, got.len(), "seed {seed}: {got:?}");
                assert!(got[0].starts_with("Orphan"), "seed {seed}: {got:?}");
            });
        });
    }
    let floor = adtb_testkit::seeds::share(100..103, 3);
    adtb_testkit::seeds::assert_reached("a write during a run", during, floor);
}

#[test]
fn a_run_replaces_only_the_findings_of_its_scope() {
    process::once(50, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        let orphan = plant_orphan(&db, "app::users", "User");
        assert_eq!(1, verified(&db, Some("users")).len());
        assert_eq!(Vec::<String>::new(), verified(&db, Some("identities")));
        assert_eq!(1, findings(&db).len());
        assert_eq!(1, verified(&db, None).len());
        assert_eq!(2, findings(&db).len());
        let ix = index(&db, "app::users", "key id");
        db.testing()
            .plant(Plant::DropEntry {
                index: ix,
                entry: orphan,
            })
            .unwrap();
        assert_eq!(Vec::<String>::new(), verified(&db, Some("users")));
        assert_eq!(1, findings(&db).len(), "the run over the database stays");
        assert_eq!(Vec::<String>::new(), verified(&db, None));
        assert_eq!(Vec::<String>::new(), findings(&db));
    });
}

#[test]
fn findings_survive_a_reopen_and_the_next_run_replaces_them() {
    let mut sim = Sim::new(51, Config::default());
    let (kept, orphan) = process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        let orphan = plant_orphan(&db, "app::users", "User");
        assert_eq!(1, verified(&db, None).len());
        let kept = findings(&db);
        db.close().unwrap();
        (kept, orphan)
    });
    let mut sim = Sim::with_files(51, Config::default(), sim.files());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        assert_eq!(kept, findings(&db));
        let ix = index(&db, "app::users", "key id");
        db.testing()
            .plant(Plant::DropEntry {
                index: ix,
                entry: orphan,
            })
            .unwrap();
        assert_eq!(Vec::<String>::new(), verified(&db, None));
        db.close().unwrap();
    });
    let mut sim = Sim::with_files(51, Config::default(), sim.files());
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        assert_eq!(Vec::<String>::new(), findings(&db));
    });
}

#[test]
fn a_running_verify_has_a_job_row_and_a_finished_one_none() {
    process::once(52, |rt| {
        let db = open_app(rt.clone());
        seed_app(&db);
        let jobs = |db: &Database<SimRuntime>| {
            api::printed(api::result(db, "from j in sys::jobs select j.kind"))
        };
        let mut writer = db.begin(&adtb::TxnOptions::default()).unwrap();
        api::in_txn_results(
            &mut writer,
            r#"insert users { id: users.key(500), name: "w" }"#,
        );
        let runner = db.clone();
        let run = rt.spawn("verify", move || {
            runner.verify(None).expect("verify runs");
        });
        while jobs(&db).is_empty() {
            rt.yield_now();
        }
        assert_eq!(vec!["Verify".to_owned()], jobs(&db));
        writer.commit(None).unwrap();
        rt.join(run);
        assert_eq!(Vec::<String>::new(), jobs(&db));
    });
}

#[test]
fn repeated_runs_find_nothing_while_writers_delete_and_vacuum() {
    let mut during = 0;
    for seed in adtb_testkit::seeds::sweep(300..302) {
        stressed(seed, |rt| {
            let db = open_stressed(rt.clone());
            seed_app(&db);
            let stop = Arc::new(AtomicBool::new(false));
            let rounds = Arc::new(AtomicUsize::new(0));
            let (rt2, writer, stopped, done) =
                (rt.clone(), db.clone(), stop.clone(), rounds.clone());
            let worker = rt.spawn("churn", move || {
                let opts = CallOptions::default();
                let mut n = 0i64;
                while !stopped.load(Ordering::Relaxed) {
                    let inserts: String = (0..30)
                        .map(|i| {
                            let id = 10_000 + n * 100 + i;
                            format!("insert users {{ id: users.key({id}), name: \"c{id}\" }}\n")
                        })
                        .collect();
                    writer.query_text(&inserts, &[], &opts).expect("inserts");
                    let low = 10_000 + n * 100;
                    let gone = format!(
                        "delete u in users where key u >= users.key({low}) and key u < users.key({})",
                        low + 25
                    );
                    writer.query_text(&gone, &[], &opts).expect("deletes");
                    writer.query_text("vacuum users", &[], &opts).expect("vacuums");
                    done.fetch_add(1, Ordering::Relaxed);
                    n += 1;
                    rt2.yield_now();
                }
            });
            let before = rounds.load(Ordering::Relaxed);
            for round in 0..4 {
                let got = verified(&db, Some("users"));
                assert_eq!(Vec::<String>::new(), got, "seed {seed} round {round}");
            }
            during += rounds.load(Ordering::Relaxed) - before;
            stop.store(true, Ordering::Relaxed);
            rt.join(worker);
        });
    }
    let floor = adtb_testkit::seeds::share(300..302, 2);
    adtb_testkit::seeds::assert_reached("a delete and vacuum during the runs", during, floor);
}

const BILLING: &str = r"module billing
add module billing
add type Status = Draft | Paid { ref: Text }
add type Invoice = { id: Key invoices, status: Status, email: Text, n: I64, score: F64, note: Text }
add relation invoices : Invoice key id generate sequence
  unique (status.Paid.ref)
  index (lower(email))
  index (score, email)
  index (n)
";

fn run_text(db: &Database<SimRuntime>, text: &str) {
    db.query_text(text, &[], &CallOptions::default())
        .unwrap_or_else(|e| panic!("`{text}`: {e}"));
}

#[test]
fn verify_is_refused_in_any_open_transaction_and_in_text_that_writes() {
    process::once(60, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        for options in [
            adtb::TxnOptions::default(),
            adtb::TxnOptions {
                read_only: true,
                ..adtb::TxnOptions::default()
            },
        ] {
            let mut t = db.begin(&options).unwrap();
            let e = t
                .query_text("verify", &[], &adtb::TxnCallOptions::default())
                .expect_err("verify in a transaction");
            assert!(api::is_invalid(&e), "{e:?}");
            t.rollback().unwrap();
        }
        let e = api::failure(
            &db,
            "insert users { id: users.key(700), name: \"w\" }\nverify",
        );
        assert!(api::is_invalid(&e), "{e:?}");
        assert_eq!(
            Vec::<String>::new(),
            api::query(
                &db,
                "from u in users where key u == users.key(700) select u.name"
            )
        );
    });
}

#[test]
fn two_runs_waiting_on_one_writer_have_a_job_row_each_and_both_finish() {
    process::once(61, |rt| {
        let db = open_app(rt.clone());
        seed_app(&db);
        let jobs = |db: &Database<SimRuntime>| {
            api::printed(api::result(db, "from j in sys::jobs select j.id")).len()
        };
        let mut writer = db.begin(&adtb::TxnOptions::default()).unwrap();
        api::in_txn_results(
            &mut writer,
            r#"insert users { id: users.key(500), name: "w" }"#,
        );
        let runs: Vec<_> = (0..2)
            .map(|n| {
                let runner = db.clone();
                rt.spawn(&format!("verify {n}"), move || {
                    runner.verify(None).expect("verify runs");
                })
            })
            .collect();
        while jobs(&db) < 2 {
            rt.yield_now();
        }
        writer.commit(None).unwrap();
        for t in runs {
            rt.join(t);
        }
        assert_eq!(0, jobs(&db));
    });
}

#[test]
fn a_panic_in_a_run_clears_its_job_row_and_releases_its_snapshot() {
    const LOG: &str = r#"module app
add module app
add type User = { id: Key users, name: Text }
define fn boom (t: Text) -> Text = host "boom" version "1.0" deterministic
add relation users : User key id generate sequence
  index (boom(name))
"#;
    process::once(62, |rt| {
        let panicking = Arc::new(AtomicBool::new(false));
        let armed = panicking.clone();
        let mut fns = adtb::HostFns::new();
        fns.register(
            "boom",
            "1.0",
            adtb::Determinism::Deterministic,
            move |b: &adtb::batch::Batch| {
                assert!(!armed.load(Ordering::Relaxed), "boom");
                Ok(b.clone())
            },
        );
        let options = adtb::OpenOptions {
            host_fns: fns,
            ..open::options(2)
        };
        let db = Database::open_in(rt, NAME, &Log::new([LOG]), &options).unwrap();
        run_text(&db, r#"insert users { id: users.key(1), name: "a" }"#);
        run_text(&db, r#"insert users { id: users.key(2), name: "b" }"#);
        panicking.store(true, Ordering::Relaxed);
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| db.verify(None)));
        panicking.store(false, Ordering::Relaxed);
        let ran = ran.unwrap_or_else(|p| panic!("the run panicked: {:?}", panic_text(&*p)));
        adtb_testkit::refused_as(
            ran,
            &adtb::Error::Rejected {
                reason: RejectReason::Faulted {
                    fault: Fault::FunctionFailed,
                },
            },
            "fault `FunctionFailed`",
        );
        assert_eq!(
            Vec::<String>::new(),
            api::printed(api::result(&db, "from j in sys::jobs select j.kind"))
        );
        run_text(&db, "delete u in users where key u == users.key(2)");
        let vacuumed = api::printed(api::results(&db, "vacuum users").remove(0));
        assert!(
            vacuumed.iter().any(|r| r.contains("removed: 1")),
            "{vacuumed:?}"
        );
    });
}

/// The yields the vacuum waits between its reads of `sys::jobs`.
const YIELDS: usize = 400;

#[test]
fn a_vacuum_during_the_index_phase_leaves_no_false_orphan() {
    let mut during = 0;
    for seed in adtb_testkit::seeds::sweep(0..4) {
        stressed(seed, |rt| {
            let db = open_stressed(rt.clone());
            let rows: String = (0..120)
                .map(|i| {
                    format!(
                        "insert users {{ id: users.key({}), name: \"c{i}\" }}\n",
                        i + 10
                    )
                })
                .collect();
            run_text(&db, &rows);
            run_text(&db, "delete u in users where key u < users.key(100)");
            let (vacuumer, rt2) = (db.clone(), rt.clone());
            let over = Arc::new(AtomicBool::new(false));
            let stop = over.clone();
            let began = Arc::new(AtomicBool::new(false));
            let marked = began.clone();
            let vacuum = rt.spawn("vacuum", move || {
                loop {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let phases =
                        api::printed(api::result(&vacuumer, "from j in sys::jobs select j.phase"));
                    if phases.iter().any(|p| p.contains("indexes")) {
                        marked.store(true, Ordering::Relaxed);
                        run_text(&vacuumer, "vacuum users");
                        return;
                    }
                    for _ in 0..YIELDS {
                        rt2.yield_now();
                    }
                }
            });
            let got = verified(&db, Some("users"));
            over.store(true, Ordering::Relaxed);
            rt.join(vacuum);
            during += usize::from(began.load(Ordering::Relaxed));
            assert_eq!(Vec::<String>::new(), got, "seed {seed}");
        });
    }
    let floor = adtb_testkit::seeds::share(0..4, 3).max(1);
    adtb_testkit::seeds::assert_reached("a vacuum begun in the index phase", during, floor);
}

#[test]
fn a_failed_store_write_returns_the_findings_and_says_they_were_not_kept() {
    process::once(63, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        plant_orphan(&db, "app::users", "User");
        db.testing().plant(Plant::RefuseKeptStore).unwrap();
        let got = verified(&db, None);
        assert!(got.iter().any(|r| r.starts_with("Orphan")), "{got:?}");
        assert!(got.iter().any(|r| r.contains("were not kept")), "{got:?}");
    });
}

#[test]
fn verify_r_reports_only_the_pages_and_constraints_of_r() {
    let mut sim = Sim::new(64, Config::default());
    let page = process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        let t = db.testing();
        let heap = t.heap("app::identities", "Google").unwrap();
        let page = t.pages(heap).unwrap()[0];
        db.close().unwrap();
        page
    });
    let mut files = sim.files();
    DATA.flip(&mut files, page, 300 - HEADER_LEN);
    let mut sim = Sim::with_files(64, Config::default(), files);
    process::run(&mut sim, |rt| {
        let db = open_app(rt);
        assert_eq!(Vec::<String>::new(), verified(&db, Some("users")));
        let got = verified(&db, Some("identities"));
        assert!(got.iter().any(|r| r.starts_with("Checksum")), "{got:?}");
    });
}

#[test]
fn verify_r_runs_only_the_constraints_that_read_r() {
    process::once(65, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        let t = db.testing();
        let heap = t.heap("app::users", "User").unwrap();
        let ix = index(&db, "app::users", "key id");
        let names = index(&db, "app::users", "index (name)");
        let ctor = *t.ctors(ix).unwrap().iter().next().unwrap();
        let tid = beneath(
            &db,
            heap,
            vec![vec![Value::I64(99), Value::Text(String::new())]],
        )[0];
        for (index, key) in [(ix, Value::I64(99)), (names, Value::Text(String::new()))] {
            let e = Entry {
                key: vec![key],
                ctor,
                tid,
            };
            t.plant(Plant::AddEntry { index, entry: e }).unwrap();
        }
        let got = verified(&db, Some("users"));
        assert!(got.iter().any(|r| r.starts_with("Violation")), "{got:?}");
        assert_eq!(Vec::<String>::new(), verified(&db, Some("identities")));
    });
}

const JOINED: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Identity = { id: Key identities, user: Key users, gid: Text }
add relation identities : Identity key id generate sequence
  index (user)
add constraint joined =
  from i in identities
  where scalar_len(i.user.name) == 0
  select i
";

#[test]
fn verify_r_keeps_a_damaged_page_a_constraint_of_r_read() {
    let mut sim = Sim::new(66, Config::default());
    let open = |rt| Database::open_in(rt, NAME, &Log::new([JOINED]), &open::options(2)).unwrap();
    let page = process::run(&mut sim, |rt| {
        let db = open(rt);
        run_text(&db, r#"insert users { id: users.key(1), name: "a" }"#);
        run_text(
            &db,
            r#"insert identities { id: identities.key(1), user: users.key(1), gid: "g" }"#,
        );
        let t = db.testing();
        let heap = t.heap("app::identities", "Identity").unwrap();
        let page = t.pages(heap).unwrap()[0];
        db.close().unwrap();
        page
    });
    let mut files = sim.files();
    DATA.flip(&mut files, page, 300 - HEADER_LEN);
    let mut sim = Sim::with_files(66, Config::default(), files);
    process::run(&mut sim, |rt| {
        let got = verified(&open(rt), Some("users"));
        assert!(got.iter().any(|r| r.starts_with("Checksum")), "{got:?}");
    });
}

#[test]
fn a_constraint_over_the_query_memory_is_a_structure_finding() {
    process::once(67, |rt| {
        let options = adtb::OpenOptions {
            query_memory_bytes: Some(4096),
            ..open::options(2)
        };
        let log = "module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add constraint named =
  from u in users
  where scalar_len(u.name) == 0
  select u
";
        let db = Database::open_in(rt, NAME, &Log::new([log]), &options).unwrap();
        let name = "n".repeat(2000);
        for i in 0..20 {
            run_text(
                &db,
                &format!(r#"insert users {{ id: users.key({i}), name: "{name}" }}"#),
            );
        }
        let t = db.testing();
        let heap = t.heap("app::users", "User").unwrap();
        let ix = index(&db, "app::users", "key id");
        let ctor = *t.ctors(ix).unwrap().iter().next().unwrap();
        let rows = (100..120)
            .map(|i| vec![Value::I64(i), Value::Text(String::new())])
            .collect();
        let tids = beneath(&db, heap, rows);
        for (i, tid) in (100..120).zip(tids) {
            let e = Entry {
                key: vec![Value::I64(i)],
                ctor,
                tid,
            };
            t.plant(Plant::AddEntry {
                index: ix,
                entry: e,
            })
            .unwrap();
        }
        let got = verified(&db, None);
        assert!(
            got.iter()
                .any(|r| r.starts_with("Structure") && r.contains("query memory")),
            "{got:?}"
        );
    });
}

#[test]
fn findings_of_a_removed_relation_go_at_the_next_run_and_ids_stay_monotonic() {
    let gone = "module app\ndrop relation identities\ndrop type Identity\n";
    let plain = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Identity = { id: Key identities, gid: Text }
add relation identities : Identity key id generate sequence
";
    let mut sim = Sim::new(68, Config::default());
    let first = process::run(&mut sim, |rt| {
        let db = Database::open_in(rt, NAME, &Log::new([plain]), &open::options(2)).unwrap();
        run_text(
            &db,
            r#"insert identities { id: identities.key(1), gid: "g" }"#,
        );
        plant_orphan(&db, "app::identities", "Identity");
        run_text(
            &db,
            "delete i in identities where key i == identities.key(1)",
        );
        let got = verified(&db, Some("identities"));
        assert_eq!(1, got.len(), "{got:?}");
        db.close().unwrap();
        got
    });
    let mut sim = Sim::with_files(68, Config::default(), sim.files());
    process::run(&mut sim, |rt| {
        let db = Database::open_in(rt, NAME, &Log::new([plain, gone]), &open::options(2)).unwrap();
        assert_eq!(1, findings(&db).len(), "{first:?}");
        assert_eq!(Vec::<String>::new(), verified(&db, None));
        assert_eq!(Vec::<String>::new(), findings(&db));
        db.close().unwrap();
    });
    let mut sim = Sim::with_files(68, Config::default(), sim.files());
    process::run(&mut sim, |rt| {
        let db = Database::open_in(rt, NAME, &Log::new([plain, gone]), &open::options(2)).unwrap();
        run_text(&db, r#"insert users { id: users.key(1), name: "a" }"#);
        plant_orphan(&db, "app::users", "User");
        let got = verified(&db, None);
        assert_eq!(1, got.len(), "{got:?}");
        assert!(got[0].contains("id: verify_findings.key(2)"), "{got:?}");
        assert!(
            got[0].contains("run: RunId(3)") || got[0].contains("run: 3"),
            "{got:?}"
        );
    });
}

#[test]
fn a_fault_planted_in_each_kind_of_index_is_a_missing_finding() {
    for clause in [
        "index (lower ( email ))",
        "index (score, email)",
        "unique (status.Paid.ref)",
    ] {
        process::once(69, |rt| {
            let db = Database::open_in(rt, NAME, &Log::new([BILLING]), &open::options(2)).unwrap();
            run_text(
                &db,
                r#"insert invoices { id: invoices.key(1), status: Paid { ref: "p" }, email: "A", n: 0, score: 0.5, note: "" }"#,
            );
            assert_eq!(Vec::<String>::new(), verified(&db, None), "{clause}");
            let ix = index(&db, "billing::invoices", clause);
            let t = db.testing();
            let all = t.all_entries(ix).unwrap();
            let entry = all[0].clone();
            t.plant(Plant::DropEntry { index: ix, entry })
                .unwrap_or_else(|e| panic!("{clause}: {e:?}"));
            let got = verified(&db, None);
            assert_eq!(1, got.len(), "{clause}: {got:?}");
            assert!(got[0].starts_with("Missing"), "{clause}: {got:?}");
        });
    }
}

#[test]
fn a_run_under_writers_of_expression_and_path_indexes_finds_nothing() {
    let mut during = 0;
    for seed in adtb_testkit::seeds::sweep(400..402) {
        stressed(seed, |rt| {
            let options = adtb::OpenOptions {
                pool_bytes: Some(64 * PAGE_SIZE as u64),
                ..open::options(2)
            };
            let db = Database::open_in(rt.clone(), NAME, &Log::new([BILLING]), &options).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let rounds = Arc::new(AtomicUsize::new(0));
            let workers: Vec<_> = (0..3i64)
                .map(|w| {
                    let (rt2, d, s, done) = (rt.clone(), db.clone(), stop.clone(), rounds.clone());
                    rt.spawn(&format!("writer {w}"), move || {
                        let mut n = 0i64;
                        while !s.load(Ordering::Relaxed) {
                            let r = (w + 1) * 100_000 + n;
                            let big = if n % 5 == 0 { "y".repeat(20_000) } else { String::new() };
                            let target = format!("i in invoices where key i == invoices.key({r})");
                            run_text(
                                &d,
                                &format!(
                                    r#"insert invoices {{ id: invoices.key({r}), status: Draft, email: "A{r}", n: 0, score: 0.5, note: "{big}" }}"#
                                ),
                            );
                            run_text(&d, &format!("update {target} set {{ i with n: 1 }}"));
                            run_text(&d, &format!(r#"update {target} set {{ i with note: "m" }}"#));
                            run_text(
                                &d,
                                &format!(
                                    r#"update {target} set {{ i with status: Paid {{ ref: "p{r}" }}, email: "B{r}" }}"#
                                ),
                            );
                            if n % 2 == 0 {
                                run_text(&d, &format!("delete {target}"));
                                run_text(&d, "vacuum invoices");
                            }
                            done.fetch_add(1, Ordering::Relaxed);
                            n += 1;
                            rt2.yield_now();
                        }
                    })
                })
                .collect();
            let before = rounds.load(Ordering::Relaxed);
            let got = verified(&db, None);
            during += rounds.load(Ordering::Relaxed) - before;
            stop.store(true, Ordering::Relaxed);
            for t in workers {
                rt.join(t);
            }
            assert_eq!(Vec::<String>::new(), got, "seed {seed}");
        });
    }
    let floor = adtb_testkit::seeds::share(400..402, 2);
    adtb_testkit::seeds::assert_reached("a writer's round during a run", during, floor);
}

#[test]
fn a_file_after_evolution_and_history_holds_clean() {
    let add = "module app\nadd constructor Identity.Apple { sub: Text }\nenable identities.Apple\n";
    let deprecate = "module app\ndeprecate identities.Apple\n";
    let remove = "module app\nremove constructor Identity.Apple\n";
    let mut sim = Sim::new(70, Config::default());
    process::run(&mut sim, |rt| {
        let db = Database::open_in(rt, NAME, &Log::new([APP, add]), &open::options(2)).unwrap();
        run_text(&db, r#"insert users { id: users.key(1), name: "a" }"#);
        run_text(
            &db,
            r#"insert identities.Apple { id: identities.key(9), user: users.key(1), sub: "s" }"#,
        );
        run_text(
            &db,
            "delete i in identities where key i == identities.key(9)",
        );
        run_text(&db, "vacuum identities");
        db.close().unwrap();
    });
    let mut sim = Sim::with_files(70, Config::default(), sim.files());
    process::run(&mut sim, |rt| {
        let log = Log::new([APP, add, deprecate, remove]);
        let db = Database::open_in(rt, NAME, &log, &open::options(2)).unwrap();
        run_text(&db, "set setting RetentionWindow = { length: 1h }");
        run_text(
            &db,
            r#"update u in users where key u == users.key(1) set User { u with name: "z" }"#,
        );
        run_text(&db, "vacuum users");
        assert_eq!(
            Vec::<String>::new(),
            api::printed(db.testing().verify_holding().unwrap())
        );
        assert_eq!(Vec::<String>::new(), verified(&db, None));
        db.close().unwrap();
    });
}

#[test]
fn findings_survive_a_crash_and_a_later_migration() {
    let mut sim = Sim::new(71, Config::default());
    let kept = process::run(&mut sim, |rt| {
        let db = open_app(rt);
        seed_app(&db);
        plant_orphan(&db, "app::users", "User");
        assert_eq!(1, verified(&db, None).len());
        let kept = findings(&db);
        std::mem::forget(db);
        kept
    });
    let more = "module app\nadd field User.age: I64 fill 0\n";
    process::run(&mut sim, move |rt| {
        let db = Database::open_in(rt, NAME, &Log::new([APP, more]), &open::options(2)).unwrap();
        assert_eq!(kept, findings(&db));
    });
}

#[test]
fn a_file_after_a_crash_of_writers_and_vacuums_holds_clean() {
    crash::silence_fatal_panics();
    let mut kept = 0;
    let rounds = AtomicUsize::new(0);
    for seed in adtb_testkit::seeds::sweep(0..5) {
        let config = Config {
            faults: Faults {
                torn_p: 0.5,
                ..Faults::none(512)
            },
            ..Config::default()
        };
        let mut sim = Sim::new(seed, config);
        let open =
            |rt| Database::open_in(rt, NAME, &Log::new([BILLING]), &open::options(2)).unwrap();
        process::run(&mut sim, |rt| open(rt).close().unwrap());
        let outcome = crash::run_process(
            &mut sim,
            Box::new(|rt| {
                let db = open(rt.clone());
                rt.crash_after(crash::crash_after(seed, 1, 2_000, 300_000));
                let big = "x".repeat(30_000);
                let mut n = 0i64;
                loop {
                    let t = format!(
                        r#"insert invoices {{ id: invoices.key({n}), status: Draft, email: "A{n}", n: {n}, score: 1.5, note: "{big}" }}"#
                    );
                    run_text(&db, &t);
                    let gone = format!(
                        "delete i in invoices where key i == invoices.key({})",
                        n / 2
                    );
                    run_text(&db, &gone);
                    run_text(&db, "vacuum invoices");
                    rounds.fetch_add(1, Ordering::Relaxed);
                    n += 1;
                }
            }),
        );
        assert_eq!(Outcome::Crashed, outcome, "seed {seed}");
        process::run(&mut sim, |rt| {
            let db = open(rt);
            assert_eq!(Vec::<String>::new(), verified(&db, None), "seed {seed}");
            let file = api::printed(db.testing().verify_holding().unwrap());
            assert_eq!(Vec::<String>::new(), file, "seed {seed}");
            kept += api::query(&db, "from i in invoices select i.n").len();
            db.close().unwrap();
        });
    }
    let rounds = rounds.load(Ordering::Relaxed);
    adtb_testkit::seeds::assert_reached("a round before the crash", rounds, 1);
    adtb_testkit::seeds::assert_reached("an invoice kept across the crash", kept, 1);
}

const ROWS_LOG: &str = "module app
add module app
add type Row = { id: Key rows, n: I64 }
add relation rows : Row key id generate sequence
";

const LIVE_ROWS: i64 = 3_000;

/// Returns each `Orphan` finding of a check of the indexes with vacuum running beside it, over
/// many live rows and a dead one with the last key, whose slot vacuum frees while the check is
/// on the rows before it.
fn orphans_beside_vacuum(seed: u64) -> Vec<String> {
    let config = Config {
        switch_rate: 0.3,
        ..Config::default()
    };
    let mut sim = Sim::new(seed, config);
    process::run(&mut sim, |rt| {
        let db = Database::open_in(
            rt.clone(),
            "hold.adt",
            &Log::new([ROWS_LOG]),
            &open::options(2),
        )
        .unwrap();
        let digit = "[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]";
        api::results(
            &db,
            &format!(
                "insert rows from (from a in {digit}, b in {digit}, c in {digit}, d in {digit} \
                 where a * 1000 + b * 100 + c * 10 + d <= {LIVE_ROWS} \
                 select {{ n: a * 1000 + b * 100 + c * 10 + d }})"
            ),
        );
        api::results(&db, &format!("delete r in rows where r.n == {LIVE_ROWS}"));
        let started = Arc::new(AtomicBool::new(false));
        let cleaner = {
            let (db, rt, started) = (db.clone(), rt.clone(), started.clone());
            rt.clone().spawn("vacuum", move || {
                while !started.load(Ordering::Acquire) {
                    rt.yield_now();
                }
                let report = api::query(&db, "vacuum rows");
                assert!(report[0].contains("removed: 1"), "{report:?}");
            })
        };
        let key_index = db.testing().index("app::rows", "key id").unwrap();
        let found = db
            .testing()
            .check_indexes(key_index, || started.store(true, Ordering::Release))
            .unwrap();
        rt.join(cleaner);
        found
            .iter()
            .map(|f| format!("{f:?}"))
            .filter(|f| f.starts_with("Orphan"))
            .collect()
    })
}

#[test]
fn a_check_of_the_indexes_beside_vacuum_finds_no_orphan() {
    for seed in adtb_testkit::seeds::sweep(0..1) {
        let orphans = orphans_beside_vacuum(seed);
        assert!(orphans.is_empty(), "seed {seed}: {orphans:?}");
    }
}

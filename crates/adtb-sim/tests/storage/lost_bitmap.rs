//! A bitmap page lost or zeroed is damage and never free space. Each damaged file refuses the call
//! and marks, and leaves named pages as they were. A healthy file, cut by no fault, never refuses.

use adtb::testing::{Knobs, Object, Plant};
use adtb_testkit::process::finished;
use std::collections::{BTreeMap, BTreeSet};

use super::open_damage::{NOT_KEPT, UNREAD, places};
use adtb::key::Value;
use adtb::runtime::Threads;
use adtb::{CallOptions, Database, Error, FatalReason, Log, OpenOptions, TxnOptions};
use adtb_heap::heap::{Slot, slots_of};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::api;
use adtb_simkit::open;
use adtb_store::mvcc::{Status, statuses_of};
use adtb_store::storage::{self, HEADER_LEN, Lsn, PageKind, Pid, Quarantine};
use adtb_testkit::damage::{DataFile, Files};
use adtb_testkit::profile::sweep;

const FILE: &str = "lost_bitmap.adt";
const PAGE: usize = 8192;
const SPAN: usize = (PAGE - HEADER_LEN) * 8;
const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text, tag: I64 }
add relation users : User key id generate sequence
  index (tag)
add type Other = { id: Key others, name: Text }
add relation others : Other key id generate sequence
";
const SELECT: &str = "from u in users select u.id";
const INSERT_OTHER: &str = r#"insert others { id: others.key(1), name: "o" }"#;
const INSERT_USER: &str = r#"insert users { id: users.key(90), name: "u", tag: 1 }"#;
const DATA: DataFile = DataFile::new(FILE, PAGE);
const ROOTS_HEAP: u32 = 2;
/// The owner of the free space and visibility maps of the roots heap.
const ROOTS_MAPS: u32 = (1 << 30) + 1;

fn options(frames: u64) -> OpenOptions {
    OpenOptions {
        pool_bytes: Some(frames * PAGE as u64),
        ..open::options(2)
    }
}

fn text(db: &Database<SimRuntime>, query: &str) -> Result<Vec<String>, Error> {
    db.query_text(query, &[], &CallOptions::default())
        .map(|mut r| {
            if r.items.is_empty() {
                Vec::new()
            } else {
                api::printed(r.items.remove(0))
            }
        })
}

fn insert_users(db: &Database<SimRuntime>, ids: std::ops::Range<i64>, name: &str) {
    for i in ids {
        api::results(
            db,
            &format!(r#"insert users {{ id: users.key({i}), name: "{name}", tag: 1 }}"#),
        );
    }
}

/// Begin transactions and roll them back until id `last` is taken.
fn take_ids(db: &Database<SimRuntime>, last: u64) {
    let txns = db.testing().transactions();
    while txns.next().get() <= last {
        let begun = db.begin(&TxnOptions::default()).unwrap();
        begun.rollback().unwrap();
    }
}

fn fill_first_group(db: &Database<SimRuntime>) {
    db.testing()
        .plant(Plant::Write {
            page: Pid::FIRST_DATA,
            at: HEADER_LEN,
            bytes: vec![0xff; PAGE - HEADER_LEN],
        })
        .unwrap();
}

fn first_users_page(db: &Database<SimRuntime>) -> Pid {
    let t = db.testing();
    t.pages(t.heap("app::users", "User").unwrap()).unwrap()[0]
}

/// Returns the files of a database with one small group, and what `pick` chooses of it.
fn one_group<T>(row: &str, pick: impl FnOnce(&Database<SimRuntime>) -> T) -> (Files, T) {
    let mut sim = Sim::new(1, Config::default());
    let mut picked = None;
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options(256));
        insert_users(&db, 0..4, row);
        picked = Some(pick(&db));
        db.close().unwrap();
    });
    (sim.files(), picked.unwrap())
}

/// Returns the reservation of each counter of the counters page `page`, by relation id, `None`
/// when the page is out of shape: past the header it holds a `u32` count, then the `u32` id of
/// each counter and the `i64` its reservation ends before, in id order.
fn reservations(page: &[u8]) -> Option<BTreeMap<u32, i64>> {
    if storage::kind(page) != PageKind::Catalog as u16 {
        return None;
    }
    let (count, body) = page[HEADER_LEN..].split_at(4);
    let count = u32::from_le_bytes(count.try_into().unwrap()) as usize;
    let counters: Vec<(u32, i64)> = (body.get(..count * 12)?.as_chunks::<12>().0.iter())
        .map(|counter| {
            let (id, end) = counter.split_at(4);
            let id = u32::from_le_bytes(id.try_into().unwrap());
            (id, i64::from_le_bytes(end.try_into().unwrap()))
        })
        .collect();
    (counters.is_sorted_by_key(|(id, _)| *id)).then(|| counters.into_iter().collect())
}

/// What a refused call wrote before it met the damage, each page keeping its kind and owner.
#[derive(Clone, Copy, PartialEq)]
enum Writes {
    /// Only status pages at open, and scrub cursor rows and the windows of query statistics in the
    /// roots heap and its maps while unmarked.
    Open,
    /// Also the heap, every index, the counters and the first bitmap, for a row and its entries.
    Row,
}

struct Kept {
    marks: Pid,
    list: Pid,
    users: u32,
    counters: Pid,
    writes: Writes,
}

impl Kept {
    #[expect(
        clippy::disallowed_methods,
        reason = "goes if file images get an owner reader of their own"
    )]
    fn may_change(&self, page: Pid, bytes: &[u8]) -> bool {
        let kind = storage::kind(bytes);
        let owner = storage::owner(bytes);
        let index = kind == PageKind::IndexLeaf as u16 || kind == PageKind::IndexInner as u16;
        kind == PageKind::CommitLog as u16
            || owner == ROOTS_HEAP
            || owner == ROOTS_MAPS
            || self.writes != Writes::Open && owner == self.users
            || self.writes == Writes::Row
                && (index || page == self.counters || page == Pid::FIRST_DATA)
    }

    /// Assert every byte of every page of `before` stands in `after`, leaving out the header copies,
    /// the marks page, the damage list and the pages `may_change` names. Each page `may_change`
    /// names keeps its kind and owner and only gains what a write adds: the bitmap sets bits, a
    /// status page resolves ids in progress, a counter's reservation rises, and a heap page of
    /// `users` keeps every version it held. A page of the roots heap may lose a version an update
    /// of a scrub cursor row superseded.
    #[expect(
        clippy::disallowed_methods,
        reason = "goes if file images get an owner reader of their own"
    )]
    fn check(&self, before: &Files, after: &Files, what: &str) {
        let (a, b) = (&before[FILE], &after[FILE]);
        assert!(b.len() >= a.len(), "{what}: the file shrank");
        for (i, (x, y)) in a.chunks(PAGE).zip(b.chunks(PAGE)).enumerate() {
            let page = Pid::from_raw(i as u64);
            if page < Pid::FIRST_DATA || page == self.marks || page == self.list {
                continue;
            }
            if self.may_change(page, x) {
                let shape = |p: &[u8]| (storage::kind(p), storage::owner(p));
                assert_eq!(shape(x), shape(y), "{what}: page {i} was reused");
                self.only_gains(page, x, y, &format!("{what}: page {i}"));
            } else {
                assert!(x == y, "{what}: page {i} changed");
            }
        }
    }

    /// Assert `after`, page `page` as a call left it, holds all `before` held, as [`Kept::check`]
    /// states.
    #[expect(
        clippy::disallowed_methods,
        reason = "goes if file images get an owner reader of their own"
    )]
    fn only_gains(&self, page: Pid, before: &[u8], after: &[u8], what: &str) {
        if page == Pid::FIRST_DATA {
            let (x, y) = (&before[HEADER_LEN..], &after[HEADER_LEN..]);
            let cleared = x.iter().zip(y).filter(|(x, y)| *x & !*y != 0).count();
            assert_eq!(0, cleared, "{what}: bytes of the bitmap lost a bit");
        } else if page == self.counters {
            assert_eq!(
                storage::format(before),
                storage::format(after),
                "{what}: format"
            );
            let (x, y) = (reservations(before), reservations(after));
            let (Some(x), Some(y)) = (&x, &y) else {
                panic!("{what}: counters out of shape: {x:?} {y:?}");
            };
            for (id, r) in x {
                assert!(
                    y.get(id).is_some_and(|s| s >= r),
                    "{what}: counter {id}: {x:?} {y:?}"
                );
            }
        } else if let Some(x) = statuses_of(before) {
            let y = statuses_of(after).unwrap_or_else(|| panic!("{what}: no longer a status page"));
            let changed = x
                .iter()
                .zip(&y)
                .position(|(x, y)| *x != Some(Status::InProgress) && x != y);
            assert_eq!(None, changed, "{what}: a resolved status changed");
        } else if storage::owner(before) == self.users && is_heap(before) {
            let (x, y) = (slots_of(before), slots_of(after));
            let (Some(x), Some(y)) = (x, y) else {
                panic!("{what}: a heap page of users out of shape");
            };
            for (s, slot) in x.iter().enumerate() {
                if let Slot::Normal { at, .. } = slot {
                    let kept = matches!(y.get(s), Some(Slot::Normal { at: a, .. })
                        if after[a.clone()] == before[at.clone()]);
                    assert!(kept, "{what}: slot {s} was {slot:?}, now {:?}", y.get(s));
                }
            }
        }
    }
}

/// Returns whether `page` is a page of a heap.
fn is_heap(page: &[u8]) -> bool {
    let kind = storage::kind(page);
    kind == PageKind::HeapFixed as u16 || kind == PageKind::HeapSlotted as u16
}

/// Run `body` on an open of `files`, and assert it changed no page beyond `writes`. Returns the
/// files it left.
fn damaged_writing(
    files: &Files,
    writes: Writes,
    what: &str,
    body: impl FnOnce(&Database<SimRuntime>),
) -> Files {
    let mut sim = Sim::with_files(1, Config::default(), files.clone());
    let mut kept = None;
    finished(&mut sim, |rt| {
        let quiet = OpenOptions {
            testing: Knobs::without_background_vacuum(),
            ..options(256)
        };
        let db = open::open(&rt, FILE, &Log::new([APP]), &quiet).unwrap();
        let t = db.testing();
        kept = Some(Kept {
            marks: t.root(Object::Marks).unwrap(),
            list: t.root(Object::DamageList).unwrap(),
            users: t
                .heap("app::users", "User")
                .map_or(0, |h| t.owner(h).unwrap()),
            counters: t.root(Object::Sequences).unwrap(),
            writes,
        });
        body(&db);
        db.close().unwrap();
    });
    let after = sim.files();
    kept.unwrap().check(files, &after, what);
    after
}

fn damaged_run(files: &Files, what: &str, body: impl FnOnce(&Database<SimRuntime>)) -> Files {
    damaged_writing(files, Writes::Open, what, body)
}

/// Returns the files of a database with five users, whose last four commit on a status page lying
/// in the second group, and that page.
fn commits_on_a_status_page_in_group_one() -> (Files, Pid) {
    let mut sim = Sim::new(1, Config::default());
    let mut status = None;
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options(256));
        insert_users(&db, 0..1, "a");
        fill_first_group(&db);
        let t = db.testing();
        let per_page = ((PAGE - HEADER_LEN) * 4) as u64;
        take_ids(&db, per_page);
        insert_users(&db, 1..5, "a");
        status = t
            .transactions()
            .commit_log()
            .status_pages()
            .get(&1)
            .copied();
        db.close().unwrap();
    });
    let status = status.unwrap();
    assert!(status.get() >= SPAN as u64, "{status:?} lies in group 1");
    (sim.files(), status)
}

fn assert_committed_rows_never_read_as_aborted(files: &Files, what: &str) {
    damaged_run(files, what, |db| {
        let database = Error::Fatal {
            reason: FatalReason::Quarantined {
                what: "the database".into(),
            },
        };
        assert_eq!(Err(database), text(db, SELECT), "{what}");
        assert_eq!(
            BTreeSet::from([Quarantine::Database]),
            db.testing().probe().marks(),
            "{what}"
        );
    });
}

#[test]
fn a_blank_or_cut_status_page_of_committed_rows_refuses_the_select_and_marks_the_database() {
    adtb_heap_cap::raise_cap(3 << 30);
    let (files, status) = commits_on_a_status_page_in_group_one();
    let mut zeroed = files.clone();
    DATA.zero(&mut zeroed, status);
    assert_committed_rows_never_read_as_aborted(&zeroed, "zeroed status");
    let mut cut = files;
    DATA.truncate(&mut cut, SPAN);
    assert_committed_rows_never_read_as_aborted(&cut, "cut at the group");
}

/// A role of zeroed pages, the pages, what the calls that meet them may write, the calls, and the
/// mark they leave.
type Zeroed = (
    &'static str,
    Vec<Pid>,
    Writes,
    &'static [&'static str],
    Quarantine,
);

const OPEN_CALLS: &[&str] = &[SELECT, INSERT_OTHER];

/// Returns a file with an index of 900 entries and its rows: the index root under a probe and
/// under an insert, every index leaf under an insert that latches one, the visibility map root
/// under vacuum, and the commit log root, commit log directory, counter page and first status page
/// under an open.
fn zeroed_index() -> (Files, Vec<Zeroed>) {
    use Writes::{Open, Row};
    const PROBE: &[&str] = &["from u in users where u.tag == 1 select u.id"];
    let mut sim = Sim::new(1, Config::default());
    let mut rows = Vec::new();
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options(256));
        let inserts: String = (0..900)
            .map(|i| format!("insert users {{ id: users.key({i}), name: \"r\", tag: {i} }}\n"))
            .collect();
        text(&db, &inserts).unwrap();
        let t = db.testing();
        let index = t.index("app::users", "index (tag)").unwrap();
        let heap = t.heap("app::users", "User").unwrap();
        let of = |kind: PageKind| {
            move |p: &Pid| storage::kind(&t.probe().page(*p).unwrap()) == kind as u16
        };
        let leaves = t
            .reachable(index)
            .unwrap()
            .0
            .into_iter()
            .filter(of(PageKind::IndexLeaf));
        let leaves: Vec<Pid> = leaves.collect();
        assert!(leaves.len() > 1, "the index has an inner page");
        let vm = t
            .owned(heap)
            .unwrap()
            .into_iter()
            .filter(of(PageKind::VisibilityMap));
        let (root, mark) = (vec![t.root(index).unwrap()], t.own_mark(index).unwrap());
        let insert: &[&str] = &[INSERT_USER];
        rows.push(("index root", root.clone(), Row, PROBE, mark));
        rows.push(("index root", root, Row, insert, mark));
        rows.push(("index leaves", leaves, Row, insert, mark));
        let heap_mark = t.own_mark(heap).unwrap();
        rows.push(("vm root", vm.collect(), Open, &["vacuum users"], heap_mark));
        let (clog_root, clog_directory, status) = {
            let clog = t.transactions().commit_log();
            (
                clog.root(),
                clog.directory_pages()[0],
                clog.status_pages()[&0],
            )
        };
        for (role, page) in [
            ("clog root", clog_root),
            ("clog directory", clog_directory),
            ("counters", t.root(Object::Sequences).unwrap()),
            ("status", status),
        ] {
            rows.push((role, vec![page], Open, OPEN_CALLS, Quarantine::Database));
        }
        db.close().unwrap();
    });
    (sim.files(), rows)
}

/// Returns a one group file and the row of its first status page once the ids it holds are
/// resolved, under an open.
fn zeroed_resolved_status() -> (Files, Vec<Zeroed>) {
    one_group("a", |db| {
        let t = db.testing();
        let per_page = ((PAGE - HEADER_LEN) * 4) as u64;
        take_ids(db, per_page + 1);
        insert_users(db, 10..11, "a");
        let (page, database) = (
            vec![t.transactions().commit_log().status_pages()[&0]],
            Quarantine::Database,
        );
        vec![("resolved status", page, Writes::Open, OPEN_CALLS, database)]
    })
}

/// Space: a zeroed index root under a probe and an insert, zeroed index leaves under an insert
/// that latches one, a zeroed visibility map root under vacuum, and a zeroed commit log root,
/// commit log directory, counter page, first status page and status page below the resolved ids
/// under an open and a select and an insert.
#[test]
fn a_zeroed_page_refuses_each_call_that_meets_it_and_marks_only_its_holder() {
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for (files, rows) in [zeroed_index(), zeroed_resolved_status()] {
        for (role, pages, writes, calls, mark) in rows {
            let mut zeroed = files.clone();
            pages.iter().for_each(|&p| DATA.zero(&mut zeroed, p));
            let whole = mark == Quarantine::Database;
            damaged_writing(&zeroed, writes, role, |db| {
                let refused: Vec<_> = calls.iter().map(|c| text(db, c).map(drop)).collect();
                let verify = whole.then(|| places(&api::sorted(db.verify(None).unwrap())));
                got.push((role, refused, db.testing().probe().marks(), verify));
            });
            let what = match mark {
                Quarantine::Database => "the database",
                Quarantine::Index(_) => "app::users index (tag)",
                Quarantine::Heap(_) => "app::users.User",
            };
            let refused = Err(Error::Fatal {
                reason: FatalReason::Quarantined { what: what.into() },
            });
            let verify = whole.then(|| {
                let (expected, found) =
                    (storage::lsn(DATA.page(&files, pages[0])), Lsn::from_raw(0));
                let stale = format!(
                    "page {} is stale: it holds LSN {}, not the {} the log expects",
                    pages[0].get(),
                    found.get(),
                    expected.get()
                );
                let rows = [
                    ("StalePage", stale.as_str()),
                    ("Structure", UNREAD),
                    ("Structure", NOT_KEPT),
                ];
                rows.map(|(c, a)| (c.to_owned(), a.to_owned())).to_vec()
            });
            let marks = BTreeSet::from([mark]);
            want.push((role, vec![refused; calls.len()], marks, verify));
        }
    }
    assert_eq!(9, got.len());
    assert_eq!(want, got);
}

#[test]
fn a_migration_over_a_zeroed_bitmap_is_refused_and_the_files_own_log_opens_for_verify_only() {
    const MORE: &str = "module more\nadd module more\nadd type T = { id: Key ts }\nadd relation ts : T key id generate sequence\n";
    let (files, ()) = one_group("a", |_| ());
    let mut files = files;
    DATA.zero(&mut files, Pid::FIRST_DATA);
    let mut sim = Sim::with_files(1, Config::default(), files);
    finished(&mut sim, |rt| {
        let got = Database::open_in(rt.clone(), FILE, &Log::new([APP, MORE]), &options(256));
        let Err(adtb::OpenError::MigrationRefused { version, reason }) = got else {
            panic!("expected migration 2 refused, found {:?}", got.map(drop));
        };
        let database = Error::Fatal {
            reason: FatalReason::Quarantined {
                what: "the database".into(),
            },
        };
        assert_eq!((2, &database), (version, &reason));
        let db = Database::open_in(rt, FILE, &Log::new([APP]), &options(256)).unwrap();
        assert!(db.testing().probe().marks().contains(&Quarantine::Database));
        adtb_testkit::refused_as(
            text(&db, SELECT),
            &database,
            "fatal: the database is quarantined",
        );
        assert!(!api::printed(db.verify(None).unwrap()).is_empty());
        db.close().unwrap();
    });
}

#[test]
fn a_page_vacuum_frees_and_another_heap_reuses_under_a_reader_is_not_refused() {
    let mut sim = Sim::new(1, Config::default());
    finished(&mut sim, |rt| {
        let db = open::opened(&rt, FILE, &Log::new([APP]), &options(256));
        insert_users(&db, 0..4, "u");
        let t = db.testing();
        let heap = t.heap("app::users", "User").unwrap();
        let index = t.index("app::users", "key id").unwrap();
        let listing = t.pages(heap).unwrap();
        let key = [Value::I64(1)];
        let held = t.entries(index, &key).unwrap();
        assert_eq!(1, held.len());
        api::results(&db, "delete u in users");
        api::results(&db, "vacuum users");
        let others = || t.pages(t.heap("app::others", "Other").unwrap()).unwrap();
        for i in 0..64 {
            if others().contains(&listing[0]) {
                break;
            }
            api::results(
                &db,
                &format!(r#"insert others {{ id: others.key({i}), name: "o" }}"#),
            );
        }
        assert!(
            others().contains(&listing[0]),
            "others reuses {:?}",
            listing[0]
        );
        assert_eq!(0, t.versions(heap, Some(&listing)).unwrap().len());
        t.refuse_named(heap, index, &held[0]).expect("not refused");
        assert_eq!(BTreeSet::new(), t.probe().marks());
        assert_eq!(Vec::<String>::new(), text(&db, SELECT).unwrap());
    });
}

/// Returns what `query` answers on `db`, panicking on anything but rows.
fn rows_or_panic(db: &Database<SimRuntime>, query: &str, seed: u64) -> Vec<String> {
    text(db, query).unwrap_or_else(|e| panic!("seed {seed}: {query}: {e:?}"))
}

#[test]
fn lookups_racing_a_vacuum_that_frees_slots_of_a_page_it_keeps_are_not_refused() {
    let seeds = sweep(0..8);
    let mut ran = 0;
    for seed in seeds.clone() {
        let config = Config {
            switch_rate: 0.3,
            ..Config::default()
        };
        let mut sim = Sim::new(seed, config);
        finished(&mut sim, |rt| {
            let db = open::opened(&rt, FILE, &Log::new([APP]), &options(256));
            insert_users(&db, 0..4, "kept");
            let page = first_users_page(&db);
            let reader = {
                let db = db.clone();
                rt.spawn("reader", move || {
                    for k in 0..12 {
                        let by_key = format!(
                            "from u in users where u.id == users.key({}) select u.id",
                            100 + k / 2
                        );
                        assert!(rows_or_panic(&db, &by_key, seed).len() <= 1);
                        let by_tag = "from u in users where u.tag == 2 select u.id";
                        assert!(rows_or_panic(&db, by_tag, seed).len() <= 1);
                        api::results(
                            &db,
                            &format!("insert others {{ id: others.key({k}), name: \"o\" }}"),
                        );
                    }
                })
            };
            for k in 0..6 {
                let row = 100 + k;
                api::results(
                    &db,
                    &format!("insert users {{ id: users.key({row}), name: \"g\", tag: 2 }}"),
                );
                api::results(
                    &db,
                    &format!("delete u in users where key u == users.key({row})"),
                );
                api::results(&db, "vacuum users");
            }
            rt.join(reader);
            assert_eq!(
                page,
                first_users_page(&db),
                "seed {seed}: the page survives"
            );
            assert_eq!(BTreeSet::new(), db.testing().probe().marks(), "seed {seed}");
            ran += 1;
        });
    }
    assert_eq!(seeds.count(), ran);
}

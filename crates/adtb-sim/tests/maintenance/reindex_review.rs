#![expect(
    clippy::disallowed_methods,
    reason = "drives real threads and clocks against a real file; removing it needs these races on the simulator"
)]

use crate::catalog_root::changing;
use adtb_testkit::process;
use adtb_testkit::refused_as;
use adtb_testkit::scratch::Scratch;
use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, SystemTime};

use adtb::runtime::{Clock, Runtime, Threads};
use adtb::testing::{
    Damage, Knobs, PageKind, Plant, Quarantine, Reindex, page::HEADER_LEN, panic_text,
};
use adtb::{
    CallOptions, CancelToken, Database, Log, OpenOptions, TxnCallOptions, TxnOptions, Value,
};
use adtb_sim::{Config, Outcome, Sim, SimRuntime};
use adtb_simkit::api;
use adtb_simkit::open;
use adtb_simkit::steps;
use adtb_sys::runtime::Faults;
use adtb_testkit::damage::DataFile;
use adtb_testkit::profile::{self, assert_reached};
use adtb_testkit::{common, crash};

const APP: &str = r"module app
add module app
add type Thing { id: Key things, owner: I64, note: Text } = A { a: Text } | B { b: Text }
add relation things : Thing key id generate sequence
  unique (a) in A
  index (owner) in (A | B)
add type Shift = { id: Key shifts, duty: I64 }
add relation shifts : Shift key id generate sequence
  index (duty)
";

/// Returns a new scratch directory and the path of a database file in it.
fn path(name: &str) -> (Scratch, String) {
    let dir = Scratch::new("reindex_review", name);
    let file = dir.join("app.adt").to_str().unwrap().to_owned();
    (dir, file)
}

fn run(db: &Database, t: &str) -> Result<Vec<String>, adtb::Error> {
    let mut r = db.query_text(t, &[], &CallOptions::default())?;
    Ok(r.pop().map(api::printed).unwrap_or_default())
}

fn idle(db: &Database) {
    while !run(
        db,
        r#"from j in sys::jobs where j.target != "" select j.id"#,
    )
    .unwrap()
    .is_empty()
    {
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[derive(Clone)]
struct Row {
    a: bool,
    owner: i64,
    val: String,
}

struct Writer {
    db: Database,
    model: BTreeMap<i64, Row>,
    next: i64,
    owner_base: i64,
    unique_refusals: usize,
    bad: Arc<Mutex<Vec<String>>>,
    commits: Arc<AtomicUsize>,
}

impl Writer {
    /// Run the write `t`, counting it in `commits` when it commits.
    fn write(&self, t: &str) -> Result<Vec<String>, adtb::Error> {
        let got = run(&self.db, t);
        if got.is_ok() {
            self.commits.fetch_add(1, Ordering::AcqRel);
        }
        got
    }

    /// Record a failure of `what` unless it is a serialization failure.
    fn check(&self, e: &adtb::Error, what: &str) {
        if !matches!(
            e,
            adtb::Error::Retry {
                reason: adtb::RetryReason::Serialization { .. }
            }
        ) {
            self.bad.lock().unwrap().push(format!("{what}: {e:?}"));
        }
    }

    fn insert(&mut self) {
        self.next += 1;
        let next = self.next;
        let owner = self.owner_base;
        let val = format!("{}{next}", "L".repeat(if next % 5 == 0 { 1000 } else { 1 }));
        let t = format!(
            r#"insert things.A {{ id: things.key({next}), owner: {owner}, note: "n", a: "{val}" }}"#
        );
        match self.write(&t) {
            Ok(_) => {
                self.model.insert(
                    next,
                    Row {
                        a: true,
                        owner,
                        val,
                    },
                );
            }
            Err(e) => self.check(&e, "insert"),
        }
    }

    fn bulk_update(&mut self, round: i64) {
        let from = self.owner_base + (round % 3);
        let to = self.owner_base + ((round + 1) % 3);
        let t =
            format!("update t in things.A where t.owner == {from} set A {{ t with owner: {to} }}");
        match self.write(&t) {
            Ok(_) => {
                for r in self.model.values_mut() {
                    if r.a && r.owner == from {
                        r.owner = to;
                    }
                }
            }
            Err(e) => self.check(&e, "bulk update"),
        }
    }

    fn heap_only_update(&self, k: i64, round: i64) {
        let c = if self.model[&k].a { "A" } else { "B" };
        let big = if round % 7 == 0 {
            "N".repeat(20_000)
        } else {
            format!("h{round}")
        };
        let t = format!(
            r#"update t in things.{c} where key t == things.key({k}) set {c} {{ t with note: "{big}" }}"#
        );
        if let Err(e) = self.write(&t) {
            self.check(&e, "hot");
        }
    }

    fn retag(&mut self, k: i64) {
        let was_a = self.model[&k].a;
        let t = if was_a {
            format!(
                r#"update t in things.A where key t == things.key({k}) set B {{ t with b: "b{k}" }}"#
            )
        } else {
            format!(
                r#"update t in things.B where key t == things.key({k}) set A {{ t with a: "a{k}" }}"#
            )
        };
        match self.write(&t) {
            Ok(_) => {
                let m = self.model.get_mut(&k).unwrap();
                m.a = !was_a;
                m.val = if was_a {
                    format!("b{k}")
                } else {
                    format!("a{k}")
                };
            }
            Err(e) => self.check(&e, "retag"),
        }
    }

    fn delete(&mut self, k: i64) {
        let c = if self.model[&k].a { "A" } else { "B" };
        let t = format!("delete t in things.{c} where key t == things.key({k})");
        match self.write(&t) {
            Ok(_) => {
                self.model.remove(&k);
            }
            Err(e) => self.check(&e, "delete"),
        }
    }

    fn refused_duplicate(&mut self) {
        if let Some((&key, r)) = self.model.iter().find(|(_, r)| r.a) {
            let read = format!("from t in things.A where key t == things.key({key}) select t");
            let old = self
                .db
                .query_text(&read, &[], &CallOptions::default())
                .and_then(|mut results| {
                    results
                        .pop()
                        .expect("a select has one result")
                        .collect::<Result<Vec<_>, _>>()
                });
            let mut old = match old {
                Ok(rows) => rows,
                Err(e) => {
                    self.check(&e, "duplicate source");
                    return;
                }
            };
            assert_eq!(1, old.len(), "the writer owns the row it duplicates");
            let old = old.remove(0);
            self.next += 1;
            let new = Value::ctor(
                0,
                vec![
                    Value::Int(self.next),
                    Value::Int(0),
                    Value::text("n"),
                    Value::text(&r.val),
                ],
            );
            let expected = adtb::Error::Rejected {
                reason: adtb::RejectReason::Violated {
                    constraint: "app::things.unique(a) in A".into(),
                    report: vec![
                        Value::record(vec![old.clone(), new.clone()]),
                        Value::record(vec![new, old]),
                    ],
                    redacted: 0,
                },
            };
            let t = format!(
                r#"insert things.A {{ id: things.key({}), owner: 0, note: "n", a: "{}" }}"#,
                self.next, r.val
            );
            match run(&self.db, &t) {
                Ok(_) => self
                    .bad
                    .lock()
                    .unwrap()
                    .push(format!("duplicate a {} admitted", r.val)),
                Err(mut e) => {
                    if let adtb::Error::Rejected {
                        reason: adtb::RejectReason::Violated { report, .. },
                    } = &mut e
                    {
                        report.sort();
                    }
                    if e == expected {
                        self.unique_refusals += 1;
                    } else {
                        self.check(&e, "duplicate");
                    }
                }
            }
        }
    }

    fn rollback(&mut self) {
        self.next += 1;
        let mut t = self.db.begin(&TxnOptions::default()).unwrap();
        let i = format!(
            r#"insert things.B {{ id: things.key({}), owner: {}, note: "n", b: "gone" }}"#,
            self.next, self.owner_base
        );
        let _refused = t.query_text(&i, &[], &TxnCallOptions::default());
        t.rollback().unwrap();
    }

    fn read_by_owner(&self, round: i64) {
        let o = self.owner_base + round % 3;
        let want = self.model.values().filter(|r| r.owner == o).count();
        match run(
            &self.db,
            &format!("from t in things where t.owner == {o} select t.id"),
        ) {
            Ok(got) if got.len() != want => {
                let what = format!("owner {o}: index gives {} rows, model {want}", got.len());
                self.bad.lock().unwrap().push(what);
            }
            Ok(_) => {}
            Err(e) => self.check(&e, "read"),
        }
    }

    fn seed(&mut self) {
        for owner in 0..3 {
            for _ in 0..4 {
                self.next += 1;
                let (next, owner) = (self.next, self.owner_base + owner);
                let val = format!("a{next}");
                let t = format!(
                    r#"insert things.A {{ id: things.key({next}), owner: {owner}, note: "n", a: "{val}" }}"#
                );
                run(&self.db, &t).unwrap();
                self.model.insert(
                    next,
                    Row {
                        a: true,
                        owner,
                        val,
                    },
                );
            }
        }
    }
}

fn writer(
    db: Database,
    w: i64,
    stop: Arc<AtomicBool>,
    bad: Arc<Mutex<Vec<String>>>,
    commits: Arc<AtomicUsize>,
) -> BTreeMap<i64, Row> {
    let mut me = Writer {
        db,
        model: BTreeMap::new(),
        next: w * 1_000_000,
        owner_base: w * 100,
        unique_refusals: 0,
        bad,
        commits,
    };
    let mut x = (w as u64 + 1) * 0x9E37_79B9;
    me.seed();
    let mut round = 0i64;
    while !stop.load(Ordering::Acquire) {
        round += 1;
        x = x.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(11);
        let keys: Vec<i64> = me.model.keys().copied().collect();
        let k = if keys.is_empty() {
            0
        } else {
            keys[(x >> 20) as usize % keys.len()]
        };
        let present = me.model.contains_key(&k);
        match (x >> 40) % 8 {
            0 => me.insert(),
            1 | 2 => me.bulk_update(round),
            3 if present => me.heap_only_update(k, round),
            4 if present => me.retag(k),
            5 if me.model.len() > 8 && present => me.delete(k),
            6 => me.refused_duplicate(),
            _ => me.rollback(),
        }
        if round % 5 == 0 {
            me.read_by_owner(round);
        }
    }
    me.model
}

#[test]
fn refused_duplicate_checks_the_named_unique_report() {
    let bad = Arc::new(Mutex::new(Vec::new()));
    let (_dir, file) = path("duplicate-report");
    let mut me = Writer {
        db: Database::open(file, &Log::new([APP]), &open::options(4)).unwrap(),
        model: BTreeMap::new(),
        next: 0,
        owner_base: 0,
        unique_refusals: 0,
        bad: Arc::clone(&bad),
        commits: Arc::default(),
    };
    me.insert();
    me.refused_duplicate();
    assert_eq!(1, me.unique_refusals);
    assert_eq!(Vec::<String>::new(), *bad.lock().unwrap());
    assert_eq!(
        vec![r#"A { id: things.key(1), owner: 0, note: "n", a: "L1" }"#],
        run(&me.db, "from t in things select t").unwrap()
    );
}

const REINDEXES: [&str; 4] = [
    "reindex things index (owner) in (A | B)",
    "reindex things index (a) in A",
    "reindex things",
    "reindex things index (owner) in (A | B) offline",
];

/// The runs of one reindex that may end before a writer's commit lands during one.
const REINDEX_RUNS: usize = 20;

/// Run every form of reindex beside three writers and a verifier, each until a writer's commit
/// lands while it runs, and check every row reads back as the writers left it.
#[expect(clippy::too_many_lines, reason = "split it below the threshold")]
fn stress(name: &str) {
    let (_dir, p) = path(name);
    let db = Database::open(&p, &Log::new([APP]), &open::options(4)).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let bad = Arc::new(Mutex::new(Vec::new()));
    let commits = Arc::new(AtomicUsize::new(0));
    let ws: Vec<_> = (1..=3)
        .map(|w| {
            let (db, stop, bad, commits) = (db.clone(), stop.clone(), bad.clone(), commits.clone());
            std::thread::spawn(move || writer(db, w, stop, bad, commits))
        })
        .collect();
    let v = {
        let (db, stop, bad) = (db.clone(), stop.clone(), bad.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match db.verify(None) {
                    Ok(rows) => {
                        let f = api::printed(rows);
                        if !f.is_empty() {
                            bad.lock().unwrap().push(format!("verify: {f:?}"));
                        }
                    }
                    Err(e) => bad.lock().unwrap().push(format!("verify: {e:?}")),
                }
            }
        })
    };
    std::thread::sleep(Duration::from_millis(20));
    let mut beside = Vec::new();
    'reindexes: for which in REINDEXES {
        let (mut landed, mut runs) = (0, 0);
        while landed == 0 && runs < REINDEX_RUNS {
            let before = commits.load(Ordering::Acquire);
            run(&db, which).unwrap();
            idle(&db);
            landed = commits.load(Ordering::Acquire) - before;
            runs += 1;
            let found = run(&db, "from f in sys::verify_findings select f").unwrap();
            if !found.is_empty() {
                bad.lock()
                    .unwrap()
                    .push(format!("findings after {which}: {found:?}"));
                break 'reindexes;
            }
            if !bad.lock().unwrap().is_empty() {
                break 'reindexes;
            }
        }
        beside.push((which, landed));
    }
    stop.store(true, Ordering::Release);
    let models: Vec<_> = ws.into_iter().map(|h| h.join().unwrap()).collect();
    v.join().unwrap();
    let bad = bad.lock().unwrap().clone();
    assert!(bad.is_empty(), "{:#?}", &bad[..bad.len().min(8)]);
    assert_eq!(REINDEXES.len(), beside.len(), "{beside:?}");
    for (which, landed) in beside {
        assert_reached(&format!("a commit landing during `{which}`"), landed, 1);
    }
    assert!(db.testing().probe().marks().is_empty());
    assert_eq!(Vec::<String>::new(), api::printed(db.verify(None).unwrap()));
    let every = |db: &Database| {
        for m in &models {
            for (k, r) in m {
                let by_key = run(
                    db,
                    &format!("from t in things where key t == things.key({k}) select t.owner"),
                )
                .unwrap();
                assert_eq!(vec![r.owner.to_string()], by_key, "row {k} by key");
                let by_owner = run(
                    db,
                    &format!("from t in things where t.owner == {} select t.id", r.owner),
                )
                .unwrap();
                assert!(
                    by_owner.iter().any(|s| s.contains(&k.to_string())),
                    "row {k} by owner"
                );
                if r.a {
                    let by_a = run(
                        db,
                        &format!(
                            r#"from t in things.A where t.a == "{}" select t.owner"#,
                            r.val
                        ),
                    )
                    .unwrap();
                    assert_eq!(vec![r.owner.to_string()], by_a, "row {k} by a");
                }
            }
        }
    };
    every(&db);
    db.close().unwrap();
    let db = Database::open(&p, &Log::new([APP]), &open::options(4)).unwrap();
    every(&db);
    assert_eq!(
        Vec::<String>::new(),
        api::printed(db.testing().verify_holding().unwrap())
    );
    db.close().unwrap();
}

fn write_skew(name: &str, rounds: usize, reindex: bool) -> usize {
    let (_dir, p) = path(name);
    let db = Database::open(&p, &Log::new([APP]), &open::options(4)).unwrap();
    run(&db, "insert shifts { id: shifts.key(1), duty: 1 }").unwrap();
    run(&db, "insert shifts { id: shifts.key(2), duty: 1 }").unwrap();
    for i in 3..40 {
        run(
            &db,
            &format!("insert shifts {{ id: shifts.key({i}), duty: {} }}", 10 + i),
        )
        .unwrap();
    }
    let stop = Arc::new(AtomicBool::new(false));
    let job = {
        let (db, stop) = (db.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut n = 0;
            while reindex && !stop.load(Ordering::Acquire) {
                run(&db, "reindex shifts index (duty)").unwrap();
                idle(&db);
                n += 1;
            }
            n
        })
    };
    let start = Arc::new(Barrier::new(3));
    let mid = Arc::new(Barrier::new(2));
    let end = Arc::new(Barrier::new(3));
    let left_duty = Arc::new(AtomicUsize::new(0));
    let spawn = |me: i64| {
        let (db, start, mid, end) = (db.clone(), start.clone(), mid.clone(), end.clone());
        let left_duty = left_duty.clone();
        std::thread::spawn(move || {
            for _ in 0..rounds {
                start.wait();
                let mut t = db.begin(&TxnOptions::default()).unwrap();
                let o = TxnCallOptions::default();
                let read = t.query_text("from s in shifts where s.duty == 1 select s.id", &[], &o);
                mid.wait();
                let n = read.map(|mut r| r.remove(0).count()).unwrap_or(0);
                let wrote = n >= 2
                    && t.query_text(
                        &format!("update s in shifts where key s == shifts.key({me}) set Shift {{ s with duty: 0 }}"),
                        &[], &o,
                    )
                    .is_ok();
                if t.commit(None).is_ok() && wrote {
                    left_duty.fetch_add(1, Ordering::Relaxed);
                }
                end.wait();
            }
        })
    };
    let (a, b) = (spawn(1), spawn(2));
    let mut broken = 0;
    for r in 0..rounds {
        start.wait();
        end.wait();
        let on = run(&db, "from s in shifts where s.duty == 1 select s.id")
            .unwrap()
            .len();
        let mut on_heap = 0;
        for k in [1, 2] {
            let d = run(
                &db,
                &format!("from s in shifts where key s == shifts.key({k}) select s.duty"),
            )
            .unwrap();
            on_heap += d.iter().filter(|d| *d == "1").count();
        }
        assert_eq!(
            on, on_heap,
            "round {r}: index gives {on}, key lookups {on_heap}"
        );
        if on == 0 {
            broken += 1;
        }
        for k in [1, 2] {
            run(&db, &format!("update s in shifts where key s == shifts.key({k}) set Shift {{ s with duty: 1 }}")).unwrap();
        }
    }
    a.join().unwrap();
    b.join().unwrap();
    stop.store(true, Ordering::Release);
    let jobs = job.join().unwrap();
    db.close().unwrap();
    assert!(!reindex || jobs > 0, "{name}: no rebuild ran");
    assert_reached(
        &format!("{name}: a side leaving duty"),
        left_duty.load(Ordering::Relaxed),
        rounds / 4,
    );
    broken
}

fn phantom(name: &str, rounds: i64, reindex: bool) -> usize {
    let (_dir, p) = path(name);
    let db = Database::open(&p, &Log::new([APP]), &open::options(4)).unwrap();
    for i in 1..40 {
        run(
            &db,
            &format!("insert shifts {{ id: shifts.key({i}), duty: -{i} }}"),
        )
        .unwrap();
    }
    let stop = Arc::new(AtomicBool::new(false));
    let job = {
        let (db, stop) = (db.clone(), stop.clone());
        std::thread::spawn(move || {
            while reindex && !stop.load(Ordering::Acquire) {
                run(&db, "reindex shifts index (duty)").unwrap();
                idle(&db);
            }
        })
    };
    let (start, mid) = (Arc::new(Barrier::new(3)), Arc::new(Barrier::new(2)));
    let spawn = |me: i64| {
        let (db, start, mid) = (db.clone(), start.clone(), mid.clone());
        std::thread::spawn(move || {
            for r in 1..=rounds {
                start.wait();
                let mut t = db.begin(&TxnOptions::default()).unwrap();
                let o = TxnCallOptions::default();
                let n = t
                    .query_text(
                        &format!("from s in shifts where s.duty == {r} select s.id"),
                        &[],
                        &o,
                    )
                    .map(|mut x| x.remove(0).count());
                mid.wait();
                if let Ok(0) = n {
                    let _w = t.query_text(
                        &format!(
                            "insert shifts {{ id: shifts.key({}), duty: {r} }}",
                            1000 * r + me
                        ),
                        &[],
                        &o,
                    );
                }
                let _c = t.commit(None);
                start.wait();
            }
        })
    };
    let (a, b) = (spawn(1), spawn(2));
    let mut broken = 0;
    for r in 1..=rounds {
        start.wait();
        start.wait();
        let n = run(
            &db,
            &format!("from s in shifts where s.duty == {r} select s.id"),
        )
        .unwrap()
        .len();
        assert!(n >= 1, "round {r}: no row, an entry is lost");
        if n > 1 {
            broken += 1;
        }
    }
    a.join().unwrap();
    b.join().unwrap();
    stop.store(true, Ordering::Release);
    job.join().unwrap();
    db.close().unwrap();
    broken
}

#[test]
fn stress_writers_and_verify() {
    stress("stress_verify");
}

#[test]
fn write_skew_through_a_reindexing_index() {
    assert_eq!(
        0,
        write_skew("skew", 12, true),
        "rounds where both sides left duty"
    );
}

#[test]
fn phantom_through_a_reindexing_index() {
    assert_eq!(
        0,
        phantom("phantom", 12, true),
        "rounds where both sides inserted"
    );
}

fn past_gate_rounds(db: &Database, rounds: u32) {
    let bulk = "update t in things.A set A { t with owner: t.owner + 100000 }";
    for r in 0..rounds {
        let before = db.testing().probe().appended();
        let d = db.clone();
        let writer = std::thread::spawn(move || run(&d, bulk));
        while db.testing().probe().appended() == before {
            std::thread::yield_now();
        }
        run(db, "reindex things index (owner) in (A | B) offline").unwrap();
        writer.join().unwrap().unwrap();
        idle(db);
        let findings = api::printed(db.verify(None).unwrap());
        assert_eq!(Vec::<String>::new(), findings, "round {r}");
    }
}

#[test]
fn a_statement_past_the_gate_loses_no_entry() {
    let (_dir, file) = path("past_gate");
    let db = Database::open(file, &Log::new([APP]), &open::options(4)).unwrap();
    let note = "n".repeat(1000);
    let mut x = db.begin(&TxnOptions::default()).unwrap();
    for k in 1..=200 {
        let t = format!(
            r#"insert things.A {{ id: things.key({k}), owner: {k}, note: "{note}", a: "{k}" }}"#
        );
        x.query_text(&t, &[], &TxnCallOptions::default()).unwrap();
    }
    x.commit(None).unwrap();
    steps::on_reindex(&db, |phase| {
        if phase == Reindex::Build {
            std::thread::sleep(Duration::from_millis(30));
        }
    });
    past_gate_rounds(&db, 3);
    assert!(db.testing().probe().marks().is_empty());
    db.close().unwrap();
}

/// Hold every rebuild in its build phase until the returned flag is set.
fn hold_build(db: &Database) -> Arc<AtomicBool> {
    let go = Arc::new(AtomicBool::new(false));
    let g = go.clone();
    steps::on_reindex(db, move |phase| {
        if phase == Reindex::Build {
            while !g.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    });
    go
}

fn wait_for_build(db: &Database) {
    while run(
        db,
        r#"from j in sys::jobs where j.phase == "build" select j.id"#,
    )
    .unwrap()
    .is_empty()
    {
        std::thread::sleep(Duration::from_millis(1));
    }
}

const GATED_INSERT: &str = r#"insert things.A { id: things.key(2), owner: 2, note: "n", a: "y" }"#;

fn offline_with_one_row(name: &str) -> (Scratch, Database, Arc<AtomicBool>) {
    let options = OpenOptions {
        testing: Knobs::without_background_vacuum(),
        ..open::options(4)
    };
    let (dir, file) = path(name);
    let db = Database::open(file, &Log::new([APP]), &options).unwrap();
    run(
        &db,
        r#"insert things.A { id: things.key(1), owner: 1, note: "n", a: "x" }"#,
    )
    .unwrap();
    let go = hold_build(&db);
    run(&db, "reindex things index (owner) in (A | B) offline").unwrap();
    wait_for_build(&db);
    (dir, db, go)
}

/// Wait until a call on `db` has paused for the rebuild, the first pause counted past `before`.
fn wait_for_a_pause(db: &Database, before: u64) {
    while db.testing().rebuild_waits() == before {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Run `text` on `db` with a deadline, doubled each time it passes before the call pauses for the
/// rebuild, until one passes during a pause. Every run must stop at its deadline.
fn stops_at_a_deadline_after_a_pause(db: &Database, text: &str, what: &str) {
    let mut window = Duration::from_millis(50);
    loop {
        let before = db.testing().rebuild_waits();
        let r = db.query_text(
            text,
            &[],
            &CallOptions {
                deadline: Some(SystemTime::now() + window),
                ..CallOptions::default()
            },
        );
        assert_rejected("DeadlineExceeded", r.map(|_rows| ()), what);
        if db.testing().rebuild_waits() > before {
            return;
        }
        window *= 2;
    }
}

#[test]
fn a_gated_write_stops_at_its_deadline() {
    let (_dir, db, go) = offline_with_one_row("gate_deadline");
    stops_at_a_deadline_after_a_pause(&db, GATED_INSERT, "the gated write");
    go.store(true, Ordering::Release);
    idle(&db);
    db.close().unwrap();
}

#[test]
fn a_gated_write_stops_when_cancelled() {
    let (_dir, db, go) = offline_with_one_row("gate_cancel");
    let token = CancelToken::new();
    let (w, t) = (db.clone(), token.clone());
    let writer = std::thread::spawn(move || {
        let opts = CallOptions {
            cancel: Some(t),
            ..CallOptions::default()
        };
        w.query_text(GATED_INSERT, &[], &opts).map(|_rows| ())
    });
    wait_for_a_pause(&db, 0);
    token.cancel();
    let r = writer.join().unwrap();
    go.store(true, Ordering::Release);
    assert_rejected("Cancelled", r, "the gated write");
    idle(&db);
    db.close().unwrap();
}

#[test]
fn close_with_a_gated_writer_does_not_wait_out_the_rebuild() {
    let (_dir, db, go) = offline_with_one_row("gate_close");
    let w = db.clone();
    let release = go;
    let writer = std::thread::spawn(move || {
        let r = w
            .query_text(GATED_INSERT, &[], &CallOptions::default())
            .map(|_rows| ());
        release.store(true, Ordering::Release);
        r
    });
    wait_for_a_pause(&db, 0);
    db.close().unwrap();
    assert_rejected("Cancelled", writer.join().unwrap(), "the gated write");
}

#[test]
fn a_closed_job_leaves_a_clean_file() {
    let (_dir, p) = path("gate_close_reopen");
    let db = Database::open(&p, &Log::new([APP]), &open::options(4)).unwrap();
    run(
        &db,
        r#"insert things.A { id: things.key(1), owner: 1, note: "n", a: "x" }"#,
    )
    .unwrap();
    let go = hold_build(&db);
    run(&db, "reindex things index (owner) in (A | B) offline").unwrap();
    go.store(true, Ordering::Release);
    db.close().unwrap();
    let db = Database::open(&p, &Log::new([APP]), &open::options(4)).unwrap();
    assert_eq!(
        Vec::<String>::new(),
        api::printed(db.testing().verify_holding().unwrap())
    );
    db.close().unwrap();
}

/// Returns the refusal of a read of `what` while it is quarantined.
fn quarantined(what: &str) -> adtb::Error {
    adtb::Error::Fatal {
        reason: adtb::FatalReason::Quarantined {
            what: what.to_owned(),
        },
    }
}

#[test]
fn dropping_every_handle_after_a_reindex_starts_releases_the_file() {
    let (_dir, p) = path("drop");
    let db = Database::open(&p, &Log::new([APP]), &open::options(4)).unwrap();
    run(
        &db,
        r#"insert things.A { id: things.key(1), owner: 1, note: "n", a: "x" }"#,
    )
    .unwrap();
    let go = hold_build(&db);
    run(&db, "reindex things").unwrap();
    wait_for_build(&db);
    go.store(true, Ordering::Release);
    drop(db);
    let again = Database::open(&p, &Log::new([APP]), &open::options(4))
        .unwrap_or_else(|e| panic!("the file is still held after every handle dropped: {e:?}"));
    again.close().unwrap();
}

const SEQ: &str = r"module app
add module app
add type P = { k: I64, v: I64 }
add relation ps : P key k
  index (v)
add type G = { id: Key gs, v: I64 }
add relation gs : G key id generate sequence
";

fn seq_open(rt: SimRuntime) -> Database<SimRuntime> {
    Database::open_in(rt, "s.adt", &Log::new([SEQ]), &open::options(2)).unwrap()
}

fn wait_jobs(rt: &SimRuntime, db: &Database<SimRuntime>) {
    let mut io = rt.io();
    while !api::printed(api::result(db, "from j in sys::jobs select j.id")).is_empty() {
        common::sleep(rt, &mut io, Duration::from_millis(1));
    }
}

type Times = Arc<Mutex<Vec<(Reindex, adtb::runtime::Instant)>>>;

fn seq_body(rt: &SimRuntime, times: Option<Times>) {
    let db = seq_open(rt.clone());
    for i in 1..=40 {
        api::results(&db, &format!("insert ps {{ k: {i}, v: {i} }}"));
    }
    let (w, clock) = (db.clone(), rt.clone());
    steps::on_reindex(&db, move |phase| {
        if phase == Reindex::Build {
            api::results(&w, "insert gs { v: 1 }");
        }
        w.testing().flush_log();
        if let Some(t) = &times {
            t.lock().unwrap().push((phase, clock.now()));
        }
    });
    api::results(&db, "reindex ps index (v)");
    wait_jobs(rt, &db);
    db.close().unwrap();
}

#[test]
fn a_crash_at_the_swap_after_a_sequence_is_used_leaves_a_clean_file() {
    let times = Arc::new(Mutex::new(Vec::new()));
    let t2 = times.clone();
    let mut sim = Sim::new(5, Config::default());
    process::run(&mut sim, move |rt| seq_body(&rt, Some(t2)));
    let at = times
        .lock()
        .unwrap()
        .iter()
        .find(|(p, _)| *p == Reindex::Swap)
        .unwrap()
        .1;
    crash::silence_fatal_panics();
    let mut sim = Sim::new(5, Config::default());
    sim.crash_at(at);
    assert_eq!(Outcome::Crashed, sim.run(|rt| seq_body(&rt, None)));
    process::run(&mut sim, |rt| {
        let db = seq_open(rt);
        assert_eq!(
            Vec::<String>::new(),
            api::printed(db.testing().verify_holding().unwrap())
        );
        db.close().unwrap();
    });
}

fn crash_job_body(rt: &SimRuntime, times: Option<Arc<Mutex<Vec<adtb::runtime::Instant>>>>) {
    let db = seq_open(rt.clone());
    for i in 1..=100 {
        api::results(&db, &format!("insert ps {{ k: {i}, v: {i} }}"));
    }
    if let Some(t) = &times {
        t.lock().unwrap().push(rt.now());
    }
    api::results(&db, "reindex ps");
    wait_jobs(rt, &db);
    if let Some(t) = &times {
        t.lock().unwrap().push(rt.now());
    }
    db.close().unwrap();
}

#[test]
fn a_crash_anywhere_in_the_job_leaves_a_clean_file() {
    let times = Arc::new(Mutex::new(Vec::new()));
    let t2 = times.clone();
    let mut sim = Sim::new(7, Config::default());
    process::run(&mut sim, move |rt| crash_job_body(&rt, Some(t2)));
    let (from, to) = {
        let t = times.lock().unwrap();
        (t[0], t[1])
    };
    let span = to.saturating_since(from);
    crash::silence_fatal_panics();
    let points = 6u32;
    for i in 1..points {
        let mut sim = Sim::new(7, Config::default());
        sim.crash_at(from + span * i / points);
        assert_eq!(
            Outcome::Crashed,
            sim.run(|rt| crash_job_body(&rt, None)),
            "point {i}"
        );
        process::run(&mut sim, move |rt| {
            let db = seq_open(rt);
            assert_eq!(
                Vec::<String>::new(),
                api::printed(db.testing().verify_holding().unwrap()),
                "point {i}"
            );
            assert_eq!(
                1,
                api::printed(api::result(&db, "from p in ps where p.v == 77 select p.k")).len(),
                "point {i}"
            );
            db.close().unwrap();
        });
    }
}

const HIST: &str = r"module app
add module app
add type T = { id: Key ts, v: I64 }
add relation ts : T key id generate sequence
  index (v)
";

const HIST_FILE: &str = "h.adt";

/// Seed a relation with history. Returns the text of a read of the past through the history key
/// index, which answers `1007`.
fn seed_history(db: &Database<SimRuntime>) -> String {
    api::results(db, "set setting RetentionWindow = { length: 2h }");
    for i in 1..=20 {
        api::results(db, &format!("insert ts {{ id: ts.key({i}), v: {i} }}"));
    }
    let commit = |t: &str| {
        let mut x = db.begin(&TxnOptions::default()).unwrap();
        api::in_txn_results(&mut x, t);
        x.commit(None).unwrap()
    };
    let first = commit("update t in ts where key t == ts.key(7) set T { t with v: 1007 }");
    commit("update t in ts where key t == ts.key(7) set T { t with v: 2007 }");
    api::results(db, "vacuum ts");
    format!(
        "at commit Position {{ epoch: {}, lsn: {} }} {{ from n in [ts.key(7)] select n.v }}",
        first.epoch, first.lsn
    )
}

fn history_root(db: &Database<SimRuntime>) -> adtb::testing::Pid {
    let t = db.testing();
    t.root(t.history_index("app::ts").unwrap()).unwrap()
}

fn marks(db: &Database<SimRuntime>) -> BTreeSet<Quarantine> {
    db.testing().probe().marks()
}

fn insert_ok(db: &Database<SimRuntime>, k: u32) -> bool {
    let t = format!("insert ts {{ id: ts.key({k}), v: {k} }}");
    db.query_text(&t, &[], &CallOptions::default()).is_ok()
}

#[test]
fn a_damaged_history_key_index_is_rebuilt_from_the_history_heap() {
    let mut sim = Sim::new(3, Config::default());
    let past = Arc::new(Mutex::new(String::new()));
    let keep = past.clone();
    process::run(&mut sim, move |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        let read = seed_history(&db);
        assert_eq!(vec!["1007"], api::query(&db, &read), "before the damage");
        db.testing()
            .plant(Plant::Refuse {
                page: history_root(&db),
                damage: Damage::Checksum,
            })
            .unwrap();
        refused_as(
            db.query_text(&read, &[], &CallOptions::default()),
            &quarantined("app::ts key id"),
            "fatal: app::ts key id is quarantined",
        );
        assert_eq!(1, marks(&db).len(), "{:?}", marks(&db));
        assert!(
            !insert_ok(&db, 500),
            "a write while the key index is marked"
        );
        api::results(&db, "reindex ts");
        wait_jobs(&rt, &db);
        assert!(db.testing().probe().marks().is_empty());
        assert_eq!(
            Vec::<String>::new(),
            api::printed(api::result(&db, "from f in sys::verify_findings select f"))
        );
        assert!(insert_ok(&db, 501), "a write after the rebuild");
        assert_eq!(vec!["1007"], api::query(&db, &read), "after the rebuild");
        assert_eq!(
            Vec::<String>::new(),
            api::printed(db.testing().verify_holding().unwrap())
        );
        *keep.lock().unwrap() = read;
        db.close().unwrap();
    });
    process::run(&mut sim, move |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        assert!(db.testing().probe().marks().is_empty());
        assert_eq!(
            vec!["1007"],
            api::query(&db, &past.lock().unwrap()),
            "after a restart"
        );
        assert_eq!(
            Vec::<String>::new(),
            api::printed(db.testing().verify_holding().unwrap())
        );
        db.close().unwrap();
    });
}

#[test]
fn a_history_page_damaged_during_the_build_is_not_released_unrepaired() {
    process::once(3, |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        let read = seed_history(&db);
        let (d, r) = (db.clone(), read.clone());
        let once = AtomicBool::new(false);
        steps::on_reindex(&db, move |phase| {
            if phase == Reindex::Build && !once.swap(true, Ordering::AcqRel) {
                d.testing()
                    .plant(Plant::Refuse {
                        page: history_root(&d),
                        damage: Damage::Checksum,
                    })
                    .unwrap();
                assert_eq!(vec!["1007"], api::query(&d, &r), "a read of the heaps");
                let t = d.testing();
                let key = t.own_mark(t.index("app::ts", "key id").unwrap()).unwrap();
                assert_eq!(
                    BTreeSet::from([key]),
                    marks(&d),
                    "a commit since the detection maps the damage"
                );
            }
        });
        api::results(&db, "reindex ts");
        wait_jobs(&rt, &db);
        assert!(db.testing().probe().marks().is_empty());
        let recorded = db.testing().probe().records().pages().clone();
        assert_eq!(
            BTreeMap::new(),
            recorded,
            "the rebuilt root leaves no record to map again"
        );
        assert_eq!(vec!["1007"], api::query(&db, &read));
        assert_eq!(
            Vec::<String>::new(),
            api::printed(db.testing().verify_holding().unwrap())
        );
        db.close().unwrap();
    });
}

#[test]
fn a_history_tree_that_cannot_be_rebuilt_keeps_the_mark() {
    process::once(3, |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        let read = seed_history(&db);
        let t = db.testing();
        let page = t.pages(t.history("app::ts", "T").unwrap()).unwrap()[0];
        db.testing()
            .plant(Plant::Refuse {
                page: history_root(&db),
                damage: Damage::Checksum,
            })
            .unwrap();
        refused_as(
            db.query_text(&read, &[], &CallOptions::default()),
            &quarantined("app::ts key id"),
            "fatal: app::ts key id is quarantined",
        );
        let before = marks(&db);
        assert_eq!(1, before.len(), "{before:?}");
        db.testing()
            .plant(Plant::Refuse {
                page,
                damage: Damage::Checksum,
            })
            .unwrap();
        api::results(&db, "reindex ts");
        wait_jobs(&rt, &db);
        assert!(
            marks(&db).is_superset(&before),
            "the mark stays: {:?}",
            marks(&db)
        );
        let found = api::printed(api::result(&db, "from f in sys::verify_findings select f"));
        assert!(found.iter().any(|f| f.contains("Structure")), "{found:?}");
        db.close().unwrap();
    });
}

fn ts_heap(db: &Database<SimRuntime>) -> Quarantine {
    let t = db.testing();
    t.own_mark(t.heap("app::ts", "T").unwrap()).unwrap()
}

#[test]
fn a_heap_marked_while_the_rebuild_waits_stops_it() {
    process::once(3, |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        for i in 1..=5 {
            api::results(&db, &format!("insert ts {{ id: ts.key({i}), v: {i} }}"));
        }
        let phases = Arc::new(Mutex::new(Vec::new()));
        let saw = phases.clone();
        steps::on_reindex(&db, move |p| saw.lock().unwrap().push(p));
        let held = db.testing().hold_vacuum();
        api::results(&db, "reindex ts index (v)");
        for _ in 0..2000 {
            rt.yield_now();
        }
        assert!(phases.lock().unwrap().is_empty());
        db.testing().plant(Plant::Mark(ts_heap(&db))).unwrap();
        drop(held);
        wait_jobs(&rt, &db);
        assert!(
            !phases.lock().unwrap().contains(&Reindex::Swap),
            "{phases:?}"
        );
        let found = api::printed(api::result(&db, "from f in sys::verify_findings select f"));
        assert_eq!(1, found.len(), "{found:?}");
        db.close().unwrap();
    });
}

#[test]
fn a_heap_marked_during_the_build_stops_the_swap() {
    process::once(3, |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        for i in 1..=5 {
            api::results(&db, &format!("insert ts {{ id: ts.key({i}), v: {i} }}"));
        }
        let d = db.clone();
        let mark = ts_heap(&db);
        let reclaimed = Arc::new(AtomicBool::new(false));
        let r = reclaimed.clone();
        steps::on_reindex(&db, move |p| {
            if p == Reindex::Build {
                d.testing().plant(Plant::Mark(mark)).unwrap();
            }
            if p == Reindex::Reclaim {
                r.store(true, Ordering::Release);
            }
        });
        api::results(&db, "reindex ts index (v)");
        wait_jobs(&rt, &db);
        assert!(!reclaimed.load(Ordering::Acquire), "the swap ran");
        assert_eq!(
            Vec::<String>::new(),
            api::printed(db.testing().verify_holding().unwrap())
        );
        let found = api::query(
            &db,
            "from f in sys::verify_findings.Structure select f.where",
        );
        let named = r#""reindex of app::ts index (v): app::ts.T is quarantined""#;
        assert_eq!(vec![named.to_owned()], found);
        db.close().unwrap();
    });
}

#[test]
fn a_panic_after_the_swap_ends_the_run_and_the_next_open_frees_no_page_of_the_new_index() {
    let mut sim = Sim::new(3, Config::default());
    let run = catch_unwind(AssertUnwindSafe(|| {
        sim.run(|rt| {
            let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
            for i in 1..=400 {
                api::results(&db, &format!("insert ts {{ id: ts.key({i}), v: {i} }}"));
            }
            let t = db.testing();
            let pages = t.pages(t.index("app::ts", "index (v)").unwrap()).unwrap();
            assert!(pages.len() > 1, "a tree of one page has no page to lose");
            db.testing()
                .plant(Plant::Refuse {
                    page: *pages.last().unwrap(),
                    damage: Damage::Checksum,
                })
                .unwrap();
            steps::on_reindex(&db, |p| {
                if p == Reindex::Sweep {
                    panic!("the injected failure");
                }
            });
            api::results(&db, "reindex ts index (v)");
            wait_jobs(&rt, &db);
        })
    }));
    let payload = run.expect_err("the panic ends the run");
    assert_eq!(
        Some("the injected failure".to_owned()),
        panic_text(&*payload)
    );
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        for i in [1, 77, 400] {
            let got = api::query(&db, &format!("from t in ts where t.v == {i} select t.v"));
            assert_eq!(vec![i.to_string()], got);
        }
        assert!(insert_ok(&db, 900), "the index takes a write");
        let t = db.testing();
        assert!(t.probe().marks().is_empty());
        let rebuilt = t.pages(t.index("app::ts", "index (v)").unwrap()).unwrap();
        for p in rebuilt {
            assert!(!t.is_free(p).unwrap(), "{p:?} was freed");
        }
        db.close().unwrap();
    });
}

#[test]
fn a_page_a_failed_sweep_freed_marks_the_database_once_reused_outside_every_walk() {
    process::once(3, |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        for i in 1..=400 {
            api::results(&db, &format!("insert ts {{ id: ts.key({i}), v: {i} }}"));
        }
        let t = db.testing();
        let pages = t.pages(t.index("app::ts", "index (v)").unwrap()).unwrap();
        assert!(pages.len() > 2, "a tree with a page between two to sweep");
        let (scrapped, unreadable) = (pages[1], *pages.last().unwrap());
        let d = db.clone();
        steps::on_reindex(&db, move |phase| {
            if phase == Reindex::Reclaim {
                d.testing()
                    .plant(Plant::Refuse {
                        page: scrapped,
                        damage: Damage::Checksum,
                    })
                    .unwrap();
                d.testing()
                    .plant(Plant::Refuse {
                        page: unreadable,
                        damage: Damage::Unreadable,
                    })
                    .unwrap();
            }
        });
        api::results(&db, "reindex ts index (v)");
        wait_jobs(&rt, &db);
        assert_eq!(Ok(true), t.is_free(scrapped), "the sweep scraps the page");
        assert_eq!(
            Ok(false),
            t.is_free(unreadable),
            "the sweep stops at the page"
        );
        let reused = (0..pages.len() + 64)
            .map(|_| {
                t.plant(Plant::Orphan {
                    kind: PageKind::HeapSlotted,
                    owner: 77,
                })
                .unwrap()
                .page()
                .unwrap()
            })
            .find(|&p| p == scrapped);
        assert_eq!(Some(scrapped), reused, "an allocation reuses the page");
        db.testing()
            .plant(Plant::Refuse {
                page: scrapped,
                damage: Damage::Checksum,
            })
            .unwrap();
        assert!(!insert_ok(&db, 900), "the commit maps the damage");
        assert_eq!(BTreeSet::from([Quarantine::Database]), marks(&db));
    });
}

#[test]
fn a_job_joins_the_threads_of_jobs_before_it() {
    process::once(3, |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        api::results(&db, "insert ts { id: ts.key(1), v: 1 }");
        for _ in 0..4 {
            api::results(&db, "reindex ts index (v)");
            wait_jobs(&rt, &db);
            for _ in 0..2000 {
                rt.yield_now();
            }
        }
        assert_eq!(1, db.testing().reindex_threads().len());
        db.close().unwrap();
    });
}

#[test]
fn a_read_runs_while_gated_writes_fill_the_workers() {
    process::once(3, |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        for i in 1..=20 {
            api::results(&db, &format!("insert ts {{ id: ts.key({i}), v: {i} }}"));
        }
        let session = Arc::new(db.role_authority().session("owner").unwrap());
        let read_done = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(None));
        let (clock, s2, rd, out) = (rt.clone(), session, read_done, seen.clone());
        let threads = Arc::new(Mutex::new(Vec::new()));
        let th = threads.clone();
        steps::on_reindex(&db, move |phase| {
            if phase == Reindex::Build {
                for i in 0..2 {
                    let (c, s) = (clock.clone(), s2.clone());
                    th.lock().unwrap().push(clock.spawn("w", move || {
                        api::task(
                            &c,
                            &s,
                            &format!("insert ts {{ id: ts.key({}), v: 1 }}", 100 + i),
                        )
                        .unwrap();
                    }));
                }
                for _ in 0..2000 {
                    clock.yield_now();
                }
                let (c, s, r) = (clock.clone(), s2.clone(), rd.clone());
                th.lock().unwrap().push(clock.spawn("r", move || {
                    api::task(&c, &s, "from t in ts select t.v").unwrap();
                    r.store(true, Ordering::Release);
                }));
                for _ in 0..200_000 {
                    if rd.load(Ordering::Acquire) {
                        break;
                    }
                    clock.yield_now();
                }
                *out.lock().unwrap() = Some(rd.load(Ordering::Acquire));
            }
        });
        api::results(&db, "reindex ts index (v) offline");
        wait_jobs(&rt, &db);
        for t in std::mem::take(&mut *threads.lock().unwrap()) {
            rt.join(t);
        }
        let ran = seen.lock().unwrap().unwrap();
        assert_eq!(
            2,
            api::query(&db, "from t in ts where t.v == 1 select t.id").len() - 1,
            "both writes ran after the gate"
        );
        db.close().unwrap();
        assert!(
            ran,
            "a read task did not run while writes waited on an offline rebuild"
        );
    });
}

#[test]
fn a_failed_force_at_the_swap_crashes_and_loses_no_row() {
    crash::silence_fatal_panics();
    let mut sim = Sim::new(3, Config::default());
    let outcome = crash::run_process(
        &mut sim,
        Box::new(|rt| {
            let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
            for i in 1..=400 {
                api::results(&db, &format!("insert ts {{ id: ts.key({i}), v: {i} }}"));
            }
            let (w, clock) = (db.clone(), rt.clone());
            steps::on_reindex(&db, move |p| {
                if p == Reindex::Swap {
                    w.testing().flush_log();
                    clock.set_faults(Faults {
                        fail_p: 1.0,
                        ..Faults::none(512)
                    });
                }
            });
            api::results(&db, "reindex ts index (v)");
            wait_jobs(&rt, &db);
            rt.set_faults(Faults::none(512));
            db.close().unwrap();
        }),
    );
    assert_eq!(
        Outcome::Crashed,
        outcome,
        "a failed force was caught as a failed rebuild"
    );
    sim.set_faults(Faults::none(512));
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        assert_eq!(
            Vec::<String>::new(),
            api::printed(db.testing().verify_holding().unwrap())
        );
        for i in [1, 77, 400] {
            let got = api::query(&db, &format!("from t in ts where t.v == {i} select t.v"));
            assert_eq!(vec![i.to_string()], got);
        }
        db.close().unwrap();
    });
}

#[test]
fn a_reindex_repairs_damage_under_a_crashed_change_the_open_could_not_free() {
    let mut sim = Sim::new(4, Config::default());
    let damaged = process::run(&mut sim, |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        for i in 1..=400 {
            api::results(&db, &format!("insert ts {{ id: ts.key({i}), v: {i} }}"));
        }
        let t = db.testing();
        let page = *t
            .pages(t.index("app::ts", "index (v)").unwrap())
            .unwrap()
            .last()
            .unwrap();
        let size = t.probe().page_size();
        t.plant(Plant::NamingSequences).unwrap();
        db.close().unwrap();
        (page, size)
    });
    let (page, size) = damaged;
    let mut files = sim.files();
    DataFile::new(HIST_FILE, size).flip(&mut files, page, 300 - HEADER_LEN);
    let mut sim = Sim::with_files(4, Config::default(), files);
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        api::results(&db, "reindex ts index (v)");
        wait_jobs(&rt, &db);
        assert_eq!(
            Vec::<String>::new(),
            api::printed(api::result(&db, "from f in sys::verify_findings select f"))
        );
        for i in [1, 77, 400] {
            let got = api::query(&db, &format!("from t in ts where t.v == {i} select t.v"));
            assert_eq!(vec![i.to_string()], got);
        }
        db.close().unwrap();
    });
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        assert_eq!(
            Vec::<String>::new(),
            api::printed(db.testing().verify_holding().unwrap()),
            "the next open frees what the crashed change left"
        );
        db.close().unwrap();
    });
}

/// How many milliseconds of simulated time a read waits beside tasks waiting on a rebuild.
const READ_WAIT_MS: u32 = 5_000;

/// Run `caller` as two tasks on a database of two workers while an online rebuild holds its build
/// phase, and a read task beside them. Returns whether the read ran during the rebuild.
fn read_beside_tasks_waiting_on_a_rebuild(caller: &'static str) -> bool {
    process::once(3, move |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        for i in 1..=20 {
            api::results(&db, &format!("insert ts {{ id: ts.key({i}), v: {i} }}"));
        }
        let session = Arc::new(db.role_authority().session("owner").unwrap());
        let read_done = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(None));
        let (clock, s2, rd, out) = (rt.clone(), session, read_done, seen.clone());
        let threads = Arc::new(Mutex::new(Vec::new()));
        let th = threads.clone();
        steps::on_reindex(&db, move |phase| {
            if phase == Reindex::Build {
                for _ in 0..2 {
                    let (c, s) = (clock.clone(), s2.clone());
                    th.lock().unwrap().push(clock.spawn("c", move || {
                        if let Err(e) = api::task(&c, &s, caller) {
                            assert!(e.is_serialization(), "{caller}: {e:?}");
                        }
                    }));
                }
                for _ in 0..2000 {
                    clock.yield_now();
                }
                let (c, s, r) = (clock.clone(), s2.clone(), rd.clone());
                th.lock().unwrap().push(clock.spawn("r", move || {
                    api::task(&c, &s, "from t in ts select t.v").unwrap();
                    r.store(true, Ordering::Release);
                }));
                let mut io = clock.io();
                for _ in 0..READ_WAIT_MS {
                    if rd.load(Ordering::Acquire) {
                        break;
                    }
                    common::sleep(&clock, &mut io, Duration::from_millis(1));
                }
                *out.lock().unwrap() = Some(rd.load(Ordering::Acquire));
            }
        });
        api::results(&db, "reindex ts index (v)");
        wait_jobs(&rt, &db);
        for t in std::mem::take(&mut *threads.lock().unwrap()) {
            rt.join(t);
        }
        let ran = seen.lock().unwrap().unwrap();
        db.close().unwrap();
        ran
    })
}

#[test]
fn a_read_runs_while_vacuums_wait_out_a_rebuild() {
    assert!(read_beside_tasks_waiting_on_a_rebuild("vacuum ts"));
}

#[test]
fn a_read_runs_while_verifies_wait_out_a_rebuild() {
    assert!(read_beside_tasks_waiting_on_a_rebuild("verify ts"));
}

#[test]
fn a_read_runs_while_a_retention_change_waits_out_a_rebuild() {
    assert!(read_beside_tasks_waiting_on_a_rebuild(
        "set setting RetentionWindow = { length: 2h }"
    ));
}

const VACUUM: &str = "vacuum things";
const VERIFY: &str = "verify things";
const RETENTION: &str = "set setting RetentionWindow = { length: 2h }";

fn stops_at_its_deadline(caller: &'static str) {
    let (_dir, db, go) = offline_with_one_row(&format!("held_deadline {caller}"));
    stops_at_a_deadline_after_a_pause(&db, caller, caller);
    go.store(true, Ordering::Release);
    idle(&db);
    db.close().unwrap();
}

#[test]
fn a_call_waiting_on_the_vacuum_lock_stops_at_its_deadline_vacuum() {
    stops_at_its_deadline(VACUUM);
}

#[test]
fn a_call_waiting_on_the_vacuum_lock_stops_at_its_deadline_verify() {
    stops_at_its_deadline(VERIFY);
}

#[test]
fn a_call_waiting_on_the_vacuum_lock_stops_at_its_deadline_retention() {
    stops_at_its_deadline(RETENTION);
}

fn stops_when_cancelled(caller: &'static str) {
    let (_dir, db, go) = offline_with_one_row(&format!("held_cancel {caller}"));
    let token = CancelToken::new();
    let (w, t) = (db.clone(), token.clone());
    let waiter = std::thread::spawn(move || {
        let opts = CallOptions {
            cancel: Some(t),
            ..CallOptions::default()
        };
        w.query_text(caller, &[], &opts).map(|_rows| ())
    });
    wait_for_a_pause(&db, 0);
    token.cancel();
    let r = waiter.join().unwrap();
    go.store(true, Ordering::Release);
    assert_rejected("Cancelled", r.map(|_rows| ()), caller);
    idle(&db);
    db.close().unwrap();
}

#[test]
fn a_call_waiting_on_the_vacuum_lock_stops_when_cancelled_vacuum() {
    stops_when_cancelled(VACUUM);
}

#[test]
fn a_call_waiting_on_the_vacuum_lock_stops_when_cancelled_verify() {
    stops_when_cancelled(VERIFY);
}

#[test]
fn a_call_waiting_on_the_vacuum_lock_stops_when_cancelled_retention() {
    stops_when_cancelled(RETENTION);
}

fn close_refuses(caller: &'static str) {
    let (_dir, db, go) = offline_with_one_row(&format!("held_close {caller}"));
    let w = db.clone();
    let waiter = std::thread::spawn(move || {
        w.query_text(caller, &[], &CallOptions::default())
            .map(|_rows| ())
    });
    wait_for_a_pause(&db, 0);
    let release = go;
    let closer = std::thread::spawn(move || db.close().unwrap());
    let r = waiter.join().unwrap();
    release.store(true, Ordering::Release);
    closer.join().unwrap();
    assert_rejected("Cancelled", r, caller);
}

#[test]
fn close_refuses_a_call_waiting_on_the_vacuum_lock_vacuum() {
    close_refuses(VACUUM);
}

#[test]
fn close_refuses_a_call_waiting_on_the_vacuum_lock_verify() {
    close_refuses(VERIFY);
}

#[test]
fn close_refuses_a_call_waiting_on_the_vacuum_lock_retention() {
    close_refuses(RETENTION);
}

fn assert_rejected(reason: &str, r: Result<(), adtb::Error>, what: &str) {
    let e = r.expect_err(what);
    assert_eq!(
        format!("Rejected {{ reason: {reason} }}"),
        e.value().to_string(),
        "{what}"
    );
}

/// Returns the transaction ids taken so far, one of them by this call.
fn xids_taken(db: &Database<SimRuntime>) -> u64 {
    db.testing().take_xid().unwrap().0
}

const CHANGE_THEN_VACUUM: &str = "set setting RetentionWindow = { length: 2h }\nvacuum ts";

#[test]
fn a_set_setting_then_vacuum_waiting_on_the_lock_changes_the_row_once() {
    let extra = process::once(3, |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        let session = Arc::new(db.role_authority().session("owner").unwrap());
        let before = xids_taken(&db);
        api::task(&rt, &session, CHANGE_THEN_VACUUM).unwrap();
        let alone = xids_taken(&db) - before;
        let hold = db.testing().hold_vacuum();
        let before = xids_taken(&db);
        let (c, s) = (rt.clone(), session);
        let t = rt.spawn("c", move || {
            api::task(&c, &s, CHANGE_THEN_VACUUM).unwrap();
        });
        for _ in 0..5000 {
            rt.yield_now();
        }
        drop(hold);
        rt.join(t);
        let held = xids_taken(&db) - before;
        db.close().unwrap();
        held - alone
    });
    assert_eq!(0, extra);
}

#[test]
fn a_command_after_one_that_took_effect_never_reruns_it() {
    const TEXT: &str =
        "set setting RetentionWindow = { length: 2h }\nreindex ts index (v)\nvacuum ts";
    let mut polled = 0;
    for seed in 0..profile::deep(4) {
        let (taken, waits) = process::once(seed, |rt| {
            let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
            for i in 1..=20 {
                api::results(&db, &format!("insert ts {{ id: ts.key({i}), v: {i} }}"));
            }
            let session = db.role_authority().session("owner").unwrap();
            let before = xids_taken(&db);
            api::task(&rt, &session, TEXT).unwrap();
            let taken = xids_taken(&db) - before;
            wait_jobs(&rt, &db);
            let waits = db.testing().rebuild_waits();
            db.close().unwrap();
            (taken, waits)
        });
        assert!(
            taken <= 4,
            "seed {seed}: the row change, the vacuum, the job and this read take at most 4, took {taken}"
        );
        polled += waits;
    }
    let polled = usize::try_from(polled).expect("a count of waits");
    assert_reached(
        "a vacuum waiting out the job",
        polled,
        profile::deep(1) as usize,
    );
}

#[test]
fn a_panic_inside_the_swap_ends_the_run_and_the_next_open_leaves_a_clean_file() {
    let mut sim = Sim::new(5, Config::default());
    let freed = Arc::new(Mutex::new(None));
    let run = catch_unwind(AssertUnwindSafe(|| {
        sim.run(|rt| {
            let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
            for i in 1..=3 {
                api::results(&db, &format!("insert ts {{ id: ts.key({i}), v: {i} }}"));
            }
            let w = db.clone();
            let before = Arc::new(Mutex::new(Vec::new()));
            let planted = freed.clone();
            steps::on_reindex(&db, move |p| {
                let t = w.testing();
                if p == Reindex::Build {
                    *before.lock().unwrap() = t.allocated().unwrap();
                }
                if p == Reindex::Swap {
                    assert_eq!(
                        "change Reindexing",
                        changing(&w),
                        "the root during the swap"
                    );
                    let was = before.lock().unwrap().clone();
                    let new: Vec<_> = t
                        .allocated()
                        .unwrap()
                        .into_iter()
                        .filter(|p| !was.contains(p))
                        .collect();
                    assert_eq!(1, new.len());
                    t.plant(Plant::Free(new[0])).unwrap();
                    *planted.lock().unwrap() = Some(new[0]);
                }
            });
            api::results(&db, "reindex ts index (v)");
            wait_jobs(&rt, &db);
        })
    }));
    let payload = run.expect_err("the panic ends the run");
    let freed = freed
        .lock()
        .unwrap()
        .expect("the swap freed a page of the new tree");
    assert_eq!(
        Some(format!("{freed:?} is not allocated")),
        panic_text(&*payload)
    );
    process::run(&mut sim, |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        assert_eq!(
            Vec::<String>::new(),
            api::printed(db.testing().verify_holding().unwrap())
        );
        assert_eq!("change None", changing(&db));
        for i in 1..=3 {
            assert_eq!(
                vec![i.to_string()],
                api::query(&db, &format!("from t in ts where t.v == {i} select t.v"))
            );
        }
        db.close().unwrap();
    });
}

#[test]
fn a_reindex_then_vacuum_waiting_on_the_lock_starts_one_job() {
    let scans = process::once(3, |rt| {
        let db = open::opened(&rt, HIST_FILE, &Log::new([HIST]), &open::options(2));
        for i in 1..=50 {
            api::results(&db, &format!("insert ts {{ id: ts.key({i}), v: {i} }}"));
        }
        let session = Arc::new(db.role_authority().session("owner").unwrap());
        let scans = Arc::new(Mutex::new(0u32));
        let s = scans.clone();
        steps::on_reindex(&db, move |phase| {
            if phase == Reindex::Scan {
                *s.lock().unwrap() += 1;
            }
        });
        let hold = db.testing().hold_vacuum();
        let (c, se) = (rt.clone(), session);
        let t = rt.spawn("c", move || {
            api::task(&c, &se, "reindex ts index (v)\nvacuum ts").unwrap();
        });
        for _ in 0..5000 {
            rt.yield_now();
        }
        drop(hold);
        rt.join(t);
        wait_jobs(&rt, &db);
        let n = *scans.lock().unwrap();
        db.close().unwrap();
        n
    });
    assert_eq!(1, scans, "each rerun of the task started another job");
}

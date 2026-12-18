//! A store's scan and fetch of the past beside a vacuum that moves versions to the history heap.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use adtb_heap::heap::{FieldType, Heap, HeapNo, Refused, Slots};
use adtb_heap::history::History;
use adtb_heap::vacuum::{self, Sum, Vacuuming};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::process::finished;

use crate::btree::Index;
use crate::key::{CtorId, Dir, Entry, KeySchema, KeyType, Scalar, Tid, Value};
use crate::mvcc::{Past, Scope, Transactions, Writers};
use crate::storage::{Options, Pager, Pid, Position};
use adtb_heap::test_world::options;
use adtb_store::testing::Probe;

const FRAMES: usize = 20;

const CTOR: CtorId = CtorId(0);

const HEAP: u32 = 10;

const PAST_HEAP: u32 = 11;

const LARGE: u32 = 9;

const PAST_LARGE: u32 = 8;

const INDEX: u32 = 20;

const PAST_INDEX: u32 = 21;

const LEDGER: u32 = 30;

/// Returns the options of a pool small enough that vacuum writes pages back as it runs, shared
/// by four threads.
fn opts() -> Options {
    Options {
        threads: 4,
        ..options(FRAMES)
    }
}

const LONG: Duration = Duration::from_secs(3600);

/// Each key's value.
type State = BTreeMap<i64, i64>;

fn row_type() -> Vec<FieldType> {
    vec![
        FieldType::Scalar(Scalar::I64),
        FieldType::Scalar(Scalar::I64),
    ]
}

fn key_schema() -> KeySchema {
    KeySchema::new(vec![(KeyType::Scalar(Scalar::I64), Dir::Asc)])
}

fn ctors() -> BTreeSet<CtorId> {
    BTreeSet::from([CTOR])
}

fn key(_: CtorId, row: &[Value]) -> Option<Vec<Value>> {
    Some(vec![row[0].clone()])
}

fn pair(row: &[Value]) -> (i64, i64) {
    match row {
        [Value::I64(k), Value::I64(v)] => (*k, *v),
        _ => panic!("a row is a key and a value, not {row:?}"),
    }
}

struct Db {
    pager: Pager<SimRuntime>,
    txns: Transactions<SimRuntime>,
    heap: Option<Heap>,
    past_heap: Heap,
    index: Index,
    past_index: Index,
    /// The TID of each key's live version.
    live: BTreeMap<i64, Tid>,
    /// Each key's committed value.
    state: State,
}

impl Db {
    fn create(rt: SimRuntime, window: Duration) -> Db {
        Db::create_of(rt, window, row_type())
    }

    /// Create the database as [`Db::create`] does, its heaps holding rows of `fields`.
    fn create_of(rt: SimRuntime, window: Duration, fields: Vec<FieldType>) -> Db {
        let pager = Pager::create(rt.clone(), &opts()).expect("create");
        let txns = Transactions::create(rt, &pager).expect("commit log");
        let heap = Heap::create(&pager, HEAP, LARGE, fields.clone()).expect("heap");
        let past_heap = Heap::create(&pager, PAST_HEAP, PAST_LARGE, fields).expect("heap");
        let index = Index::create(&pager, INDEX, key_schema(), ctors()).expect("index");
        let past_index =
            Index::create(&pager, PAST_INDEX, key_schema(), ctors()).expect("history index");
        let past = Past::create(&pager, LEDGER).expect("ledger");
        txns.keep_history(&pager, past, window).expect("history");
        pager.flush_log();
        Db {
            pager,
            txns,
            heap: Some(heap),
            past_heap,
            index,
            past_index,
            live: BTreeMap::new(),
            state: State::new(),
        }
    }

    fn heap(&self) -> &Heap {
        self.heap.as_ref().expect("the constructor's heap")
    }

    /// Commit one transaction setting each key of `ops` to its value, or deleting it for `None`.
    /// Returns its commit position.
    fn write(&mut self, ops: &[(i64, Option<i64>)]) -> Position {
        let begun = self.txns.begin(&self.pager).expect("begin");
        let x = begun.xid();
        for &(k, v) in ops {
            if let Some(tid) = self.live.remove(&k) {
                self.heap()
                    .delete(&self.pager, tid, x)
                    .kept(&crate::heap::Tested)
                    .expect("delete")
                    .unchecked(&crate::heap::Tested);
            }
            if let Some(v) = v {
                let row = vec![Value::I64(k), Value::I64(v)];
                let (txns, heap) = (&self.txns, self.heap());
                let mut judge = txns.judge(&self.pager, txns.horizon_now(heap.id().0));
                let tid = heap
                    .insert_pruning(&self.pager, x, &row, &mut judge)
                    .kept(&crate::heap::Tested)
                    .expect("insert");
                let entry = Entry {
                    key: vec![Value::I64(k)],
                    ctor: CTOR,
                    tid,
                };
                assert!(self.index.insert(&self.pager, &entry).expect("index"));
                self.live.insert(k, tid);
            }
            match v {
                Some(v) => self.state.insert(k, v),
                None => self.state.remove(&k),
            };
        }
        let lsn = self.txns.commit(&self.pager, begun).expect("commit").lsn();
        self.pager.wait_durable(lsn)
    }

    /// Take a read-only snapshot, keep its safe snapshot marker and release it. Returns the
    /// position the marker covers.
    fn mark(&self) -> Position {
        let hold = self.txns.take(Scope::Every).expect("snapshot");
        let at = hold
            .taken()
            .upto()
            .map(|l| self.pager.position(l))
            .expect("a commit to cover");
        self.txns
            .log_safe_snapshot(&self.pager, hold.taken(), hold.snapshot());
        drop(hold);
        at
    }

    fn history(&self) -> History<'_> {
        History {
            heaps: vec![(CTOR, &self.past_heap)],
            index: &self.past_index,
            key: &key,
        }
    }

    /// Returns the latest position the database has committed.
    fn upto(&self) -> Position {
        let hold = self.txns.take(Scope::Every).expect("snapshot");
        let at = hold.taken().upto();
        drop(hold);
        self.pager
            .position(at.unwrap_or_else(|| Probe::of(&self.pager).durable()))
    }
}

#[test]
fn store_scan_sees_history_pages_created_during_its_current_walk() {
    for grant in [64 << 20, 256] {
        scan_beside_a_move(grant);
    }
}

/// Scan a heap of 1000 rows under a grant of `grant` bytes while two of its deleted versions are
/// copied to the history heap, one of them then pruned. Under 256 bytes the deleted versions the
/// scan holds spill before the copies are read.
#[expect(clippy::too_many_lines, reason = "split it below the threshold")]
fn scan_beside_a_move(grant: usize) {
    let mut sim = Sim::new(19, Config::default());
    finished(&mut sim, |rt| {
        let mut db = Db::create(rt, LONG);
        let ops: Vec<_> = (0..1000).map(|k| (k, Some(k))).collect();
        db.write(&ops);
        let hold = db.txns.take(Scope::Every).expect("snapshot");
        let last = db.live[&999];
        let first = db.live[&0];
        db.write(&[(0, None), (999, None)]);
        assert!(
            db.past_heap
                .pages(&db.pager)
                .expect("history pages")
                .is_empty()
        );
        let heap = Arc::new(db.heap.take().expect("current heap"));
        let past = Arc::new(db.past_heap);
        let stored = |heap: Arc<Heap>| crate::exec::StoredHeap {
            sum: vec![heap.clone()],
            heap,
            row: row_type(),
        };
        let id = crate::plan::HeapId(u64::from(HEAP));
        let bindings = crate::exec::Bindings::new(
            Arc::new(BTreeMap::from([(id, stored(heap.clone()))])),
            Arc::default(),
        );
        let now = crate::exec::Store::safe(db.txns.reader(&db.pager, &hold, None), bindings);
        let listed = now.listed();
        let history = crate::exec::Histories::of(
            &BTreeMap::from([(id, stored(past.clone()))]),
            &BTreeMap::new(),
            listed,
        );
        let store = crate::exec::Store::over(
            db.pager.clone(),
            now.reads().clone(),
            now.bindings().clone(),
            listed,
            history,
        )
        .expect("the store's bindings bind what it lists");
        let grant = crate::exec::Budget::new(1 << 30)
            .admit(grant)
            .expect("a grant fits");
        let sp = crate::exec::Spill::new(db.pager.drives(), grant.clone(), usize::MAX);
        let mut moved = false;
        let mut rows = Vec::new();
        let listing = store.pages(id).expect("a listing");
        store
            .scan(id, listing, 1, &grant, &sp, |batch| {
                rows.extend((0..batch.len()).map(|r| pair(&batch.row(r))));
                if !moved {
                    for tid in [first, last] {
                        let version = heap.read(&db.pager, tid).expect("read").expect("version");
                        assert!(
                            past.copy_version(
                                &Vacuuming::unheld(&db.pager, &db.txns),
                                &heap,
                                &version
                            )
                            .expect("copy")
                            .is_some()
                        );
                    }
                    heap.prune(
                        &db.pager,
                        Pid(last.page()),
                        |w: &Writers| {
                            Ok(if w.deleted() {
                                crate::mvcc::Fate::Remove
                            } else {
                                crate::mvcc::Fate::Keep
                            })
                        },
                        &[last.slot()],
                        false,
                    )
                    .expect("prune moved last row");
                    moved = true;
                }
                Ok(std::ops::ControlFlow::Continue(()))
            })
            .expect("historical scan");
        rows.sort_unstable();
        assert_eq!(rows, (0..1000).map(|k| (k, k)).collect::<Vec<_>>());
        assert_eq!(
            grant.limit() == 256,
            grant.spilled() > 0,
            "spilled under {}",
            grant.limit()
        );
        let mut calls = 0;
        let listing = store.pages(id).expect("a listing");
        store
            .scan(id, listing, 1, &grant, &sp, |_| {
                calls += 1;
                Ok(std::ops::ControlFlow::Break(
                    crate::exec::StopsEarly::tested(),
                ))
            })
            .expect("stopped scan");
        assert_eq!(calls, 1);
    });
}

/// Visibility at a held marker, with `vacuum_keeping` run over the current heap between each
/// fetch's walk and its return.
struct VacuumOnFetch {
    reader: crate::mvcc::Reader<crate::mvcc::Logged<SimRuntime>>,
    db: Arc<Db>,
    heap: Arc<Heap>,
    moved: AtomicUsize,
}

impl crate::exec::Reads for VacuumOnFetch {
    fn saw(
        &self,
        (at, heap): (Pid, HeapNo),
        writers: &Writers,
    ) -> Result<Option<bool>, crate::exec::Error> {
        match self.reader.sees(writers) {
            Ok(seen) => Ok(Some(seen.visible())),
            Err(e) => {
                match Heap::refuse_unreserved(&self.db.pager, (at, Slots::Versions(heap.0)), (), e)
                {
                    Refused::Page(e) => Err(e.into()),
                    Refused::Gone => Ok(None),
                }
            }
        }
    }

    fn scanning(&self, _: HeapNo) -> Result<Option<crate::mvcc::ScanId>, crate::mvcc::Conflict> {
        Ok(None)
    }

    fn scanned(
        &self,
        _: HeapNo,
        _: crate::mvcc::ScanId,
        _: Option<(crate::exec::StopsEarly, &[Pid])>,
    ) {
    }

    fn probed(
        &self,
        _: Pid,
        _: std::ops::Bound<Vec<u8>>,
        _: std::ops::Bound<Vec<u8>>,
        _: BTreeSet<CtorId>,
    ) -> Result<(), crate::mvcc::Conflict> {
        Ok(())
    }

    fn fetched(&self, _: HeapNo, _: Tid) -> Result<(), crate::mvcc::Conflict> {
        let sum = Sum {
            heaps: vec![(CTOR, &*self.heap)],
            indexes: vec![&self.db.index],
        };
        let report = vacuum::vacuum_keeping(
            &Vacuuming::unheld(&self.db.pager, &self.db.txns),
            &sum,
            &self.db.history(),
            usize::MAX,
            &vacuum::Progress::new(),
            &mut || true,
        )
        .expect("vacuum");
        self.moved.fetch_add(report.moved, Ordering::Relaxed);
        Ok(())
    }

    fn covers(&self, heap: HeapNo) -> bool {
        self.reader.covers(heap.0)
    }
}

/// Write `old` as the row of key 1, mark, and replace it with `new`, in heaps of `fields`; then
/// fetch key 1 at the mark through a store whose reads run `vacuum_keeping` between each fetch's
/// walk and its return. Returns the lengths of the out-of-line values the current heap held before
/// the fetches, the versions vacuum moved and the rows the fetches returned.
#[expect(clippy::too_many_lines, reason = "split it below the threshold")]
fn fetch_beside_vacuum(
    rt: SimRuntime,
    fields: Vec<FieldType>,
    old: Vec<Value>,
    new: Vec<Value>,
) -> (Vec<u64>, usize, Vec<Vec<Value>>) {
    let mut db = Db::create_of(rt, LONG, fields.clone());
    let mut live = None;
    let mut at = None;
    for row in [old, new] {
        let begun = db.txns.begin(&db.pager).expect("begin");
        let x = begun.xid();
        if let Some(tid) = live {
            db.heap()
                .delete(&db.pager, tid, x)
                .kept(&crate::heap::Tested)
                .expect("delete")
                .unchecked(&crate::heap::Tested);
        }
        let tid = db.heap().insert(&db.pager, x, &row).expect("insert");
        let entry = Entry {
            key: vec![Value::I64(1)],
            ctor: CTOR,
            tid,
        };
        assert!(db.index.insert(&db.pager, &entry).expect("index"));
        live = Some(tid);
        db.pager
            .wait_durable(db.txns.commit(&db.pager, begun).expect("commit").lsn());
        at = at.or_else(|| Some(db.mark()));
    }
    let at = at.expect("a mark after the first row");
    let out_of_line = db
        .heap()
        .out_of_line(&db.pager)
        .expect("out-of-line values")
        .expect("heap pages in shape")
        .iter()
        .map(|p| p.len)
        .collect();
    let heap = Arc::new(db.heap.take().expect("current heap"));
    let past = Arc::new(
        Heap::open(
            &db.pager,
            PAST_HEAP,
            db.past_heap.root(),
            fields.clone(),
            db.past_heap.large(),
        )
        .expect("history heap"),
    );
    let index = db.index.clone();
    let db = Arc::new(db);
    let pinned = db.txns.pin(&db.pager, at, db.upto()).expect("pin");
    let reads = Arc::new(VacuumOnFetch {
        reader: db.txns.reader_at(&db.pager, &pinned),
        db: db.clone(),
        heap: heap.clone(),
        moved: AtomicUsize::new(0),
    });
    let stored = |heap: Arc<Heap>| crate::exec::StoredHeap {
        sum: vec![heap.clone()],
        heap,
        row: fields.clone(),
    };
    let id = crate::plan::HeapId(u64::from(HEAP));
    let ix = crate::plan::IndexId(u64::from(INDEX));
    let bindings = crate::exec::Bindings::new(
        Arc::new(BTreeMap::from([(id, stored(heap))])),
        Arc::new(BTreeMap::from([(
            ix,
            crate::exec::StoredIndex {
                index,
                ctors: BTreeMap::from([(CTOR, 0)]),
                rows: None,
            },
        )])),
    );
    let listed = Arc::new(crate::plan::Reads {
        heaps: [id].into(),
        indexes: [ix].into(),
    });
    let history = crate::exec::Histories::of(
        &BTreeMap::from([(id, stored(past))]),
        &BTreeMap::new(),
        &listed,
    );
    let store =
        crate::exec::Store::over(db.pager.clone(), reads.clone(), bindings, &listed, history)
            .expect("the store's bindings bind what it lists");
    let grant = crate::exec::Budget::new(1 << 30)
        .admit(64 << 20)
        .expect("a grant fits");
    let bounds = crate::exec::ProbeBounds {
        grant: &grant,
        check: &|| Ok(()),
    };
    let named = store
        .probe(ix, &[Value::I64(1)], &BTreeMap::from([(0, id)]), bounds)
        .expect("probe");
    let mut found = Vec::new();
    for n in named.iter() {
        if let Some((_, row)) = store.fetch(id, n).expect("fetch") {
            found.push(row);
        }
    }
    drop(pinned);
    (out_of_line, reads.moved.load(Ordering::Relaxed), found)
}

/// A fetch of the past returns the version it walked to when vacuum moves that version to the
/// history heap between the walk and the return, its values in line or out of line.
#[test]
fn a_fetch_of_the_past_returns_the_version_it_walked_to_when_vacuum_moves_it() {
    let blob: Vec<u8> = (0..9000u32).map(|i| (i * 7) as u8).collect();
    let bytes = vec![
        FieldType::Scalar(Scalar::I64),
        FieldType::Scalar(Scalar::Bytes),
    ];
    let cases = [
        (
            23,
            row_type(),
            vec![Value::I64(1), Value::I64(10)],
            vec![Value::I64(1), Value::I64(11)],
            Vec::new(),
        ),
        (
            24,
            bytes,
            vec![Value::I64(1), Value::Bytes(blob)],
            vec![Value::I64(1), Value::Bytes(vec![1])],
            vec![9000],
        ),
    ];
    for (seed, fields, old, new, out_of_line) in cases {
        let mut sim = Sim::new(seed, Config::default());
        finished(&mut sim, |rt| {
            let got = fetch_beside_vacuum(rt, fields, old.clone(), new);
            assert_eq!((out_of_line, 1, vec![old]), got, "seed {seed}");
        });
    }
}

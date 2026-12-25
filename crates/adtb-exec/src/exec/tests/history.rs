//! A store's scan and fetch of the past beside a vacuum that moves versions to the history heap.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use adtb_heap::heap::{FieldType, Heap, HeapNo, Refused, Slots};
use adtb_heap::test_world::history::{CTOR, HEAP, INDEX, LONG, PAST_HEAP, pair, row_type};
use adtb_heap::vacuum::{self, Sum, Vacuuming};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::process::finished;

use crate::key::{CtorId, Entry, Scalar, Tid, Value};
use crate::mvcc::{Scope, Writers};
use crate::storage::Pid;

type Db = adtb_heap::test_world::history::Db<SimRuntime>;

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
        let (mut db, _) = Db::create(rt, LONG);
        let ops: Vec<_> = (0..1000).map(|k| (k, Some(k))).collect();
        db.write(&ops);
        let hold = db.txns().take(Scope::Every).expect("snapshot");
        let last = db.live()[&999];
        let first = db.live()[&0];
        db.write(&[(0, None), (999, None)]);
        assert!(
            db.past_heap()
                .pages(db.pager())
                .expect("history pages")
                .is_empty()
        );
        let heap = Arc::new(db.take_heap().expect("current heap"));
        let past = db.shared_past_heap();
        let stored = |heap: Arc<Heap>| crate::exec::StoredHeap {
            sum: vec![heap.clone()],
            heap,
            row: row_type(),
        };
        let id = crate::plan::HeapId::from_raw(u64::from(HEAP));
        let bindings = crate::exec::Bindings::new(
            Arc::new(BTreeMap::from([(id, stored(heap.clone()))])),
            Arc::default(),
        );
        let now = crate::exec::Store::safe(db.txns().reader(db.pager(), &hold, None), bindings);
        let listed = now.listed();
        let history = crate::exec::Histories::of(
            &BTreeMap::from([(id, stored(past.clone()))]),
            &BTreeMap::new(),
            listed,
        );
        let store = crate::exec::Store::over(
            db.pager().clone(),
            now.reads().clone(),
            now.bindings().clone(),
            listed,
            history,
        )
        .expect("the store's bindings bind what it lists");
        let grant = crate::exec::Budget::new(1 << 30)
            .admit(grant)
            .expect("a grant fits");
        let sp = crate::exec::Spill::new(
            db.pager().drives(),
            grant.clone(),
            usize::MAX,
            crate::exec::Stop::default(),
        );
        let mut moved = false;
        let mut rows = Vec::new();
        let listing = store.pages(id).expect("a listing");
        store
            .scan(id, listing, 1, &grant, &sp, |batch| {
                rows.extend((0..batch.len()).map(|r| pair(&batch.row(r))));
                if !moved {
                    for tid in [first, last] {
                        let version = heap.read(db.pager(), tid).expect("read").expect("version");
                        assert!(
                            past.copy_version(
                                &Vacuuming::unheld(db.pager(), db.txns()),
                                &heap,
                                &version
                            )
                            .expect("copy")
                            .is_some()
                        );
                    }
                    heap.prune(
                        db.pager(),
                        Pid::of(last),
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
        at: Pid,
        heap: HeapNo,
        writers: &Writers,
    ) -> Result<Option<bool>, crate::exec::Error> {
        match self.reader.sees(writers) {
            Ok(seen) => Ok(Some(seen.visible())),
            Err(e) => {
                match Heap::refuse_unreserved(
                    self.db.pager(),
                    at,
                    Slots::Versions(heap.get()),
                    (),
                    e,
                ) {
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
            indexes: vec![self.db.index()],
        };
        let report = vacuum::vacuum_keeping(
            &Vacuuming::unheld(self.db.pager(), self.db.txns()),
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
        self.reader.covers(heap.get())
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
    let (mut db, _) = Db::create_of(rt, LONG, fields.clone());
    let mut live = None;
    let mut at = None;
    for row in [old, new] {
        let begun = db.txns().begin(db.pager()).expect("begin");
        let x = begun.xid();
        if let Some(tid) = live {
            db.heap()
                .delete(db.pager(), tid, x)
                .kept(&crate::heap::Tested)
                .expect("delete")
                .unchecked(&crate::heap::Tested);
        }
        let tid = db.heap().insert(db.pager(), x, &row).expect("insert");
        let entry = Entry {
            key: vec![Value::I64(1)],
            ctor: CTOR,
            tid,
        };
        assert!(db.index().insert(db.pager(), &entry).expect("index"));
        live = Some(tid);
        db.pager()
            .wait_durable(db.txns().commit(db.pager(), begun).expect("commit").lsn());
        at = at.or_else(|| Some(db.mark()));
    }
    let at = at.expect("a mark after the first row");
    let out_of_line = db
        .heap()
        .out_of_line(db.pager())
        .expect("out-of-line values")
        .expect("heap pages in shape")
        .iter()
        .map(|p| p.len)
        .collect();
    let heap = Arc::new(db.take_heap().expect("current heap"));
    let past = Arc::new(
        Heap::open(
            db.pager(),
            PAST_HEAP,
            db.past_heap().root(),
            fields.clone(),
            db.past_heap().large(),
        )
        .expect("history heap"),
    );
    let index = db.index().clone();
    let db = Arc::new(db);
    let pinned = db.txns().pin(db.pager(), at, db.upto()).expect("pin");
    let reads = Arc::new(VacuumOnFetch {
        reader: db.txns().reader_at(db.pager(), &pinned),
        db: db.clone(),
        heap: heap.clone(),
        moved: AtomicUsize::new(0),
    });
    let stored = |heap: Arc<Heap>| crate::exec::StoredHeap {
        sum: vec![heap.clone()],
        heap,
        row: fields.clone(),
    };
    let id = crate::plan::HeapId::from_raw(u64::from(HEAP));
    let ix = crate::plan::IndexId::from_raw(u64::from(INDEX));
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
    let store = crate::exec::Store::over(
        db.pager().clone(),
        reads.clone(),
        bindings,
        &listed,
        history,
    )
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

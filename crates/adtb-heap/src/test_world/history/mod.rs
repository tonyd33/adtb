//! Build a database of one constructor keyed by an `i64`, whose committed versions vacuum can move
//! to a history heap.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use crate::btree::{BTree, Index};
use crate::heap::{FieldType, Heap, LargeStore, Tested};
use crate::history::History;
use crate::key::{CtorId, Dir, Entry, KeySchema, KeyType, Scalar, Tid, Value};
use crate::mvcc::{Past, Scope, Transactions};
use crate::runtime::Runtime;
use adtb_store::storage::{Options, Pager, Pid, Position};
use adtb_store::testing::Probe;

use adtb_store::test_world::options;

pub const FRAMES: usize = 20;
pub const CTOR: CtorId = CtorId::from_raw(0);
pub const HEAP: u32 = 10;
pub const PAST_HEAP: u32 = 11;
pub const LARGE: u32 = 9;
pub const PAST_LARGE: u32 = 8;
pub const INDEX: u32 = 20;
pub const PAST_INDEX: u32 = 21;
pub const LEDGER: u32 = 30;
pub const LONG: Duration = Duration::from_secs(3600);

/// Each key's value.
pub type State = BTreeMap<i64, i64>;

/// Returns the options of a pool small enough that vacuum writes pages back as it runs, shared
/// by four threads.
pub fn opts() -> Options {
    Options {
        threads: 4,
        ..options(FRAMES)
    }
}

pub fn row_type() -> Vec<FieldType> {
    vec![
        FieldType::Scalar(Scalar::I64),
        FieldType::Scalar(Scalar::I64),
    ]
}

pub fn key_schema() -> KeySchema {
    KeySchema::new(vec![(KeyType::Scalar(Scalar::I64), Dir::Asc)])
}

pub fn ctors() -> BTreeSet<CtorId> {
    BTreeSet::from([CTOR])
}

pub fn key(_: CtorId, row: &[Value]) -> Option<Vec<Value>> {
    Some(vec![row[0].clone()])
}

pub fn pair(row: &[Value]) -> (i64, i64) {
    match row {
        [Value::I64(k), Value::I64(v)] => (*k, *v),
        _ => panic!("a row is a key and a value, not {row:?}"),
    }
}

/// The root of each structure of a [`Db`], kept outside the simulated process so it survives a
/// crash.
#[derive(Clone, Copy, Debug)]
pub struct Roots {
    clog: Pid,
    large: Pid,
    past_large: Pid,
    heap: Pid,
    past_heap: Pid,
    index: Pid,
    past_index: Pid,
    ledger: Pid,
}

#[derive(Debug)]
pub struct Db<R: Runtime> {
    pager: Pager<R>,
    txns: Transactions<R>,
    heap: Option<Heap>,
    past_heap: Arc<Heap>,
    index: Index,
    past_index: Index,
    /// The TID of each key's live version.
    live: BTreeMap<i64, Tid>,
    /// Each key's committed value.
    state: State,
}

impl<R: Runtime> Db<R> {
    pub fn create(rt: R, window: Duration) -> (Db<R>, Roots) {
        Db::create_of(rt, window, row_type())
    }

    /// Create the database as [`Db::create`] does, its heaps holding rows of `fields`.
    pub fn create_of(rt: R, window: Duration, fields: Vec<FieldType>) -> (Db<R>, Roots) {
        let pager = Pager::create(rt.clone(), &opts()).expect("create");
        let txns = Transactions::create(rt, &pager).expect("commit log");
        let heap = Heap::create(&pager, HEAP, LARGE, fields.clone()).expect("heap");
        let past_heap = Heap::create(&pager, PAST_HEAP, PAST_LARGE, fields).expect("heap");
        let index = Index::create(&pager, INDEX, key_schema(), ctors()).expect("index");
        let past_index =
            Index::create(&pager, PAST_INDEX, key_schema(), ctors()).expect("history index");
        let past = Past::create(&pager, LEDGER).expect("ledger");
        txns.keep_history(&pager, past, window).expect("history");
        let roots = Roots {
            clog: txns.commit_log().root(),
            large: heap.large().root(),
            past_large: past_heap.large().root(),
            heap: heap.root(),
            past_heap: past_heap.root(),
            index: index.tree().root(),
            past_index: past_index.tree().root(),
            ledger: past.tree().root(),
        };
        pager.flush_log();
        let db = Db {
            pager,
            txns,
            heap: Some(heap),
            past_heap: Arc::new(past_heap),
            index,
            past_index,
            live: BTreeMap::new(),
            state: State::new(),
        };
        (db, roots)
    }

    /// Open the database `roots` names after a crash, with the heap of the constructor when its
    /// root is still allocated.
    pub fn recovered(rt: R, roots: Roots, window: Duration) -> Db<R> {
        let (pager, _) = Pager::open(rt.clone(), &opts()).expect("reopen");
        let txns = Transactions::open(rt, &pager, roots.clog).expect("commit log");
        txns.keep_history(
            &pager,
            Past::open(BTree::open(roots.ledger, LEDGER)),
            window,
        )
        .expect("history");
        let large = LargeStore::open(LARGE, roots.large);
        let past_large = LargeStore::open(PAST_LARGE, roots.past_large);
        let allocated = pager.allocated().expect("bitmap");
        let heap = allocated
            .contains(&roots.heap)
            .then(|| Heap::open(&pager, HEAP, roots.heap, row_type(), large).expect("heap"));
        let past_heap =
            Heap::open(&pager, PAST_HEAP, roots.past_heap, row_type(), past_large).expect("heap");
        let index = Index::open(BTree::open(roots.index, INDEX), key_schema(), ctors());
        let past_index = Index::open(
            BTree::open(roots.past_index, PAST_INDEX),
            key_schema(),
            ctors(),
        );
        let mut db = Db {
            pager,
            txns,
            heap,
            past_heap: Arc::new(past_heap),
            index,
            past_index,
            live: BTreeMap::new(),
            state: State::new(),
        };
        db.live = db.find_live();
        db
    }

    pub fn pager(&self) -> &Pager<R> {
        &self.pager
    }

    pub fn txns(&self) -> &Transactions<R> {
        &self.txns
    }

    pub fn heap(&self) -> &Heap {
        self.heap.as_ref().expect("the constructor's heap")
    }

    /// Take the constructor's heap out of the database.
    pub fn take_heap(&mut self) -> Option<Heap> {
        self.heap.take()
    }

    pub fn past_heap(&self) -> &Heap {
        &self.past_heap
    }

    /// Returns a handle on the history heap shared with the database.
    pub fn shared_past_heap(&self) -> Arc<Heap> {
        Arc::clone(&self.past_heap)
    }

    pub fn index(&self) -> &Index {
        &self.index
    }

    /// Returns the TID of each key's live version.
    pub fn live(&self) -> &BTreeMap<i64, Tid> {
        &self.live
    }

    /// Returns the TID of each live version of the current heap, by key.
    fn find_live(&self) -> BTreeMap<i64, Tid> {
        let mut out = BTreeMap::new();
        if let Some(heap) = &self.heap {
            heap.scan(&self.pager, |v| {
                if v.header.writers.deleter().is_none() {
                    out.insert(pair(&v.row).0, v.tid);
                }
            })
            .expect("scan");
        }
        out
    }

    /// Commit one transaction setting each key of `ops` to its value, or deleting it for `None`.
    /// Returns its commit position.
    pub fn write(&mut self, ops: &[(i64, Option<i64>)]) -> Position {
        let begun = self.txns.begin(&self.pager).expect("begin");
        let x = begun.xid();
        for &(k, v) in ops {
            if let Some(tid) = self.live.remove(&k) {
                self.heap()
                    .delete(&self.pager, tid, x)
                    .kept(&Tested)
                    .expect("delete")
                    .unchecked(&Tested);
            }
            if let Some(v) = v {
                let row = vec![Value::I64(k), Value::I64(v)];
                let (txns, heap) = (&self.txns, self.heap());
                let mut judge = txns.judge(&self.pager, txns.horizon_now(heap.id().get()));
                let tid = heap
                    .insert_pruning(&self.pager, x, &row, &mut judge)
                    .kept(&Tested)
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
    pub fn mark(&self) -> Position {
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

    pub fn history(&self) -> History<'_> {
        History {
            heaps: vec![(CTOR, &*self.past_heap)],
            index: &self.past_index,
            key: &key,
        }
    }

    /// Returns the latest position the database has committed.
    pub fn upto(&self) -> Position {
        let hold = self.txns.take(Scope::Every).expect("snapshot");
        let at = hold.taken().upto();
        drop(hold);
        self.pager
            .position(at.unwrap_or_else(|| Probe::of(&self.pager).durable()))
    }
}

#[cfg(test)]
mod tests;

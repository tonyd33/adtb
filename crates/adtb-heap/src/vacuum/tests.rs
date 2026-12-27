use crate::btree::Index;
use crate::heap::{Heap, Tested};
use crate::key::{CtorId, Entry, Tid, Value};
use crate::mvcc::Transactions;
use crate::storage::Pager;
use crate::test_world::finished;
use crate::test_world::fixture::{Parts, Storage};
use crate::test_world::history::key_schema;
use crate::test_world::rows::{EMAIL, row_type};
use crate::vacuum::{self, Progress, Report, Vacuuming};
use crate::verify::{self, Depth, Finding, Inventory, Problem};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_store::test_world::{PAGE, options};

const CTOR: CtorId = CtorId::from_raw(0);

/// A heap of rows with an out-of-line value and its key index.
struct Db {
    pager: Pager<SimRuntime>,
    txns: Transactions<SimRuntime>,
    heaps: Vec<Heap>,
    indexes: Vec<Index>,
}

impl Db {
    fn create(rt: &SimRuntime) -> Db {
        let mut s = Storage::create(rt, &options(16));
        s.commit_log(rt);
        s.heap(row_type(EMAIL), 64);
        s.index(key_schema(), [CTOR].into());
        let (pager, txns, heaps, indexes) = s.split();
        Db {
            pager,
            txns: txns.expect("the world's commit log"),
            heaps,
            indexes,
        }
    }

    fn index(&self, row: &[Value], tid: Tid) {
        let entry = Entry {
            key: vec![row[0].clone()],
            ctor: CTOR,
            tid,
        };
        assert!(self.indexes[0].insert(&self.pager, &entry).expect("index"));
    }

    fn vacuum(&self) -> Report {
        let sum = vacuum::Sum {
            heaps: vec![(CTOR, &self.heaps[0])],
            indexes: vec![&self.indexes[0]],
        };
        let held = Vacuuming::unheld(&self.pager, &self.txns);
        let progress = Progress::default();
        vacuum::vacuum(&held, &sum, usize::MAX, &progress, &mut || true).expect("vacuum")
    }

    /// Returns what the whole-file `verify` finds, leaked pages aside.
    fn verify_file(&self) -> Vec<String> {
        let (heaps, indexes) = (&self.heaps, &self.indexes);
        Parts::new(&self.pager, Some(&self.txns), heaps, indexes, &[]).verify()
    }
}

#[test]
fn the_sweep_reads_only_pages_written_since_the_last() {
    let mut sim = Sim::new(37, Config::default());
    finished(&mut sim, |rt| {
        let db = Db::create(&rt);
        let heap = &db.heaps[0];
        let large = heap.large();
        let big = |n: u8| {
            vec![
                Value::I64(n.into()),
                Value::Text("b".into()),
                Value::Bytes(vec![n; 20_000]),
            ]
        };
        let begun = db.txns.begin(&db.pager).unwrap();
        let x = begun.xid();
        let kept = heap.insert(&db.pager, x, &big(1)).unwrap();
        db.index(&big(1), kept);
        db.txns.commit(&db.pager, begun).unwrap().done();
        assert!(!large.touched(&db.pager).unwrap().is_empty());
        let report = db.vacuum();
        assert_eq!(0, report.chunks, "{report:?}");
        assert!(large.touched(&db.pager).unwrap().is_empty());
        let begun = db.txns.begin(&db.pager).unwrap();
        let x = begun.xid();
        heap.delete(&db.pager, kept, x)
            .kept(&Tested)
            .unwrap()
            .unchecked(&Tested);
        db.txns.commit(&db.pager, begun).unwrap().done();
        let begun = db.txns.begin(&db.pager).unwrap();
        let x = begun.xid();
        let other = heap.insert(&db.pager, x, &big(2)).unwrap();
        db.index(&big(2), other);
        let report = db.vacuum();
        assert!(report.chunks >= 20_000 / PAGE, "{report:?}");
        assert!(large.touched(&db.pager).unwrap().is_empty());
        db.txns.commit(&db.pager, begun).unwrap().done();
        let inventory = Inventory {
            sums: vec![verify::Sum {
                heaps: vec![(CTOR, heap)],
                indexes: vec![&db.indexes[0]],
            }],
            ..Inventory::default()
        };
        let report = verify::verify_with(&db.pager, &inventory, Depth::STRUCTURE);
        let mut found = report.findings;
        found.retain(|f| f.problem != Problem::Leaked);
        assert_eq!(Vec::<Finding>::new(), found);
        assert_eq!(Vec::<String>::new(), db.verify_file());
    });
}

#[test]
fn a_value_no_version_points_at_waits_for_its_writer_then_goes() {
    let mut sim = Sim::new(38, Config::default());
    finished(&mut sim, |rt| {
        let db = Db::create(&rt);
        let heap = &db.heaps[0];
        let large = heap.large();
        let begun = db.txns.begin(&db.pager).unwrap();
        let x = begun.xid();
        large
            .write(&db.pager, x, heap.id(), &vec![5; 30_000])
            .unwrap();
        let report = db.vacuum();
        assert_eq!(0, report.chunks, "{report:?}");
        assert!(!large.touched(&db.pager).unwrap().is_empty());
        db.txns.abort(&db.pager, begun).unwrap();
        let report = db.vacuum();
        assert!(report.chunks >= 30_000 / PAGE, "{report:?}");
        assert!(large.pages(&db.pager).unwrap().is_empty());
        assert!(large.touched(&db.pager).unwrap().is_empty());
        assert_eq!(Vec::<String>::new(), db.verify_file());
    });
}

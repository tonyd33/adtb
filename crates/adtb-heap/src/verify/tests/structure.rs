//! Structural verification of heaps, an index and a tree over a pager: the pages nothing names, a
//! page of another owner, a check without the log, versions a running writer superseded and a
//! head counting too many versions.

use std::collections::BTreeSet;

use crate::btree::{BTree, Index};
use crate::heap::{FieldType, Heap};
use crate::key::{CtorId, Dir, Entry, KeySchema, KeyType, Scalar, Tid, Value};
use crate::mvcc::{Transactions, Writers};
use crate::storage::{PageKind, Pager, Pid};
use crate::verify::{self, Inventory, Owner, Problem, Report, Sum};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_store::test_world::options;
use adtb_testkit::process::finished;

const FRAMES: usize = 32;

struct Db {
    pager: Pager<SimRuntime>,
    txns: Transactions<SimRuntime>,
    heaps: Vec<Heap>,
    index: Index,
    tree: BTree,
}

impl Db {
    fn create(rt: SimRuntime) -> Db {
        let pager = Pager::create(rt.clone(), &options(FRAMES)).expect("create");
        let txns = Transactions::create(rt, &pager).unwrap();
        let slotted = vec![
            FieldType::Scalar(Scalar::I64),
            FieldType::Scalar(Scalar::Bytes),
        ];
        let fixed = vec![
            FieldType::Scalar(Scalar::I64),
            FieldType::Scalar(Scalar::I32),
        ];
        let heaps = vec![
            Heap::create_with_fanout(&pager, (10, 9), slotted, 3).unwrap(),
            Heap::create_with_fanout(&pager, (11, 12), fixed, 3).unwrap(),
        ];
        let schema = KeySchema::new(vec![(KeyType::Scalar(Scalar::I64), Dir::Asc)]);
        let index = Index::create(
            &pager,
            20,
            schema,
            BTreeSet::from([CtorId::from_raw(0), CtorId::from_raw(1)]),
        )
        .unwrap();
        let tree = BTree::create(&pager, 30).unwrap();
        let db = Db {
            pager,
            txns,
            heaps,
            index,
            tree,
        };
        let begun = db.txns.begin(&db.pager).unwrap();
        let x = begun.xid();
        for key in 0..300i64 {
            let h = (key % 2) as usize;
            let row = if h == 0 {
                let len = if key % 50 == 0 { 9000 } else { 40 };
                vec![Value::I64(key), Value::Bytes(vec![key as u8; len])]
            } else {
                vec![Value::I64(key), Value::I32(key as i32)]
            };
            let tid = db.heaps[h].insert(&db.pager, x, &row).unwrap();
            let entry = Entry {
                key: vec![Value::I64(key)],
                ctor: CtorId::from_raw(h as u32),
                tid,
            };
            assert!(db.index.insert(&db.pager, &entry).unwrap());
            db.tree.insert(&db.pager, &key.to_be_bytes()).unwrap();
        }
        db.txns.commit(&db.pager, begun).unwrap().done();
        db.pager.flush_log();
        db
    }

    /// Returns what `f` makes of the inventory of the file, with `pages` the caller's own.
    fn with_inventory<T>(
        &self,
        pages: &[Pid],
        f: impl FnOnce(&Inventory<'_, SimRuntime>) -> T,
    ) -> T {
        let inventory = Inventory {
            transactions: Some(&self.txns),
            sums: vec![Sum {
                heaps: vec![
                    (CtorId::from_raw(0), &self.heaps[0]),
                    (CtorId::from_raw(1), &self.heaps[1]),
                ],
                indexes: vec![&self.index],
            }],
            trees: vec![self.tree],
            pages: pages.to_vec(),
        };
        f(&inventory)
    }

    fn verify_with(&mut self, pages: &[Pid]) -> Report {
        self.with_inventory(pages, |i| verify::verify(&self.pager, i))
    }

    fn verify(&mut self) -> Report {
        self.verify_with(&[])
    }
}

fn run(seed: u64, body: impl FnOnce(&mut Db)) {
    let mut sim = Sim::new(seed, Config::default());
    finished(&mut sim, |rt| body(&mut Db::create(rt)));
}

fn problems(report: &Report) -> Vec<(Pid, Problem)> {
    report
        .findings
        .iter()
        .map(|f| (f.pid, f.problem.clone()))
        .collect()
}

#[test]
fn a_page_nothing_refers_to_is_leaked() {
    run(2, |db| {
        let lost = db.pager.allocate(1, PageKind::HeapSlotted, 10).unwrap();
        let report = db.verify();
        assert_eq!(vec![(lost, Problem::Leaked)], problems(&report));
        assert!(db.verify_with(&[lost]).is_clean());
    });
}

#[test]
fn a_tree_page_of_another_owner_breaks_the_tree_and_hides_no_leak() {
    run(7, |db| {
        let pages = db.tree.pages(&db.pager).unwrap();
        let leaf = *pages.last().unwrap();
        db.pager
            .update(&[leaf], |p| {
                p[0][16..20].copy_from_slice(&31u32.to_le_bytes());
            })
            .unwrap();
        let report = db.verify();
        assert!(!report.complete);
        assert!(
            problems(&report)
                .iter()
                .any(|(p, f)| *p == leaf && matches!(f, Problem::Structure(Owner::Tree(_), _))),
            "{report:#?}"
        );
        assert!(report.leaked().is_empty());
    });
}

#[test]
fn a_check_without_the_log_reads_only_the_structures() {
    run(9, |db| {
        let lost = db.pager.allocate(1, PageKind::HeapSlotted, 10).unwrap();
        let report = db.with_inventory(&[], |i| {
            verify::verify_with(&db.pager, i, verify::Depth::STRUCTURE)
        });
        assert_eq!(vec![(lost, Problem::Leaked)], problems(&report));
        assert!(report.commits.is_empty() && report.pager.is_empty());
    });
}

/// Supersede key 2 by a running transaction, then free the successor as if it were dead.
/// Returns the transaction and the TID of the old version.
fn orphan_a_successor(db: &Db) -> (crate::mvcc::Begun, Tid) {
    let at = db
        .index
        .probe(&db.pager, &[Value::I64(2)])
        .unwrap()
        .remove(0)
        .tid;
    let begun = db.txns.begin(&db.pager).unwrap();
    let x = begun.xid();
    let row = vec![Value::I64(1002), Value::Bytes(vec![2; 40])];
    let u = db.heaps[0].update(&db.pager, at, x, &row, &[0]).unwrap();
    assert!(!u.heap_only);
    let gone = |w: &Writers| {
        Ok(if w.inserted_by(x) {
            crate::mvcc::Fate::Remove
        } else {
            crate::mvcc::Fate::Keep
        })
    };
    let done = db.heaps[0]
        .prune(&db.pager, Pid::of(u.tid), gone, &[u.tid.slot()], false)
        .unwrap();
    assert!(done.freed >= 1);
    (begun, at)
}

#[test]
fn a_version_superseded_by_a_running_transaction_names_a_version_it_wrote() {
    run(12, |db| {
        let (_running, at) = orphan_a_successor(db);
        let report = db.verify();
        let found = problems(&report);
        assert_eq!(1, found.len(), "{report:#?}");
        assert!(matches!(&found[0], (pid, Problem::Structure(_, s))
            if *pid == Pid::of(at) && s.contains("names no version of it")));
    });
}

#[test]
fn a_successor_freed_after_its_writer_resolved_may_dangle() {
    run(13, |db| {
        let (begun, _) = orphan_a_successor(db);
        db.txns.abort(&db.pager, begun).unwrap();
        assert!(db.verify().is_clean());
    });
}

fn a_large_value(db: &Db) -> crate::heap::Pointer {
    db.heaps[0].out_of_line(&db.pager).unwrap().unwrap()[0]
}

#[test]
fn a_head_counting_too_many_versions_is_overcounted() {
    run(10, |db| {
        let p = a_large_value(db);
        db.heaps[0]
            .large()
            .plant_count(&db.pager, p.first, 3)
            .unwrap();
        let report = db.verify();
        assert_eq!(
            vec![(
                Pid::of(p.first),
                Problem::Overcounted {
                    slot: p.first.slot(),
                    count: 3,
                    versions: 1
                }
            )],
            problems(&report)
        );
    });
}

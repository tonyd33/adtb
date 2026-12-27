//! A row encoded by one heap and given to another.

use adtb_testkit::process;

use super::claims::fields;
use super::unreserved::options;
use adtb_heap::heap::{Error as HeapError, Heap, Tested, Unencodable};
use adtb_store::key::Value;
use adtb_store::mvcc::Transactions;
use adtb_store::storage::Pager;

#[test]
fn a_heap_refuses_a_row_another_heap_encoded_and_takes_its_own() {
    process::once(9, |rt| {
        let pager = Pager::create(rt.clone(), &options()).unwrap();
        let txns = Transactions::create(rt, &pager).unwrap();
        let from = Heap::create(&pager, 41, 40, fields()).unwrap();
        let to = Heap::create(&pager, 43, 42, fields()).unwrap();
        let row = [Value::I64(7)];
        let begun = txns.begin(&pager).unwrap();
        let insert = |row| {
            let mut judge = txns.judge_now(&pager, to.id().get());
            (to.insert_encoded(&pager, begun.xid(), row, &mut judge)).kept(&Tested)
        };
        let by = from.id().get();
        let refused = Unencodable::Heap {
            by,
            to: to.id().get(),
        };
        for row in [from.encoded(&row).unwrap(), from.admit(&row).unwrap()] {
            assert_eq!(Err(HeapError::Unencodable(refused.clone())), insert(row));
        }
        let mut held = Vec::new();
        to.scan(&pager, |v| held.push(v.tid)).unwrap();
        assert!(held.is_empty(), "{held:?}");
        let tid = insert(to.encoded(&row).unwrap()).unwrap();
        to.scan(&pager, |v| held.push(v.tid)).unwrap();
        assert_eq!(vec![tid], held);
        txns.commit(&pager, begun).unwrap().done();
        pager.close();
    });
}

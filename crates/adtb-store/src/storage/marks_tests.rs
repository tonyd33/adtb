use std::collections::BTreeSet;

use super::Quarantine;
use crate::storage::pager::Pager;
use crate::storage::policy::Holder;
use crate::storage::tests::created;

#[test]
fn a_mark_set_while_the_open_holds_the_database_survives_a_crash() {
    let (bed, pager) = created("marks-under-held");
    let opening = crate::storage::Opening::begin(&pager);
    pager.map_unarmed(Holder::LsnMap, &opening);
    pager
        .plant_mark(Quarantine::Heap(1), &opening)
        .expect("mark the heap");
    drop(opening);
    drop(pager);
    let (pager, _) = Pager::open(bed.rt(), bed.options()).expect("reopen");
    assert_eq!(BTreeSet::from([Quarantine::Heap(1)]), pager.quarantined());
    pager.close();
}

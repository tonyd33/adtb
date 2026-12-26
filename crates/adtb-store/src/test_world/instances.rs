//! Compile the store at the host's runtime and the simulator's in this crate.

use std::hint::black_box;

use adtb_sim::SimRuntime;
use adtb_sys::os::OsRuntime;

use crate::btree::{BTree, Index, LatchedTree, retire};
use crate::mvcc::{Past, Transactions};
use crate::runtime::Runtime;
use crate::storage::{self, DumpReader, DumpWriter, Pager};

/// Compile, at both runtimes, the functions dependents enter this crate by. Dependents at an opt
/// level that shares generics link these instances and compile any other for themselves.
///
/// Each pointer must reach `black_box`: an unused pointer is optimised away and compiles nothing.
#[used]
static ROOTS: [fn(); 2] = [roots::<OsRuntime>, roots::<SimRuntime>];

fn roots<R: Runtime>() {
    black_box([
        storage::create::<R> as *const (),
        storage::recycle_at_open::<R> as *const (),
        storage::restore_aside::<R> as *const (),
        storage::publish_database::<R> as *const (),
        storage::restore_file::<R> as *const (),
        DumpReader::<R>::open as *const (),
        DumpWriter::<R>::begin as *const (),
        Pager::<R>::backup_in as *const (),
        Pager::<R>::backup_incremental_in as *const (),
        Pager::<R>::verify_live as *const (),
        Past::expire::<R> as *const (),
        Transactions::<R>::open as *const (),
        Transactions::<R>::create as *const (),
        Transactions::<R>::begin as *const (),
        Transactions::<R>::pin as *const (),
        Transactions::<R>::commit as *const (),
        Transactions::<R>::truncate_swept as *const (),
        BTree::check_live::<R> as *const (),
        BTree::verify::<R> as *const (),
        BTree::strays::<R> as *const (),
        LatchedTree::take_over::<R> as *const (),
        retire::<R> as *const (),
        Index::create::<R> as *const (),
        Index::insert::<R> as *const (),
        Index::fill::<R> as *const (),
        Index::range::<R> as *const (),
    ]);
}

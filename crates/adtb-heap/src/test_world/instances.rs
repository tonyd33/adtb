//! Compile the heap at the host's runtime and the simulator's in this crate.

use std::hint::black_box;
use std::sync::Arc;

use adtb_sim::SimRuntime;
use adtb_sys::os::OsRuntime;

use crate::heap::Heap;
use crate::runtime::Runtime;
use crate::vacuum;
use crate::verify;

/// Compile, at both runtimes, the functions dependents enter this crate by. Dependents at an opt
/// level that shares generics link these instances and compile any other for themselves.
///
/// Each pointer must reach `black_box`: an unused pointer is optimised away and compiles nothing.
#[used]
static ROOTS: [fn(); 2] = [roots::<OsRuntime>, roots::<SimRuntime>];

fn roots<R: Runtime>() {
    black_box([
        vacuum::expire::<R> as *const (),
        verify::verify_with::<R> as *const (),
        Heap::create::<R> as *const (),
        Heap::insert_pruning::<R> as *const (),
        Heap::update_pruning::<R> as *const (),
        Heap::retag_pruning::<R, Arc<Heap>> as *const (),
        Heap::take_back::<R> as *const (),
        Heap::held_pages::<R> as *const (),
    ]);
}

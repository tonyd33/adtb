//! Compile the executor at the host's runtime and the simulator's in this crate.

use std::hint::black_box;

use adtb_sim::SimRuntime;
use adtb_sys::os::OsRuntime;

use crate::exec::{Production, Scheduler, execute, produce};
use crate::runtime::Runtime;

/// Compile, at both runtimes, the functions dependents enter this crate by. Dependents at an opt
/// level that shares generics link these instances and compile any other for themselves.
///
/// Each pointer must reach `black_box`: an unused pointer is optimised away and compiles nothing.
#[used]
static ROOTS: [fn(); 2] = [roots::<OsRuntime>, roots::<SimRuntime>];

fn roots<R: Runtime>() {
    black_box([
        execute::<R> as *const (),
        produce::<R> as *const (),
        Production::<R>::next as *const (),
        Scheduler::<R>::start as *const (),
    ]);
}

//! Physical plans, batches and the executor.
#![forbid(unsafe_code)]

pub mod batch;
pub mod exec;
pub mod plan;
#[cfg(any(test, feature = "testing"))]
pub mod test_world;

use adtb_heap::heap;
use adtb_store::{btree, key, mvcc, ranks, steps, storage};
use adtb_sys::runtime;

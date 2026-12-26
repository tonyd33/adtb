//! The helpers the simulator's test binaries share that name the engine.

#[cfg(test)]
extern crate adtb_heap_cap as _;

pub use adtb::test_world::{api, open};
pub mod elle;
#[cfg(all(debug_assertions, not(test)))]
mod instances;
pub mod limits;
pub mod load;
pub mod racers;
pub mod steps;
pub mod verify;

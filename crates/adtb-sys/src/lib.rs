//! Every `unsafe` block of the engine, and the runtime interfaces: I/O, clock, threads, entropy.

#[cfg(feature = "test-heap-cap")]
extern crate adtb_heap_cap as _;

pub mod buf;
pub mod confined;
pub mod crc32c;
mod debug;
pub mod fatal;
pub mod gated;
pub mod lock;
#[cfg(target_os = "linux")]
pub mod os;
pub mod outside;
pub mod pages;
pub mod panics;
pub mod runtime;
mod sync;
pub mod worker;

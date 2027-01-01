//! File scans and exports: the rows of CSV and NDJSON files, read and written at a declared row
//! type, in memory and through I/O their caller gives.

#![forbid(unsafe_code)]

#[cfg(test)]
extern crate adtb_heap_cap as _;

mod csv;
mod files;
mod flat;
mod host;
mod json;
mod scan;

pub use adtb_sys::confined::{After, Undone, Unresolved};
pub use csv::Writer;
pub use files::{Disk, Refused};
pub use flat::Flat;
pub use host::{Error, Host};
pub use scan::{Record, Seen, scan, text};

#[cfg(test)]
#[path = "tests/beneath.rs"]
mod beneath_tests;

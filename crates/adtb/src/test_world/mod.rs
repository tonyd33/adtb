//! Build the worlds of engine tests: an open database, its loads and grants, and the write path.

pub mod api;
#[cfg(test)]
pub(crate) mod grants;
pub mod load;
pub mod open;
pub mod quarantine;
pub mod support;
pub mod verify;
#[cfg(test)]
pub(crate) mod write_path;

#[cfg(test)]
pub(crate) use adtb_heap::test_world::{fixture, rows};
#[cfg(test)]
pub(crate) use adtb_store::test_world::{NAME, PAGE, options};
#[cfg(test)]
pub(crate) use adtb_testkit::process::finished;

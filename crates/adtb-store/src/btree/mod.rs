//! Hold the B-link trees and the union indexes over them.

mod build;
mod index;
mod leaf;
mod node;
mod tree;
mod unlink;
mod verify;

#[cfg(test)]
mod tests;

pub use build::{BuildError, IndexLatch, IndexTrees, LatchedTree, Merged, RunEntry, retire};
pub use index::{Index, check_key};
#[cfg(test)]
pub(crate) use node::FORMAT;
#[cfg(any(test, feature = "testing"))]
pub use tree::before_next_stray_refusal;
pub use tree::{BTree, Error, Rot, prefix_end};
#[cfg(any(test, feature = "testing"))]
pub use tree::{Cursor, Entries};

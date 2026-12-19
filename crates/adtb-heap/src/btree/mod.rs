//! The store's B-link trees, with the tests of them that verify what they hold.

pub(crate) use adtb_store::btree::{BTree, Error, Index, Rot};

#[cfg(test)]
mod tests;

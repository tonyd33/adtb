//! Structural verification, with the tests of it that open a database.

pub(crate) use adtb_heap::verify::{
    Depth, Finding, Inventory, Mended, Owner, Problem, Report, Sum, finish_splits,
    lower_overcounted, mend_store, verify_with,
};

#[cfg(test)]
mod tests;

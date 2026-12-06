//! The executor, with the tests of it that open a database.

pub use adtb_exec::exec::*;

/// Returns `n` as an `i64`, `i64::MAX` when it does not fit.
pub(crate) fn saturated(n: impl TryInto<i64>) -> i64 {
    n.try_into().unwrap_or(i64::MAX)
}

#[cfg(test)]
mod exec_tests;
#[cfg(test)]
mod host_fns_tests;

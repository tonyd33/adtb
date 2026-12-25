//! The witness that the log and meta locks are held together.

use adtb_sys::lock::LockGuard;

use super::pager::{Appended, Meta};

/// The witness of an append: the log and meta locks held together.
pub(super) struct Appending(());

impl Appending {
    /// Returns the witness of `log` and `meta` held together.
    pub(super) fn of(_log: &LockGuard<'_, Appended>, _meta: &LockGuard<'_, Meta>) -> Appending {
        Appending(())
    }
}

#[cfg(test)]
pub(super) fn appending_for_test() -> Appending {
    Appending(())
}

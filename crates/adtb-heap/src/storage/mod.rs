//! The store's pager, with the tests of log recycling that verify what it holds.

pub(crate) use adtb_store::storage::{
    Damage, FIRST_EDITABLE, Finding, HEADER_LEN, LATCHES_PER_THREAD, Lsn, PageError, PageExclusive,
    PageKind, PageShared, Pager, Pid, Reservation, Shape, Stamp, Stopped, Undecoded, Walk, flags,
    format, kind, kind_fault, lsn, set_owner,
};

#[cfg(test)]
mod tests;

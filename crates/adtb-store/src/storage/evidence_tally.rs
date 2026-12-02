use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether the evidence holds a record not mapped this open, read without the meta lock.
#[derive(Debug, Clone)]
pub(in crate::storage) struct Unmapped(Arc<AtomicBool>);

impl Unmapped {
    pub(in crate::storage) fn any(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// How many entries hold unmapped damage and whether a full list is unmapped, with the
/// [`Unmapped`] flag set from both by every change.
#[derive(Debug)]
pub(super) struct Tally {
    pages: usize,
    full: bool,
    full_mapped: bool,
    flag: Unmapped,
}

impl Tally {
    pub(super) fn new() -> Tally {
        Tally {
            pages: 0,
            full: false,
            full_mapped: false,
            flag: Unmapped(Arc::new(AtomicBool::new(false))),
        }
    }

    pub(super) fn flag(&self) -> Unmapped {
        self.flag.clone()
    }

    /// Count an entry whose damage was unmapped, `before`, and is, `after`, a change.
    pub(super) fn changed(&mut self, before: bool, after: bool) {
        self.pages = self.pages + usize::from(after) - usize::from(before);
        self.publish();
    }

    /// Returns whether the list ran out of room.
    pub(super) fn full(&self) -> bool {
        self.full
    }

    /// Returns whether a full list is not mapped this open.
    pub(super) fn full_unmapped(&self) -> bool {
        self.full && !self.full_mapped
    }

    /// Count the list full as the open found it.
    pub(super) fn found_full(&mut self, full: bool) {
        self.full = full;
        self.publish();
    }

    /// Count the list full from now on when `full`.
    pub(super) fn overflowed(&mut self, full: bool) {
        self.full |= full;
        self.publish();
    }

    /// Count a full list mapped from now on when `mapped`.
    pub(super) fn mapped_full(&mut self, mapped: bool) {
        self.full_mapped |= mapped;
        self.publish();
    }

    fn publish(&self) {
        let any = self.pages > 0 || self.full_unmapped();
        self.flag.0.store(any, Ordering::Release);
    }
}

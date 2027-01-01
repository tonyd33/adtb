//! How many connections listeners serve at once.

use std::sync::{Arc, OnceLock};

use adtb_sys::os;

/// The connections of a listener, or of all those of a server that state no bound of their own.
#[derive(Debug, Default)]
pub(crate) struct Seats {
    /// The most served at once, by default the lower of 10,000 and half the descriptors the
    /// process may open.
    pub(crate) most: Option<usize>,
    /// Held once here and once by each connection served.
    pub(crate) served: Arc<()>,
}

impl Seats {
    pub(crate) fn most(&self) -> usize {
        (self.most).unwrap_or_else(|| (os::descriptors() / 2).min(10_000))
    }
}

/// The place of a connection among those [`Seats`] bounds, given back as it drops.
#[derive(Debug)]
pub struct Seat {
    pub(crate) of: Arc<Seats>,
    pub(crate) taken: OnceLock<Arc<()>>,
}

impl Seat {
    /// Take one of the places. Returns whether one was free: false as well
    /// where another connection asks at once for the last.
    pub fn take(&self) -> bool {
        let place = self.of.served.clone();
        Arc::strong_count(&place) <= self.of.most() + 1 && self.taken.set(place).is_ok()
    }
}

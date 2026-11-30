//! Limits of this build, each of which a build with the `testing` feature may change for its
//! process.

use std::sync::atomic::{AtomicUsize, Ordering};

/// A limit of this build.
#[derive(Debug)]
pub struct Limit {
    shipped: usize,
    tested: AtomicUsize,
}

impl Limit {
    pub const fn new(shipped: usize) -> Limit {
        Limit {
            shipped,
            tested: AtomicUsize::new(shipped),
        }
    }

    /// Returns the value this process holds to.
    pub fn get(&self) -> usize {
        if cfg!(feature = "testing") {
            self.tested.load(Ordering::Relaxed)
        } else {
            self.shipped
        }
    }

    /// Returns the value a build without the `testing` feature holds to.
    pub fn shipped(&self) -> usize {
        self.shipped
    }

    /// Hold this process to `value` until the returned guard drops, which restores the value held
    /// before.
    #[cfg(feature = "testing")]
    pub fn hold(&'static self, value: usize) -> Held {
        Held {
            limit: self,
            before: self.tested.swap(value, Ordering::Relaxed),
        }
    }
}

/// A limit held to a value other than its own until this drops.
#[cfg(feature = "testing")]
#[derive(Debug)]
#[must_use = "the limit is restored when this drops"]
pub struct Held {
    limit: &'static Limit,
    before: usize,
}

#[cfg(feature = "testing")]
impl Held {
    /// Returns the value the limit is held to.
    pub fn value(&self) -> usize {
        self.limit.get()
    }
}

#[cfg(feature = "testing")]
impl Drop for Held {
    fn drop(&mut self) {
        self.limit.tested.store(self.before, Ordering::Relaxed);
    }
}

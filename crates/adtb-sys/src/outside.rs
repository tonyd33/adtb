//! Call the embedder's code from engine code: a host function's body, a waker, a callback.

use std::marker::PhantomData;

use crate::lock::Aside;
use crate::panics;

/// A mark that the calling thread runs the embedder's code within engine code, held until it
/// drops.
#[derive(Debug)]
#[must_use]
pub struct Outside {
    _panics: panics::Outside,
    _ranks: Aside,
    _thread: PhantomData<*const ()>,
}

/// Mark the calling thread as running the embedder's code until the mark drops: a panic there
/// unwinds, a call it makes may park the thread, and the order of locks starts anew for it.
///
/// Panic, in debug builds and under `latch-checks`, if the thread holds a page latch or a lock a
/// call of the embedder's might wait for: one not ranked above the page latches.
#[cfg_attr(any(debug_assertions, feature = "latch-checks"), track_caller)]
pub fn outside() -> Outside {
    Outside {
        _panics: panics::outside(),
        _ranks: Aside::new(),
        _thread: PhantomData,
    }
}

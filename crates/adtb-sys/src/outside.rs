//! Call the embedder's code from engine code: a host function's body, a waker, a callback.

use std::cell::Cell;
use std::marker::PhantomData;
use std::ops::Deref;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use crate::lock::Aside;
use crate::panics;
use crate::runtime::FatalIo;

thread_local! {
    static DEPTH: Cell<usize> = const { Cell::new(0) };
}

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
    let ranks = Aside::new();
    DEPTH.with(|d| d.set(d.get() + 1));
    Outside {
        _panics: panics::outside(),
        _ranks: ranks,
        _thread: PhantomData,
    }
}

impl Drop for Outside {
    fn drop(&mut self) {
        DEPTH.with(|d| d.set(d.get() - 1));
    }
}

/// Returns how many [`Outside`] marks the calling thread holds.
pub fn depth() -> usize {
    DEPTH.with(Cell::get)
}

/// The depth of the thread that runs a part of another's work, its own again when this drops.
#[derive(Debug)]
#[must_use]
pub struct Depth {
    own: usize,
    _thread: PhantomData<*const ()>,
}

impl Depth {
    /// Make [`depth`] of the calling thread `depth` until the returned mark drops.
    pub fn at(depth: usize) -> Depth {
        Depth {
            own: DEPTH.with(|d| d.replace(depth)),
            _thread: PhantomData,
        }
    }
}

impl Drop for Depth {
    fn drop(&mut self) {
        DEPTH.with(|d| d.set(self.own));
    }
}

/// A value of the embedder's, whose drop runs as the embedder's code.
///
/// A panic of the drop ends there. A [`FatalIo`] payload unwinds on, unless the thread unwinds
/// already.
pub struct Embedded<T>(Option<T>);

impl<T> Embedded<T> {
    pub fn new(value: T) -> Embedded<T> {
        Embedded(Some(value))
    }
}

impl<T> Deref for Embedded<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0.as_ref().expect("only the drop takes the value")
    }
}

impl<T> Drop for Embedded<T> {
    fn drop(&mut self) {
        let value = self.0.take();
        let dropped = catch_unwind(AssertUnwindSafe(|| {
            let _outside = outside();
            drop(value);
        }));
        if let Err(payload) = dropped
            && payload.is::<FatalIo>()
            && !std::thread::panicking()
        {
            resume_unwind(payload);
        }
    }
}

crate::debug_name!([T] Embedded<T>);

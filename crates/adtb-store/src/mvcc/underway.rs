//! What the calling thread runs on each database, which the refusals of its own calls read.

use std::cell::RefCell;
use std::marker::PhantomData;

use adtb_sys::outside::{self, Depth};

use super::Xid;

std::thread_local! {
    static UNDERWAY: RefCell<Stack> = const {
        RefCell::new(Stack {
            entries: Vec::new(),
            next: 0,
        })
    };
}

#[derive(Default)]
struct Stack {
    entries: Vec<(u64, Work)>,
    next: u64,
}

/// A piece of work on a database, or a read-write transaction held open.
#[derive(Clone, Copy, Debug)]
pub struct Work {
    /// The address of the database it runs on.
    pub db: usize,
    /// How a refusal names it.
    pub by: &'static str,
    /// Whether what the thread enters within it is part of `by`.
    pub names: bool,
    pub hold: WorkHold,
    /// How many calls of the program's code the thread was within as it began.
    pub depth: usize,
}

/// What a piece of work holds until it ends, besides the database open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkHold {
    Open,
    /// The open gate, as every call holds it.
    Shared,
    /// The open gate, alone.
    Gate,
    Vacuum,
    /// The rows and keys a read-write transaction wrote.
    Transaction(Xid),
    /// Every write to the relation of this id.
    Writes(u32),
    /// The thread of the metrics callback of the databases of this line, which a close and a switch
    /// of theirs wait for.
    Reports(u64),
}

/// A [`Work`] of the calling thread, until this drops.
#[derive(Debug)]
pub struct Underway {
    number: u64,
    _thread: PhantomData<*const ()>,
}

impl Drop for Underway {
    fn drop(&mut self) {
        // A thread that ends has dropped the stack.
        UNDERWAY
            .try_with(|u| u.borrow_mut().entries.retain(|(n, _)| *n != self.number))
            .unwrap_or(());
    }
}

impl Work {
    /// Count this as what the calling thread runs until the returned mark drops.
    pub fn enter(self) -> Underway {
        let number = UNDERWAY.try_with(|u| {
            let mut u = u.borrow_mut();
            let number = u.next;
            u.next += 1;
            u.entries.push((number, self));
            number
        });
        Underway {
            number: number.unwrap_or(u64::MAX),
            _thread: PhantomData,
        }
    }

    /// Returns what `f` gives of the innermost work of the calling thread, on whatever database, it
    /// gives anything of.
    pub fn innermost<T>(f: impl Fn(&Work) -> Option<T>) -> Option<T> {
        UNDERWAY
            .try_with(|u| {
                let u = u.borrow();
                u.entries.iter().rev().find_map(|(_, w)| f(w))
            })
            .unwrap_or(None)
    }
}

/// What a thread runs, for another to run a part of.
#[derive(Clone, Debug, Default)]
pub struct WorkRecord {
    entries: Vec<Work>,
    depth: usize,
}

impl WorkRecord {
    /// Returns what the calling thread runs.
    pub fn here() -> WorkRecord {
        let entries = |u: &RefCell<Stack>| u.borrow().entries.iter().map(|(_, e)| *e).collect();
        WorkRecord {
            entries: UNDERWAY.try_with(entries).unwrap_or_default(),
            depth: outside::depth(),
        }
    }

    /// Run `part` with this record as all the calling thread runs, which takes up its own again
    /// once `part` ends, by unwinding too.
    pub fn run<T>(self, part: impl FnOnce() -> T) -> T {
        let _depth = Depth::at(self.depth);
        let own = Stack {
            next: self.entries.len() as u64,
            entries: (0..).zip(self.entries).collect(),
        };
        let _own = Own(UNDERWAY.with(|u| u.replace(own)));
        part()
    }
}

/// The entries of a thread that runs a part of another's work, taken up again when this drops.
struct Own(Stack);

impl Drop for Own {
    fn drop(&mut self) {
        let own = std::mem::take(&mut self.0);
        UNDERWAY.with(|u| u.replace(own));
    }
}

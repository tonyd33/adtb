use std::collections::BTreeMap;

use adtb_lang::limit::Limit;

/// The most bytes a call may hold to wait in a queue. Every text within the text byte bound is to
/// check to less, else no queue ever admits it.
pub static LARGEST_CALL: Limit = Limit::new(64 << 20);

/// Whose a call is, in whose share of a queue it counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Caller {
    /// The engine, of its own work.
    Engine,
    /// The program, of its calls in process, all together.
    Process,
    /// The role session of the id.
    Session(u64),
}

/// What bounds the calls of a queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Admission {
    pub entries: usize,
    /// The sum of the queued calls' bytes.
    pub bytes: usize,
}

impl Default for Admission {
    fn default() -> Admission {
        Admission {
            entries: 1024,
            bytes: 2 * LARGEST_CALL.get(),
        }
    }
}

/// What a call must fit to enter a queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fits {
    /// Its caller's share: with the call counted, what the caller holds is at most what stays
    /// free, in calls and in bytes.
    Share,
    /// The whole bound.
    Whole,
    Anything,
}

/// Why a call does not fit a queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unfit {
    /// It may fit later.
    Full,
    /// The empty queue takes no call of more than `most` bytes.
    TooLarge { most: usize },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Load {
    calls: usize,
    bytes: usize,
}

impl Load {
    fn with(self, bytes: usize) -> Load {
        Load {
            calls: self.calls + 1,
            bytes: self.bytes.saturating_add(bytes),
        }
    }

    fn without(self, bytes: usize) -> Load {
        Load {
            calls: self.calls - 1,
            bytes: self.bytes - bytes,
        }
    }
}

/// What the calls of one queue hold, in all and for each caller with a call in it.
#[derive(Debug)]
pub(super) struct Ledger {
    bound: Admission,
    total: Load,
    callers: BTreeMap<Caller, Load>,
}

impl Ledger {
    pub(super) fn new(bound: Admission) -> Ledger {
        Ledger {
            bound,
            total: Load::default(),
            callers: BTreeMap::new(),
        }
    }

    /// Returns the bytes of the largest call the share of a caller admits to the empty queue.
    pub(super) fn largest_call(&self) -> usize {
        self.bound.bytes / 2
    }

    /// Refuse a call of `caller` holding `bytes` that does not fit as `fits` says.
    pub(super) fn check(&self, caller: Caller, bytes: usize, fits: Fits) -> Result<(), Unfit> {
        let most = self.largest_call();
        let total = self.total.with(bytes);
        let held = match fits {
            Fits::Anything => return Ok(()),
            _ if bytes > most => return Err(Unfit::TooLarge { most }),
            Fits::Share => self.load(caller).with(bytes),
            Fits::Whole => Load::default(),
        };
        let free = |bound: usize, used| bound.checked_sub(used);
        let fits = free(self.bound.entries, total.calls).is_some_and(|n| held.calls <= n)
            && free(self.bound.bytes, total.bytes).is_some_and(|n| held.bytes <= n);
        if fits { Ok(()) } else { Err(Unfit::Full) }
    }

    /// Count a call of `caller` holding `bytes`, which enters the queue.
    pub(super) fn enter(&mut self, caller: Caller, bytes: usize) {
        let held = self.load(caller).with(bytes);
        self.total = self.total.with(bytes);
        self.callers.insert(caller, held);
    }

    /// Take back what [`Ledger::enter`] counted for a call, which leaves the queue.
    pub(super) fn leave(&mut self, caller: Caller, bytes: usize) {
        let held = self.load(caller).without(bytes);
        self.total = self.total.without(bytes);
        if held.calls == 0 {
            self.callers.remove(&caller);
        } else {
            self.callers.insert(caller, held);
        }
    }

    fn load(&self, caller: Caller) -> Load {
        self.callers.get(&caller).copied().unwrap_or_default()
    }
}

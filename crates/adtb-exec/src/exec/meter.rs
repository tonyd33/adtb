//! What each operator of a metered program did over its runs, for `explain analyze`.

use std::any::TypeId;
use std::collections::HashMap;
use std::hash::Hash;
use std::time::Duration;

use adtb_sys::lock::Lock;

use crate::plan::explain::Actual;
use crate::runtime::Runtime;

/// What one operator did over every run: the rows it passed on, the times it ran and how long.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    rows: u64,
    loops: u64,
    time: Duration,
}

impl Tally {
    /// Returns the tally as a plan node shows it.
    pub fn actual(self) -> Actual {
        Actual {
            rows: self.rows,
            loops: self.loops,
            time_us: u64::try_from(self.time.as_micros()).unwrap_or(u64::MAX),
            storage: String::new(),
        }
    }

    /// Returns the tally of both `self` and `other`.
    pub(super) fn and(self, other: Tally) -> Tally {
        Tally {
            rows: self.rows + other.rows,
            loops: self.loops + other.loops,
            time: self.time + other.time,
        }
    }
}

/// The tallies of the operators of a program or the terms of a statement, each by its key: an
/// operator by its address and type in its program, a term by its id.
///
/// An operator's address identifies it only while its program lives, which holds these tallies,
/// and only with its type: an operator's first field may share its address.
#[derive(Debug)]
pub struct Meters<K = Op>(Lock<HashMap<K, Tally>>);

type Op = (usize, TypeId);

/// Returns the key that identifies operator `op` among the meters of its program.
pub(super) fn op<T: 'static>(op: &T) -> Op {
    (std::ptr::from_ref(op).addr(), TypeId::of::<T>())
}

impl<K> Default for Meters<K> {
    fn default() -> Self {
        Meters(Lock::new(HashMap::new()))
    }
}

impl<K: Hash + Eq + Clone> Meters<K> {
    /// Add a run of `key`, passing on `rows` rows over `time`, to its tally.
    pub fn add(&self, rt: &impl Runtime, key: K, rows: usize, time: Duration) {
        let mut by = self.0.lock(rt);
        let t = by.entry(key).or_default();
        t.rows += rows as u64;
        t.loops += 1;
        t.time += time;
    }

    /// Returns the tally of every key that ran.
    pub fn read(&self, rt: &impl Runtime) -> Tallies<K> {
        Tallies(self.0.lock(rt).clone())
    }
}

/// The tallies the keys of a [`Meters`] ran up, read once their runs ended.
#[derive(Clone, Debug)]
pub struct Tallies<K = Op>(HashMap<K, Tally>);

impl<K: Hash + Eq> Tallies<K> {
    /// Returns the tally of `key`; a key that never ran has the zero tally.
    pub fn get(&self, key: &K) -> Tally {
        self.0.get(key).copied().unwrap_or_default()
    }
}

impl Tallies {
    /// Returns the tally of operator `at`.
    pub(super) fn of<T: 'static>(&self, at: &T) -> Tally {
        self.get(&op(at))
    }
}

use std::cell::Cell;
use std::sync::Arc;
use std::task::Waker;

use super::ledger::Admission;
use super::memory::{Budget, Declined};

/// The bytes a message may decode to before it asks for room.
const FREE_ROOM: usize = 64 << 10;

/// A role and a connection of it.
type Whose = (i64, u64);

/// What the messages now decoded take. One message at a time has a room of its own, as large as a
/// message may take, and the others share as much again. Those that find no room wait in line for
/// the first, holding none: each connection with one place, the next turn that of the role that had
/// one longest ago.
#[derive(Debug)]
pub(super) struct Decoding {
    most: usize,
    /// What the messages that share a room hold of it.
    shared: usize,
    /// The role and connection of the message that has the room of its own, then those of the others
    /// in line, in the order they came.
    line: Vec<(Whose, Waker)>,
    /// The roles that had a turn, the one that had its last longest ago first.
    served: Vec<i64>,
}

impl Decoding {
    /// Returns the rooms of the messages whose calls wait in a queue of `bound`.
    pub(super) fn new(bound: Admission) -> Decoding {
        Decoding {
            most: (bound.bytes / 2).saturating_mul(Allotment::COPIES),
            shared: 0,
            line: Vec::new(),
            served: Vec::new(),
        }
    }
}

/// The memory a message decodes to, of what every decode may take. Dropped, it gives the memory back.
#[derive(Debug)]
pub struct Allotment {
    budget: Arc<Budget>,
    whose: Whose,
    waker: Waker,
    admitted: Cell<bool>,
    taken: Cell<usize>,
    /// What it holds of the shared room.
    held: Cell<usize>,
    /// Whether it has its connection's place in line.
    placed: Cell<bool>,
}

impl Allotment {
    /// The bytes a message may take for each byte its call holds in the queue.
    pub const COPIES: usize = 3;

    /// Returns room for a message of `connection` of `role`. `waker` is told of its turn
    /// when it waits for one.
    pub fn new(budget: &Arc<Budget>, role: i64, connection: u64, waker: &Waker) -> Allotment {
        Allotment {
            budget: budget.clone(),
            whose: (role, connection),
            waker: waker.clone(),
            admitted: Cell::new(false),
            taken: Cell::new(0),
            held: Cell::new(0),
            placed: Cell::new(false),
        }
    }

    /// Returns whether the message asked for room before it was admitted to any.
    pub fn asks(&self) -> bool {
        !self.admitted.get() && self.taken.get() > FREE_ROOM
    }

    /// Let the message take room, from its start.
    pub fn admit(&self) {
        self.admitted.set(true);
        self.taken.set(0);
    }

    /// Returns whether the message waits in line for the room of its own, which it takes once its
    /// turn has come, or behind another of its connection, to decode from its start.
    pub fn waits(&self) -> bool {
        let all = self.budget.decoding();
        self.admitted.get() && self.is_in(&all) && !self.leads(&all)
    }

    /// Returns whether the message was last told to wait, its turn come since or not.
    pub fn declined(&self) -> bool {
        self.admitted.get() && self.taken.get() == 0
    }

    /// Returns whether its connection has a place in line.
    fn is_in(&self, all: &Decoding) -> bool {
        all.line.iter().any(|(of, _)| *of == self.whose)
    }

    fn leads(&self, all: &Decoding) -> bool {
        self.placed.get() && all.line[0].0 == self.whose
    }

    /// Take `bytes` more. Fail with `TooLarge` when they make more than a message may take. Fail
    /// with `Overloaded` when they need room and the message [asks](Allotment::asks) for it, or
    /// when they pass what is free of the shared room and another message has the room of its own,
    /// or another of its connection waits for it: the message then holds nothing and
    /// [waits](Allotment::waits).
    pub fn take(&self, bytes: usize) -> Result<(), Declined> {
        let taken = self.taken.get().saturating_add(bytes);
        self.taken.set(taken);
        if taken <= self.held.get().max(FREE_ROOM) {
            return Ok(());
        }
        if !self.admitted.get() {
            return Err(Declined::Overloaded);
        }
        let mut all = self.budget.decoding();
        if taken > all.most {
            return Err(Declined::TooLarge {
                most: all.most / Self::COPIES,
            });
        }
        if self.leads(&all) {
            return Ok(());
        }
        let asked = taken.next_multiple_of(FREE_ROOM);
        all.shared -= self.held.take();
        let behind = self.is_in(&all);
        if !behind && asked <= all.most - all.shared {
            all.shared += asked;
            self.held.set(asked);
            return Ok(());
        }
        if !behind {
            all.line.push((self.whose, self.waker.clone()));
            self.placed.set(true);
        }
        if self.leads(&all) {
            return Ok(());
        }
        self.taken.set(0);
        Err(Declined::Overloaded)
    }
}

impl Drop for Allotment {
    fn drop(&mut self) {
        let mut all = self.budget.decoding();
        all.shared -= self.held.get();
        if !self.placed.get() {
            return;
        }
        let (led, (role, _)) = (self.leads(&all), self.whose);
        all.line.retain(|(of, _)| *of != self.whose);
        if led {
            let Decoding { line, served, .. } = &mut *all;
            served.retain(|of| *of != role);
            served.push(role);
            line.sort_by_key(|(of, _)| served.iter().position(|role| *role == of.0));
        }
        let next = all.line.first().cloned();
        drop(all);
        self.waker.wake_by_ref();
        if let Some((_, waker)) = next {
            waker.wake();
        }
    }
}

#[cfg(test)]
#[path = "tests/allotment.rs"]
mod tests;

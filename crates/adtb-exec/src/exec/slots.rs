use std::collections::HashMap;

use adtb_lang::kernel::Var;

use super::{Broken, Error};

/// The slot of each variable in scope where a program is compiled. A slot is taken again once
/// every variable that held it has left scope, so a frame is as wide as the variables bound at
/// once and not as those of the whole plan.
#[derive(Debug, Default)]
pub(super) struct Slots {
    at: HashMap<Var, u32>,
    next: u32,
    width: u32,
}

/// A variable in scope, to be passed to [`Slots::unbind`] where it leaves it.
#[derive(Debug)]
#[must_use = "the variable is in scope until it is unbound"]
pub(super) struct Scoped {
    pub(super) slot: u32,
    var: Var,
    outer: Option<u32>,
}

impl Slots {
    /// Bind `var` to a slot no variable in scope holds.
    pub(super) fn bind(&mut self, var: Var) -> Scoped {
        let slot = self.next;
        self.next += 1;
        self.width = self.width.max(self.next);
        let outer = self.at.insert(var, slot);
        Scoped { slot, var, outer }
    }

    /// Take the variable out of scope. Its slot stays taken until [`Slots::release`].
    pub(super) fn unbind(&mut self, s: Scoped) {
        match s.outer {
            Some(slot) => self.at.insert(s.var, slot),
            None => self.at.remove(&s.var),
        };
    }

    /// Returns the slot of `var`. Fail with `Broken::Unscoped` when it is not in scope.
    pub(super) fn of(&self, var: Var) -> Result<u32, Error> {
        (self.at.get(&var).copied()).ok_or_else(|| Broken::Unscoped(var.0).into())
    }

    /// Returns the first slot no variable holds.
    pub(super) fn next(&self) -> u32 {
        self.next
    }

    /// Leave the slots from `next` on to the variables bound after this.
    ///
    /// Preconditions: every variable bound to one of them is out of scope, and what was read of it
    /// is copied out of its slot.
    pub(super) fn release(&mut self, next: u32) {
        self.next = self.next.min(next);
    }

    /// Returns the most slots taken at once.
    pub(super) fn width(&self) -> usize {
        self.width as usize
    }
}

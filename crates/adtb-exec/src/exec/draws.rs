use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use super::Val;

/// The fresh values a write statement drew, by placeholder, and the placeholders an execution
/// read the value of before they were drawn.
///
/// An execution given draws builds each drawn placeholder as its value, and in place of printing
/// an undrawn one it records it and goes on with a stand-in; its value is then meaningless and
/// the caller draws what it recorded and runs it again.
#[derive(Debug, Default)]
pub struct Draws {
    drawn: BTreeMap<Val, Val>,
    undrawn: Mutex<BTreeSet<Val>>,
}

impl Draws {
    /// Returns these draws, none recorded undrawn.
    #[must_use]
    pub fn restarted(&self) -> Draws {
        Draws {
            drawn: self.drawn.clone(),
            undrawn: Mutex::default(),
        }
    }

    /// Draw `placeholder` as `value`.
    pub fn draw(&mut self, placeholder: Val, value: Val) {
        self.drawn.insert(placeholder, value);
    }

    /// Returns the placeholders the execution recorded undrawn, in order.
    pub fn undrawn(&self) -> BTreeSet<Val> {
        std::mem::take(&mut *self.undrawn.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub(super) fn drawn(&self, placeholder: &Val) -> Option<&Val> {
        self.drawn.get(placeholder)
    }

    /// Record each placeholder `v` holds. Returns whether it holds one.
    pub(super) fn record(&self, v: &Val) -> bool {
        let mut found = BTreeSet::new();
        v.placeholders(&mut found);
        let any = !found.is_empty();
        if any {
            (self.undrawn.lock().unwrap_or_else(PoisonError::into_inner)).append(&mut found);
        }
        any
    }
}

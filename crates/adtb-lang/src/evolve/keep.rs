use std::collections::BTreeSet;

use crate::ids::{CatConstraintId, CatIndexId};

/// An object, by its catalog id, that a migration keeps although its operators drop it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kept {
    /// A constraint or check, kept through every operator.
    Rule(CatConstraintId),
    /// A unique, kept through a `drop unique`. One an operator adds over the same rows is it.
    Unique(CatIndexId),
}

impl Kept {
    /// Returns the ids of the uniques among `kept`.
    pub(super) fn uniques(kept: &[Kept]) -> BTreeSet<u64> {
        (kept.iter())
            .filter_map(|k| match k {
                Kept::Unique(id) => Some(id.raw()),
                Kept::Rule(_) => None,
            })
            .collect()
    }
}

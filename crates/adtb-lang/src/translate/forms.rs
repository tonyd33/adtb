//! What the form of a term at the pinned version says of the rows it holds.

#![deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]

use std::collections::HashSet;

use crate::kernel::{Form, Terms, Tm, Var};
use crate::reads::yields;
use crate::types::RelId;

/// Returns whether `t` reads a row a conflict probe returned, `probed` the variables bound to one.
pub(super) fn reads_probed(terms: &Terms, probed: &HashSet<Var>, t: Tm) -> bool {
    let kind = terms.kind(t);
    kind.as_var().is_some_and(|v| probed.contains(&v))
        || kind
            .as_field()
            .is_some_and(|(x, _)| reads_probed(terms, probed, x))
}

/// Returns the probed row a set of rows `t` updates or deletes holds at most, as `update old`
/// makes it.
pub(super) fn probed_rows(terms: &Terms, probed: &HashSet<Var>, t: Tm) -> Option<Var> {
    match terms.kind(t).form() {
        Form::One(x) => terms.kind(x).as_var().filter(|v| probed.contains(v)),
        Form::If(_, rows, _) => probed_rows(terms, probed, rows),
        Form::Empty
        | Form::Union(..)
        | Form::For(..)
        | Form::Case(..)
        | Form::Let(..)
        | Form::LetBang(..)
        | Form::Block(..)
        | Form::Whole => None,
    }
}

/// Returns the relation `set` holds only rows read from: the relation, a constructor relation of
/// it, a comprehension over one that yields its bound row, a `top` of one, or a union of two of
/// one relation.
pub(super) fn rows_of(terms: &Terms, set: Tm) -> Option<RelId> {
    let kind = terms.kind(set);
    let within = |x: Tm| rows_of(terms, x);
    match kind.form() {
        Form::For(v, source, body) => within(source).filter(|_| yields(terms, body, &[v])),
        Form::Union(a, b) => within(a).filter(|&r| within(b) == Some(r)),
        Form::Whole => (kind.as_rel().map(|(r, _)| r))
            .or(kind.as_transition().map(|(_, r, _)| r))
            .or_else(|| within(kind.as_restrict()?.0))
            .or_else(|| within(kind.as_top()?)),
        Form::Empty
        | Form::One(_)
        | Form::If(..)
        | Form::Case(..)
        | Form::Let(..)
        | Form::LetBang(..)
        | Form::Block(..) => None,
    }
}

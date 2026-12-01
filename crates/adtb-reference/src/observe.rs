//! What an evaluation reads, told to an observer as it happens.

use adtb_lang::kernel::{Terms, Tm, Var};
use adtb_lang::types::Ty;

/// How an evaluation looked at values whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Whole {
    /// A primitive took them as operands: a comparison, a conversion to text, an unwrap.
    Operand,
    /// A union merged its operands' elements.
    Union,
    /// A `for` merged the elements its iterations yield, one other than each element its
    /// generators bound.
    Select,
    /// A group, an ordering, a fixpoint round or a minimum or maximum compared them.
    Compared,
}

/// An observer of the reads of an evaluation, told each step as it happens.
pub trait Observe {
    /// Note that the evaluation of `t` of `terms` begins.
    fn enter(&self, terms: &Terms, t: Tm);

    /// Note that the evaluation of `t` of `terms` that began last ends, with a value or without.
    fn leave(&self, terms: &Terms, t: Tm);

    /// Note that field access `t` of `terms` read its field of a value of type `base` whose
    /// constructor is `ctor`, `None` for a record.
    fn field(&self, terms: &Terms, t: Tm, base: &Ty, ctor: Option<u32>);

    /// Note that the evaluation looked at values of type `ty` whole, as `how` says.
    fn whole(&self, ty: &Ty, how: Whole);

    /// Note that `v` of `terms` is bound to a value of the evaluation that ended last.
    fn bound(&self, terms: &Terms, v: Var);

    /// Note that the value of the evaluation that ended last is the next argument of the call or
    /// the user aggregate that the evaluation under way makes.
    fn argument(&self);

    /// Note that `v` of `terms`, a parameter of the function the evaluation under way calls, is
    /// bound to the first of its arguments not yet bound.
    fn parameter(&self, terms: &Terms, v: Var);

    /// Note that `v` of `terms`, a parameter of a part of the user aggregate the evaluation under
    /// way folds, is bound to a value computed from its arguments.
    fn accumulator(&self, terms: &Terms, v: Var);

    /// Note that `t` of `terms`, a `match` or an `if`, chose its branch by the value of the
    /// evaluation that ended last.
    fn chose(&self, terms: &Terms, t: Tm);
}

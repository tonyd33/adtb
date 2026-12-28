use adtb_lang::analysis::Totality;
use adtb_lang::kernel::{Build, Kind, Prim, Terms, Tm, Transition, Var};
use adtb_lang::schema::Schema;

use super::polarity::literal;

/// Returns `t` with every transition it reads bound to the empty change: `inserted` and
/// `deleted` empty, and `prior(R)` as `R`.
pub(crate) fn unchanged(schema: &Schema, terms: &mut Terms, t: Tm) -> Tm {
    terms.substitute(schema, t, |terms, at, _| {
        let Kind::Transition(x, r, s) = terms.kind(at).clone() else {
            return None;
        };
        let ty = terms.ty(at).clone();
        let mut b = Build::new(schema, terms);
        Some(match x {
            Transition::Prior => b.rel(r, s),
            Transition::Inserted | Transition::Deleted => b.empty_set(ty),
        })
    })
}

/// Returns whether query `t`, which reads no transition, returns no row and does not fault in any
/// state, by its form alone: each branch ranges over the empty set, or compares a field of two rows
/// whose keys it equates as apart, and evaluates nothing partial before that.
///
/// Preconditions:
/// - The written out size of `t` is charged to the text this thread compiles: the walk takes a
///   shared term each time it is reached.
pub(super) fn empty_by_form(
    schema: &Schema,
    terms: &Terms,
    total: &mut Totality<'_>,
    t: Tm,
) -> bool {
    let mut judge = Judge {
        schema,
        terms,
        total,
        rows: Vec::new(),
        conds: Vec::new(),
    };
    judge.empty(t)
}

struct Judge<'a, 's> {
    schema: &'a Schema,
    terms: &'a Terms,
    total: &'a mut Totality<'s>,
    /// The generators that range over a relation variable.
    rows: Vec<Var>,
    /// The conditions the term judged sits under, each total.
    conds: Vec<Tm>,
}

impl Judge<'_, '_> {
    /// Returns whether `t` returns no row and does not fault wherever `conds` hold.
    fn empty(&mut self, t: Tm) -> bool {
        let kind = self.terms.kind(t);
        if let Some((c, a, b)) = kind.as_if() {
            let held = self.conds.len();
            let none = self.assume(c).unwrap_or_else(|| self.empty(a));
            self.conds.truncate(held);
            return none
                && (self.terms.kind(b).is_empty_set()
                    || self.total.total(self.terms, c) && self.empty(b));
        }
        if let Kind::Union(a, b) = *kind {
            return self.empty(a) && self.empty(b);
        }
        let Kind::For(x, src, body) = *kind else {
            return kind.is_empty_set();
        };
        if self.terms.kind(src).as_rel().is_some() {
            self.rows.push(x);
        }
        self.empty(src) || self.total.total(self.terms, src) && self.empty(body)
    }

    /// Add the conjuncts of `c` to `conds`, in order. Returns whether nothing satisfies them, once
    /// that is known: `false` at a partial conjunct, `true` where they contradict each other.
    fn assume(&mut self, c: Tm) -> Option<bool> {
        let kind = self.terms.kind(c);
        if let Some((a, b, f)) = kind.as_if()
            && literal(self.schema, self.terms, f) == Some(false)
        {
            return self.assume(a).or_else(|| self.assume(b));
        }
        if let Kind::Exists(set) = kind
            && self.empty(*set)
        {
            return Some(true);
        }
        if !self.total.total(self.terms, c) {
            return Some(false);
        }
        self.conds.push(c);
        self.conds.iter().any(|c| self.never(*c)).then_some(true)
    }

    /// Returns whether `c` compares one path of fields of two rows whose keys `conds` equate as
    /// apart, or is an `or` of such comparisons.
    fn never(&self, c: Tm) -> bool {
        let kind = self.terms.kind(c);
        if let Some((a, t, b)) = kind.as_if() {
            return literal(self.schema, self.terms, t) == Some(true)
                && self.never(a)
                && self.never(b);
        }
        let Some((Prim::Ne | Prim::Lt | Prim::Gt, [a, b])) = kind.as_prim() else {
            return false;
        };
        self.same(*a, *b)
    }

    fn same(&self, a: Tm, b: Tm) -> bool {
        let (a, b) = (self.terms.kind(a), self.terms.kind(b));
        if let (Some((x, f)), Some((y, g))) = (a.as_field(), b.as_field()) {
            return f == g && self.same(x, y);
        }
        let (Some(x), Some(y)) = (a.as_var(), b.as_var()) else {
            return false;
        };
        let equated = |c: &Tm| {
            let Some((Prim::Eq, [a, b])) = self.terms.kind(*c).as_prim() else {
                return false;
            };
            let row = |t: Tm| self.terms.kind(self.terms.kind(t).as_key()?).as_var();
            let rows = (row(*a), row(*b));
            rows == (Some(x), Some(y)) || rows == (Some(y), Some(x))
        };
        [x, y].iter().all(|v| self.rows.contains(v)) && self.conds.iter().any(equated)
    }
}

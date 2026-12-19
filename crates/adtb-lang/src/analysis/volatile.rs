use std::collections::BTreeSet;

use crate::capability::Reach;
use crate::elab::Judge;
use crate::kernel::{Form, Search, Terms, Tm, Var};
use crate::schema::Schema;

fn mentions(terms: &Terms, t: Tm, vars: &BTreeSet<Var>) -> bool {
    terms.any(t, |k| k.as_var().is_some_and(|v| vars.contains(&v)))
}

/// Returns whether a write in `t` depends on a volatile read: its target is a volatile relation, its
/// target, predicate or values read one, or a condition, a source it ranges over or a `let` whose
/// value reaches it does.
pub(super) fn write_depends_on_volatile(
    schema: &Schema,
    judge: &Judge,
    terms: &Terms,
    t: Tm,
) -> bool {
    let mut tainted = BTreeSet::new();
    terms.search(t, |t| visit(schema, judge, terms, t, &mut tainted))
}

/// Visit `t` before the terms under it, tainting the variables a volatile read reaches.
fn visit(
    schema: &Schema,
    judge: &Judge,
    terms: &Terms,
    t: Tm,
    tainted: &mut BTreeSet<Var>,
) -> Search {
    let dirty = |x: Tm, tainted: &BTreeSet<Var>| {
        judge.closure(terms, &[x]).0.contains(&Reach::Volatile) || mentions(terms, x, tainted)
    };
    let kind = terms.kind(t);
    if kind.is_write() {
        let volatile = kind.written().is_some_and(|r| schema.relation(r).volatile);
        return if volatile || dirty(t, tainted) {
            Search::Found
        } else {
            Search::Into(Vec::new())
        };
    }
    match kind.form() {
        Form::Let(x, e, body) | Form::For(x, e, body) => {
            if dirty(e, tainted) {
                if terms.writes(body) && kind.is_for() {
                    return Search::Found;
                }
                tainted.insert(x);
            }
            Search::Into(vec![e, body])
        }
        Form::If(c, a, b) => {
            if dirty(c, tainted) && (terms.writes(a) || terms.writes(b)) {
                return Search::Found;
            }
            Search::Into(vec![a, b])
        }
        Form::Case(scrutinee, arms) => {
            if dirty(scrutinee, tainted) {
                if arms.iter().any(|(_, _, b)| terms.writes(*b)) {
                    return Search::Found;
                }
                tainted.extend(arms.iter().map(|(_, v, _)| *v));
            }
            Search::Into(arms.iter().map(|(_, _, b)| *b).collect())
        }
        Form::Empty
        | Form::One(_)
        | Form::Union(..)
        | Form::LetBang(..)
        | Form::Block(..)
        | Form::Whole => Search::Into(terms.children(t)),
    }
}

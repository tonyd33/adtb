use std::collections::{BTreeSet, HashMap};

use adtb_lang::kernel::{CaseArm, Kind, Terms, Tm, Transition, Var};
use adtb_lang::schema::Schema;
use adtb_lang::types::{CtorSet, RelId, Ty};

use super::{ctors_or_all, scope_name};

/// The positions a read can sit in, relative to the query's result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Place {
    /// Adding rows to the read can add rows to the result.
    up: bool,
    /// Adding rows to the read can remove rows from the result.
    down: bool,
    aggregated: bool,
}

impl Place {
    fn negated(self) -> Place {
        Place {
            up: self.down,
            down: self.up,
            ..self
        }
    }

    fn both(self) -> Place {
        let any = self.up || self.down;
        Place {
            up: any,
            down: any,
            ..self
        }
    }

    fn in_aggregate(self) -> Place {
        Place {
            aggregated: true,
            ..self
        }
    }
}

/// Returns, for each read of `inserted` or `deleted` in `t` that sits under negation or inside an
/// aggregate, why it is outside the bound. The forms that keep or flip the sign of a read are
/// listed: any other counts it both ways.
pub(super) fn non_monotone(schema: &Schema, terms: &Terms, t: Tm) -> Vec<String> {
    let mut walk = Walk {
        schema,
        terms,
        seen: BTreeSet::new(),
        bound: HashMap::new(),
        out: Vec::new(),
    };
    let top = Place {
        up: true,
        down: false,
        aggregated: false,
    };
    walk.visit(t, top);
    walk.out
}

struct Walk<'a> {
    schema: &'a Schema,
    terms: &'a Terms,
    seen: BTreeSet<(Tm, Place)>,
    /// The bound expression of each `let` variable.
    bound: HashMap<Var, Tm>,
    out: Vec<String>,
}

impl Walk<'_> {
    fn visit(&mut self, t: Tm, at: Place) {
        if !self.seen.insert((t, at)) {
            return;
        }
        match self.terms.kind(t).clone() {
            Kind::Transition(x, r, s) => self.transition(x, r, s, at),
            Kind::Var(v) => {
                if let Some(e) = self.bound.get(&v).copied() {
                    self.visit(e, at);
                }
            }
            Kind::Let(x, e, b) => {
                self.bound.insert(x, e);
                self.visit(b, at);
            }
            Kind::If(c, a, b) => {
                let truth = |t| literal(self.schema, self.terms, t);
                let cond = match (truth(a), truth(b)) {
                    (_, Some(false)) | (Some(true), _) => at,
                    (Some(false), _) | (_, Some(true)) => at.negated(),
                    _ => at.both(),
                };
                self.visit(c, cond);
                self.visit(a, at);
                self.visit(b, at);
            }
            Kind::IsEmpty(s) => self.visit(s, at.negated()),
            Kind::Case { scrutinee, arms } => {
                self.visit(scrutinee, at.both());
                for CaseArm { body: a, .. } in arms {
                    self.visit(a, at);
                }
            }
            Kind::Agg { .. } | Kind::Group { .. } | Kind::Top { .. } => {
                for c in self.terms.children(t) {
                    self.visit(c, at.in_aggregate());
                }
            }
            // A normal form builds a value only to report it.
            Kind::Union(..)
            | Kind::For(..)
            | Kind::Exists(_)
            | Kind::Restrict(..)
            | Kind::Fix(..)
            | Kind::Singleton(_)
            | Kind::Record(_)
            | Kind::Ctor { .. } => {
                for c in self.terms.children(t) {
                    self.visit(c, at);
                }
            }
            Kind::Prim(..)
            | Kind::Const(_)
            | Kind::Field(..)
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Call { .. }
            | Kind::Caller
            | Kind::Key(_)
            | Kind::KeyOf(..)
            | Kind::Deref { .. }
            | Kind::Tag(_)
            | Kind::Try(_)
            | Kind::Rel(..)
            | Kind::EmptySet
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::Only(_)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(_)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Upsert { .. }
            | Kind::Rejects { .. }
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => {
                for c in self.terms.children(t) {
                    self.visit(c, at.both());
                }
            }
        }
    }

    /// Record a read of `x` of the constructors `s` of `r`, at `at`, when it is aggregated or
    /// negated.
    fn transition(&mut self, x: Transition, r: RelId, s: Option<CtorSet>, at: Place) {
        let which = match x {
            Transition::Inserted => "inserted",
            Transition::Deleted => "deleted",
            Transition::Prior => return,
        };
        let ctors = ctors_or_all(self.schema, r, &s);
        let place = if at.aggregated {
            "inside an aggregate"
        } else if at.down {
            "under negation"
        } else {
            return;
        };
        let why = format!(
            "`{which}({})` is read {place}",
            scope_name(self.schema, r, &ctors)
        );
        if !self.out.contains(&why) {
            self.out.push(why);
        }
    }
}

/// Returns the truth `t` always has when it is a constant: `false` for the empty set.
pub(super) fn literal(schema: &Schema, terms: &Terms, t: Tm) -> Option<bool> {
    let true_ = schema.engine_ctors().bool_true();
    let kind = terms.kind(t);
    if kind.is_empty_set() {
        return Some(false);
    }
    let (ctor, fields) = kind.as_ctor()?;
    (fields.is_empty() && matches!(terms.ty(t), Ty::Data { def, .. } if *def == true_.def()))
        .then_some(ctor == true_.index())
}

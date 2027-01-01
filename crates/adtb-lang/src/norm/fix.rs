use std::collections::{HashMap, HashSet};

use crate::kernel::{Form, Kind, Prim, Terms, Tm, TmMap, TmSet, Var};
use crate::schema::ctor;

/// Where a subterm of a `fix` body sits, for stratification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Pos {
    Positive,
    Condition,
    /// Not positive, for the reason given.
    Not(&'static str),
}

/// Returns an error naming the first binder of the `fix` at `t` that occurs in one of its bodies at a position that is not positive.
pub fn stratified(terms: &Terms, t: Tm) -> Result<(), String> {
    let Kind::Fix(binds, _) = terms.kind(t) else {
        return Ok(());
    };
    let xs: Vec<Var> = binds.iter().map(|(x, _)| *x).collect();
    let mut s = Strata {
        terms,
        xs: &xs,
        seen: HashSet::new(),
    };
    for (_, e) in binds {
        s.walk(*e, Pos::Positive)?;
    }
    Ok(())
}

struct Strata<'t> {
    terms: &'t Terms,
    xs: &'t [Var],
    seen: HashSet<(Tm, Pos)>,
}

impl Strata<'_> {
    fn walk(&mut self, t: Tm, pos: Pos) -> Result<(), String> {
        if !self.seen.insert((t, pos)) {
            return Ok(());
        }
        let terms = self.terms;
        let kind = terms.kind(t);
        if let Kind::Var(v) = kind {
            return match pos {
                Pos::Not(why) if self.xs.contains(v) => Err(format!(
                    "`{}` occurs in a body of its own `fix` at a position that is not positive ({why}); negation and aggregation reach only relations of a lower stratum",
                    terms.var_info(*v).name
                )),
                Pos::Positive | Pos::Condition | Pos::Not(_) => Ok(()),
            };
        }
        if let Some(operands) = self.operands(kind, pos) {
            return operands.into_iter().try_for_each(|(c, p)| self.walk(c, p));
        }
        let why = match (reason(terms, kind), pos) {
            (Some(why), _) | (None, Pos::Not(why)) => why,
            (None, Pos::Positive | Pos::Condition) => {
                if kind.is_exists() {
                    "an `exists` that is not a positive condition"
                } else if kind.is_branch() {
                    "a condition that is not positive"
                } else {
                    "a position that is not positive"
                }
            }
        };
        terms
            .children(t)
            .into_iter()
            .try_for_each(|c| self.walk(c, Pos::Not(why)))
    }

    /// Returns the position of each operand of `kind` at `pos`, or `None` when the form makes none
    /// of them positive or a positive condition there.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    fn operands(&self, kind: &Kind, pos: Pos) -> Option<Vec<(Tm, Pos)>> {
        let positive = pos == Pos::Positive;
        match kind {
            Kind::Union(a, b) | Kind::For(_, a, b) => positive.then(|| vec![(*a, pos), (*b, pos)]),
            Kind::If(c, a, b) => match pos {
                Pos::Positive => {
                    let cond = if self.terms.kind(*b).is_empty_set() {
                        Pos::Condition
                    } else {
                        Pos::Not("a condition whose `else` is not empty")
                    };
                    Some(vec![(*c, cond), (*a, pos), (*b, pos)])
                }
                Pos::Condition if self.is_bool(*b, false) || self.is_bool(*a, true) => {
                    Some(vec![(*c, pos), (*a, pos), (*b, pos)])
                }
                Pos::Condition | Pos::Not(_) => None,
            },
            Kind::Case { scrutinee, arms } => positive.then(|| {
                let mut ops = vec![(*scrutinee, Pos::Not("a scrutinee"))];
                ops.extend(arms.iter().map(|a| (a.body, pos)));
                ops
            }),
            Kind::Let(_, a, b) => {
                positive.then(|| vec![(*a, Pos::Not("the bound expression of a `let`")), (*b, pos)])
            }
            Kind::Fix(binds, body) => positive.then(|| {
                let mut ops: Vec<(Tm, Pos)> = binds.iter().map(|(_, e)| (*e, pos)).collect();
                ops.push((*body, pos));
                ops
            }),
            Kind::Restrict(x, _) => positive.then(|| vec![(*x, pos)]),
            Kind::Exists(x) => (pos == Pos::Condition).then(|| vec![(*x, Pos::Positive)]),
            Kind::Var(_)
            | Kind::Const(_)
            | Kind::Prim(..)
            | Kind::Record(_)
            | Kind::Field(..)
            | Kind::Ctor { .. }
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
            | Kind::Transition(..)
            | Kind::EmptySet
            | Kind::Singleton(_)
            | Kind::IsEmpty(_)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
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
            | Kind::Transact(..) => None,
        }
    }

    /// Returns whether `t`, a term of type `Bool`, is the literal `value`.
    fn is_bool(&self, t: Tm, value: bool) -> bool {
        self.terms.kind(t).as_ctor() == Some((ctor::bool(value), &[]))
    }
}

fn ctor_of(terms: &Terms, t: Tm) -> Option<u32> {
    terms.kind(t).as_ctor().map(|(c, _)| c)
}

/// Returns what makes the operands of `k` not positive, for the forms that are never positive.
fn reason(terms: &Terms, k: &Kind) -> Option<&'static str> {
    let not =
        |a, b| ctor_of(terms, a) == Some(ctor::FALSE) && ctor_of(terms, b) == Some(ctor::TRUE);
    [
        (k.is_empty_test(), "the argument of `empty`"),
        (
            k.as_if().is_some_and(|(_, a, b)| not(a, b)),
            "the operand of `not`",
        ),
        (k.is_agg(), "the range or body of an aggregate"),
        (k.is_group(), "the source or key of `group`"),
        (k.as_top().is_some(), "the source or key of `top`"),
        (
            k.built_fields().is_some(),
            "a field of a record or constructor value",
        ),
        (k.as_prim().is_some(), "an argument of a primitive"),
        (
            k.as_call().is_some() || k.is_lam() || k.is_app(),
            "a function body or argument",
        ),
    ]
    .into_iter()
    .find_map(|(is, why)| is.then_some(why))
}

/// How a value of a `fix` body depends on the relations of the `fix`'s own stratum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Taint {
    None,
    /// Computed from an element of such a relation.
    Derived,
    /// An element of such a relation itself.
    Elem,
}

/// Returns whether the `fix` at `t` is bounded: every value it adds is built from finitely many values present before it runs.
///
/// A construction counts only where its result can become an element of a relation of the stratum; one used only in a condition, a comparison or an aggregate key does not.
pub fn bounded(terms: &Terms, t: Tm) -> bool {
    let Kind::Fix(binds, _) = terms.kind(t) else {
        return true;
    };
    let mut b = Bounds {
        terms,
        vars: binds.iter().map(|(x, _)| (*x, Taint::Elem)).collect(),
        memo: TmMap::default(),
        origins: HashMap::new(),
        flowed: TmSet::default(),
        ok: true,
    };
    for (_, e) in binds {
        b.flow(*e);
    }
    b.ok
}

struct Bounds<'t> {
    terms: &'t Terms,
    vars: HashMap<Var, Taint>,
    memo: TmMap<Taint>,
    /// The terms a variable's value comes from: a `let`'s bound value, a generator's source, a scrutinee, an inner `fix`'s bodies.
    origins: HashMap<Var, Vec<Tm>>,
    flowed: TmSet,
    ok: bool,
}

impl Bounds<'_> {
    /// Returns the taint of the value of `t`, or of its elements when `t` is a set.
    fn taint(&mut self, t: Tm) -> Taint {
        if let Some(&r) = self.memo.get(&t) {
            return r;
        }
        let r = self.compute(t);
        self.memo.insert(t, r);
        r
    }

    fn compute(&mut self, t: Tm) -> Taint {
        let kind = self.terms.kind(t);
        if let Some(v) = kind.as_var() {
            return self.vars.get(&v).copied().unwrap_or(Taint::None);
        }
        if let Some((binds, _)) = kind.as_fix() {
            self.vars
                .extend(binds.iter().map(|&(x, _)| (x, Taint::Elem)));
        }
        let bound = kind.as_range().or(kind.as_let().map(|(x, e, _)| (x, e)));
        if let Some((x, s)) = bound {
            let ts = self.taint(s);
            self.vars.insert(x, ts);
        }
        let passed = match kind.form() {
            Form::One(x) | Form::For(_, _, x) | Form::Let(_, _, x) => Some(vec![x]),
            Form::Union(a, b) | Form::If(_, a, b) => Some(vec![a, b]),
            Form::Case(s, arms) => {
                let ts = self.taint(s);
                self.vars.extend(arms.iter().map(|a| (a.var, ts)));
                Some(arms.iter().map(|a| a.body).collect())
            }
            Form::Whole => kind.as_part().or(kind.as_only()).map(|x| vec![x]),
            Form::Empty | Form::LetBang(..) | Form::Block(..) => None,
        };
        let every = self.most(kind.children());
        passed.map_or(derived(every), |ts| self.most(ts))
    }

    fn most(&mut self, ts: Vec<Tm>) -> Taint {
        (ts.into_iter().map(|t| self.taint(t)).max()).unwrap_or(Taint::None)
    }

    /// Visit `t`, whose value or elements can become elements of a relation of the stratum, recording any construction over a tainted value.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    fn flow(&mut self, t: Tm) {
        if !self.flowed.insert(t) {
            return;
        }
        self.taint(t);
        let terms = self.terms;
        match terms.kind(t) {
            Kind::Var(v) => {
                for o in self.origins.get(v).cloned().unwrap_or_default() {
                    self.flow(o);
                }
            }
            Kind::Union(a, b) | Kind::If(_, a, b) => {
                self.flow(*a);
                self.flow(*b);
            }
            Kind::For(y, s, b) | Kind::Let(y, s, b) => {
                self.origins.insert(*y, vec![*s]);
                self.flow(*b);
            }
            Kind::Case { scrutinee, arms } => {
                for arm in arms {
                    self.origins.insert(arm.var, vec![*scrutinee]);
                    self.flow(arm.body);
                }
            }
            Kind::Singleton(x)
            | Kind::Restrict(x, _)
            | Kind::Only(x)
            | Kind::Field(x, _)
            | Kind::Key(x)
            | Kind::KeyOf(_, x)
            | Kind::Top { source: x, .. }
            | Kind::Present { source: x, .. }
            | Kind::At { body: x, .. } => self.flow(*x),
            Kind::Fix(binds, body) => {
                let bodies: Vec<Tm> = binds.iter().map(|(_, e)| *e).collect();
                for (x, _) in binds {
                    self.origins.insert(*x, bodies.clone());
                }
                for e in bodies {
                    self.flow(e);
                }
                self.flow(*body);
            }
            Kind::Record(fs) | Kind::Ctor { fields: fs, .. } => {
                for (_, f) in fs {
                    if self.taint(*f) == Taint::Elem {
                        self.ok = false;
                    }
                    self.flow(*f);
                }
            }
            Kind::Prim(p, xs) => {
                if constructing(p.clone()) && xs.iter().any(|x| self.taint(*x) != Taint::None) {
                    self.ok = false;
                }
            }
            Kind::Try(x) => {
                if self.taint(*x) == Taint::Elem {
                    self.ok = false;
                }
                self.flow(*x);
            }
            Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Call { .. }
            | Kind::AtApart { .. }
            | Kind::App(..)
            | Kind::Placeholder { .. } => {
                if self.taint(t) != Taint::None {
                    self.ok = false;
                }
            }
            Kind::Fresh(..) => self.ok = false,
            Kind::Const(_)
            | Kind::Lam(..)
            | Kind::Caller
            | Kind::Deref { .. }
            | Kind::Tag(_)
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::EmptySet
            | Kind::IsEmpty(_)
            | Kind::Exists(_)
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
            | Kind::Transact(..) => {}
        }
    }
}

fn derived(t: Taint) -> Taint {
    t.min(Taint::Derived)
}

/// Returns whether `p` may return a value that is none of its arguments and no part of one.
fn constructing(p: Prim) -> bool {
    use Prim::*;
    !matches!(
        p,
        Eq | Ne
            | Lt
            | Le
            | Gt
            | Ge
            | StartsWith
            | EndsWith
            | Contains
            | Matches
            | Overlaps
            | Covers
            | Start
            | End
            | Unwrap
            | KeyValue
    )
}

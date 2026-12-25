use std::collections::HashMap;

use crate::kernel::{Agg, CaseArm, Form, Kind, Search, Terms, Tm, Var};

/// Returns an error when the `sum` or `avg` at `t` ranges over a comprehension whose `select` may merge equal values of distinct bindings.
pub fn ranges_over_bindings(terms: &Terms, t: Tm) -> Result<(), String> {
    let Kind::Agg { op, source, .. } = terms.kind(t) else {
        return Ok(());
    };
    let name = match op {
        Agg::Sum => "sum",
        Agg::Avg => "avg",
        _ => return Ok(()),
    };
    let mut k = Keyed {
        terms,
        chain: Vec::new(),
        alias: HashMap::new(),
        selected: HashMap::new(),
    };
    if k.merges(*source) {
        return Err(format!(
            "`{name}` ranges over rows, not over values a `select` may have merged; range over the rows and aggregate the field"
        ));
    }
    Ok(())
}

/// What [`Keyed::selects`] is asked: the term, whether of its bindings, and the chain.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Asked {
    term: Tm,
    bindings: bool,
    chain: Chain,
}

struct Keyed<'t> {
    terms: &'t Terms,
    /// The generators enclosing the current position.
    chain: Chain,
    /// Arm variables standing for the generator variable their `case` scrutinises.
    alias: HashMap<Var, Var>,
    /// The result of [`Keyed::selects`] by what it was asked.
    selected: HashMap<Asked, bool>,
}

/// Generators, each with whether its source has distinct elements.
type Chain = Vec<(Var, bool)>;

impl Keyed<'_> {
    /// Returns whether `t` is a comprehension whose `select` is neither key-preserving nor the record of its bindings.
    fn merges(&mut self, t: Tm) -> bool {
        let terms = self.terms;
        terms.search(t, |t| {
            let kind = terms.kind(t);
            if kind.is_for() && !self.selects(t, true) {
                Search::Found
            } else {
                Search::Into(sources(kind))
            }
        })
    }

    /// Returns whether no two distinct elements behind `t` were merged into one by a `select`.
    fn distinct(&mut self, t: Tm) -> bool {
        let terms = self.terms;
        !terms.search(t, |t| {
            let kind = terms.kind(t);
            if !kind.is_for() {
                return Search::Into(sources(kind));
            }
            let saved = std::mem::take(&mut self.chain);
            let r = self.selects(t, false);
            self.chain = saved;
            if r {
                Search::Into(Vec::new())
            } else {
                Search::Found
            }
        })
    }

    /// Returns whether every element `t` yields is the variable of a generator over distinct elements, or, when `bindings`, the record of every generator's variable.
    fn selects(&mut self, t: Tm, bindings: bool) -> bool {
        let key = Asked {
            term: t,
            bindings,
            chain: self.chain.clone(),
        };
        if let Some(&r) = self.selected.get(&key) {
            return r;
        }
        let r = self.select(t, bindings);
        self.selected.insert(key, r);
        r
    }

    fn select(&mut self, t: Tm, bindings: bool) -> bool {
        match self.terms.kind(t).form() {
            Form::For(y, s, b) => {
                let keyed = self.distinct(s);
                self.chain.push((y, keyed));
                let r = self.selects(b, bindings);
                self.chain.pop();
                r
            }
            Form::If(_, a, b) | Form::Union(a, b) => {
                self.selects(a, bindings) && self.selects(b, bindings)
            }
            Form::Case(scrutinee, arms) => {
                let s = self.terms.kind(scrutinee).as_var().map(|v| self.resolve(v));
                arms.iter().all(
                    |CaseArm {
                         var: v, body: e, ..
                     }| {
                        if let Some(s) = s {
                            self.alias.insert(*v, s);
                        }
                        self.selects(*e, bindings)
                    },
                )
            }
            Form::Let(_, _, b) => self.selects(b, bindings),
            Form::Empty => true,
            Form::One(e) => {
                let k = self.terms.kind(e);
                if let Some(v) = k.as_var() {
                    let v = self.resolve(v);
                    self.chain.iter().any(|(x, keyed)| *x == v && *keyed)
                } else if let Some(fs) = k.as_record().filter(|_| bindings) {
                    let vars: Vec<Var> = fs
                        .iter()
                        .filter_map(|(_, f)| self.terms.kind(*f).as_var().map(|v| self.resolve(v)))
                        .collect();
                    !self.chain.is_empty() && self.chain.iter().all(|(x, _)| vars.contains(x))
                } else {
                    false
                }
            }
            Form::LetBang(..) | Form::Block(..) | Form::Whole => false,
        }
    }

    fn resolve(&self, mut v: Var) -> Var {
        while let Some(s) = self.alias.get(&v) {
            v = *s;
        }
        v
    }
}

/// Returns the sets whose elements a set of kind `kind` holds, outside a comprehension.
#[deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]
fn sources(kind: &Kind) -> Vec<Tm> {
    match kind {
        Kind::Union(a, b) | Kind::If(_, a, b) => vec![*a, *b],
        Kind::Case { arms, .. } => arms.iter().map(|a| a.body).collect(),
        Kind::Let(_, _, b)
        | Kind::Restrict(b, _)
        | Kind::Top { source: b, .. }
        | Kind::At { body: b, .. }
        | Kind::Present { source: b, .. }
        | Kind::Fix(_, b) => vec![*b],
        Kind::Var(_)
        | Kind::AtApart { .. }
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
        | Kind::For(..)
        | Kind::IsEmpty(_)
        | Kind::Exists(_)
        | Kind::Agg { .. }
        | Kind::Group { .. }
        | Kind::Fresh(..)
        | Kind::Placeholder { .. }
        | Kind::Only(_)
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
        | Kind::Transact(..) => Vec::new(),
    }
}

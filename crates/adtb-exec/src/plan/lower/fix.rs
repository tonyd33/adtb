//! Planning fixpoints, by their deltas where each step is a generator or a branch.

use adtb_lang::kernel::{CaseArm, Form, Kind, Tm, Var};
use adtb_lang::types::Ty;

use super::super::{Error, Eval, Fix, FixBind};
use super::Planner;

impl Planner<'_> {
    pub(super) fn fix(&mut self, t: Tm, binds: &[(Var, Tm)], body: Tm) -> Result<Eval, Error> {
        let xs: Vec<Var> = binds.iter().map(|(x, _)| *x).collect();
        let deltas: Vec<(Var, Var)> = binds
            .iter()
            .map(|(x, _)| {
                let ty = self.t.var_info(*x).ty.clone();
                (*x, self.fresh("%delta", ty))
            })
            .collect();
        let mut steps = Vec::new();
        if self.rw.semi_naive {
            for (_, e) in binds {
                steps.push(self.delta(*e, &xs, &deltas));
            }
        }
        let semi = self.rw.semi_naive && steps.iter().all(Option::is_some);
        let mut out = Vec::new();
        for (i, (x, e)) in binds.iter().enumerate() {
            let step = if semi {
                Some(self.eval(steps[i].expect("every step exists"))?)
            } else {
                None
            };
            out.push(FixBind {
                var: *x,
                body: self.eval(*e)?,
                delta: deltas[i].1,
                step,
            });
        }
        Ok(Eval::Fix(Box::new(Fix {
            binds: out,
            body: self.eval(body)?,
            term: t,
        })))
    }

    /// Returns a set term holding every element `e` gains when the variables `xs` gain their deltas, over the grown variables, or `None` when an occurrence of them is not a generator or a branch.
    fn delta(&mut self, e: Tm, xs: &[Var], deltas: &[(Var, Var)]) -> Option<Tm> {
        let ty = self.ty(e);
        if !self.mentions(e, xs) {
            return Some(self.empty(ty));
        }
        let union = |p: &mut Self, a: Tm, b: Tm| {
            if p.is_empty_set(a) {
                b
            } else if p.is_empty_set(b) {
                a
            } else {
                p.b().union(a, b, ty.clone())
            }
        };
        let kind = self.kind(e);
        match kind.form() {
            Form::Union(a, b) => {
                let a = self.delta(a, xs, deltas)?;
                let b = self.delta(b, xs, deltas)?;
                Some(union(self, a, b))
            }
            Form::For(y, s, b) => {
                let ds = self.delta(s, xs, deltas)?;
                let db = self.delta(b, xs, deltas)?;
                let left = if self.is_empty_set(ds) {
                    ds
                } else {
                    self.b().for_(y, ds, b, ty.clone())
                };
                let right = if self.is_empty_set(db) {
                    db
                } else {
                    self.b().for_(y, s, db, ty.clone())
                };
                Some(union(self, left, right))
            }
            Form::If(c, a, b) if !self.mentions(c, xs) => {
                let a = self.delta(a, xs, deltas)?;
                let b = self.delta(b, xs, deltas)?;
                Some(self.b().if_(c, a, b, ty))
            }
            Form::Case(scrutinee, arms) if !self.mentions(scrutinee, xs) => {
                let mut out = Vec::new();
                for &CaseArm {
                    ctor: c,
                    var: v,
                    body: a,
                } in arms
                {
                    out.push(CaseArm {
                        ctor: c,
                        var: v,
                        body: self.delta(a, xs, deltas)?,
                    });
                }
                Some(self.b().case(scrutinee, out, ty))
            }
            Form::Let(y, a, b) if !self.mentions(a, xs) => {
                let b = self.delta(b, xs, deltas)?;
                Some(self.b().let_(y, a, b, ty))
            }
            Form::If(..)
            | Form::Case(..)
            | Form::Let(..)
            | Form::Empty
            | Form::One(_)
            | Form::LetBang(..)
            | Form::Block(..) => None,
            Form::Whole => self.delta_whole(&kind, xs, deltas, ty),
        }
    }

    /// Returns [`Self::delta`] of a term of [`Form::Whole`]: a variable's delta, a restriction of
    /// its set's or a fixpoint's whose bindings read none of `xs`.
    fn delta_whole(
        &mut self,
        kind: &Kind,
        xs: &[Var],
        deltas: &[(Var, Var)],
        ty: Ty,
    ) -> Option<Tm> {
        if let Some(v) = kind.as_var() {
            let d = deltas.iter().find(|(x, _)| *x == v)?.1;
            return Some(self.var_tm(d));
        }
        if let Some((a, s)) = kind.as_restrict() {
            let a = self.delta(a, xs, deltas)?;
            return Some(self.b().restrict(a, s.clone()));
        }
        let (inner, b) = kind.as_fix()?;
        if inner.iter().any(|(_, x)| self.mentions(*x, xs)) {
            return None;
        }
        let b = self.delta(b, xs, deltas)?;
        Some(self.b().fix(inner.to_vec(), b, ty))
    }
}

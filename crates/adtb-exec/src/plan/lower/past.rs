//! Planning reads of the past.

use std::collections::HashSet;
use std::sync::Arc;

use adtb_lang::capability::RootKind;
use adtb_lang::kernel::{Agg, Apart, Kind, StatedVersion, Tm};
use adtb_lang::types::{RelId, RelRef, Ty};

use super::super::{AtRead, Broken, Catalog, Error, Eval, Options, Pasts, TypedPlan};
use super::{Input, Planner, plan_in, wrap_eval};

impl Planner<'_> {
    /// Returns `t`, a fold over a read of the past whose body reads nothing, planned as that read
    /// of the fold over the read's body.
    pub(super) fn folded_in_the_past(&mut self, t: Tm) -> Option<Result<Eval, Error>> {
        let kind = self.kind(t);
        let (source, parts) = if let Kind::Agg {
            op, source, body, ..
        } = kind
            && !matches!(op, Agg::User(_))
        {
            (source, vec![body])
        } else if let Kind::Exists(s) | Kind::IsEmpty(s) = kind {
            (s, Vec::new())
        } else {
            return None;
        };
        let Kind::At {
            instant,
            point,
            pins,
            body,
        } = self.kind(source)
        else {
            return None;
        };
        if self.past || !parts.into_iter().all(|p| self.scalar(p)) {
            return None;
        }
        let new: Vec<Tm> = self
            .t
            .children(t)
            .into_iter()
            .map(|c| if c == source { body } else { c })
            .collect();
        let folded = self.b().rebuild_kept(t, &new);
        Some(self.at(instant, point, pins, folded))
    }

    /// Returns the read of `body` at the state `point` names, planned apart from every query
    /// that holds it.
    pub(super) fn at(
        &mut self,
        instant: bool,
        point: Tm,
        pins: Option<StatedVersion>,
        body: Tm,
    ) -> Result<Eval, Error> {
        if self.bounded {
            return Err(Error::Outside("at"));
        }
        if self.past {
            return Err(Error::NotAQuery("a read of the past inside another"));
        }
        let (lets, point) = self.lift_eval(point)?;
        let outer = std::mem::take(&mut self.outer);
        self.past = true;
        let body = self.eval(body);
        self.past = false;
        self.outer = outer;
        let body = body?;
        let at = AtRead {
            instant,
            point,
            pins: pins.map(|v| v.number()),
            body,
        };
        Ok(wrap_eval(lets, Eval::At(Box::new(at))))
    }

    /// Returns the read of `body`, typed at its own version, at the state `point` names, its
    /// body planned apart over the schema and normal program of that version and a view of the
    /// catalog as that schema names it, and each of its free variables bound to the value of the
    /// arg at its position.
    pub(super) fn apart(
        &mut self,
        instant: bool,
        point: Tm,
        body: &Apart,
        args: &[Tm],
    ) -> Result<Eval, Error> {
        if self.bounded {
            return Err(Error::Outside("at"));
        }
        if self.past {
            return Err(Error::NotAQuery("a read of the past inside another"));
        }
        let (mut lets, point) = self.lift_eval(point)?;
        let mut bound = Vec::with_capacity(args.len());
        for (&v, &a) in body.frees().iter().zip(args) {
            let (more, a) = self.lift_eval(a)?;
            lets.extend(more);
            bound.push((v, a));
        }
        let normal =
            (self.pasts.program(body.version())).ok_or(Broken::Unprogrammed(body.version()))?;
        let schema = Arc::clone(body.schema());
        let catalog = Arc::new(self.catalog.viewed(self.schema, &schema));
        if let Some(r) = unstored(body, &catalog) {
            let rel = schema.relation(r);
            let module = &schema.module(rel.module).name;
            return Err(Error::Unstored {
                version: body.version(),
                rel: format!("{module}::{}", rel.name),
            });
        }
        let input = Input {
            schema: &schema,
            normal,
            pasts: Pasts::default(),
            catalog: &catalog,
            terms: body.terms(),
            roots: &[body.body()],
            kind: RootKind::AtBody,
            past: true,
        };
        let options = Options { rewrites: self.rw };
        let [plan] =
            <[_; 1]>::try_from(plan_in(&input, options, false)).expect("one plan per root");
        let at = AtRead {
            instant,
            point,
            pins: Some(body.version()),
            body: Eval::Typed(Box::new(TypedPlan {
                plan: plan?,
                schema,
                catalog,
                args: bound,
            })),
        };
        Ok(wrap_eval(lets, Eval::At(Box::new(at))))
    }
}

/// Returns a relation `body` reads, by its relation variable or through a key, that `catalog`
/// does not describe.
fn unstored(body: &Apart, catalog: &Catalog) -> Option<RelId> {
    let terms = body.terms();
    let mut seen = HashSet::new();
    let mut todo = vec![body.body()];
    while let Some(t) = todo.pop() {
        if !seen.insert(t) {
            continue;
        }
        let kind = terms.kind(t);
        let read = if let Kind::Rel(r, _) = kind {
            Some(*r)
        } else if let Kind::Deref { key, .. } = kind
            && let Ty::Key {
                rel: RelRef::Declared(r),
                ..
            } = terms.ty(*key)
        {
            Some(*r)
        } else {
            None
        };
        if let Some(r) = read.filter(|r| !catalog.relations().contains_key(r)) {
            return Some(r);
        }
        todo.extend(terms.children(t));
    }
    None
}

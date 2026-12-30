use std::collections::HashMap;
use std::sync::Arc;

use adtb_lang::kernel::{CaseArm, IndexFieldAt, Kind, PathStep, Prim, Tm, Var};
use adtb_lang::limit::{self, Pass};
use adtb_lang::textual::key_names;
use adtb_lang::types::{CtorSet, Fields, RelId, RelRef, Ty};

use super::movable::{After, EqualSides};
use super::{
    Access, BuildKey, EqualKey, Fixed, Fixes, HEAP_ROWS, IndexProbe, Limit, Movable, Moved,
    PLAN_NODES, PROBE_COST, PROBE_ROWS, Planner, QueryCx, Scope, Slot, Span, chain, erase,
    is_nothing, nothing, prepend, union,
};
use crate::plan::catalog::Entering;
use crate::plan::{
    Broken, Build, BuildId, Chain, Element, End, Error, Lookup, Pipeline, RangeBound, Route,
    Source, Spine, Step,
};

/// The rows `var` of the constructors `ctors` of relation `rel`.
#[derive(Clone, Copy)]
pub(super) struct Rows<'a> {
    pub(super) rel: RelId,
    pub(super) ctors: &'a CtorSet,
    pub(super) var: Var,
}

/// The chain of one constructor of a read, which holds for each other one, and how many steps
/// planned it.
struct Same {
    chain: Arc<Chain>,
    steps: usize,
}

/// The conditions `conds` in order, then `rest`, over the rows a probe binds.
#[derive(Clone, Copy)]
struct Then<'a> {
    conds: &'a [Tm],
    rest: Tm,
}

/// What a join runs around its probe: the steps before it, the conditions the probe may take over,
/// and what follows those it leaves.
struct Around<'a> {
    pre: Vec<Step>,
    prefix: &'a Movable,
    rest: Tm,
}

/// Returns the rows a build of the constructors `ctors` is expected to keep past `filters`.
fn kept_rows(ctors: &CtorSet, filters: &[(Slot, Moved)]) -> f64 {
    ctors.len() as f64 * HEAP_ROWS * 0.5f64.powi(filters.len() as i32)
}

impl Planner<'_> {
    /// Returns the lookup computing `deref`, a dereference of `key` admitting `admits`.
    pub(super) fn lookup(
        &mut self,
        deref: Tm,
        key: Tm,
        admits: &Option<CtorSet>,
    ) -> Result<Lookup, Error> {
        let Ty::Key {
            rel: RelRef::Declared(rel),
            ..
        } = self.ty(key)
        else {
            return Err(Broken::DerefNotKey.into());
        };
        let ctors = self.ctors_of(rel, admits);
        let desc = self.catalog.relation(rel);
        Ok(Lookup {
            index: desc.key_index,
            key: self
                .key_values(rel, key)
                .into_iter()
                .map(|(_, k)| k)
                .collect(),
            routes: ctors
                .iter()
                .map(|c| (*c, self.catalog.heap(rel, *c)))
                .collect(),
            deref,
        })
    }

    /// Returns the value of each key field of `rel` in the key `k`.
    fn key_values(&mut self, rel: RelId, k: Tm) -> Vec<(String, Tm)> {
        let r = self.schema.relation(rel);
        let def = self.schema.ty(r.elem_def);
        let args = match &r.elem {
            Ty::Data { args, .. } => args.clone(),
            _ => Vec::new(),
        };
        let field_ty = |f: &str| {
            def.field_named(0, f)
                .unwrap_or_else(|| panic!("key field `{f}` is a field of the relation's rows"))
                .ty
                .subst(&args)
        };
        match r.key.as_slice() {
            [f] if self.schema.self_key(rel, f) => {
                vec![(f.clone(), k)]
            }
            [f] => {
                let ty = field_ty(f);
                vec![(f.clone(), self.b().prim(Prim::KeyValue, vec![k], ty))]
            }
            fs => {
                let tys: Fields = key_names(self.schema, rel)
                    .into_iter()
                    .map(|f| {
                        let ty = field_ty(&f);
                        (f, ty)
                    })
                    .collect();
                let rec = self.b().prim(Prim::KeyValue, vec![k], Ty::Record(tys));
                fs.iter()
                    .map(|f| (f.clone(), self.b().field(rec, f.clone())))
                    .collect()
            }
        }
    }

    /// Returns what of a row `x` of `rel` condition `c` fixes, each with its value, when `c` is an
    /// equality whose other side mentions neither `x` nor a variable of `arms`, each the value at
    /// a path from `x`.
    fn equality(
        &mut self,
        rel: RelId,
        c: &Moved,
        x: Var,
        arms: &HashMap<Var, Vec<PathStep>>,
    ) -> Option<Fixes> {
        let Kind::Prim(Prim::Eq, args) = self.moved_kind(c) else {
            return None;
        };
        let [a, b] = args[..] else { return None };
        if erase(&self.ty(a)) != erase(&self.ty(b)) {
            return None;
        }
        let bound: Vec<Var> = std::iter::once(x).chain(arms.keys().copied()).collect();
        for (this, other) in [(a, b), (b, a)] {
            if self.mentions(other, &bound) || !self.mentions(this, &bound) {
                continue;
            }
            if let Kind::Key(row) = self.kind(this)
                && self.t.kind(row).as_var() == Some(x)
            {
                let mut fixes = Vec::new();
                for (f, v) in self.key_values(rel, other) {
                    fixes.push((Fixed::field(f, v), self.part(c, v)?));
                }
                return Some(fixes);
            }
            let path = self.path_of(this, x, arms).filter(|p| !p.is_empty());
            return Some(vec![(Fixed { path, term: this }, self.part(c, other)?)]);
        }
        None
    }

    /// Returns the path from `x` that `t` reads, each variable of `arms` standing for the value at
    /// its path.
    fn path_of(&self, t: Tm, x: Var, arms: &HashMap<Var, Vec<PathStep>>) -> Option<Vec<PathStep>> {
        let k = self.t.kind(t);
        if let Some(v) = k.as_var() {
            return if v == x {
                Some(Vec::new())
            } else {
                arms.get(&v).cloned()
            };
        }
        let (row, f) = k.as_field()?;
        let mut p = self.path_of(row, x, arms)?;
        p.push(PathStep::Field(f.to_owned()));
        Some(p)
    }

    /// Add to `out` what of row `x` of `rel` every result of set term `t` needs fixed: under a
    /// case over a path from `x` with one arm that is not empty, the total conditions guarding
    /// that arm's results, and so on inside it, and inside the source of a comprehension over
    /// such a case.
    fn arm_equalities(
        &mut self,
        rel: RelId,
        t: After,
        x: Var,
        arms: &mut HashMap<Var, Vec<PathStep>>,
        out: &mut Fixes,
    ) {
        let Kind::Case {
            scrutinee,
            arms: cases,
        } = self.first_kind(&t)
        else {
            return;
        };
        let Some(body) = self.live_arm(scrutinee, &cases, x, arms, Planner::is_empty_set) else {
            return;
        };
        let (conds, rest) = self.peel(body);
        let prefix = self.total_prefix(&conds);
        for (_, cond) in prefix.iter() {
            self.cond_equalities(rel, cond, x, arms, out);
        }
        if let Some(rest) = prefix.after(rest) {
            self.arm_equalities(rel, rest, x, arms, out);
        }
    }

    /// Add to `out` what of row `x` of `rel` condition `c` needs fixed to hold: an equality, the
    /// conjuncts of a conjunction, or under a case over a path from `x` with one arm that is not
    /// false, what that arm needs.
    fn cond_equalities(
        &mut self,
        rel: RelId,
        c: Moved,
        x: Var,
        arms: &mut HashMap<Var, Vec<PathStep>>,
        out: &mut Fixes,
    ) {
        if let Some(pairs) = self.equality(rel, &c, x, arms) {
            out.extend(pairs);
            return;
        }
        let Kind::Case {
            scrutinee,
            arms: cases,
        } = self.moved_kind(&c)
        else {
            return;
        };
        let false_arm = |p: &Self, a: Tm| p.literal(a) == Some(false);
        let Some(body) = self.live_arm(scrutinee, &cases, x, arms, false_arm) else {
            return;
        };
        let from = out.len();
        let mut conjuncts = Vec::new();
        self.conjuncts(body, &mut conjuncts);
        for d in conjuncts {
            if let Some(d) = self.part(&c, d) {
                self.cond_equalities(rel, d, x, arms, out);
            }
        }
        if let Some(path) = self.path_of(scrutinee, x, arms)
            && let Some(at) = self.arm_ctor(&cases, false_arm)
        {
            self.whole_ctor(&c, scrutinee, &path, at, from, out);
        }
    }

    /// Returns the body of the one arm of `cases` of a case over `scrutinee`, a path from `x`,
    /// that `dead` does not hold of, binding its variable in `arms` to the path through its
    /// constructor.
    fn live_arm(
        &self,
        scrutinee: Tm,
        cases: &[CaseArm<Tm>],
        x: Var,
        arms: &mut HashMap<Var, Vec<PathStep>>,
        dead: impl Fn(&Self, Tm) -> bool,
    ) -> Option<Tm> {
        let mut path = self.path_of(scrutinee, x, arms).filter(|p| !p.is_empty())?;
        let live: Vec<&CaseArm<Tm>> = cases.iter().filter(|a| !dead(self, a.body)).collect();
        let [
            CaseArm {
                ctor: c,
                var: v,
                body,
            },
        ] = live[..]
        else {
            return None;
        };
        path.push(PathStep::Ctor(*c));
        arms.insert(*v, path);
        Some(*body)
    }

    /// Returns whether `fixed`, of a row `x` of `rel`, is key element `e` of one of its indexes.
    fn is_element(&self, rel: RelId, x: Var, e: &Element, fixed: &Fixed) -> bool {
        match e {
            Element::Field(f) => {
                matches!(fixed.path.as_deref(), Some([PathStep::Field(g)]) if g == f)
            }
            Element::Derived { index, element } | Element::Through { index, element } => {
                let (x0, f) = &self.normal.index_fields()[&IndexFieldAt {
                    of: rel,
                    index: *index,
                    field: *element,
                }];
                if !f.path.is_empty() {
                    return fixed.path.as_ref() == Some(&f.path);
                }
                let mut vars = HashMap::from([(*x0, x)]);
                self.same_term(fixed.term, f.value, &mut vars)
            }
        }
    }

    /// Returns whether term `a` of the plan's arena is term `b` of the normal program's, each
    /// variable of `b` renamed by `vars` or bound alike in both.
    fn same_term(&self, a: Tm, b: Tm, vars: &mut HashMap<Var, Var>) -> bool {
        let from = self.normal.terms();
        let (ca, cb) = (self.t.children(a), from.children(b));
        if ca.len() != cb.len() || erase(self.t.ty(a)) != erase(from.ty(b)) {
            return false;
        }
        let zeros = vec![Tm(0); ca.len()];
        let ka = self.t.kind(a).with_children(&zeros);
        let kb = from.kind(b).with_children(&zeros);
        let (mut va, mut vb) = (Vec::new(), Vec::new());
        ka.with_vars(&mut |v| {
            va.push(v);
            v
        });
        kb.with_vars(&mut |v| {
            vb.push(v);
            v
        });
        if va.len() != vb.len() {
            return false;
        }
        for (u, w) in vb.iter().zip(&va) {
            if *vars.entry(*u).or_insert(*w) != *w {
                return false;
            }
        }
        if kb.with_vars(&mut |v| vars[&v]) != ka {
            return false;
        }
        ca.into_iter()
            .zip(cb)
            .all(|(x, y)| self.same_term(x, y, vars))
    }

    /// Returns the best index of the relation of `rows` covering its constructors whose elements
    /// the conditions of `prefix`, or the arms of `rest` as [`Planner::arm_equalities`] reads
    /// them, fix for its row.
    pub(super) fn index_for(
        &mut self,
        rows: Rows<'_>,
        prefix: &Movable,
        rest: Tm,
    ) -> Option<IndexProbe> {
        let Rows { rel, ctors, var: x } = rows;
        if self.past {
            return None;
        }
        let mut fixed: Vec<(Option<Slot>, Fixes)> = Vec::new();
        let (mut in_arms, mut through) = (Vec::new(), Vec::new());
        for (slot, c) in prefix.iter() {
            match self.equality(rel, &c, x, &HashMap::new()) {
                Some(pairs) => fixed.push((Some(slot), pairs)),
                None => {
                    let mut arms = HashMap::new();
                    self.cond_equalities(rel, c, x, &mut arms, &mut in_arms);
                    through.extend(arms.into_values());
                }
            }
        }
        if let Some(rest) = prefix.after(rest) {
            let mut arms = HashMap::new();
            self.arm_equalities(rel, rest, x, &mut arms, &mut in_arms);
            through.extend(arms.into_values());
        }
        if !in_arms.is_empty() {
            fixed.push((None, in_arms));
        }
        let limits: Vec<Limit> = if self.rw.range_probe && !self.bounded {
            prefix
                .iter()
                .filter_map(|(_, c)| self.comparison(c, x))
                .collect()
        } else {
            Vec::new()
        };
        if fixed.is_empty() && limits.is_empty() {
            return None;
        }
        let mut best: Option<((bool, usize, bool), IndexProbe)> = None;
        for desc in &self.catalog.relation(rel).indexes {
            let Some(entering) = desc.entering(ctors, |index, field| {
                let at = IndexFieldAt {
                    of: rel,
                    index,
                    field,
                };
                let path = &self.normal.index_fields()[&at].1.path;
                (path.iter().rposition(|s| matches!(s, PathStep::Ctor(_))))
                    .is_some_and(|k| through.iter().any(|p| p.starts_with(&path[..=k])))
            }) else {
                continue;
            };
            let index = entering.desc();
            let mut key = Vec::new();
            for e in &index.elements {
                let found = fixed
                    .iter()
                    .flat_map(|(_, ps)| ps)
                    .find(|(f, _)| self.is_element(rel, x, e, f));
                match found {
                    Some((_, v)) => key.push(v.clone()),
                    None => break,
                }
            }
            let full = key.len() == index.elements.len();
            let range = match index.elements.get(key.len()) {
                Some(Element::Field(f)) if index.ordered => {
                    let bound = |below: bool| {
                        limits
                            .iter()
                            .find(|l| l.field == *f && l.from_below == below)
                            .map(|l| l.bound)
                    };
                    let span = Span {
                        lo: bound(true),
                        hi: bound(false),
                    };
                    (span.lo.is_some() || span.hi.is_some()).then_some(span)
                }
                _ => None,
            };
            if (key.is_empty() && range.is_none()) || (!full && !index.ordered) {
                continue;
            }
            let covered = &index.elements[..key.len()];
            let used = fixed
                .iter()
                .filter(|(_, ps)| {
                    ps.iter().all(|(f, v)| {
                        covered.iter().zip(&key).any(|(e, k)| {
                            matches!(e, Element::Field(_))
                                && self.is_element(rel, x, e, f)
                                && k == v
                        })
                    })
                })
                .filter_map(|(i, _)| *i)
                .collect();
            let rank = (full && index.unique, key.len(), range.is_some());
            if best.as_ref().is_none_or(|b| rank > b.0) {
                let probe = IndexProbe {
                    index: entering,
                    key,
                    range,
                    used,
                };
                best = Some((rank, probe));
            }
        }
        best.map(|(_, p)| p)
    }

    /// Returns the bound comparison `c` puts on a field of row `x`, when it compares the field with
    /// a term of the same type that does not mention `x`.
    fn comparison(&mut self, c: Moved, x: Var) -> Option<Limit> {
        let Kind::Prim(op, args) = self.moved_kind(&c) else {
            return None;
        };
        let (below, inclusive) = match op {
            Prim::Gt => (true, false),
            Prim::Ge => (true, true),
            Prim::Lt => (false, false),
            Prim::Le => (false, true),
            _ => return None,
        };
        let [a, b] = args[..] else { return None };
        if erase(&self.ty(a)) != erase(&self.ty(b)) {
            return None;
        }
        for (this, other, below) in [(a, b, below), (b, a, !below)] {
            if let Kind::Field(row, f) = self.kind(this)
                && self.t.kind(row).as_var() == Some(x)
                && !self.mentions(other, &[x])
            {
                let bound = RangeBound {
                    value: self.part(&c, other)?.place(),
                    inclusive,
                };
                return Some(Limit {
                    field: f,
                    from_below: below,
                    bound,
                });
            }
        }
        None
    }

    /// Returns the refusal of a read of `rows` under `prefix` that no index probe reaches.
    fn unbounded(&mut self, rows: Rows<'_>, prefix: &Movable) -> Error {
        let Rows { rel, ctors, var: x } = rows;
        let mut fields: Vec<String> = Vec::new();
        for (_, c) in prefix.iter() {
            for (f, _) in self
                .equality(rel, &c, x, &HashMap::new())
                .unwrap_or_default()
            {
                if let Some([PathStep::Field(f)]) = f.path.as_deref()
                    && !fields.contains(f)
                {
                    fields.push(f.clone());
                }
            }
        }
        Error::Unbounded {
            rel,
            ctors: ctors.clone(),
            fields,
        }
    }

    /// Returns the pipelines reading `rows` at the start of a query, then `body`.
    pub(super) fn scan(
        &mut self,
        rows: Rows<'_>,
        body: Tm,
        q: &mut QueryCx,
        sc: &Scope,
    ) -> Result<Spine, Error> {
        let Rows {
            rel: r,
            ctors,
            var: x,
        } = rows;
        let (conds, rest) = self.pulled(body);
        let prefix = self.total_prefix(&conds);
        if self.rw.index_scan
            && let Some(probe) = self.index_for(rows, &prefix, rest)
        {
            let n = if probe.unique() { 1.0 } else { PROBE_ROWS };
            let IndexProbe {
                index,
                key,
                range,
                used,
            } = probe;
            let left = prefix.without(&used)?;
            let then = Then { conds: &left, rest };
            let routes = self.routes(rows, &index.desc().ctors, then, q, &sc.clone().times(n))?;
            let key = key.into_iter().map(Moved::place).collect();
            let ends = self.index_ends(&index, key, range, x, routes);
            return Ok(union(
                ends.into_iter()
                    .map(|end| {
                        Spine::Pipeline(Pipeline {
                            source: Source::Unit,
                            chain: chain(Vec::new(), end),
                        })
                    })
                    .collect(),
            ));
        }
        let heaps = if self.rw.prune {
            ctors.clone()
        } else {
            self.all_ctors(r)
        };
        let (mut out, mut same) = (Vec::new(), None);
        for c in heaps {
            let inner = sc.bind_known(x, Some(c)).times(HEAP_ROWS);
            let ch = if ctors.contains(&c) {
                let then = Then {
                    conds: &conds,
                    rest,
                };
                Arc::unwrap_or_clone(self.of_ctor(x, then, q, &inner, &mut same)?)
            } else {
                nothing()
            };
            if self.rw.prune && is_nothing(&ch) {
                continue;
            }
            out.push(Spine::Pipeline(Pipeline {
                source: Source::Scan {
                    heap: self.catalog.heap(r, c),
                    ctor: c,
                    var: x,
                },
                chain: ch,
            }));
        }
        Ok(union(out))
    }

    /// Returns the chain of `then` where `sc` fixes the constructor of the row `x`: `same`,
    /// that of another constructor, once planning it has asked nothing of which one it was.
    fn of_ctor(
        &mut self,
        x: Var,
        then: Then<'_>,
        q: &mut QueryCx,
        sc: &Scope,
        same: &mut Option<Same>,
    ) -> Result<Arc<Chain>, Error> {
        if let Some(Same { chain, steps }) = same {
            // The plan holds one chain for them all, its program one for each.
            limit::charge(Pass::Plan, (PLAN_NODES - 1) * *steps).map_err(Error::Spent)?;
            self.steps += *steps;
            return Ok(chain.clone());
        }
        self.decided.remove(&x);
        let before = self.steps;
        let chain = Arc::new(self.filtered(then.conds, then.rest, q, sc)?);
        if !self.decided.contains(&x) {
            *same = Some(Same {
                chain: chain.clone(),
                steps: self.steps - before,
            });
        }
        Ok(chain)
    }

    /// Returns one route per constructor an index probe of `rows` reaches, each continuing with
    /// `then`.
    fn routes(
        &mut self,
        rows: Rows<'_>,
        covered: &CtorSet,
        then: Then<'_>,
        q: &mut QueryCx,
        sc: &Scope,
    ) -> Result<Vec<Route>, Error> {
        let Rows { rel: r, ctors, var } = rows;
        let reached = if self.rw.prune { ctors } else { covered };
        let (mut out, mut same) = (Vec::new(), None);
        for c in reached {
            let ch = if ctors.contains(c) {
                let inner = sc.bind_known(var, Some(*c));
                self.of_ctor(var, then, q, &inner, &mut same)?
            } else {
                Arc::new(nothing())
            };
            if self.rw.prune && is_nothing(&ch) {
                continue;
            }
            out.push(Route {
                ctor: *c,
                heap: self.catalog.heap(r, *c),
                chain: ch,
            });
        }
        Ok(out)
    }

    /// Returns the ends probing `index`: one routing to every route, or one per route.
    fn index_ends(
        &mut self,
        index: &Entering,
        key: Vec<Tm>,
        range: Option<Span>,
        x: Var,
        routes: Vec<Route>,
    ) -> Vec<End> {
        let index = index.desc().id;
        let end = |routes| match range {
            Some(Span { lo, hi }) => End::Range {
                index,
                key: key.clone(),
                lo,
                hi,
                var: x,
                routes,
            },
            None => End::Index {
                index,
                key: key.clone(),
                var: x,
                routes,
            },
        };
        if routes.is_empty() {
            Vec::new()
        } else if self.rw.fuse_probe {
            vec![end(routes)]
        } else {
            routes.into_iter().map(|r| end(vec![r])).collect()
        }
    }

    /// Returns `s` with its bounds specialised as [`Planner::here`] does.
    fn span_here(&mut self, s: Span, sc: &Scope) -> Result<Span, Error> {
        let mut at = |b: Option<RangeBound>| -> Result<Option<RangeBound>, Error> {
            b.map(|b| {
                Ok(RangeBound {
                    value: self.here(b.value, sc)?,
                    inclusive: b.inclusive,
                })
            })
            .transpose()
        };
        Ok(Span {
            lo: at(s.lo)?,
            hi: at(s.hi)?,
        })
    }

    /// Returns the chain reading `rows` for each row reaching it, then `body`.
    pub(super) fn join(
        &mut self,
        rows: Rows<'_>,
        body: Tm,
        q: &mut QueryCx,
        sc: &Scope,
    ) -> Result<Chain, Error> {
        let Rows { ctors, var: y, .. } = rows;
        let outer = sc;
        let (all, rest) = self.pulled(body);
        let hoisted = self.total_prefix(&all);
        let mut pre = Vec::new();
        let mut conds = Vec::new();
        for (i, c) in all.iter().enumerate() {
            match hoisted.get(i) {
                Some(m) if !self.reads(&m, &[y]) => {
                    pre.push(Step::Filter(self.here(m.place(), sc)?));
                }
                _ => conds.push(*c),
            }
        }
        let sc = &sc.clone().times(0.5f64.powi(pre.len() as i32));
        let prefix = self.total_prefix(&conds);
        let indexed = self.rw.index_join || self.bounded;
        let probe = indexed
            .then(|| self.index_for(rows, &prefix, rest))
            .flatten();
        if probe.is_none() && ctors.len() > 1 && indexed {
            let each: Vec<CtorSet> = ctors.iter().map(|&c| CtorSet::from([c])).collect();
            let one = |ctors| Rows { ctors, ..rows };
            if each
                .iter()
                .all(|c| self.index_for(one(c), &prefix, rest).is_some())
            {
                let arms = each
                    .iter()
                    .map(|c| self.join(one(c), body, q, outer))
                    .collect::<Result<_, _>>()?;
                return Ok(chain(Vec::new(), End::Fork(arms)));
            }
        }
        if self.bounded && probe.is_none() {
            return Err(self.unbounded(rows, &prefix));
        }
        let access = self.cheapest(rows, probe, &prefix, sc);
        let around = Around {
            pre,
            prefix: &prefix,
            rest,
        };
        match access {
            Access::Index(probe) => self.join_index(rows, probe, around, q, sc),
            Access::Build { keys, filters } => self.join_build(rows, keys, filters, around, q, sc),
        }
    }

    /// Returns the cheapest way to read `rows` once for each row of `sc`: the index probe `probe`,
    /// a build keyed by the equalities of `prefix`, or a build of every row its filters keep. A
    /// bounded plan reads only by `probe`.
    fn cheapest(
        &mut self,
        rows: Rows<'_>,
        probe: Option<IndexProbe>,
        prefix: &Movable,
        sc: &Scope,
    ) -> Access {
        let Rows { ctors, var: y, .. } = rows;
        let mut options: Vec<(f64, Access)> = Vec::new();
        if let Some(probe) = probe {
            let per = if probe.unique() {
                PROBE_COST
            } else {
                PROBE_COST + PROBE_ROWS
            };
            options.push((sc.rows * per, Access::Index(probe)));
        }
        let mut keys = Vec::new();
        let mut filters = Vec::new();
        for (slot, c) in prefix.iter() {
            if self.reads_any(&c, &sc.local) {
                if self.rw.hash_join
                    && let Some(EqualSides { build, probe }) =
                        self.equal_sides(&c, |p, build, probe| {
                            p.reads(build, &[y])
                                && !p.reads_any(build, &sc.local)
                                && !p.reads(probe, &[y])
                        })
                {
                    keys.push(EqualKey { slot, build, probe });
                }
            } else if self.reads(&c, &[y]) {
                filters.push((slot, c));
            }
        }
        let build_rows = ctors.len() as f64 * HEAP_ROWS;
        let kept = kept_rows(ctors, &filters);
        if !keys.is_empty() && !self.bounded {
            options.push((
                build_rows + sc.rows,
                Access::Build {
                    keys: keys.clone(),
                    filters: filters.clone(),
                },
            ));
        }
        if !self.bounded {
            options.push((
                build_rows + sc.rows * kept,
                Access::Build {
                    keys: Vec::new(),
                    filters,
                },
            ));
        }
        let (_, access) = options
            .into_iter()
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .expect("a cross join is always an option");
        access
    }

    /// Returns the chain of `around` with a probe of the index of `probe` for each row.
    fn join_index(
        &mut self,
        rows: Rows<'_>,
        probe: IndexProbe,
        around: Around<'_>,
        q: &mut QueryCx,
        sc: &Scope,
    ) -> Result<Chain, Error> {
        let Around { pre, prefix, rest } = around;
        let n = if probe.unique() { 1.0 } else { PROBE_ROWS };
        let IndexProbe {
            index,
            key,
            range,
            used,
        } = probe;
        let left = prefix.without(&used)?;
        let inner = sc.clone().times(n);
        let then = Then { conds: &left, rest };
        let routes = self.routes(rows, &index.desc().ctors, then, q, &inner)?;
        let key = key
            .into_iter()
            .map(|k| self.here(k.place(), sc))
            .collect::<Result<_, _>>()?;
        let range = range.map(|s| self.span_here(s, sc)).transpose()?;
        let mut ends = self.index_ends(&index, key, range, rows.var, routes);
        Ok(match ends.len() {
            0 if pre.is_empty() => nothing(),
            0 => chain(pre, End::Nothing),
            1 => chain(pre, ends.pop().expect("one end")),
            _ => chain(
                pre,
                End::Fork(ends.into_iter().map(|e| chain(Vec::new(), e)).collect()),
            ),
        })
    }

    /// Returns the chain of `around` with a probe, for each row, of a build of `rows` by `keys`
    /// that keeps those passing `filters`.
    fn join_build(
        &mut self,
        rows: Rows<'_>,
        keys: Vec<EqualKey>,
        filters: Vec<(Slot, Moved)>,
        around: Around<'_>,
        q: &mut QueryCx,
        sc: &Scope,
    ) -> Result<Chain, Error> {
        let Rows { ctors, var: y, .. } = rows;
        let Around {
            mut pre,
            prefix,
            rest,
        } = around;
        let n = if keys.is_empty() {
            kept_rows(ctors, &filters)
        } else {
            1.0
        };
        let mut moved = Vec::new();
        let (mut build_keys, mut probe) = (Vec::new(), Vec::new());
        for EqualKey {
            slot: s,
            build: b,
            probe: p,
        } in keys
        {
            moved.push(s);
            build_keys.push(b);
            probe.push(p);
        }
        let mut build_filters = Vec::new();
        for (s, f) in filters {
            moved.push(s);
            build_filters.push(f);
        }
        let build = self.build(rows, build_keys, build_filters, q)?;
        let left = prefix.without(&moved)?;
        let known = (ctors.len() == 1).then(|| ctors[0]);
        let inner = sc.bind_known(y, known).times(n);
        let rest = self.filtered(&left, rest, q, &inner)?;
        let probe = probe
            .into_iter()
            .map(|k| self.here(Moved::place(k), sc))
            .collect::<Result<_, _>>()?;
        pre.push(Step::Probe {
            build,
            key: probe,
            var: y,
        });
        Ok(prepend(pre, rest))
    }

    fn build(
        &mut self,
        rows: Rows<'_>,
        key: Vec<Moved>,
        filters: Vec<Moved>,
        q: &mut QueryCx,
    ) -> Result<BuildId, Error> {
        let Rows {
            rel: r,
            ctors,
            var: y,
        } = rows;
        let key: Vec<Tm> = key.into_iter().map(Moved::place).collect();
        let filters: Vec<Tm> = filters.into_iter().map(Moved::place).collect();
        let memo = BuildKey {
            rel: r,
            ctors: ctors.clone(),
            var: y,
            key: key.clone(),
            filters: filters.clone(),
        };
        if let Some(b) = q.memo.get(&memo) {
            return Ok(*b);
        }
        let heaps = if self.rw.prune {
            ctors.clone()
        } else {
            self.all_ctors(r)
        };
        let row = self.var_tm(y);
        let mut pipelines = Vec::new();
        for c in heaps {
            let end = if ctors.contains(&c) {
                End::Emit(row)
            } else {
                End::Nothing
            };
            let steps = if ctors.contains(&c) {
                filters.iter().map(|f| Step::Filter(*f)).collect()
            } else {
                Vec::new()
            };
            if self.rw.prune && matches!(end, End::Nothing) {
                continue;
            }
            pipelines.push(Pipeline {
                source: Source::Scan {
                    heap: self.catalog.heap(r, c),
                    ctor: c,
                    var: y,
                },
                chain: chain(steps, end),
            });
        }
        let id = BuildId::at(q.builds.len());
        q.builds.push(Build {
            var: y,
            key,
            pipelines,
        });
        q.memo.insert(memo, id);
        Ok(id)
    }
}

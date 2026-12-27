use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;

use adtb_lang::analysis::Totality;
use adtb_lang::ast::FnBody;
use adtb_lang::capability::RootKind;
use adtb_lang::kernel::{self, Agg, Form, Kind, PathStep, Terms, Tm, Valid, Var};
use adtb_lang::limit::{self, Pass};
use adtb_lang::norm::NormalProgram;
use adtb_lang::schema::Schema;
use adtb_lang::types::{CtorSet, Fields, KeyCtors, RelId, Ty};

use super::catalog::{Catalog, IndexDesc};
use super::terms::Facts;
use super::validate::{Judges, validate};
use super::*;

mod fix;
mod group;
mod movable;
mod past;
mod probe;
mod split;

use movable::{EqualSides, Movable, Moved, Slot};
use probe::Rows;

/// The rows the fixed cost model assumes in every heap.
const HEAP_ROWS: f64 = 1000.0;
/// The rows the fixed cost model assumes a probe of an index that is not unique returns.
const PROBE_ROWS: f64 = 100.0;
/// The cost the fixed cost model assigns to one index probe, relative to reading one row.
const PROBE_COST: f64 = 4.0;
/// The nodes of the plan and of its program that one step makes beside the terms it adds.
const PLAN_NODES: usize = 3;
/// The rows the fixed cost model assumes an unnested set holds.
const SET_ROWS: f64 = 10.0;

/// Returns the plan of `root`, a normal form in `terms` of a root of `kind`.
///
/// Preconditions:
/// - `root` is a normal form `adtb_lang::norm` returned for `schema` as a root of `kind`, or a
///   term rewritten from one, reachable from the roots `terms` was validated at.
/// - `normal` holds the normal program of `schema`, and of each version a read of the past in
///   `root` was typed at.
/// - `catalog` describes every relation variable `root` reads.
///
/// Fail with [`Error::Spent`] when the plan, which repeats what follows a read of a sum once for
/// each constructor, takes more steps than the text this thread compiles is allowed.
pub fn plan<'a>(
    schema: &Schema,
    normal: impl Into<Programs<'a>>,
    catalog: &Catalog,
    terms: Valid<'_>,
    root: Tm,
    kind: RootKind,
    options: Options,
) -> Result<Plan, Error> {
    let normal = normal.into();
    let input = Input {
        schema,
        normal: normal.now(),
        pasts: normal.pasts(),
        catalog,
        terms: terms.shared(),
        roots: &[root],
        kind,
        past: false,
    };
    let [plan] = <[_; 1]>::try_from(plan_in(&input, options, false)).expect("one plan per root");
    plan
}

/// Returns the plan of each of `roots`, roots of `kind`, as [`plan`] does, reading every constructor relation
/// only through an index probe keyed by values bound before it. The plans share one arena.
///
/// Errors, per root:
/// - [`Error::Unbounded`] when some read has no such probe.
/// - [`Error::Outside`] when the root holds a `fix`.
/// - [`Error::Spent`] as [`plan`] fails with it.
pub fn plan_bounded(
    schema: &Schema,
    normal: &NormalProgram,
    catalog: &Catalog,
    terms: Valid<'_>,
    roots: &[Tm],
    kind: RootKind,
) -> Vec<Result<Plan, Error>> {
    let input = Input {
        schema,
        normal,
        pasts: Pasts::default(),
        catalog,
        terms: terms.shared(),
        roots,
        kind,
        past: false,
    };
    plan_in(&input, Options::default(), true)
}

/// What [`plan`] plans: `roots`, normal forms in `terms`.
struct Input<'a> {
    schema: &'a Schema,
    /// The normal program of `schema`.
    normal: &'a NormalProgram,
    /// The normal program of each earlier version a read of the past may be typed at.
    pasts: Pasts<'a>,
    catalog: &'a Catalog,
    terms: &'a Arc<Terms>,
    roots: &'a [Tm],
    kind: RootKind,
    /// Set for the body of a read of the past planned apart.
    past: bool,
}

fn plan_in(input: &Input<'_>, options: Options, bounded: bool) -> Vec<Result<Plan, Error>> {
    let Input {
        schema,
        normal,
        catalog,
        terms,
        roots,
        kind,
        past,
        pasts,
    } = *input;
    let mut p = Planner {
        schema,
        normal,
        pasts,
        catalog,
        rw: match forced() {
            Some(rw) if !bounded => rw,
            _ => options.rewrites,
        },
        bounded,
        past,
        t: Terms::extending(Arc::clone(terms)),
        total: Totality::new(schema, kind)
            .with_aggregates(normal.terms(), normal.aggregate_parts()),
        facts: Facts::default(),
        vars: HashMap::new(),
        outer: Vec::new(),
        lists: 0,
        measured: terms.len(),
    };
    let mut planned: Vec<Result<(Eval, BTreeSet<Var>), Error>> = Vec::with_capacity(roots.len());
    for &root in roots {
        if let Err(e) = user_code(schema, terms, root) {
            planned.push(Err(e));
            continue;
        }
        // A root whose planning failed may leave its bindings and chains behind.
        p.vars.clear();
        p.outer.clear();
        p.past = past;
        let eval = p.eval(root);
        planned.push(eval.map(|eval| (eval, (*p.facts.free(&p.t, root)).clone())));
    }
    let Planner {
        t,
        mut facts,
        mut total,
        ..
    } = p;
    let terms = Arc::new(t);
    planned
        .into_iter()
        .map(|planned| {
            let (root, params) = planned?;
            let plan = Plan {
                terms: terms.clone(),
                params,
                root,
            };
            validate(
                Judges::new(schema, catalog, &mut facts, &mut total, bounded),
                &plan,
                past,
            )?;
            Ok(plan)
        })
        .collect()
}

/// Refuse a term reaching a call of a function other than a host function: a Wasm function or
/// one that takes or returns a function, which no plan runs.
fn user_code(schema: &Schema, terms: &Terms, root: Tm) -> Result<(), Error> {
    let mut seen = std::collections::HashSet::new();
    let mut todo = vec![root];
    while let Some(t) = todo.pop() {
        if !seen.insert(t) {
            continue;
        }
        if let Kind::Call { func, .. } = terms.kind(t) {
            let def = schema.function(*func);
            if !matches!(def.body, FnBody::Host { .. }) {
                return Err(Error::UserCode(def.name.clone()));
            }
        }
        todo.extend(terms.children(t));
    }
    Ok(())
}

struct Planner<'a> {
    schema: &'a Schema,
    normal: &'a NormalProgram,
    pasts: Pasts<'a>,
    catalog: &'a Catalog,
    rw: Rewrites,
    /// Set to read every constructor relation only through an index probe.
    bounded: bool,
    /// Set while planning the body of an `at` block, which reads no index but key indexes, and
    /// those only by key lookups.
    past: bool,
    t: Terms,
    total: Totality<'a>,
    facts: Facts,
    vars: HashMap<Var, Tm>,
    /// One entry per chain being planned, innermost last.
    outer: Vec<Outer>,
    /// The lists of conditions [`Planner::total_prefix`] has judged.
    lists: u32,
    /// The terms of `t` charged so far.
    measured: usize,
}

/// What a query planned inside a chain may add to the query that holds the chain.
struct Outer {
    /// The variables bound where the holding query is evaluated.
    env: Rc<BTreeSet<Var>>,
    /// The rows the fixed cost model assumes reach the chain.
    rows: f64,
    /// Bindings for the holding query's spine.
    lets: Vec<(Var, Eval)>,
}

/// What is known at one point of a query's pipelines.
#[derive(Clone, Debug, Default)]
struct Scope {
    /// The variables bound inside the query.
    local: Rc<BTreeSet<Var>>,
    /// Variables whose constructor is fixed.
    known: Rc<BTreeMap<Var, u32>>,
    /// The rows the fixed cost model assumes reach this point per evaluation of the query.
    rows: f64,
}

impl Scope {
    fn new() -> Scope {
        Scope {
            rows: 1.0,
            ..Scope::default()
        }
    }

    fn bind(&self, v: Var) -> Scope {
        let mut s = self.clone();
        Rc::make_mut(&mut s.local).insert(v);
        if s.known.contains_key(&v) {
            Rc::make_mut(&mut s.known).remove(&v);
        }
        s
    }

    fn bind_known(&self, v: Var, ctor: Option<u32>) -> Scope {
        let mut s = self.bind(v);
        if let Some(c) = ctor {
            Rc::make_mut(&mut s.known).insert(v, c);
        }
        s
    }

    fn times(mut self, f: f64) -> Scope {
        self.rows *= f;
        self
    }
}

#[derive(Default)]
struct QueryCx {
    builds: Vec<Build>,
    memo: HashMap<BuildKey, BuildId>,
    /// The variables bound where the query is evaluated.
    env: Rc<BTreeSet<Var>>,
    /// Bindings that wrap the query's spine.
    lets: Vec<(Var, Eval)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BuildKey {
    rel: RelId,
    ctors: CtorSet,
    var: Var,
    key: Vec<Tm>,
    filters: Vec<Tm>,
}

/// An index probe: the index, the values of its leading fields, the bounds of the next one, and
/// the conditions the values replace.
struct IndexProbe {
    index: IndexDesc,
    key: Vec<Moved>,
    range: Option<Span>,
    used: Vec<Slot>,
}

/// The bounds a range probe puts on the index field after its key.
#[derive(Clone, Copy, Debug)]
struct Span {
    lo: Option<RangeBound>,
    hi: Option<RangeBound>,
}

/// A bound a comparison puts on a field of a row.
#[derive(Clone, Debug)]
struct Limit {
    field: String,
    /// Whether it bounds the field from below.
    from_below: bool,
    bound: RangeBound,
}

impl IndexProbe {
    fn unique(&self) -> bool {
        self.index.unique && self.key.len() == self.index.elements.len()
    }
}

/// What an equality condition fixes of a row.
#[derive(Clone, Debug)]
struct Fixed {
    /// The path from the row the fixed side reads, when it reads one.
    path: Option<Vec<PathStep>>,
    term: Tm,
}

/// What conditions fix of a row, each with its value.
type Fixes = Vec<(Fixed, Moved)>;

impl Fixed {
    fn field(f: String, term: Tm) -> Fixed {
        Fixed {
            path: Some(vec![PathStep::Field(f)]),
            term,
        }
    }
}

/// An equality condition: its slot and the sides a build keys by and a probe looks up.
#[derive(Clone, Debug)]
struct EqualKey {
    slot: Slot,
    build: Moved,
    probe: Moved,
}

/// One way to read a constructor relation inside a pipeline.
enum Access {
    Index(IndexProbe),
    /// A probe of a build keyed by the build and probe sides of equality conditions, filtered by
    /// conditions.
    Build {
        keys: Vec<EqualKey>,
        filters: Vec<(Slot, Moved)>,
    },
}

fn chain(steps: Vec<Step>, end: End) -> Chain {
    Chain { steps, end }
}

/// A grouping of the rows a comprehension reads, added to the spine: the variable bound to it,
/// its rows, and the comprehension over the rows of one group.
struct Flattened {
    var: Var,
    rows: Eval,
    source: Tm,
}

/// The key a grouping keys its rows by, and the key a probe of it looks up.
struct GroupKey {
    by: Tm,
    probe: Tm,
}

fn nothing() -> Chain {
    chain(Vec::new(), End::Nothing)
}

fn prepend(mut steps: Vec<Step>, c: Chain) -> Chain {
    steps.extend(c.steps);
    Chain { steps, end: c.end }
}

fn union(mut ss: Vec<Spine>) -> Spine {
    match ss.len() {
        1 => ss.pop().expect("one spine"),
        _ => Spine::Union(ss),
    }
}

fn wrap_eval(lets: Vec<(Var, Eval)>, body: Eval) -> Eval {
    lets.into_iter()
        .rev()
        .fold(body, |b, (v, e)| Eval::Let(v, Box::new(e), Box::new(b)))
}

fn wrap_spine(lets: Vec<(Var, Eval)>, body: Spine) -> Spine {
    lets.into_iter()
        .rev()
        .fold(body, |b, (v, e)| Spine::Let(v, e, Box::new(b)))
}

fn binds(lets: Vec<(Var, Eval)>) -> Vec<Step> {
    lets.into_iter().map(|(v, e)| Step::Bind(v, e)).collect()
}

/// Returns whether the chain neither evaluates nor emits anything.
fn is_nothing(c: &Chain) -> bool {
    c.steps.is_empty() && matches!(c.end, End::Nothing)
}

/// Returns the type with every constructor-set restriction removed.
pub(super) fn erase(t: &Ty) -> Ty {
    match t {
        Ty::Data { def, args, .. } => Ty::Data {
            def: *def,
            args: args.iter().map(erase).collect(),
            ctors: None,
        },
        Ty::Key { rel, .. } => Ty::Key {
            rel: *rel,
            ctors: KeyCtors::All,
        },
        Ty::Sum { ctors, .. } => Ty::Sum {
            ctors: ctors
                .iter()
                .map(|(c, fs)| {
                    (
                        c.clone(),
                        fs.iter().map(|(n, t)| (n.clone(), erase(t))).collect(),
                    )
                })
                .collect(),
            sel: None,
        },
        Ty::Set(t) | Ty::NonEmpty(t) => Ty::Set(Box::new(erase(t))),
        Ty::Record(fs) => Ty::Record(fs.iter().map(|(n, t)| (n.clone(), erase(t))).collect()),
        _ => t.clone(),
    }
}

impl Planner<'_> {
    fn kind(&self, t: Tm) -> Kind {
        self.t.kind(t).clone()
    }

    fn ty(&self, t: Tm) -> Ty {
        self.t.ty(t).clone()
    }

    fn b(&mut self) -> kernel::Build<'_> {
        kernel::Build::new(self.schema, &mut self.t)
    }

    fn fresh(&mut self, name: &str, ty: Ty) -> Var {
        self.t.var(name, ty)
    }

    fn var_tm(&mut self, v: Var) -> Tm {
        if let Some(t) = self.vars.get(&v) {
            return *t;
        }
        let t = self.b().var(v);
        self.vars.insert(v, t);
        t
    }

    fn scalar(&mut self, t: Tm) -> bool {
        self.facts.scalar(&self.t, t)
    }

    fn total(&mut self, t: Tm) -> bool {
        self.total.total(&self.t, t)
    }

    fn mentions(&mut self, t: Tm, vs: &[Var]) -> bool {
        self.facts.mentions(&self.t, t, vs)
    }

    fn free_in(&mut self, t: Tm, local: &BTreeSet<Var>) -> bool {
        self.facts
            .free(&self.t, t)
            .iter()
            .any(|v| local.contains(v))
    }

    fn bool_ty(&self) -> Ty {
        Ty::Data {
            def: self.schema.prelude().bool(),
            args: Vec::new(),
            ctors: None,
        }
    }

    /// Returns the value of `t` when it is a literal `True` or `False`.
    fn literal(&self, t: Tm) -> Option<bool> {
        let (ctor, fields) = self.t.kind(t).as_ctor()?;
        (fields.is_empty() && erase(self.t.ty(t)) == self.bool_ty())
            .then(|| ctor == self.schema.engine_ctors().bool_true().index())
    }

    fn is_empty_set(&self, t: Tm) -> bool {
        self.t.kind(t).is_empty_set()
    }

    fn empty(&mut self, ty: Ty) -> Tm {
        self.b().empty_set(ty)
    }

    fn ctors_of(&self, r: RelId, s: &Option<CtorSet>) -> CtorSet {
        match s {
            Some(s) => s.clone(),
            None => self.all_ctors(r),
        }
    }

    fn all_ctors(&self, r: RelId) -> CtorSet {
        let n = self
            .schema
            .ty(self.schema.relation(r).elem_def)
            .ctors()
            .len();
        (0..n as u32).collect()
    }

    /// Returns the relation and constructor set of a source that reads one constructor relation.
    fn rel_source(&self, src: Tm) -> Option<(RelId, CtorSet)> {
        let kind = self.t.kind(src);
        if let Some((r, s)) = kind.as_rel() {
            return Some((r, self.ctors_of(r, s)));
        }
        let (inner, s) = kind.as_restrict()?;
        let (r, cs) = self.rel_source(inner)?;
        Some((r, cs.into_iter().filter(|c| s.contains(c)).collect()))
    }

    /// Split a set term into the conditions guarding it, in evaluation order, and the term they guard.
    fn peel(&mut self, mut t: Tm) -> (Vec<Tm>, Tm) {
        let mut conds = Vec::new();
        while let &Kind::If(c, a, b) = self.t.kind(t)
            && self.is_empty_set(b)
        {
            self.conjuncts(c, &mut conds);
            t = a;
        }
        (conds, t)
    }

    /// Add the conjuncts of `c` to `out`, a `let` of a copyable value at the root moved onto each.
    fn conjuncts(&mut self, c: Tm, out: &mut Vec<Tm>) {
        match self.t.kind(c).form() {
            Form::If(a, b, f) if self.literal(f) == Some(false) => {
                self.conjuncts(a, out);
                self.conjuncts(b, out);
            }
            Form::Let(x, e, b) if self.total.copyable(&self.t, e) => {
                let from = out.len();
                self.conjuncts(b, out);
                for k in &mut out[from..] {
                    *k = self.facts.sink_let(self.schema, &mut self.t, x, e, *k);
                }
            }
            Form::If(..)
            | Form::Let(..)
            | Form::Empty
            | Form::One(_)
            | Form::Union(..)
            | Form::For(..)
            | Form::Case(..)
            | Form::LetBang(..)
            | Form::Block(..)
            | Form::Whole => out.push(c),
        }
    }

    /// Returns `rest` guarded by `conds` in order, a set term of type `ty`.
    fn guarded(&mut self, conds: &[Tm], rest: Tm, ty: &Ty) -> Tm {
        let mut out = rest;
        for c in conds.iter().rev() {
            match self.literal(*c) {
                Some(true) => {}
                Some(false) => out = self.empty(ty.clone()),
                None => {
                    let e = self.empty(ty.clone());
                    out = self.b().if_(*c, out, e, ty.clone());
                }
            }
        }
        out
    }

    /// Split a set term as `peel` does, adding the total conditions of a comprehension over a constructor relation directly under it that do not depend on its row.
    fn pulled(&mut self, body: Tm) -> (Vec<Tm>, Tm) {
        let (mut conds, rest) = self.peel(body);
        let Kind::For(y, src, inner) = self.kind(rest) else {
            return (conds, rest);
        };
        if self.rel_source(src).is_none() {
            return (conds, rest);
        }
        let (ic, ir) = self.peel(inner);
        let prefix = self.total_prefix(&ic);
        let mut kept = Vec::new();
        let before = conds.len();
        for (i, c) in ic.iter().enumerate() {
            match prefix.get(i) {
                Some(m) if !self.reads(&m, &[y]) => conds.push(m.place()),
                _ => kept.push(*c),
            }
        }
        if conds.len() == before {
            return (conds, rest);
        }
        let ty = self.ty(rest);
        let inner = self.guarded(&kept, ir, &ty);
        let rest = self.b().for_(y, src, inner, ty);
        (conds, rest)
    }

    /// Returns scalar `t` with every arm but the fixed constructor's unreachable in each case over a variable of fixed constructor, when static routing is on.
    fn here(&mut self, t: Tm, sc: &Scope) -> Result<Tm, Error> {
        if !self.rw.static_route || sc.known.is_empty() {
            return Ok(t);
        }
        self.specialise(t, &sc.known, &mut HashMap::new())
    }

    fn specialise(
        &mut self,
        t: Tm,
        known: &BTreeMap<Var, u32>,
        memo: &mut HashMap<Tm, Tm>,
    ) -> Result<Tm, Error> {
        if let Some(n) = memo.get(&t) {
            return Ok(*n);
        }
        let out = match self.kind(t).form() {
            Form::Case(scrutinee, arms)
                if let Some(v) = self.t.kind(scrutinee).as_var()
                    && let Some(c) = known.get(&v) =>
            {
                let ty = self.ty(t);
                let CaseArm {
                    var: x, body: arm, ..
                } = arms
                    .iter()
                    .find(|CaseArm { ctor: d, .. }| d == c)
                    .copied()
                    .ok_or(Broken::KnownArmMissing)?;
                let mut inner = known.clone();
                inner.insert(x, *c);
                let live = self.specialise(arm, &inner, &mut HashMap::new())?;
                let dead = self.b().unreachable(ty.clone());
                let arms = arms
                    .iter()
                    .map(
                        |&CaseArm {
                             ctor: d, var: v, ..
                         }| CaseArm {
                            ctor: d,
                            var: v,
                            body: if d == *c { live } else { dead },
                        },
                    )
                    .collect();
                self.b().case(scrutinee, arms, ty)
            }
            Form::Case(..)
            | Form::Empty
            | Form::One(_)
            | Form::Union(..)
            | Form::For(..)
            | Form::If(..)
            | Form::Let(..)
            | Form::LetBang(..)
            | Form::Block(..)
            | Form::Whole => {
                let cs = self.t.children(t);
                let new: Vec<Tm> = cs
                    .iter()
                    .map(|c| self.specialise(*c, known, memo))
                    .collect::<Result<_, _>>()?;
                if new == cs {
                    t
                } else {
                    self.b().rebuild_kept(t, &new)
                }
            }
        };
        memo.insert(t, out);
        Ok(out)
    }

    /// Returns `t` as a scalar expression at a point of a chain of `q`, with the bindings that compute what it reads.
    fn lift_here(
        &mut self,
        t: Tm,
        q: &mut QueryCx,
        sc: &Scope,
    ) -> Result<(Vec<(Var, Eval)>, Tm), Error> {
        let (lets, t) = self.in_chain(q, sc, |p| p.lift_eval(t))?;
        Ok((lets, self.here(t, sc)?))
    }

    /// Returns `f`'s result, with the bindings the queries it plans flatten into `q` added to `q`.
    fn in_chain<T>(&mut self, q: &mut QueryCx, sc: &Scope, f: impl FnOnce(&mut Self) -> T) -> T {
        self.outer.push(Outer {
            env: q.env.clone(),
            rows: sc.rows,
            lets: Vec::new(),
        });
        let out = f(self);
        let o = self.outer.pop().expect("the entry pushed above");
        q.lets.extend(o.lets);
        out
    }

    fn eval(&mut self, t: Tm) -> Result<Eval, Error> {
        self.step(t)?;
        if self.scalar(t) {
            return Ok(Eval::Expr(t));
        }
        if let Some(past) = self.folded_in_the_past(t) {
            return past;
        }
        let ty = self.ty(t);
        match self.kind(t) {
            Kind::Fix(..) if self.bounded => Err(Error::Outside("fix")),
            Kind::Fix(binds, body) => self.fix(t, &binds, body),
            Kind::Let(x, e, b) => Ok(Eval::Let(
                x,
                Box::new(self.eval(e)?),
                Box::new(self.eval(b)?),
            )),
            Kind::If(c, a, b) => {
                let (lets, c) = self.lift_eval(c)?;
                let body = Eval::If(c, Box::new(self.eval(a)?), Box::new(self.eval(b)?));
                Ok(wrap_eval(lets, body))
            }
            Kind::Case { scrutinee, arms } => self.case(scrutinee, arms),
            Kind::Try(e) => Ok(Eval::Try(Box::new(self.eval(e)?))),
            Kind::At {
                instant,
                point,
                pins,
                body,
            } => self.at(instant, point, pins, body),
            Kind::AtApart {
                instant,
                point,
                body,
                args,
                ..
            } => self.apart(instant, point, &body, &args),
            Kind::Deref { key, admits, .. } => {
                let (lets, k) = self.lift_eval(key)?;
                let lookup = self.lookup(t, k, &admits)?;
                Ok(wrap_eval(lets, Eval::Lookup(lookup)))
            }
            Kind::Agg {
                op,
                var,
                source,
                body,
            } => self.aggregate(op, var, source, body, ty),
            Kind::Exists(s) => self.query(s, Sink::Exists, Some(&[])),
            Kind::IsEmpty(s) => self.query(s, Sink::IsEmpty, Some(&[])),
            Kind::Group { var, source, by } => {
                let sink = Sink::Group {
                    var,
                    by: self.eval(by)?,
                    rows: true,
                    aggs: Vec::new(),
                };
                self.query(source, sink, Some(&[by]))
            }
            Kind::Top {
                count,
                keys,
                var,
                source,
            } => {
                let count = self.eval(count)?;
                let parts: Vec<Tm> = keys.iter().map(|(k, _)| *k).collect();
                let keys = self.keys(&keys)?;
                self.query(source, Sink::Top { count, keys, var }, Some(&parts))
            }
            Kind::Present {
                var,
                source,
                keys,
                take,
                after,
            } => {
                let parts: Vec<Tm> = keys.iter().map(|(k, _)| *k).collect();
                let keys = self.keys(&keys)?;
                let take = take.map(|x| self.eval(x)).transpose()?;
                let after = after.map(|x| self.eval(x)).transpose()?;
                self.query(
                    source,
                    Sink::Present {
                        var,
                        keys,
                        take,
                        after,
                    },
                    Some(&parts),
                )
            }
            Kind::Lam(..)
            | Kind::App(..)
            | Kind::Transition(..)
            | Kind::Fresh(..)
            | Kind::Only(_)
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
            | Kind::Transact(..) => Err(Broken::Unplanned(t).into()),
            Kind::Var(_)
            | Kind::Const(_)
            | Kind::Prim(..)
            | Kind::Record(_)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Call { .. }
            | Kind::Caller
            | Kind::Key(_)
            | Kind::KeyOf(..)
            | Kind::Tag(_)
            | Kind::Rel(..)
            | Kind::Restrict(..)
            | Kind::EmptySet
            | Kind::Singleton(_)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::Placeholder { .. }
            | Kind::Reject(_)
            | Kind::Unreachable => self
                .expression(t, &ty)?
                .ok_or_else(|| Broken::Unplanned(t).into()),
        }
    }

    fn case(&mut self, scrutinee: Tm, arms: Vec<CaseArm<Tm>>) -> Result<Eval, Error> {
        let (lets, s) = self.lift_eval(scrutinee)?;
        let mut out = Vec::new();
        for CaseArm { ctor, var, body } in arms {
            out.push(CaseArm {
                ctor,
                var,
                body: self.eval(body)?,
            });
        }
        Ok(wrap_eval(lets, Eval::Case(s, out)))
    }

    /// Plan the aggregate `op`, of result type `ty`, of `body` over each `var` of `source`.
    fn aggregate(
        &mut self,
        op: Agg,
        var: Var,
        source: Tm,
        body: Tm,
        ty: Ty,
    ) -> Result<Eval, Error> {
        let folded = self.eval(body)?;
        let sink = match op {
            Agg::User(a) => Sink::Fold {
                var,
                body: folded,
                fold: self.fold(a, &ty)?,
            },
            Agg::Count | Agg::Sum | Agg::Min | Agg::Max | Agg::Avg => Sink::Agg {
                op,
                var,
                body: folded,
                ty,
                body_ty: self.ty(body),
            },
        };
        self.query(source, sink, Some(&[body]))
    }

    /// Plan `t` as a query of its elements when it is a set a chain streams, or else as an
    /// expression over its operands, each operand that is no scalar evaluated first. Returns
    /// `None` when `t` streams no set and has no operand to evaluate.
    fn expression(&mut self, t: Tm, ty: &Ty) -> Result<Option<Eval>, Error> {
        if matches!(ty, Ty::Set(_) | Ty::NonEmpty(_)) && self.streams(t) {
            return self.query(t, Sink::Set, Some(&[])).map(Some);
        }
        let cs = self.t.children(t);
        let mut last = None;
        for (i, c) in cs.iter().enumerate() {
            if !self.scalar(*c) {
                last = Some(i);
            }
        }
        let Some(last) = last else {
            return Ok(None);
        };
        let mut lets = Vec::new();
        let mut new = cs.clone();
        for (i, c) in cs.iter().enumerate().take(last + 1) {
            let v = self.fresh("%t", self.ty(*c));
            lets.push((v, self.eval(*c)?));
            new[i] = self.var_tm(v);
        }
        let e = self.b().rebuild_kept(t, &new);
        Ok(Some(wrap_eval(lets, Eval::Expr(e))))
    }

    /// Returns whether a chain reads the set term `t` by its root form, without evaluating it first.
    fn streams(&self, t: Tm) -> bool {
        let kind = self.t.kind(t);
        self.rel_source(t).is_some()
            || kind.as_restrict().is_some()
            || match kind.form() {
                Form::Empty
                | Form::One(_)
                | Form::Union(..)
                | Form::If(..)
                | Form::Case(..)
                | Form::Let(..)
                | Form::For(..) => true,
                Form::LetBang(..) | Form::Block(..) | Form::Whole => false,
            }
    }

    /// Charge a step at `t`, and refuse it as [`Self::refuse`] does. Every step that may plan a
    /// term again under another constructor or arm passes here.
    fn step(&mut self, t: Tm) -> Result<(), Error> {
        let added = self.measured..self.t.len();
        self.measured = added.end;
        let made: usize = added.map(|at| 1 + self.t.ty(Tm(at as u32)).nodes()).sum();
        let nodes = PLAN_NODES + made + self.t.ty(t).nodes();
        limit::charge(Pass::Plan, nodes).map_err(Error::Spent)?;
        self.refuse(t)
    }

    /// Refuse a term whose root form a plan does not compute.
    fn refuse(&self, t: Tm) -> Result<(), Error> {
        match self.t.kind(t) {
            Kind::Transition(..) => Err(Error::NotAQuery("a read of a statement's transition")),
            Kind::Lam(..) | Kind::App(..) => Err(Broken::FunctionValue.into()),
            Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Upsert { .. }
            | Kind::Rejects { .. }
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::Fresh(..)
            | Kind::Only(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => Err(Error::NotAQuery("a write")),
            Kind::Var(_)
            | Kind::Const(_)
            | Kind::Prim(..)
            | Kind::Record(_)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Case { .. }
            | Kind::If(..)
            | Kind::Let(..)
            | Kind::Call { .. }
            | Kind::Caller
            | Kind::Key(_)
            | Kind::KeyOf(..)
            | Kind::Deref { .. }
            | Kind::Tag(_)
            | Kind::Try(_)
            | Kind::Rel(..)
            | Kind::Restrict(..)
            | Kind::EmptySet
            | Kind::Singleton(_)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(_)
            | Kind::Exists(_)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Placeholder { .. }
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(_)
            | Kind::Unreachable => Ok(()),
        }
    }

    /// Returns the parts of user-defined aggregate `a` copied into the plan's arena, for a result of type `ty`.
    fn fold(&mut self, a: u32, ty: &Ty) -> Result<Fold, Error> {
        let (schema, normal) = (self.schema, self.normal);
        let def = &schema.aggregates[a as usize];
        let refused = || Error::UserCode(def.name.clone());
        let parts = normal.aggregates()[a as usize]
            .as_ref()
            .ok_or_else(refused)?;
        let (&[st, x], &[fin]) = (parts.step().0.as_slice(), parts.finish().0.as_slice()) else {
            return Err(Broken::AggregateArity.into());
        };
        let state = self.import_var(st);
        let value = self.import_var(x);
        let mut vars = HashMap::from([(st, state), (x, value), (fin, state)]);
        let mut memo = HashMap::new();
        let init = self.import(parts.init(), &mut vars, &mut memo);
        let step = self.import(parts.step().1, &mut vars, &mut memo);
        let finish = self.import(parts.finish().1, &mut vars, &mut memo);
        if ![init, step, finish].into_iter().all(|t| self.scalar(t)) {
            return Err(refused());
        }
        Ok(Fold {
            init,
            step,
            finish,
            state,
            value,
            optional: *ty != def.result,
        })
    }

    fn import_var(&mut self, v: Var) -> Var {
        let normal = self.normal;
        let info = normal.terms().var_info(v);
        self.t.var(&info.name, info.ty.clone())
    }

    /// Returns term `t` of `from`, the normal program's arena, copied into the plan's, each variable renamed by `vars` or to a fresh one.
    fn import(&mut self, t: Tm, vars: &mut HashMap<Var, Var>, memo: &mut HashMap<Tm, Tm>) -> Tm {
        if let Some(n) = memo.get(&t) {
            return *n;
        }
        let normal = self.normal;
        let from = normal.terms();
        let cs: Vec<Tm> = from
            .children(t)
            .into_iter()
            .map(|c| self.import(c, vars, memo))
            .collect();
        from.kind(t).with_vars(&mut |v| {
            vars.entry(v).or_insert_with(|| self.import_var(v));
            v
        });
        let out = self.b().import_kept(from, t, &cs, |v| vars[&v]);
        memo.insert(t, out);
        out
    }

    fn keys(&mut self, keys: &[(Tm, bool)]) -> Result<Vec<(Eval, bool)>, Error> {
        keys.iter().map(|(k, d)| Ok((self.eval(*k)?, *d))).collect()
    }

    /// Returns `t` as a scalar expression, with the bindings that compute what it reads.
    fn lift_eval(&mut self, t: Tm) -> Result<(Vec<(Var, Eval)>, Tm), Error> {
        if self.scalar(t) {
            return Ok((Vec::new(), t));
        }
        let v = self.fresh("%t", self.ty(t));
        let e = self.eval(t)?;
        Ok((vec![(v, e)], self.var_tm(v)))
    }

    /// Returns the query forming `sink` from the set `source`. `parts` are the sink's terms
    /// evaluated per element, `None` when the sink may abort on an element otherwise.
    fn query(&mut self, source: Tm, sink: Sink, parts: Option<&[Tm]>) -> Result<Eval, Error> {
        let Some(Flattened {
            var: s,
            rows,
            source,
        }) = self.flatten(source)?
        else {
            return self.flat_query(source, sink, parts);
        };
        let q = self.flat_query(source, sink, parts)?;
        Ok(Eval::Let(s, Box::new(rows), Box::new(q)))
    }

    fn flat_query(&mut self, source: Tm, sink: Sink, parts: Option<&[Tm]>) -> Result<Eval, Error> {
        let total = self.rw.early_stop
            && parts.is_some_and(|ps| ps.iter().all(|t| self.total(*t)))
            && self.total(source);
        let mut q = QueryCx {
            env: self.facts.free(&self.t, source),
            ..QueryCx::default()
        };
        let spine = self.spine(source, &mut q, &Scope::new())?;
        Ok(Eval::Query(Box::new(Query {
            builds: q.builds,
            spine: wrap_spine(q.lets, spine),
            sink,
            total,
        })))
    }

    /// Returns `source`, a comprehension over a constructor relation inside a chain, as a
    /// comprehension over the variable it binds first to the rows of one group of a grouping
    /// added to the spine of the query holding the chain, when the fixed cost model prefers it.
    fn flatten(&mut self, source: Tm) -> Result<Option<Flattened>, Error> {
        if !self.rw.flatten || self.bounded {
            return Ok(None);
        }
        let Some(outer) = self.outer.last() else {
            return Ok(None);
        };
        let (env, rows) = (outer.env.clone(), outer.rows);
        let Kind::For(y, src, body) = self.kind(source) else {
            return Ok(None);
        };
        let Some((r, ctors)) = self.rel_source(src) else {
            return Ok(None);
        };
        let (conds, rest) = self.peel(body);
        let prefix = self.total_prefix(&conds);
        let outside =
            |p: &mut Self, m: &Moved| p.free_of(m).iter().all(|v| *v == y || env.contains(v));
        let (mut filters, mut keys, mut probes, mut moved) = (vec![], vec![], vec![], vec![]);
        for (slot, m) in prefix.iter() {
            if self.reads(&m, &[y]) && outside(self, &m) {
                filters.push(m.place());
                moved.push(slot);
                continue;
            }
            if let Some(EqualSides { build, probe }) = self.equal_sides(&m, |p, build, probe| {
                p.reads(build, &[y]) && outside(p, build) && !p.reads(probe, &[y])
            }) {
                keys.push(build);
                probes.push(probe);
                moved.push(slot);
            }
        }
        if keys.is_empty() {
            return Ok(None);
        }
        let heap_rows = ctors.len() as f64 * HEAP_ROWS;
        let per_row = match self.rw.index_scan {
            true => match self.index_for(
                Rows {
                    rel: r,
                    ctors: &ctors,
                    var: y,
                },
                &prefix,
                rest,
            ) {
                Some(p) if p.unique() => PROBE_COST,
                Some(_) => PROBE_COST + PROBE_ROWS,
                None => heap_rows,
            },
            false => heap_rows,
        };
        if heap_rows + rows >= rows * per_row {
            return Ok(None);
        }
        let kept = prefix.without(&moved)?;
        let GroupKey { by, probe } = self.group_key(keys, probes);
        let row_ty = self.elem_ty(src)?;
        let set_ty = Ty::Set(Box::new(row_ty.clone()));
        let one = self.var_tm(y);
        let one = self.b().singleton(one, set_ty.clone());
        let picked = self.guarded(&filters, one, &set_ty);
        let picked = self.b().for_(y, src, picked, set_ty.clone());
        let group_ty = Ty::Record(Fields::new([
            ("key".into(), self.ty(by)),
            ("rows".into(), Ty::NonEmpty(Box::new(row_ty))),
        ]));
        let sink = Sink::Group {
            var: y,
            by: Eval::Expr(by),
            rows: true,
            aggs: Vec::new(),
        };
        let grouped = self.flat_query(picked, sink, Some(&[by]))?;
        let g = self.fresh("%groups", Ty::Set(Box::new(group_ty)));
        self.outer
            .last_mut()
            .expect("the entry read above")
            .lets
            .push((g, grouped));
        let s = self.fresh("%rows", set_ty);
        let groups = self.var_tm(g);
        let body_ty = self.ty(body);
        let each = self.guarded(&kept, rest, &body_ty);
        let from = self.var_tm(s);
        let source_ty = self.ty(source);
        let source = self.b().for_(y, from, each, source_ty);
        Ok(Some(Flattened {
            var: s,
            rows: Eval::GroupRows { groups, key: probe },
            source,
        }))
    }

    /// Returns the keys of `keys` and `probes`: the one term of each, or a record of them.
    fn group_key(&mut self, keys: Vec<Moved>, probes: Vec<Moved>) -> GroupKey {
        let keys: Vec<Tm> = keys.into_iter().map(Moved::place).collect();
        let probes: Vec<Tm> = probes.into_iter().map(Moved::place).collect();
        if let ([k], [p]) = (&keys[..], &probes[..]) {
            return GroupKey { by: *k, probe: *p };
        }
        let names: Vec<String> = (0..keys.len()).map(|i| format!("k{i:04}")).collect();
        let record = |p: &mut Self, ts: &[Tm]| {
            let fields: Vec<(String, Tm)> = names.iter().cloned().zip(ts.iter().copied()).collect();
            let ty = Ty::Record(fields.iter().map(|(n, t)| (n.clone(), p.ty(*t))).collect());
            p.b().record(fields, ty)
        };
        GroupKey {
            by: record(self, &keys),
            probe: record(self, &probes),
        }
    }

    fn spine(&mut self, t: Tm, q: &mut QueryCx, sc: &Scope) -> Result<Spine, Error> {
        self.step(t)?;
        match self.kind(t).form() {
            Form::Union(a, b) => {
                let mut parts = Vec::new();
                for x in [a, b] {
                    match self.spine(x, q, sc)? {
                        Spine::Union(ps) => parts.extend(ps),
                        p => parts.push(p),
                    }
                }
                Ok(Spine::Union(parts))
            }
            Form::Empty => Ok(Spine::Union(Vec::new())),
            Form::If(c, a, b) => {
                let (lets, c) = self.lift_eval(c)?;
                let s = match self.literal(c) {
                    Some(true) => self.spine(a, q, sc)?,
                    Some(false) => self.spine(b, q, sc)?,
                    None => Spine::If(
                        c,
                        Box::new(self.spine(a, q, sc)?),
                        Box::new(self.spine(b, q, sc)?),
                    ),
                };
                Ok(wrap_spine(lets, s))
            }
            Form::Case(scrutinee, arms) => {
                let (lets, s) = self.lift_eval(scrutinee)?;
                let mut out = Vec::new();
                for &CaseArm {
                    ctor: c,
                    var: v,
                    body: a,
                } in arms
                {
                    let inner = sc.bind_known(v, Some(c));
                    out.push(CaseArm {
                        ctor: c,
                        var: v,
                        body: self.spine(a, q, &inner)?,
                    });
                }
                Ok(wrap_spine(lets, Spine::Case(s, out)))
            }
            Form::Let(x, e, b) => {
                let e = self.eval(e)?;
                Ok(Spine::Let(x, e, Box::new(self.spine(b, q, &sc.bind(x))?)))
            }
            Form::For(x, src, body) => {
                if let Some((r, ctors)) = self.rel_source(src) {
                    if self.rw.unswitch
                        && let Some(u) = self.unswitch(t, x, src, body)?
                    {
                        return self.spine(u, q, sc);
                    }
                    let rows = Rows {
                        rel: r,
                        ctors: &ctors,
                        var: x,
                    };
                    return self.scan(rows, body, q, sc);
                }
                Ok(Spine::Pipeline(Pipeline {
                    source: Source::Unit,
                    chain: self.chain(t, q, sc)?,
                }))
            }
            Form::One(_) | Form::LetBang(..) | Form::Block(..) | Form::Whole => {
                Ok(Spine::Pipeline(Pipeline {
                    source: Source::Unit,
                    chain: self.chain(t, q, sc)?,
                }))
            }
        }
    }

    /// Returns the chain applying `conds` in order, then `rest`.
    fn filtered(
        &mut self,
        conds: &[Tm],
        rest: Tm,
        q: &mut QueryCx,
        sc: &Scope,
    ) -> Result<Chain, Error> {
        let mut sc = sc.clone();
        let mut steps = Vec::new();
        let mut silent = true;
        for c in conds {
            let mut c = *c;
            while self.rw.static_route
                && let Kind::Case { scrutinee, arms } = self.kind(c)
                && let Kind::Var(v) = self.kind(scrutinee)
                && let Some(&k) = sc.known.get(&v)
            {
                let CaseArm {
                    var: x, body: arm, ..
                } = arms
                    .into_iter()
                    .find(|a| a.ctor == k)
                    .ok_or(Broken::KnownArmMissing)?;
                steps.push(Step::Bind(x, Eval::Expr(scrutinee)));
                sc = sc.bind_known(x, Some(k));
                c = arm;
            }
            match self.literal(c) {
                Some(true) => continue,
                Some(false) if silent => return Ok(nothing()),
                Some(false) => return Ok(chain(steps, End::Nothing)),
                None => {}
            }
            silent = silent && self.scalar(c) && self.total(c);
            let (lets, c) = self.lift_here(c, q, &sc)?;
            steps.extend(binds(lets));
            steps.push(Step::Filter(c));
        }
        let rest = self.chain(rest, q, &sc)?;
        if silent && is_nothing(&rest) {
            return Ok(nothing());
        }
        Ok(prepend(steps, rest))
    }

    fn chain(&mut self, t: Tm, q: &mut QueryCx, sc: &Scope) -> Result<Chain, Error> {
        self.step(t)?;
        match self.kind(t).form() {
            Form::Empty => Ok(nothing()),
            Form::One(e) => {
                let (lets, e) = self.lift_here(e, q, sc)?;
                Ok(chain(binds(lets), End::Emit(e)))
            }
            Form::Union(a, b) => {
                let mut parts = Vec::new();
                for x in [a, b] {
                    let c = self.chain(x, q, sc)?;
                    match c {
                        Chain {
                            steps,
                            end: End::Fork(cs),
                        } if steps.is_empty() => parts.extend(cs),
                        c if is_nothing(&c) && self.rw.prune => {}
                        c => parts.push(c),
                    }
                }
                Ok(match parts.len() {
                    0 => nothing(),
                    1 => parts.pop().expect("one chain"),
                    _ => chain(Vec::new(), End::Fork(parts)),
                })
            }
            Form::If(_, _, b) if self.is_empty_set(b) => {
                let (conds, rest) = self.peel(t);
                self.filtered(&conds, rest, q, sc)
            }
            Form::If(c, a, b) => {
                let (lets, c) = self.lift_here(c, q, sc)?;
                let end = match self.literal(c) {
                    Some(true) => return Ok(prepend(binds(lets), self.chain(a, q, sc)?)),
                    Some(false) => return Ok(prepend(binds(lets), self.chain(b, q, sc)?)),
                    None => End::If(
                        c,
                        Box::new(self.chain(a, q, sc)?),
                        Box::new(self.chain(b, q, sc)?),
                    ),
                };
                Ok(chain(binds(lets), end))
            }
            Form::Case(scrutinee, arms) => {
                if self.rw.static_route
                    && let Kind::Var(v) = self.kind(scrutinee)
                    && let Some(&c) = sc.known.get(&v)
                {
                    let CaseArm { var: x, body, .. } = arms
                        .iter()
                        .find(|a| a.ctor == c)
                        .cloned()
                        .ok_or(Broken::KnownArmMissing)?;
                    let rest = self.chain(body, q, &sc.bind_known(x, Some(c)))?;
                    return Ok(prepend(vec![Step::Bind(x, Eval::Expr(scrutinee))], rest));
                }
                let (lets, s) = self.lift_here(scrutinee, q, sc)?;
                let mut out = Vec::new();
                for &CaseArm {
                    ctor: c,
                    var: x,
                    body,
                } in arms
                {
                    out.push(CaseArm {
                        ctor: c,
                        var: x,
                        body: self.chain(body, q, &sc.bind_known(x, Some(c)))?,
                    });
                }
                Ok(chain(binds(lets), End::Case(s, out)))
            }
            Form::Let(x, e, b) => {
                let e = self.in_chain(q, sc, |p| p.eval(e))?;
                let rest = self.chain(b, q, &sc.bind(x))?;
                Ok(prepend(vec![Step::Bind(x, e)], rest))
            }
            Form::For(y, src, body) => self.for_chain(y, src, body, q, sc),
            Form::LetBang(..) | Form::Block(..) | Form::Whole => {
                let y = self.fresh("%e", self.elem_ty(t)?);
                let body = self.var_tm(y);
                let ty = self.ty(t);
                let body = self.b().singleton(body, ty);
                self.for_chain(y, t, body, q, sc)
            }
        }
    }

    fn elem_ty(&self, set: Tm) -> Result<Ty, Error> {
        match self.t.ty(set) {
            Ty::Set(e) | Ty::NonEmpty(e) => Ok((**e).clone()),
            other => Err(Broken::RangeNotSet(other.clone()).into()),
        }
    }

    fn for_chain(
        &mut self,
        y: Var,
        src: Tm,
        body: Tm,
        q: &mut QueryCx,
        sc: &Scope,
    ) -> Result<Chain, Error> {
        self.refuse(src)?;
        if let Some((r, ctors)) = self.rel_source(src) {
            if (self.rw.unswitch || self.bounded)
                && let Some(split) = self.split_join(y, src, body)?
            {
                return self.chain(split, q, sc);
            }
            let rows = Rows {
                rel: r,
                ctors: &ctors,
                var: y,
            };
            return self.join(rows, body, q, sc);
        }
        if self.rw.group_agg
            && !self.bounded
            && let Some(c) = self.fused_group(y, src, body, q, sc)?
        {
            return Ok(c);
        }
        if let Kind::Restrict(inner, s) = self.kind(src)
            && !self.scalar(inner)
        {
            let z = self.fresh("%e", self.elem_ty(inner)?);
            let one = self.var_tm(z);
            let inner_ty = self.ty(inner);
            let one = self.b().singleton(one, inner_ty);
            let kept = self.b().restrict(one, s);
            let body_ty = self.ty(body);
            let each = self.b().for_(y, kept, body, body_ty);
            return self.for_chain(z, inner, each, q, sc);
        }
        let (lets, s) = self.lift_here(src, q, sc)?;
        let mut steps = binds(lets);
        steps.push(Step::Unnest(y, s));
        let rest = self.chain(body, q, &sc.bind(y).times(SET_ROWS))?;
        Ok(prepend(steps, rest))
    }

    /// Returns `for x in src do body` with a condition or a scrutinee that does not depend on `x` taken out of the loop, when there is one.
    fn unswitch(&mut self, t: Tm, x: Var, src: Tm, body: Tm) -> Result<Option<Tm>, Broken> {
        let ty = self.ty(t);
        let (conds, rest) = self.peel(body);
        let prefix = self.total_prefix(&conds);
        for (slot, c) in prefix.iter() {
            if !self.reads(&c, &[x]) {
                let others = prefix.without(&[slot])?;
                let inner = self.guarded(&others, rest, &ty);
                let looped = self.b().for_(x, src, inner, ty.clone());
                return Ok(Some(self.guarded(&[c.place()], looped, &ty)));
            }
            if let Kind::Case { scrutinee, arms } = self.moved_kind(&c)
                && let Some(scrutinee) = self.part(&c, scrutinee)
                && !self.reads(&scrutinee, &[x])
            {
                let mut out = Vec::new();
                for CaseArm {
                    ctor: k,
                    var: v,
                    body: arm,
                } in arms
                {
                    let cs = prefix.with(slot, arm)?;
                    let inner = self.guarded(&cs, rest, &ty);
                    out.push(CaseArm {
                        ctor: k,
                        var: v,
                        body: self.b().for_(x, src, inner, ty.clone()),
                    });
                }
                return Ok(Some(self.b().case(scrutinee.place(), out, ty)));
            }
        }
        let head = match self.kind(rest).form() {
            Form::Case(scrutinee, _) => scrutinee,
            Form::If(c, ..) => c,
            Form::Empty
            | Form::One(_)
            | Form::Union(..)
            | Form::For(..)
            | Form::Let(..)
            | Form::LetBang(..)
            | Form::Block(..)
            | Form::Whole => return Ok(None),
        };
        let Some(head) = self.after_prefix(&prefix, head) else {
            return Ok(None);
        };
        if self.reads(&head, &[x]) {
            return Ok(None);
        }
        let head = head.place();
        Ok(match self.kind(rest).form() {
            Form::Case(_, arms) => {
                let mut out = Vec::new();
                for &CaseArm {
                    ctor: k,
                    var: v,
                    body: arm,
                } in arms
                {
                    let inner = self.guarded(&conds, arm, &ty);
                    out.push(CaseArm {
                        ctor: k,
                        var: v,
                        body: self.b().for_(x, src, inner, ty.clone()),
                    });
                }
                Some(self.b().case(head, out, ty))
            }
            Form::If(_, a, b) => {
                let a = self.guarded(&conds, a, &ty);
                let b = self.guarded(&conds, b, &ty);
                let a = self.b().for_(x, src, a, ty.clone());
                let b = self.b().for_(x, src, b, ty.clone());
                Some(self.b().if_(head, a, b, ty))
            }
            Form::Empty
            | Form::One(_)
            | Form::Union(..)
            | Form::For(..)
            | Form::Let(..)
            | Form::LetBang(..)
            | Form::Block(..)
            | Form::Whole => None,
        })
    }
}

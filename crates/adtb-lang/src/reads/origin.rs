//! Where the rows a term's value holds were read from: the relation, constructor and state of
//! each, found by one forward pass over the terms of a body.

#![deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]

use std::collections::{BTreeMap, BTreeSet};

use super::{Bodies, CaseArm, dead, declared, parameters, stored_field};
use crate::kernel::{Agg, Kind, Terms, Tm, Transition, Var};
use crate::limit::{self, Pass};
use crate::schema::{FieldRef, Schema, has_param};
use crate::types::{FnId, RelId, Ty, TypeId};

/// The state of the database a row is read at. Rows of one relation in one known state are equal
/// exactly when their keys are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum State {
    Now,
    Inserted,
    Deleted,
    Prior,
    /// A state no rule names, such as one an `at` reads: equal to no other.
    Unknown,
}

/// A stored row's relation, constructor and state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Origin {
    rel: RelId,
    ctor: u32,
    state: State,
}

impl Origin {
    pub(super) fn rel(self) -> RelId {
        self.rel
    }

    pub(super) fn ctor(self) -> u32 {
        self.ctor
    }
}

/// The stored rows a value holds at any depth, or a set's elements hold: the origin of each,
/// whether a form no rule covers may put rows of any relation there, and whether it may hold a
/// value that is not a stored row as read.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Flow {
    origins: BTreeSet<Origin>,
    unknown: bool,
    loose: bool,
    keys: BTreeSet<KeySource>,
}

/// Where a key a value holds was read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeySource {
    /// The field that declares it, of the rows of the relation given where the field's type is a
    /// parameter's.
    Field(FieldRef, Option<RelId>),
    /// A row the text ranges over or follows.
    Row,
    /// No rule says where, as for a parameter.
    Unknown,
}

impl Flow {
    fn built() -> Flow {
        Flow {
            loose: true,
            ..Flow::default()
        }
    }

    fn unknown() -> Flow {
        Flow {
            unknown: true,
            ..Flow::built().given()
        }
    }

    /// Returns this flow with a key no field gave.
    fn given(mut self) -> Flow {
        self.keys.insert(KeySource::Unknown);
        self
    }

    fn stored(schema: &Schema, rel: RelId, ctors: Option<&[u32]>, state: State) -> Flow {
        let n = schema.ty(schema.relation(rel).elem_def).ctors().len();
        let every: Vec<u32> =
            (0..u32::try_from(n).expect("a sum has fewer than 2^32 constructors")).collect();
        Flow {
            origins: ctors
                .unwrap_or(&every)
                .iter()
                .map(|&ctor| Origin { rel, ctor, state })
                .collect(),
            ..Flow::default()
        }
    }

    fn join(&mut self, other: Flow) {
        self.origins.extend(other.origins);
        self.unknown |= other.unknown;
        self.loose |= other.loose;
        self.keys.extend(other.keys);
    }

    fn loosened(mut self) -> Flow {
        self.loose = true;
        self
    }

    pub(super) fn origins(&self) -> &BTreeSet<Origin> {
        &self.origins
    }

    /// Returns the sources of the keys the value holds outside the stored rows it holds.
    pub(super) fn keys(&self) -> &BTreeSet<KeySource> {
        &self.keys
    }

    pub(super) fn is_unknown(&self) -> bool {
        self.unknown
    }

    /// Returns whether every value is a row of one relation as stored in one state, so values
    /// are equal exactly when their keys are.
    pub(super) fn keyed(&self) -> bool {
        let mut at = self.origins.iter().map(|o| (o.rel, o.state));
        let first = at.next();
        !self.unknown
            && !self.loose
            && first.is_none_or(|(_, s)| s != State::Unknown)
            && at.all(|x| Some(x) == first)
    }
}

/// What the parameters of the body a pass judges hold, and whether the body runs under an `at`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Context {
    /// What each parameter of the root's chain of abstractions holds, by position.
    args: Vec<Flow>,
    /// What each parameter of that chain past `args` holds.
    rest: Flow,
    at: bool,
}

impl Context {
    /// Returns the context of a query: its parameters hold values a client gives.
    pub(super) fn query() -> Context {
        Context {
            args: Vec::new(),
            rest: Flow::built().given(),
            at: false,
        }
    }

    /// Returns the context of a function body called with arguments holding `args`.
    pub(super) fn call(args: Vec<Flow>, at: bool) -> Context {
        Context {
            args,
            rest: Flow::unknown(),
            at,
        }
    }

    /// Returns the context of the parts of a user aggregate, whose parameters hold rows of any
    /// relation.
    pub(super) fn aggregate(at: bool) -> Context {
        Context {
            args: Vec::new(),
            rest: Flow::unknown(),
            at,
        }
    }
}

/// How a variable is bound.
#[derive(Clone, Debug)]
enum Binder {
    /// To the value of a term.
    Value(Tm),
    /// To each element of a set term.
    Elements(Tm),
    /// To the value of a scrutinee of an arm of constructor index.
    Arm(Tm, u32),
    /// To a row stored in a relation, of the constructors given, by the term binding it.
    Stored(Tm, RelId, Option<Vec<u32>>),
    /// By the fixpoint term given.
    Fix(Tm),
    /// By a form no rule covers.
    Unknown,
}

/// The origins of the terms of one body judged in one context.
pub(super) struct Flows<'t> {
    terms: &'t Terms,
    params: BTreeMap<Var, Flow>,
    at: bool,
    binders: BTreeMap<Var, Binder>,
    under_at: BTreeSet<Tm>,
    /// The flow of each term, with the open fixpoints it was found by.
    memo: BTreeMap<Tm, (Flow, Open)>,
    fix: BTreeMap<Var, Flow>,
    /// The variables of each fixpoint whose flows are being found, outermost first.
    open: Vec<Vec<Var>>,
    /// The open fixpoints read since the flow being found began.
    read: Open,
}

/// A set of open fixpoints, a bit for each by its depth, the last for every deeper one too.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Open(u128);

impl Open {
    fn at(depth: usize) -> Open {
        Open(1 << depth.min(127))
    }

    fn holds(self, other: Open) -> bool {
        self.0 & other.0 != 0
    }

    fn with(self, other: Open) -> Open {
        Open(self.0 | other.0)
    }

    fn without(self, other: Open) -> Open {
        Open(self.0 & !other.0)
    }
}

impl<'t> Flows<'t> {
    /// Returns the pass over the terms under `roots`, the parameters of the first root's chain of
    /// abstractions holding what `ctx` gives.
    pub(super) fn new(terms: &'t Terms, roots: &[Tm], ctx: &Context) -> Flows<'t> {
        let params = roots
            .first()
            .map(|&r| parameters(terms, r))
            .unwrap_or_default()
            .into_iter()
            .zip(
                ctx.args
                    .iter()
                    .cloned()
                    .chain(std::iter::repeat(ctx.rest.clone())),
            )
            .collect();
        let mut flows = Flows {
            terms,
            params,
            at: ctx.at,
            binders: BTreeMap::new(),
            under_at: BTreeSet::new(),
            memo: BTreeMap::new(),
            fix: BTreeMap::new(),
            open: Vec::new(),
            read: Open::default(),
        };
        flows.bind(roots);
        flows
    }

    /// Record the binder of each variable under `roots` and each term under an `at`.
    fn bind(&mut self, roots: &[Tm]) {
        let terms = self.terms;
        let mut seen = BTreeSet::new();
        let mut stack: Vec<(Tm, bool)> = roots.iter().map(|&r| (r, false)).collect();
        while let Some((t, at)) = stack.pop() {
            if !seen.insert((t, at)) {
                continue;
            }
            if at {
                self.under_at.insert(t);
            }
            let mut bound = |v: Var, b: Binder| {
                self.binders.insert(v, b);
            };
            match terms.kind(t) {
                Kind::For(x, e, _) => bound(*x, Binder::Elements(*e)),
                Kind::Let(v, e, _) => bound(*v, Binder::Value(*e)),
                Kind::Case { scrutinee, arms } => {
                    for &CaseArm {
                        ctor: c, var: v, ..
                    } in arms
                    {
                        bound(v, Binder::Arm(*scrutinee, c));
                    }
                }
                Kind::Agg { var, source, .. }
                | Kind::Group { var, source, .. }
                | Kind::Top { var, source, .. }
                | Kind::Present { var, source, .. } => bound(*var, Binder::Elements(*source)),
                Kind::Fix(binds, _) => {
                    for &(v, _) in binds {
                        bound(v, Binder::Fix(t));
                    }
                }
                Kind::Replace(_, rows, f) => {
                    if let Kind::Lam(v, _) = terms.kind(*f) {
                        bound(*v, Binder::Elements(*rows));
                    }
                }
                Kind::Upsert {
                    rel,
                    rows,
                    old,
                    new,
                    ..
                } => {
                    let ctors = if let Ty::Data { ctors, .. } = &terms.var_info(*old).ty {
                        ctors.clone()
                    } else {
                        None
                    };
                    bound(*old, Binder::Stored(t, *rel, ctors));
                    bound(*new, Binder::Elements(*rows));
                }
                Kind::LetBang(v, ..) => bound(*v, Binder::Unknown),
                Kind::Var(..)
                | Kind::Const(..)
                | Kind::Prim(..)
                | Kind::Record(..)
                | Kind::Field(..)
                | Kind::Ctor { .. }
                | Kind::If(..)
                | Kind::App(..)
                | Kind::Call { .. }
                | Kind::Caller
                | Kind::Key(..)
                | Kind::KeyOf(..)
                | Kind::Deref { .. }
                | Kind::Tag(..)
                | Kind::Try(..)
                | Kind::Rel(..)
                | Kind::Transition(..)
                | Kind::Restrict(..)
                | Kind::EmptySet
                | Kind::Singleton(..)
                | Kind::Union(..)
                | Kind::IsEmpty(..)
                | Kind::Exists(..)
                | Kind::Fresh(..)
                | Kind::Placeholder { .. }
                | Kind::Only(..)
                | Kind::At { .. }
                | Kind::AtApart { .. }
                | Kind::Reject(..)
                | Kind::Unreachable
                | Kind::Skip
                | Kind::Insert(..)
                | Kind::Delete(..)
                | Kind::Lam(..)
                | Kind::Rejects { .. }
                | Kind::Par(..)
                | Kind::Fail(..)
                | Kind::Block(..)
                | Kind::Transact(..) => {}
            }
            let inside = at || terms.kind(t).is_at();
            stack.extend(terms.children(t).into_iter().map(|c| (c, inside)));
        }
    }

    /// Returns whether `t` is evaluated under an `at`.
    pub(super) fn at(&self, t: Tm) -> bool {
        self.at || self.under_at.contains(&t)
    }

    /// Returns what the value of `t` holds.
    pub(super) fn flow(&mut self, bodies: &mut Bodies, t: Tm) -> Flow {
        let mut chain = Vec::new();
        let mut end = t;
        while !self.memo.contains_key(&end)
            && let Kind::Var(v) = self.terms.kind(end)
            && !self.params.contains_key(v)
            && !self.fix.contains_key(v)
            && let Some(Binder::Value(e) | Binder::Elements(e)) = self.binders.get(v)
        {
            chain.push(end);
            end = *e;
        }
        let (mut out, by) = match self.memo.get(&end) {
            Some(found) => found.clone(),
            None => {
                let outer = std::mem::take(&mut self.read);
                let raw = self.raw(bodies, end);
                let f = typed(bodies.schema, self.terms.ty(end), raw);
                let by = std::mem::replace(&mut self.read, outer);
                self.memo.insert(end, (f.clone(), by));
                (f, by)
            }
        };
        self.read = self.read.with(by);
        for &x in chain.iter().rev() {
            out = typed(bodies.schema, self.terms.ty(x), out);
            self.memo.insert(x, (out.clone(), by));
        }
        out
    }

    fn state(&self, t: Tm, state: State) -> State {
        if self.at(t) { State::Unknown } else { state }
    }

    fn join(&mut self, bodies: &mut Bodies, ts: impl IntoIterator<Item = Tm>) -> Flow {
        let mut out = Flow::default();
        for t in ts {
            out.join(self.flow(bodies, t));
        }
        out
    }

    fn var(&mut self, bodies: &mut Bodies, v: Var) -> Flow {
        if let Some(f) = self.params.get(&v).or_else(|| self.fix.get(&v)) {
            if let Some(depth) = self.open.iter().rposition(|vars| vars.contains(&v)) {
                self.read = self.read.with(Open::at(depth));
            }
            return f.clone();
        }
        match self.binders.get(&v).cloned() {
            Some(Binder::Value(e) | Binder::Elements(e)) => self.flow(bodies, e),
            Some(Binder::Arm(s, c)) => {
                let mut f = self.flow(bodies, s);
                if let Ty::Data { def, .. } = self.terms.ty(s) {
                    let schema = bodies.schema;
                    f.origins
                        .retain(|o| schema.relation(o.rel).elem_def != *def || o.ctor == c);
                }
                f
            }
            Some(Binder::Stored(t, rel, ctors)) => Flow::stored(
                bodies.schema,
                rel,
                ctors.as_deref(),
                self.state(t, State::Now),
            ),
            Some(Binder::Fix(t)) => {
                self.flow(bodies, t);
                self.fix.get(&v).cloned().unwrap_or_else(Flow::unknown)
            }
            Some(Binder::Unknown) | None => Flow::unknown(),
        }
    }

    /// Returns what `t`, the key of `x`, holds: a key the own key field of `x` declares where `x` may
    /// be no stored row.
    fn key(&mut self, bodies: &mut Bodies, t: Tm, x: Tm) -> Flow {
        let schema = bodies.schema;
        if let Ty::Key { rel, .. } = self.terms.ty(t)
            && let Some(r) = declared(schema, *rel)
            && let [k] = schema.relation(r).key.as_slice()
            && schema.self_key(r, k)
            && self.flow(bodies, x).loose
        {
            return self.field(bodies, x, k);
        }
        Flow {
            keys: BTreeSet::from([KeySource::Row]),
            ..Flow::built()
        }
    }

    /// Returns what field `name` of `x` holds: the keys the field declares, and those `x` holds where
    /// a parameter types the field or it declares none.
    fn field(&mut self, bodies: &mut Bodies, x: Tm, name: &str) -> Flow {
        let mut f = self.flow(bodies, x).loosened();
        let schema = bodies.schema;
        let (mut declaring, mut built) = (BTreeSet::new(), false);
        for d in stored_field(schema, self.terms, x, name).1 {
            let ty = &schema.ty(d.def()).field_def(d).ty;
            if ty.mentions(&is_key) {
                declaring.insert(KeySource::Field(d, None));
            }
            if has_param(ty) {
                built = true;
                let rels = f.origins.iter().map(|o| o.rel);
                let of = rels.filter(|r| schema.relation(*r).elem_def == d.def());
                declaring.extend(of.map(|r| KeySource::Field(d, Some(r))));
            }
        }
        // A field typed by a parameter holds what a value built at hand gave it.
        if !declaring.is_empty() && !built {
            f.keys.clear();
        }
        f.keys.extend(declaring);
        f
    }

    /// Returns what the value of `t` holds, before its type limits it: rows of any relation where
    /// the spend of the text runs out, which the read set meets at its next charge.
    fn raw(&mut self, bodies: &mut Bodies, t: Tm) -> Flow {
        if limit::charge(Pass::Reads, self.terms.ty(t).nodes()).is_err() {
            return Flow::unknown();
        }
        let terms = self.terms;
        let schema = bodies.schema;
        match terms.kind(t) {
            Kind::Var(v) => self.var(bodies, *v),
            Kind::Rel(r, set) => {
                Flow::stored(schema, *r, set.as_deref(), self.state(t, State::Now))
            }
            Kind::Transition(tr, r, set) => {
                let state = match tr {
                    Transition::Inserted => State::Inserted,
                    Transition::Deleted => State::Deleted,
                    Transition::Prior => State::Prior,
                };
                Flow::stored(schema, *r, set.as_deref(), self.state(t, state))
            }
            Kind::Deref { key, admits, .. } => {
                if let Ty::Key { rel, .. } = terms.ty(*key)
                    && let Some(rel) = declared(schema, *rel)
                {
                    Flow::stored(schema, rel, admits.as_deref(), self.state(t, State::Now))
                } else {
                    Flow::unknown()
                }
            }
            Kind::Const(..)
            | Kind::Caller
            | Kind::KeyOf(..)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. } => Flow::built().given(),
            Kind::Key(x) => self.key(bodies, t, *x),
            Kind::Tag(..) | Kind::IsEmpty(..) | Kind::Exists(..) | Kind::Lam(..) => Flow::built(),
            Kind::EmptySet | Kind::Reject(..) | Kind::Unreachable | Kind::Skip | Kind::Fail(..) => {
                Flow::default()
            }
            Kind::Prim(_, xs) => self.join(bodies, xs.iter().copied()).loosened().given(),
            Kind::Record(fs) | Kind::Ctor { fields: fs, .. } => {
                let mut out = Flow::built();
                for &(_, a) in fs {
                    out.join(self.flow(bodies, a));
                    if let Kind::Field(row, _) = terms.kind(a)
                        && terms.is_transport(a)
                    {
                        out.join(self.flow(bodies, *row).loosened());
                    }
                }
                out
            }
            Kind::Field(x, name) if terms.ty(t).mentions(&is_key) => self.field(bodies, *x, name),
            Kind::Field(x, _) => self.flow(bodies, *x).loosened(),
            Kind::Case { scrutinee, arms } => {
                let live: Vec<Tm> = arms
                    .iter()
                    .filter(|&&CaseArm { ctor: c, .. }| !dead(terms, *scrutinee, c))
                    .map(|a| a.body)
                    .collect();
                self.join(bodies, live)
            }
            Kind::If(c, a, b) => {
                let live: Vec<Tm> = [
                    (*a, crate::schema::ctor::TRUE),
                    (*b, crate::schema::ctor::FALSE),
                ]
                .into_iter()
                .filter(|&(_, k)| !dead(terms, *c, k))
                .map(|(x, _)| x)
                .collect();
                self.join(bodies, live)
            }
            Kind::Let(_, _, b)
            | Kind::LetBang(_, _, b)
            | Kind::Block(_, b)
            | Kind::For(_, _, b)
            | Kind::At { body: b, .. } => self.flow(bodies, *b),
            Kind::Try(x)
            | Kind::Only(x)
            | Kind::Transact(x, _)
            | Kind::Singleton(x)
            | Kind::Top { source: x, .. }
            | Kind::Present { source: x, .. } => self.flow(bodies, *x),
            Kind::Restrict(x, cs) => {
                let mut f = self.flow(bodies, *x);
                if let Ty::Set(e) | Ty::NonEmpty(e) = terms.ty(t)
                    && let Ty::Data { def, .. } = &**e
                {
                    f.origins.retain(|o| {
                        schema.relation(o.rel).elem_def != *def || cs.contains(&o.ctor)
                    });
                }
                f
            }
            Kind::Union(a, b) => self.join(bodies, [*a, *b]),
            Kind::Agg { op, body, .. } => {
                let mut f = self.flow(bodies, *body).loosened();
                f.unknown |= matches!(op, Agg::User(_));
                f
            }
            Kind::Group { source, by, .. } => self.join(bodies, [*source, *by]).loosened(),
            Kind::Fix(binds, body) => {
                for &(v, _) in binds {
                    self.fix.insert(v, Flow::default());
                }
                let here = Open::at(self.open.len());
                self.open.push(binds.iter().map(|&(v, _)| v).collect());
                loop {
                    if limit::charge(Pass::Reads, binds.len() + self.memo.len()).is_err() {
                        self.open.pop();
                        return Flow::unknown();
                    }
                    // A flow only grows, over the finitely many origins of the schema.
                    let next: Vec<(Var, Flow)> = binds
                        .iter()
                        .map(|&(v, e)| {
                            let mut grown = self.fix[&v].clone();
                            grown.join(self.flow(bodies, e));
                            (v, grown)
                        })
                        .collect();
                    let changed = next.iter().any(|(v, f)| self.fix.get(v) != Some(f));
                    self.fix.extend(next);
                    if !changed {
                        break;
                    }
                    self.memo.retain(|_, (_, by)| !by.holds(here));
                }
                let out = self.flow(bodies, *body);
                self.open.pop();
                // What was found by this fixpoint now rests on what the fixpoint itself read.
                self.read = self.read.without(here);
                for (_, by) in self.memo.values_mut().filter(|(_, by)| by.holds(here)) {
                    *by = by.without(here).with(self.read);
                }
                out
            }
            Kind::Call { func, args, .. } => {
                let args = args.iter().map(|&a| self.flow(bodies, a)).collect();
                called(bodies, *func, Context::call(args, self.at(t)))
            }
            Kind::App(..)
            | Kind::AtApart { .. }
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Upsert { .. }
            | Kind::Rejects { .. }
            | Kind::Par(..) => Flow::unknown(),
        }
    }
}

/// Returns what a call of `f` in `ctx` returns: what the body returns, judged with its parameters
/// holding the arguments' rows. A call of a function with no body, or of one being judged,
/// returns rows of any relation.
fn called(bodies: &mut Bodies, f: FnId, ctx: Context) -> Flow {
    let key = (f, ctx);
    if let Some(done) = bodies.flows.get(&key) {
        return done.clone().unwrap_or_else(Flow::unknown);
    }
    let Some(body) = bodies.program.function_source(f) else {
        return Flow::unknown();
    };
    bodies.flows.insert(key.clone(), None);
    let mut flows = Flows::new(body.terms(), &[body.root()], &key.1);
    let mut inner = body.root();
    while let Kind::Lam(_, b) = body.terms().kind(inner) {
        inner = *b;
    }
    let out = flows.flow(bodies, inner);
    bodies.flows.insert(key, Some(out.clone()));
    out
}

fn is_key(ty: &Ty) -> bool {
    matches!(ty, Ty::Key { .. })
}

/// Returns `f` limited to the rows and keys a value of `ty` can hold.
fn typed(schema: &Schema, ty: &Ty, mut f: Flow) -> Flow {
    if has_param(ty) {
        return f;
    }
    if !f.keys.is_empty() && !ty.mentions(&is_key) {
        f.keys.clear();
    }
    let mut defs: BTreeSet<TypeId> = BTreeSet::new();
    schema.reached(ty, &mut defs, &mut BTreeSet::new());
    f.origins
        .retain(|o| defs.contains(&schema.relation(o.rel).elem_def));
    f.unknown &= schema.relations.iter().any(|r| defs.contains(&r.elem_def));
    f
}

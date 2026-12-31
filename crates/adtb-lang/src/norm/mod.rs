//! Normalise checked programs to the terms planners and the reference interpreter run.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::OnceLock;

use crate::capability::{self, RootKind};
pub use crate::capability::{Root, RootBody};
use crate::elab::{
    Adhoc, AdhocCommand, AsCommitted, AsSchema, Compiled, EngineIndexes, Judged, Program,
    ProgramBody, Query, Txn, bodies,
};
use crate::kernel::{Build, CaseArm, Form, Frees, Invalid, Kind, Node, Site, Terms, Tm, Var, Vars};
use crate::limit::{Pass, charge, charged_by, uncharged};
use crate::schema::{Schema, restrict};
use crate::types::*;

mod env;
mod fix;
mod limit;
mod normal;
mod totality;

use env::{Depths, Env};
pub use fix::{bounded, stratified};
#[cfg(feature = "testing")]
pub use limit::MAX_RUN_HEIGHT;
pub use limit::Written;
use limit::{Budget, within_run_bound};
pub use normal::{
    AdhocParts, NormalAdhoc, NormalAggregate, NormalProgram, NormalQuery, QueryParts,
};
pub use totality::{Totality, literal_count};

/// Why a body has no normal form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cause {
    /// The body expands past a limit of this build on the height of what is normalised or
    /// planned, or its text spent past its allowance.
    TooLarge(Option<crate::limit::Spent>),
    /// Normalising the body breaks a guarantee of the checker.
    Stuck(&'static str),
    /// A term of the body breaks an invariant of the kernel, and how.
    Invalid(Box<(Invalid, String)>),
}

impl std::fmt::Display for Cause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Cause::TooLarge(None) => f.write_str("the text expands past this build's limits"),
            Cause::TooLarge(Some(s)) => s.fmt(f),
            Cause::Stuck(m) => f.write_str(m),
            Cause::Invalid(b) => f.write_str(&b.1),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub root: Root,
    pub cause: Cause,
}

impl Error {
    /// Returns the error of a term of `terms` that breaks an invariant of the kernel.
    fn invalid(schema: &Schema, root: Root, terms: &Terms, e: Invalid) -> Error {
        let shown = format!(
            "kernel term {:?} breaks the invariant that the checker guarantees: {} ({:?} : {})",
            e.at(),
            e.reason(),
            terms.kind(e.at()),
            schema.show_ty(terms.ty(e.at()))
        );
        Error {
            root,
            cause: Cause::Invalid(Box::new((e, shown))),
        }
    }

    /// Returns the kernel term that breaks an invariant of the kernel, when this is the error.
    pub fn broken(&self) -> Option<&Invalid> {
        match &self.cause {
            Cause::Invalid(b) => Some(&b.0),
            Cause::TooLarge(_) | Cause::Stuck(_) => None,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.cause.fmt(f)
    }
}

fn at<T>(root: Root, r: Result<T, Cause>) -> Result<T, Error> {
    r.map_err(|cause| Error { root, cause })
}

/// Normalise every body of a checked schema a database holds, which charges no text.
pub fn program(c: &Compiled<impl AsSchema>) -> Result<NormalProgram, Error> {
    uncharged(|| new_program(c))
}

/// Normalise every body of a checked schema new text states or changes, charging the text this
/// thread compiles.
pub fn new_program(c: &Compiled<impl AsSchema>) -> Result<NormalProgram, Error> {
    program_ending(c, false)
}

/// Normalise every body of a checked schema, with a last step when `stepped` that measures the
/// terms the last body added, as the first step of a body after it does.
fn program_ending(c: &Compiled<impl AsSchema>, stepped: bool) -> Result<NormalProgram, Error> {
    let program = NormalProgram::normalised(c, stepped)?;
    within_run_bound(
        program.terms(),
        program
            .bodies()
            .into_iter()
            // A function is planned only inlined into its caller, which passes the bound itself.
            .filter(|RootBody { root, .. }| !matches!(root, Root::Function(_)))
            .map(|RootBody { root, body: t, .. }| (root, t)),
    )?;
    Ok(program)
}

/// Normalise every body of a checked schema as [`new_program`] does, charging last what `c` lacks: the
/// uniques and indexes of the engine's own relation variables. A refusal may name another body, or
/// another allowance, than one of a program that holds them.
///
/// Precondition: the bodies of `c` were walked as [`EngineIndexes::Charged`] says.
pub(crate) fn program_charging(c: &Compiled<impl AsSchema>) -> Result<NormalProgram, Error> {
    static CHARGED: OnceLock<EngineCharge> = OnceLock::new();
    let last = c.program().roots().last().map(ProgramBody::root);
    let followed = last.is_some_and(|root| {
        matches!(
            root,
            Root::IndexField(..) | Root::ViewIndexField(..) | Root::Aggregate(_)
        )
    });
    let program = program_ending(c, !followed)?;
    let charged = CHARGED.get_or_init(|| uncharged(EngineCharge::measured));
    let charged = if followed {
        charged.followed
    } else {
        charged.last
    };
    // The next charge of the text meets the refusal.
    charge(Pass::Normalise, charged).ok();
    Ok(program)
}

/// What normalising the uniques and indexes of the engine's own relation variables charges past a
/// first step, which is the same in every schema. They come before every other body that reads a
/// row of an index and before the aggregates.
struct EngineCharge {
    /// With another body after them, whose first step measures the last of their terms.
    followed: usize,
    /// With none.
    last: usize,
}

impl EngineCharge {
    fn measured() -> EngineCharge {
        let schema = crate::schema::build(&[]).expect("the engine's declarations build");
        let charged = |engine, stepped| {
            let c = Compiled::new(&schema, bodies(&schema, None, Judged::Here, engine, None).0);
            charged_by(|| {
                program_ending(&c, stepped).expect("the engine's declarations normalise");
            })
        };
        let without = charged(EngineIndexes::Charged, true);
        EngineCharge {
            followed: charged(EngineIndexes::Checked, true) - without,
            last: charged(EngineIndexes::Checked, false) - without,
        }
    }
}

/// Normalise checked ad hoc text, inlining the functions of `p`.
pub fn adhoc(c: &Compiled<impl AsCommitted>, a: &Adhoc) -> Result<NormalAdhoc, Error> {
    adhoc_over(&c.of_adhoc(a), a)
}

/// Normalise checked ad hoc text as [`adhoc`] does.
///
/// Preconditions: `c` is the pair `a` was checked against, its temp relations included.
pub(crate) fn adhoc_over(c: &Compiled<impl AsSchema>, a: &Adhoc) -> Result<NormalAdhoc, Error> {
    let (schema, p) = (c.schema(), c.program());
    let mut n = Normaliser::new(c, a.terms());
    n.text = a.kind();
    let params = a
        .params()
        .iter()
        .map(|(name, v)| (name.clone(), n.free_var(MAIN, *v)))
        .collect();
    let mut items = Vec::with_capacity(a.items().len());
    for (i, t) in a.items().iter().enumerate() {
        items.push(n.root(Root::Item(i), *t)?);
    }
    let mut commands = Vec::with_capacity(a.commands().len());
    for (i, c) in a.commands().iter().enumerate() {
        let terms = c
            .command
            .terms()
            .into_iter()
            .map(|t| n.root(Root::Command(i), t))
            .collect::<Result<Vec<Tm>, Error>>()?;
        commands.push(AdhocCommand {
            command: c.command.with_terms(&terms),
            ..c.clone()
        });
    }
    let items_at = items.iter().enumerate().map(|(i, t)| (Root::Item(i), *t));
    let commands_at = commands.iter().enumerate().flat_map(|(i, c)| {
        c.command
            .terms()
            .into_iter()
            .map(move |t| (Root::Command(i), t))
    });
    within_run_bound(&n.out, items_at.chain(commands_at))?;
    NormalAdhoc::validated(
        schema,
        &[a.terms(), p.terms()],
        AdhocParts {
            terms: n.out,
            items,
            commands,
            params,
        },
    )
}

/// Normalise a checked registered query, inlining the functions of `p`.
pub fn query(c: &Compiled<impl AsSchema>, q: &Query) -> Result<NormalQuery, Error> {
    query_as(c, q, RootKind::Query)
}

/// Normalise a checked registered query as [`query`] does, as a root of `kind`.
pub fn query_as(
    c: &Compiled<impl AsSchema>,
    q: &Query,
    kind: RootKind,
) -> Result<NormalQuery, Error> {
    registered(c, q.terms(), q.term(), kind)
}

/// Normalise a checked registered transaction, inlining the functions of `p`.
pub fn txn(c: &Compiled<impl AsSchema>, t: &Txn) -> Result<NormalQuery, Error> {
    txn_as(c, t, RootKind::Query)
}

/// Normalise a checked registered transaction as [`txn`] does, as a root of `kind`.
pub fn txn_as(c: &Compiled<impl AsSchema>, t: &Txn, kind: RootKind) -> Result<NormalQuery, Error> {
    registered(c, t.terms(), t.term(), kind)
}

pub(crate) fn registered(
    c: &Compiled<impl AsSchema>,
    terms: &Terms,
    term: Tm,
    kind: RootKind,
) -> Result<NormalQuery, Error> {
    let schema = c.schema();
    let mut n = Normaliser::new(c, terms);
    n.text = kind;
    let (params, body) = n.under_lams(MAIN, term, usize::MAX);
    let params: Vec<Var> = params.into_iter().map(|v| n.free_var(MAIN, v)).collect();
    let body = n.root(Root::Query, body)?;
    if let Some(e) = terms.broken() {
        return Err(Error::invalid(schema, Root::Query, terms, e.clone()));
    }
    NormalQuery::validated(schema, n.out, params, body)
}

const MAIN: usize = 0;
const FNS: usize = 1;

/// A value during normalisation: a first-order term of the output, or a function.
#[derive(Clone, Debug)]
enum Val {
    Tm(Tm),
    /// A function and whether it calls a volatile one.
    Lam {
        var: Var,
        body: Tm,
        cx: Cx,
        calls: bool,
    },
    If(Tm, Rc<Held>, Rc<Held>),
    /// A choice by constructor and whether a function it chooses calls a volatile one.
    Case(Tm, Rc<Vec<CaseArm<Val>>>, bool),
    Let(Var, Tm, Rc<Held>),
    Fix(Vec<(Var, Tm)>, Rc<Held>),
}

/// A function value within others, and what [`Val::calls`] gives of it.
#[derive(Debug)]
struct Held {
    val: Val,
    calls: bool,
}

impl Val {
    fn held(self) -> Rc<Held> {
        let calls = self.calls();
        Rc::new(Held { val: self, calls })
    }

    fn chosen_by(scrutinee: Tm, arms: Vec<CaseArm<Val>>) -> Val {
        let calls = arms.iter().any(|a| a.body.calls());
        Val::Case(scrutinee, Rc::new(arms), calls)
    }

    /// Returns whether this is a function that calls a volatile one, of what it is made of holding.
    fn calls(&self) -> bool {
        match self {
            Val::Tm(_) => false,
            Val::Lam { calls, .. } | Val::Case(_, _, calls) => *calls,
            Val::If(_, a, b) => a.calls || b.calls,
            Val::Let(_, _, v) | Val::Fix(_, v) => v.calls,
        }
    }
}

/// Where a source term is normalised: its arena, the values of its variables, and the function it
/// is normalised within.
#[derive(Clone, Debug)]
struct Cx {
    arena: usize,
    env: Env,
    within: Rc<Within>,
}

/// The function a source term is normalised within.
#[derive(Debug)]
struct Within {
    targs: Vec<Ty>,
    /// Where the text normalised reaches the function: its call there, or where it is named
    /// there as a value; `None` for a term of that text.
    site: Option<Site>,
    depths: Depths,
}

impl Cx {
    fn new(arena: usize, targs: Vec<Ty>) -> Cx {
        Cx::within(arena, targs, None)
    }

    fn within(arena: usize, targs: Vec<Ty>, site: Option<Site>) -> Cx {
        Cx {
            arena,
            env: Env::default(),
            within: Rc::new(Within {
                targs,
                site,
                depths: Depths::default(),
            }),
        }
    }

    fn with(&self, var: Var, val: Val) -> Cx {
        Cx {
            arena: self.arena,
            env: self.env.with(var, val, &self.within.depths),
            within: self.within.clone(),
        }
    }

    fn get(&self, var: Var) -> Option<&Val> {
        self.env.get(var, &self.within.depths)
    }
}

/// What to do with a function once its value is known.
#[derive(Clone)]
enum Then {
    /// Apply it to this argument; the result has type `ty`.
    Apply(Val, Ty),
    /// Bind it to `var` in `body`; the result has type `ty`.
    Bind { var: Var, body: Tm, cx: Cx, ty: Ty },
}

/// A binder, a write or a condition of a [`Normaliser::spine`] already normalised, waiting for
/// its body.
enum Wrap {
    Block(Tm, Ty),
    LetBang(Var, Tm, Ty),
    Let(Var, Tm, Ty),
    /// An `If` with its condition and then branch; the body is its else branch.
    If(Tm, Val, Ty),
    /// The tail whose normal form the body is, memoised once known.
    Memo(MemoKey),
}

/// What the normal form of a term depends on.
#[derive(PartialEq, Eq, Hash)]
struct MemoKey {
    arena: usize,
    term: Tm,
    targs: Vec<Ty>,
    /// The terms its free variables are bound to, in the order [`Normaliser::free_vars`] gives.
    vals: Vec<Option<Tm>>,
}

/// Charge the text for `nodes` the normaliser visits or makes.
fn visited(nodes: usize) -> Result<(), Cause> {
    charge(Pass::Normalise, nodes).map_err(|s| Cause::TooLarge(Some(s)))
}

struct Normaliser<'a> {
    schema: &'a Schema,
    src: [&'a Terms; 2],
    fns: &'a [Option<Tm>],
    program: &'a Program,
    out: Terms,
    out_frees: Frees,
    tot: Totality<'a>,
    free: HashMap<(usize, Var), Var>,
    frees: [Frees; 2],
    memo: HashMap<MemoKey, Tm>,
    /// The body of the root being normalised.
    body: Option<(usize, Tm)>,
    /// Whether each term asked of each arena calls a volatile function.
    volatile: HashMap<(usize, Tm), bool>,
    /// The binders of function values that [`Normaliser::then`] is continuing under.
    entered: BTreeSet<Var>,
    budget: Budget,
    /// The kind of the text normalised: its ad hoc items and commands, or its registered body.
    text: RootKind,
    /// Whether every deref of the root being normalised is partial.
    unchecked: bool,
    /// The kind whose entry judges totality in the root being normalised.
    root: RootKind,
}

impl<'a> Normaliser<'a> {
    /// Returns the normaliser of `terms` over `c`, inlining the functions of its program.
    fn new(c: &'a Compiled<impl AsSchema>, terms: &'a Terms) -> Self {
        let (schema, p) = (c.schema(), c.program());
        let src = [terms, p.terms()];
        let fns = p.functions();
        Normaliser {
            schema,
            src,
            fns,
            program: p,
            out: Terms::default(),
            out_frees: Frees::default(),
            tot: Totality::new(schema, RootKind::Adhoc)
                .with_aggregates(p.terms(), p.aggregate_parts()),
            free: HashMap::new(),
            frees: [Frees::default(), Frees::default()],
            memo: HashMap::new(),
            body: None,
            volatile: HashMap::new(),
            entered: BTreeSet::new(),
            budget: Budget::default(),
            text: RootKind::Adhoc,
            unchecked: false,
            root: RootKind::Adhoc,
        }
    }

    /// Normalise what follows as the body of `root`.
    fn enter(&mut self, root: Root) {
        let kind = match root {
            Root::Item(_) | Root::Command(_) | Root::Query => self.text,
            _ => capability::kind_of(self.schema, root),
        };
        self.mode(capability::entry(kind).derefs_partial(), kind);
    }

    /// Normalise what follows with every deref partial when `unchecked`, judging totality as a
    /// root of kind `root`. Clear the memo when the mode changes: a nullary function's memo key
    /// is the same in every root.
    fn mode(&mut self, unchecked: bool, root: RootKind) {
        let hiding = |k| capability::entry(k).hiding();
        if hiding(root) != hiding(self.root) {
            self.tot = Totality::new(self.schema, root)
                .with_aggregates(self.program.terms(), self.program.aggregate_parts());
            self.memo.clear();
        }
        self.root = root;
        if unchecked != self.unchecked {
            self.unchecked = unchecked;
            self.memo.clear();
        }
    }

    /// Normalise an `at` block stating a version, reached from the text normalised at the site
    /// of `cx`, as stated at that site. Kept out of `step`, whose frame bounds the depth
    /// normalised.
    #[inline(never)]
    fn sited_step(&mut self, kind: &Kind, ty: Ty, cx: &Cx) -> Result<Val, Cause> {
        let sited = cx.within.site.and_then(|s| kind.sited(s));
        self.at_step(sited.as_ref().unwrap_or(kind), ty, cx)
    }

    /// Normalise an `at` block, its derefs as the entry of an `at` body states.
    fn at_step(&mut self, kind: &Kind, ty: Ty, cx: &Cx) -> Result<Val, Cause> {
        let (unchecked, root) = (self.unchecked, self.root);
        let body = capability::entry(RootKind::AtBody);
        self.mode(unchecked || body.derefs_partial(), root);
        let v = self.congruent(kind, ty, cx);
        self.mode(unchecked, root);
        v
    }

    fn node(&self, arena: usize, t: Tm) -> &'a Node {
        let terms: &'a Terms = self.src[arena];
        terms.node(t)
    }

    fn copyable(&mut self, t: Tm) -> bool {
        self.tot.copyable(&self.out, t)
    }

    fn draws(&mut self, t: Tm) -> bool {
        self.tot.draws(&self.out, t)
    }

    fn b(&mut self) -> Build<'_> {
        Build::new(self.schema, &mut self.out)
    }

    /// Returns `t` with each variable its root binds replaced by a new one.
    fn bound_afresh(&mut self, t: Tm) -> Tm {
        let mut bound = Vec::new();
        self.out.kind(t).with_vars(&mut |v| {
            bound.push(v);
            v
        });
        let map = bound
            .into_iter()
            .map(|v| (v, self.out.var_like(v)))
            .collect();
        self.out.renamed(t, &map, &mut self.out_frees)
    }

    /// Returns a new variable for the binder `v` of the output term `body` and `body` over it, to
    /// put terms that may mention `v` under the binder.
    fn opened(&mut self, v: Var, body: Tm) -> (Var, Tm) {
        let x = self.out.var_like(v);
        let body = self
            .out
            .renamed(body, &BTreeMap::from([(v, x)]), &mut self.out_frees);
        (x, body)
    }

    /// Returns a new output variable for binder `v` of `cx`'s arena.
    fn fresh(&mut self, v: Var, cx: &Cx) -> Var {
        let info = self.src[cx.arena].var_info(v);
        self.out.var(&info.name, info.ty.subst(&cx.within.targs))
    }

    /// Returns the output variable standing for free variable `v` of `arena`.
    fn free_var(&mut self, arena: usize, v: Var) -> Var {
        if let Some(x) = self.free.get(&(arena, v)) {
            return *x;
        }
        let info = self.src[arena].var_info(v);
        let x = self.out.var(&info.name, info.ty.clone());
        self.free.insert((arena, v), x);
        x
    }

    /// Charge a step after the last body, `last`, and the terms it added after its own last step.
    fn step_after(&mut self, last: Root) -> Result<(), Error> {
        at(last, self.budget.spend(&self.out))
    }

    fn root(&mut self, root: Root, t: Tm) -> Result<Tm, Error> {
        self.enter(root);
        self.body = Some((MAIN, t));
        let v = at(root, self.norm(t, &Cx::new(MAIN, Vec::new())))?;
        at(root, self.first_order(v))
    }

    /// Split `t` into the variables of at most `n` leading `Lam`s and the body under them.
    fn under_lams(&self, arena: usize, mut t: Tm, n: usize) -> (Vec<Var>, Tm) {
        let mut vars = Vec::new();
        while vars.len() < n
            && let Kind::Lam(v, b) = &self.node(arena, t).kind
        {
            vars.push(*v);
            t = *b;
        }
        (vars, t)
    }

    /// Normalise the body under the first `arity` `Lam`s of `t`, or return `None` when a parameter or the body has a function type.
    fn function(
        &mut self,
        root: Root,
        arena: usize,
        t: Tm,
        arity: usize,
    ) -> Result<Option<(Vec<Var>, Tm)>, Error> {
        let (vars, body) = self.under_lams(arena, t, arity);
        let first_order = vars
            .iter()
            .all(|v| !self.src[arena].var_info(*v).ty.mentions_fn())
            && !self.node(arena, body).ty.mentions_fn();
        if !first_order {
            return Ok(None);
        }
        let params: Vec<Var> = vars.iter().map(|v| self.free_var(arena, *v)).collect();
        self.enter(root);
        self.body = Some((arena, body));
        let v = at(root, self.norm(body, &Cx::new(arena, Vec::new())))?;
        Ok(Some((params, at(root, self.first_order(v))?)))
    }

    /// Normalise `t`, a `Lam` over one row, to its variable and body.
    fn row_function(&mut self, root: Root, t: Tm) -> Result<(Var, Tm), Error> {
        match self.function(root, MAIN, t, 1)? {
            Some((vars, body)) => Ok((vars[0], body)),
            None => at(
                root,
                Err(Cause::Stuck("a function of a row has a function type")),
            ),
        }
    }

    fn first_order(&self, v: Val) -> Result<Tm, Cause> {
        match v {
            Val::Tm(t) => Ok(t),
            _ => Err(Cause::Stuck(
                "a function value remains where the normal form needs a first-order value",
            )),
        }
    }

    fn free_vars(&mut self, arena: usize, t: Tm) -> Result<Vars, Cause> {
        self.frees[arena].charging(self.src[arena], t, visited)
    }

    /// Returns the memo key of `t` in `cx`, or `None` when a free variable of `t` is bound to a function.
    /// The key leaves out the site of `cx`: a body reused from the memo keeps its first site.
    fn key(&mut self, t: Tm, cx: &Cx) -> Result<Option<MemoKey>, Cause> {
        let fv = self.free_vars(cx.arena, t)?;
        let mut vals = Vec::with_capacity(fv.len());
        for v in fv.iter() {
            match cx.get(*v) {
                Some(Val::Tm(x)) => vals.push(Some(*x)),
                Some(_) => return Ok(None),
                None => vals.push(None),
            }
        }
        Ok(Some(MemoKey {
            arena: cx.arena,
            term: t,
            targs: cx.within.targs.to_vec(),
            vals,
        }))
    }

    fn norm(&mut self, t: Tm, cx: &Cx) -> Result<Val, Cause> {
        self.budget.spend(&self.out)?;
        if !cx.within.targs.is_empty() {
            let copied = cx.within.targs.iter().map(Ty::nodes).sum();
            visited(copied)?;
        }
        self.budget.depth += 1;
        let v = self.norm_step(t, cx);
        self.budget.depth -= 1;
        v
    }

    fn norm_step(&mut self, t: Tm, cx: &Cx) -> Result<Val, Cause> {
        if let Some(v) = self.node(cx.arena, t).kind.as_var()
            && let Some(val) = cx.get(v)
        {
            return Ok(val.clone());
        }
        let key = self.key(t, cx)?;
        if let Some(k) = &key
            && let Some(o) = self.memo.get(k)
        {
            return Ok(Val::Tm(*o));
        }
        let v = self.step(t, cx)?;
        if let (Some(k), Val::Tm(o)) = (key, &v)
            && !self.draws(*o)
        {
            self.memo.insert(k, *o);
        }
        Ok(v)
    }

    fn tm(&mut self, t: Tm, cx: &Cx) -> Result<Tm, Cause> {
        let v = self.norm(t, cx)?;
        self.first_order(v)
    }

    fn tms(&mut self, ts: &[Tm], cx: &Cx) -> Result<Vec<Tm>, Cause> {
        ts.iter().map(|t| self.tm(*t, cx)).collect()
    }

    /// Normalise `body` with `var` bound to a fresh output variable, returning both.
    fn under(&mut self, var: Var, body: Tm, cx: &Cx) -> Result<(Var, Tm), Cause> {
        let x = self.fresh(var, cx);
        let xt = self.var_tm(x);
        let cx = cx.with(var, Val::Tm(xt));
        Ok((x, self.tm(body, &cx)?))
    }

    fn var_tm(&mut self, x: Var) -> Tm {
        self.b().var(x)
    }

    fn step(&mut self, t: Tm, cx: &Cx) -> Result<Val, Cause> {
        let node = self.node(cx.arena, t);
        let ty = node.ty.subst(&cx.within.targs);
        let kind = &node.kind;
        match kind {
            Kind::Var(v) => Ok(self.var_val(*v, cx)),
            Kind::Deref {
                key,
                reference: true,
                admits,
            } if self.unchecked => {
                let partial = Kind::Deref {
                    key: *key,
                    reference: false,
                    admits: admits.clone(),
                };
                self.congruent(&partial, ty, cx)
            }
            Kind::Const(_)
            | Kind::Caller
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::EmptySet
            | Kind::Fresh(..)
            | Kind::Unreachable
            | Kind::Skip => Ok(self.kept(kind.clone(), &ty)),
            Kind::Field(x, l) => self.field_step(t, *x, l, &ty, cx),
            Kind::Case { scrutinee, arms } => self.case_step(*scrutinee, arms, ty, cx),
            Kind::If(..) | Kind::Let(..) | Kind::LetBang(..) | Kind::Block(..) => self.spine(t, cx),
            Kind::Lam(v, b) => Ok(Val::Lam {
                var: *v,
                body: *b,
                cx: cx.clone(),
                calls: self.calls_volatile(t, cx)?,
            }),
            Kind::App(f, a) => self.app_step(*f, *a, ty, cx),
            Kind::Call {
                func,
                type_args,
                args,
                site,
            } => self.call_step(*func, *site, type_args, args, &ty, cx),
            Kind::For(v, s, b) => {
                let s = self.tm(*s, cx)?;
                let whole = self.calls_volatile(*b, cx)?;
                Ok(Val::Tm(self.for_over(*v, s, *b, whole, cx, &ty)?))
            }
            Kind::Agg { .. } => self.agg_step(kind, ty, cx),
            Kind::Group { var, source, by } => self.group_step(*var, *source, *by, &ty, cx),
            Kind::Top {
                count,
                keys,
                var,
                source,
            } => self.top_step(*count, keys, *var, *source, ty, cx),
            Kind::Present { .. } => self.present_step(kind, ty, cx),
            Kind::At { pins: Some(_), .. } if cx.within.site.is_some() => {
                self.sited_step(kind, ty, cx)
            }
            Kind::At { .. } => self.at_step(kind, ty, cx),
            Kind::Fix(binds, body) => self.fix_step(binds, *body, ty, cx),
            Kind::Replace(r, rows, f) => self.replace_step(*r, *rows, *f, cx),
            Kind::Upsert { .. } => self.upsert_step(kind, cx),
            Kind::Prim(..)
            | Kind::Record(_)
            | Kind::Ctor { .. }
            | Kind::Key(_)
            | Kind::KeyOf(..)
            | Kind::Deref { .. }
            | Kind::Tag(_)
            | Kind::Try(_)
            | Kind::Restrict(..)
            | Kind::Singleton(_)
            | Kind::Union(..)
            | Kind::IsEmpty(_)
            | Kind::Exists(_)
            | Kind::Only(_)
            | Kind::Reject(_)
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Rejects { .. }
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::Transact(..)
            | Kind::AtApart { .. }
            | Kind::Placeholder { .. } => self.congruent(kind, ty, cx),
        }
    }

    /// Normalise a chain of `Let`, `LetBang`, `Block` and `If` through their bodies and else
    /// branches in a loop, memoising each tail where the chain turns between `If` and the others.
    fn spine(&mut self, mut t: Tm, cx: &Cx) -> Result<Val, Cause> {
        let mut cx = cx.clone();
        let mut wraps = Vec::new();
        let mut in_if = self.node(cx.arena, t).kind.as_if().is_some();
        let inner = loop {
            let node = self.node(cx.arena, t);
            let is_if = node.kind.as_if().is_some();
            let links = match node.kind.form() {
                Form::If(..) | Form::Let(..) | Form::LetBang(..) | Form::Block(..) => true,
                Form::Empty
                | Form::One(_)
                | Form::Union(..)
                | Form::For(..)
                | Form::Case(..)
                | Form::Whole => false,
            };
            if links && is_if != in_if {
                in_if = is_if;
                let key = self.key(t, &cx)?;
                if let Some(k) = &key
                    && let Some(o) = self.memo.get(k)
                {
                    break Val::Tm(*o);
                }
                if let Some(k) = key {
                    wraps.push(Wrap::Memo(k));
                }
            }
            let ty = node.ty.subst(&cx.within.targs);
            match node.kind.form() {
                Form::If(c, a, b) => {
                    let c = self.tm(c, &cx)?;
                    if let Some((k, _)) = self.ctor_value(c)
                        && self.is_bool(c)
                    {
                        t = if k == 1 { a } else { b };
                        continue;
                    }
                    let a = self.norm(a, &cx)?;
                    wraps.push(Wrap::If(c, a, ty));
                    t = b;
                }
                Form::Block(a, b) => {
                    let a = self.tm(a, &cx)?;
                    wraps.push(Wrap::Block(a, ty));
                    t = b;
                }
                Form::LetBang(v, a, b) => {
                    let a = self.tm(a, &cx)?;
                    let x = self.fresh(v, &cx);
                    let xt = self.var_tm(x);
                    cx = cx.with(v, Val::Tm(xt));
                    wraps.push(Wrap::LetBang(x, a, ty));
                    t = b;
                }
                Form::Let(v, a, b) => {
                    match self.norm(a, &cx)? {
                        Val::Tm(bound) if self.substitutes(bound, v, b, &cx)? => {
                            cx = cx.with(v, Val::Tm(bound));
                        }
                        Val::Tm(bound) => {
                            let x = self.fresh(v, &cx);
                            let xt = self.var_tm(x);
                            cx = cx.with(v, Val::Tm(xt));
                            wraps.push(Wrap::Let(x, bound, ty));
                        }
                        f if self.spine_copyable(&f) => cx = cx.with(v, f),
                        f => {
                            let k = Then::Bind {
                                var: v,
                                body: b,
                                cx: cx.clone(),
                                ty,
                            };
                            break self.then(f, k)?;
                        }
                    }
                    t = b;
                }
                Form::Empty
                | Form::One(_)
                | Form::Union(..)
                | Form::For(..)
                | Form::Case(..)
                | Form::Whole => break self.norm(t, &cx)?,
            }
        };
        wraps
            .into_iter()
            .rev()
            .try_fold(inner, |v, w| self.wrap(w, v))
    }

    /// Returns `body` under the binder, the write or the condition `w` stands for.
    fn wrap(&mut self, w: Wrap, body: Val) -> Result<Val, Cause> {
        Ok(match w {
            Wrap::If(c, a, ty) => match (a, body) {
                (Val::Tm(a), Val::Tm(b)) => Val::Tm(self.b().if_(c, a, b, ty)),
                (a, b) => Val::If(c, a.held(), b.held()),
            },
            Wrap::Memo(k) => {
                if let Val::Tm(o) = &body
                    && !self.draws(*o)
                {
                    self.memo.insert(k, *o);
                }
                body
            }
            Wrap::Block(a, ty) => {
                let b = self.first_order(body)?;
                Val::Tm(self.b().block(a, b, ty))
            }
            Wrap::LetBang(x, a, ty) => {
                let b = self.first_order(body)?;
                Val::Tm(self.b().let_bang(x, a, b, ty))
            }
            Wrap::Let(x, bound, ty) => self.kept_let(x, bound, body, ty),
        })
    }

    fn kept_let(&mut self, x: Var, bound: Tm, body: Val, ty: Ty) -> Val {
        match body {
            Val::Tm(r) => Val::Tm(self.b().let_(x, bound, r, ty)),
            v => Val::Let(x, bound, v.held()),
        }
    }

    /// Returns whether binding `var` to `t` in `body` substitutes `t` at each use: `t` is copyable,
    /// and it does not branch or `body` uses `var` at most once.
    fn substitutes(&mut self, t: Tm, var: Var, body: Tm, cx: &Cx) -> Result<bool, Cause> {
        Ok(self.copyable(t)
            && (!self.out.kind(t).is_branch() || self.uses(cx.arena, body, var)? <= 1))
    }

    fn uses(&mut self, arena: usize, t: Tm, var: Var) -> Result<usize, Cause> {
        self.frees[arena].uses(self.src[arena], t, var, visited)
    }

    /// Returns `kind`, its children normalised, at the type `ty` it was checked at.
    fn kept(&mut self, kind: Kind, ty: &Ty) -> Val {
        Val::Tm(self.b().kept(kind, ty))
    }

    fn var_val(&mut self, v: Var, cx: &Cx) -> Val {
        match cx.get(v) {
            Some(val) => val.clone(),
            None => {
                let x = self.free_var(cx.arena, v);
                Val::Tm(self.var_tm(x))
            }
        }
    }

    /// Normalise each child of `kind` in order, binding nothing.
    fn congruent(&mut self, kind: &Kind, ty: Ty, cx: &Cx) -> Result<Val, Cause> {
        let cs = self.tms(&kind.children(), cx)?;
        Ok(self.kept(kind.with_children(&cs), &ty))
    }

    fn field_step(&mut self, source: Tm, x: Tm, l: &str, ty: &Ty, cx: &Cx) -> Result<Val, Cause> {
        let carry = self.src[cx.arena].is_transport(source);
        let x = self.tm(x, cx)?;
        let fs = self.out.kind(x).built_fields();
        let found = fs.and_then(|fs| {
            let at = fs.binary_search_by(|(n, _)| n.as_str().cmp(l)).ok()?;
            Some((at, fs[at].1))
        });
        if let Some((at, e)) = found
            && (self.copyable(x) || self.copyable_beside(x, at)?)
        {
            if !carry && self.out.is_transport(e) {
                let node = self.out.node(e).clone();
                return Ok(self.kept(node.kind, &node.ty));
            }
            return Ok(Val::Tm(e));
        }
        let tm = self.b().kept(Kind::Field(x, l.into()), ty);
        if carry {
            self.out.transport_fields.insert(tm);
        }
        Ok(Val::Tm(tm))
    }

    /// Returns whether every field of the record or constructor `x` but the one at `at` is
    /// copyable.
    fn copyable_beside(&mut self, x: Tm, at: usize) -> Result<bool, Cause> {
        let fields = self.out.children(x);
        visited(fields.len())?;
        let mut others = fields.into_iter().enumerate().filter(|(i, _)| *i != at);
        Ok(others.all(|(_, o)| self.copyable(o)))
    }

    fn case_step(
        &mut self,
        scrutinee: Tm,
        arms: &[CaseArm<Tm>],
        ty: Ty,
        cx: &Cx,
    ) -> Result<Val, Cause> {
        let s = self.tm(scrutinee, cx)?;
        if let Some((c, fields)) = self.ctor_value(s)
            && fields.into_iter().all(|f| self.copyable(f))
            && let Some(CaseArm {
                var: v, body: e, ..
            }) = arms.iter().find(|a| a.ctor == c)
        {
            let cx = cx.with(*v, Val::Tm(s));
            return self.norm(*e, &cx);
        }
        if let Some(c) = sole_ctor(self.schema, self.out.ty(s))
            && self.copyable(s)
            && let Some(CaseArm {
                var: v, body: e, ..
            }) = arms.iter().find(|a| a.ctor == c)
        {
            let cx = cx.with(*v, Val::Tm(s));
            return self.norm(*e, &cx);
        }
        let named = self.node(cx.arena, scrutinee).kind.as_var();
        let row = match self.out.ty(s) {
            Ty::Tag(_) => None,
            row => Some(row.clone()),
        };
        let mut out = Vec::with_capacity(arms.len());
        for CaseArm {
            ctor: c,
            var: v,
            body: e,
        } in arms
        {
            let x = match &row {
                Some(row) => {
                    let name = self.src[cx.arena].var_info(*v).name.clone();
                    self.out.var(&name, restrict(self.schema, row, vec![*c]))
                }
                None => self.fresh(*v, cx),
            };
            let xt = self.var_tm(x);
            let mut cx = cx.with(*v, Val::Tm(xt));
            if let Some(y) = named {
                cx = cx.with(y, Val::Tm(xt));
            }
            out.push(CaseArm {
                ctor: *c,
                var: x,
                body: self.norm(*e, &cx)?,
            });
        }
        if out
            .iter()
            .all(|CaseArm { body: v, .. }| matches!(v, Val::Tm(_)))
        {
            let arms = out
                .into_iter()
                .map(
                    |CaseArm {
                         ctor: c,
                         var: x,
                         body: v,
                     }| match v {
                        Val::Tm(t) => CaseArm {
                            ctor: c,
                            var: x,
                            body: t,
                        },
                        _ => unreachable!("checked first-order"),
                    },
                )
                .collect();
            return Ok(Val::Tm(self.b().kept_case(s, arms, ty)));
        }
        Ok(Val::chosen_by(s, out))
    }

    fn app_step(&mut self, f: Tm, a: Tm, ty: Ty, cx: &Cx) -> Result<Val, Cause> {
        let f = self.norm(f, cx)?;
        let a = self.norm(a, cx)?;
        self.then(f, Then::Apply(a, ty))
    }

    /// Normalise a call of `func` written at `site`, inlining a function of the program.
    fn call_step(
        &mut self,
        func: FnId,
        site: Site,
        type_args: &[Ty],
        args: &[Tm],
        ty: &Ty,
        cx: &Cx,
    ) -> Result<Val, Cause> {
        let type_args: Vec<Ty> = type_args
            .iter()
            .map(|t| t.subst(&cx.within.targs))
            .collect();
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            vals.push(self.norm(*a, cx)?);
        }
        let Some(lam) = self.fns.get(func.0 as usize).copied().flatten() else {
            let args = vals
                .into_iter()
                .map(|v| self.first_order(v))
                .collect::<Result<Vec<_>, _>>()?;
            let call = Kind::Call {
                func,
                type_args,
                args,
                site,
            };
            return Ok(Val::Tm(self.b().kept(call, ty)));
        };
        if vals.is_empty() {
            let unit = self.b().unit();
            vals.push(Val::Tm(unit));
        }
        let mut fty = self.node(FNS, lam).ty.subst(&type_args);
        let within = Cx::within(FNS, type_args, cx.within.site.or(Some(site)));
        let mut f = self.norm(lam, &within)?;
        for a in vals {
            let Ty::Fn(_, r) = fty else {
                return Err(Cause::Stuck(
                    "a call with more arguments than its function takes",
                ));
            };
            fty = *r;
            f = self.then(f, Then::Apply(a, fty.clone()))?;
        }
        Ok(f)
    }

    fn agg_step(&mut self, kind: &Kind, ty: Ty, cx: &Cx) -> Result<Val, Cause> {
        let Kind::Agg {
            op,
            nonempty,
            var,
            source,
            body,
        } = *kind
        else {
            unreachable!("an aggregate's step takes an aggregate")
        };
        let source = self.tm(source, cx)?;
        let (var, body) = self.under(var, body, cx)?;
        let agg = Kind::Agg {
            op,
            nonempty,
            var,
            source,
            body,
        };
        Ok(Val::Tm(self.b().kept(agg, &ty)))
    }

    fn group_step(&mut self, var: Var, source: Tm, by: Tm, ty: &Ty, cx: &Cx) -> Result<Val, Cause> {
        let source = self.tm(source, cx)?;
        let (var, by) = self.under(var, by, cx)?;
        Ok(Val::Tm(self.b().kept(Kind::Group { var, source, by }, ty)))
    }

    fn top_step(
        &mut self,
        count: Tm,
        keys: &[(Tm, bool)],
        var: Var,
        source: Tm,
        ty: Ty,
        cx: &Cx,
    ) -> Result<Val, Cause> {
        let count = self.tm(count, cx)?;
        let source = self.tm(source, cx)?;
        let (var, keys) = self.keys(var, keys, cx)?;
        Ok(Val::Tm(self.b().top(count, keys, var, source, ty)))
    }

    fn present_step(&mut self, kind: &Kind, ty: Ty, cx: &Cx) -> Result<Val, Cause> {
        let Kind::Present {
            var,
            source,
            keys,
            take,
            after,
        } = kind
        else {
            unreachable!("present_step is given a present")
        };
        let source = self.tm(*source, cx)?;
        let (var, keys) = self.keys(*var, keys, cx)?;
        let take = take.map(|t| self.tm(t, cx)).transpose()?;
        let after = after.map(|t| self.tm(t, cx)).transpose()?;
        Ok(Val::Tm(
            self.b().present(var, source, keys, take, after, ty),
        ))
    }

    fn fix_step(&mut self, binds: &[(Var, Tm)], body: Tm, ty: Ty, cx: &Cx) -> Result<Val, Cause> {
        let mut inner = cx.clone();
        let mut xs = Vec::with_capacity(binds.len());
        for (v, _) in binds {
            let x = self.fresh(*v, cx);
            let xt = self.var_tm(x);
            inner = inner.with(*v, Val::Tm(xt));
            xs.push(x);
        }
        let mut out = Vec::with_capacity(binds.len());
        for (x, (_, e)) in xs.into_iter().zip(binds) {
            out.push((x, self.tm(*e, &inner)?));
        }
        match self.norm(body, &inner)? {
            Val::Tm(b) => Ok(Val::Tm(self.b().fix(out, b, ty))),
            v => Ok(Val::Fix(out, v.held())),
        }
    }

    fn replace_step(&mut self, r: RelId, rows: Tm, f: Tm, cx: &Cx) -> Result<Val, Cause> {
        let rows = self.tm(rows, cx)?;
        let fty = self.node(cx.arena, f).ty.subst(&cx.within.targs);
        let f = self.norm(f, cx)?;
        let f = self.eta(f, fty)?;
        Ok(Val::Tm(self.b().replace(r, rows, f)))
    }

    fn upsert_step(&mut self, kind: &Kind, cx: &Cx) -> Result<Val, Cause> {
        let Kind::Upsert {
            rel,
            rows,
            on,
            old,
            new,
            otherwise,
            single,
        } = kind
        else {
            unreachable!("upsert_step is given an upsert")
        };
        let rows = self.tm(*rows, cx)?;
        let o = self.fresh(*old, cx);
        let n = self.fresh(*new, cx);
        let (ot, nt) = (self.var_tm(o), self.var_tm(n));
        let inner = cx.with(*old, Val::Tm(ot)).with(*new, Val::Tm(nt));
        let otherwise = self.tm(*otherwise, &inner)?;
        Ok(Val::Tm(
            self.b().upsert(*rel, rows, *on, o, n, otherwise, *single),
        ))
    }

    fn keys(
        &mut self,
        var: Var,
        keys: &[(Tm, bool)],
        cx: &Cx,
    ) -> Result<(Var, Vec<(Tm, bool)>), Cause> {
        let x = self.fresh(var, cx);
        let xt = self.var_tm(x);
        let cx = cx.with(var, Val::Tm(xt));
        let mut out = Vec::with_capacity(keys.len());
        for (k, desc) in keys {
            out.push((self.tm(*k, &cx)?, *desc));
        }
        Ok((x, out))
    }

    /// Returns the constructor and fields of `t` when it is a constructor value.
    fn ctor_value(&self, t: Tm) -> Option<(u32, Vec<Tm>)> {
        let (ctor, fields) = self.out.kind(t).as_ctor()?;
        Some((ctor, fields.iter().map(|(_, f)| *f).collect()))
    }

    fn is_bool(&self, t: Tm) -> bool {
        matches!(self.out.ty(t), Ty::Data { def, .. } if *def == self.tot.schema().prelude().bool())
    }

    /// Bind `var` to `bound` in `body`: substituting a copyable value that does not branch or is
    /// used at most once, keeping a `let` for any other.
    fn bind(&mut self, var: Var, bound: Val, body: Tm, cx: &Cx, ty: Ty) -> Result<Val, Cause> {
        match bound {
            Val::Tm(b) if self.substitutes(b, var, body, cx)? => {
                let cx = cx.with(var, Val::Tm(b));
                self.norm(body, &cx)
            }
            Val::Tm(b) => {
                let x = self.fresh(var, cx);
                let xt = self.var_tm(x);
                let cx = cx.with(var, Val::Tm(xt));
                let body = self.norm(body, &cx)?;
                Ok(self.kept_let(x, b, body, ty))
            }
            f if self.spine_copyable(&f) => {
                let cx = cx.with(var, f);
                self.norm(body, &cx)
            }
            f => self.then(
                f,
                Then::Bind {
                    var,
                    body,
                    cx: cx.clone(),
                    ty,
                },
            ),
        }
    }

    /// Returns `λx. f x` for the function `f` of type `ty`, normalising the application.
    fn eta(&mut self, f: Val, ty: Ty) -> Result<Tm, Cause> {
        let Ty::Fn(a, r) = &ty else {
            return Err(Cause::Stuck("a row function is not a function"));
        };
        let x = self.out.var("ξ", (**a).clone());
        let xt = self.var_tm(x);
        let body = self.then(f, Then::Apply(Val::Tm(xt), (**r).clone()))?;
        let body = self.first_order(body)?;
        Ok(self.b().lam(x, body, ty))
    }

    /// Returns whether choosing the function `v` evaluates only copyable terms.
    fn spine_copyable(&mut self, v: &Val) -> bool {
        match v {
            Val::Tm(t) => self.copyable(*t),
            Val::Lam { .. } => true,
            Val::If(c, a, b) => {
                self.copyable(*c) && self.spine_copyable(&a.val) && self.spine_copyable(&b.val)
            }
            Val::Case(s, arms, _) => {
                self.copyable(*s)
                    && arms
                        .iter()
                        .all(|CaseArm { body: v, .. }| self.spine_copyable(v))
            }
            Val::Let(_, b, v) => self.copyable(*b) && self.spine_copyable(&v.val),
            Val::Fix(..) => false,
        }
    }

    /// Continue with the function `v` by `k` under the binders `xs`.
    fn then_under(
        &mut self,
        xs: impl Iterator<Item = Var> + Clone,
        v: &Val,
        k: Then,
    ) -> Result<Val, Cause> {
        self.entered.extend(xs.clone());
        let v = self.then(v.clone(), k);
        for x in xs {
            self.entered.remove(&x);
        }
        v
    }

    /// Returns the part of the function `f` that the binders entered choose, when `f` is applied
    /// again under its own binder, which stands for the same value there.
    fn chosen(&self, f: &Val) -> Option<Val> {
        let entered = |x: &Var| self.entered.contains(x);
        match f {
            Val::Case(_, arms, _) => arms
                .iter()
                .find(|a| entered(&a.var))
                .map(|a| a.body.clone()),
            Val::Let(x, _, v) => entered(x).then(|| v.val.clone()),
            Val::Fix(binds, v) => {
                let (x, _) = binds.first()?;
                entered(x).then(|| v.val.clone())
            }
            Val::Tm(_) | Val::Lam { .. } | Val::If(..) => None,
        }
    }

    /// Continue with the function `f` by `k`, pushing `k` into the branches that choose it.
    fn then(&mut self, f: Val, k: Then) -> Result<Val, Cause> {
        if let Some(v) = self.chosen(&f) {
            return self.then(v, k);
        }
        match f {
            Val::Tm(t) if self.out.kind(t).is_unreachable() => {
                Ok(Val::Tm(self.b().unreachable(k.ty().clone())))
            }
            Val::Tm(_) => Err(Cause::Stuck(
                "an application of a function that normalisation cannot resolve",
            )),
            Val::Lam {
                var,
                body,
                cx,
                calls,
            } => match k {
                Then::Apply(arg, ty) => self.bind(var, arg, body, &cx, ty),
                Then::Bind {
                    var: v,
                    body: b,
                    cx: outer,
                    ..
                } => {
                    let lam = Val::Lam {
                        var,
                        body,
                        cx,
                        calls,
                    };
                    self.norm(b, &outer.with(v, lam))
                }
            },
            Val::If(c, a, b) => {
                let ty = k.ty().clone();
                let a = self.then(a.val.clone(), k.clone())?;
                let b = self.then(b.val.clone(), k)?;
                match (a, b) {
                    (Val::Tm(a), Val::Tm(b)) => Ok(Val::Tm(self.b().if_(c, a, b, ty))),
                    (a, b) => Ok(Val::If(c, a.held(), b.held())),
                }
            }
            Val::Case(s, arms, _) => {
                let ty = k.ty().clone();
                let mut out = Vec::with_capacity(arms.len());
                for CaseArm {
                    ctor: c,
                    var: x,
                    body: v,
                } in arms.iter()
                {
                    out.push(CaseArm {
                        ctor: *c,
                        var: *x,
                        body: self.then_under(std::iter::once(*x), v, k.clone())?,
                    });
                }
                if out
                    .iter()
                    .all(|CaseArm { body: v, .. }| matches!(v, Val::Tm(_)))
                {
                    let arms = out
                        .into_iter()
                        .map(
                            |CaseArm {
                                 ctor: c,
                                 var: x,
                                 body: v,
                             }| match v {
                                Val::Tm(t) => CaseArm {
                                    ctor: c,
                                    var: x,
                                    body: t,
                                },
                                _ => unreachable!("checked first-order"),
                            },
                        )
                        .collect();
                    let t = self.b().kept_case(s, arms, ty);
                    return Ok(Val::Tm(self.bound_afresh(t)));
                }
                Ok(Val::chosen_by(s, out))
            }
            Val::Let(x, b, v) => {
                let ty = k.ty().clone();
                match self.then_under(std::iter::once(x), &v.val, k)? {
                    Val::Tm(r) => {
                        let t = self.b().let_(x, b, r, ty);
                        Ok(Val::Tm(self.bound_afresh(t)))
                    }
                    v => Ok(Val::Let(x, b, v.held())),
                }
            }
            Val::Fix(binds, v) => {
                let ty = k.ty().clone();
                match self.then_under(binds.iter().map(|(x, _)| *x), &v.val, k)? {
                    Val::Tm(r) => {
                        let t = self.b().fix(binds, r, ty);
                        Ok(Val::Tm(self.bound_afresh(t)))
                    }
                    v => Ok(Val::Fix(binds, v.held())),
                }
            }
        }
    }

    /// Returns whether term `t` of `arena` calls a volatile function, itself or through one it calls.
    fn term_calls(&mut self, arena: usize, t: Tm) -> bool {
        let (volatile, src) = (self.program.volatile(), self.src[arena]);
        *(self.volatile.entry((arena, t)))
            .or_insert_with(|| volatile.called(self.schema, src, t, Pass::Normalise))
    }

    /// Returns whether `t` may call a volatile function, itself or through a function a variable of
    /// it is bound to.
    fn calls_volatile(&mut self, t: Tm, cx: &Cx) -> Result<bool, Cause> {
        if self.program.volatile().is_empty()
            || !self
                .body
                .is_some_and(|(arena, t)| self.term_calls(arena, t))
        {
            return Ok(false);
        }
        if self.term_calls(cx.arena, t) {
            return Ok(true);
        }
        let free = self.free_vars(cx.arena, t)?;
        visited(free.len())?;
        Ok(free.iter().any(|v| cx.get(*v).is_some_and(Val::calls)))
    }

    /// Returns whether `for y in _ do b` is a subset of its source.
    fn filters(&self, y: Var, b: Tm) -> bool {
        match self.out.kind(b).form() {
            Form::Empty => true,
            Form::One(e) => self.out.kind(e).as_var() == Some(y),
            Form::If(_, a, b) => self.filters(y, a) && self.filters(y, b),
            Form::Union(..)
            | Form::For(..)
            | Form::Case(..)
            | Form::Let(..)
            | Form::LetBang(..)
            | Form::Block(..)
            | Form::Whole => false,
        }
    }

    /// Normalise `for var in s do body` for an already normalised source `s`. When `whole`, keep a
    /// source that may give one element twice, so that `body` is evaluated once for each element.
    fn for_over(
        &mut self,
        var: Var,
        s: Tm,
        body: Tm,
        whole: bool,
        cx: &Cx,
        ty: &Ty,
    ) -> Result<Tm, Cause> {
        let kind = self.out.kind(s).clone();
        match kind.form() {
            Form::Empty => Ok(self.b().empty_set(ty.clone())),
            Form::One(e) if self.copyable(e) => {
                let cx = cx.with(var, Val::Tm(e));
                self.tm(body, &cx)
            }
            Form::Union(a, b) if !whole => {
                let a = self.for_over(var, a, body, whole, cx, ty)?;
                let b = self.for_over(var, b, body, whole, cx, ty)?;
                Ok(self.b().union(a, b, ty.clone()))
            }
            Form::For(y, a, b) if !whole || self.filters(y, b) => {
                let (y, b) = self.opened(y, b);
                let inner = self.for_over(var, b, body, whole, cx, ty)?;
                Ok(self.b().for_(y, a, inner, ty.clone()))
            }
            Form::If(c, a, b) => {
                let a = self.for_over(var, a, body, whole, cx, ty)?;
                let b = self.for_over(var, b, body, whole, cx, ty)?;
                Ok(self.b().if_(c, a, b, ty.clone()))
            }
            Form::One(_)
            | Form::Union(..)
            | Form::For(..)
            | Form::Case(..)
            | Form::Let(..)
            | Form::LetBang(..)
            | Form::Block(..)
            | Form::Whole => {
                let (x, b) = self.under(var, body, cx)?;
                Ok(self.b().for_(x, s, b, ty.clone()))
            }
        }
    }
}

impl Then {
    fn ty(&self) -> &Ty {
        match self {
            Then::Apply(_, ty) | Then::Bind { ty, .. } => ty,
        }
    }
}

/// Returns the one constructor a value of `ty` can have, when its type has one or narrows it to one.
fn sole_ctor(schema: &Schema, ty: &Ty) -> Option<u32> {
    let one = |cs: &[u32]| match cs {
        [c] => Some(*c),
        _ => None,
    };
    match ty {
        Ty::Data {
            ctors: Some(cs), ..
        }
        | Ty::Sum { sel: Some(cs), .. } => one(cs),
        Ty::Data {
            def, ctors: None, ..
        } => (schema.ty(*def).ctors().len() == 1).then_some(0),
        Ty::Sum { ctors, sel: None } => (ctors.len() == 1).then_some(0),
        Ty::Tag(inner) => sole_ctor(schema, inner),
        _ => None,
    }
}

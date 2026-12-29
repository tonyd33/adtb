use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use adtb_lang::kernel::{Agg, CaseArm, Tm, Var};
use adtb_lang::schema::{Committed, Schema};
use adtb_lang::types::{Base, Ty};

use crate::plan::{self, Catalog, Element, HeapId, IndexId, Plan};

use super::Error;
use super::code::{Code, Compiler, Shared, StopCheck};
use super::meter::{Meters, Tallies};
use super::store::{Conv, conv};
use super::types::{base, ctor_count, ctor_fields, row_place};

pub(super) type Expr = Arc<Code>;

/// An `Eval` of a plan with its expressions compiled.
#[derive(Debug)]
pub enum Eval {
    Expr(Expr),
    Let(u32, Box<Eval>, Box<Eval>),
    If(Expr, Box<Eval>, Box<Eval>),
    Case(Expr, Arms<Eval>),
    Try(Box<Eval>),
    Lookup(Lookup),
    Query(Arc<Query>),
    Fix(Box<Fix>),
    /// The groups, then the key whose group's rows it returns.
    GroupRows(Expr, Expr),
    At(Box<At>),
    /// Only an `At`'s body.
    Typed(Box<TypedRead>),
}

/// The expression binding a variable of a body planned apart.
#[derive(Debug)]
pub(super) struct ApartArg {
    pub(super) var: u32,
    /// The variable's slot, `None` when the body does not read it.
    pub(super) at: Option<u32>,
    pub(super) value: Expr,
}

/// The body of a read of the past compiled apart, over the schema of the version it is typed at,
/// with each of its parameters and the expression binding it.
#[derive(Debug)]
pub struct TypedRead {
    program: Arc<Program>,
    args: Vec<ApartArg>,
    schema: Arc<Committed>,
    catalog: Arc<Catalog>,
}

impl TypedRead {
    /// Returns the schema and the catalog the body is compiled against.
    pub(super) fn over(&self) -> (&Schema, &Catalog) {
        (&self.schema, &self.catalog)
    }

    pub(super) fn program(&self) -> &Arc<Program> {
        &self.program
    }

    pub(super) fn args(&self) -> &[ApartArg] {
        &self.args
    }
}

/// The arms of a match on the constructor of a value of type `ty`: at each constructor's
/// position, the slot its value binds and its arm, `None` for a constructor no arm reads.
#[derive(Debug)]
pub struct Arms<T> {
    ty: Ty,
    by: Vec<Option<(u32, T)>>,
}

impl<T> Arms<T> {
    pub fn ty(&self) -> &Ty {
        &self.ty
    }

    /// Returns at each constructor's position the slot its value binds and its arm.
    pub fn by(&self) -> &[Option<(u32, T)>] {
        &self.by
    }
}

/// A read of the past: `body` evaluated at the state `point` names.
#[derive(Debug)]
pub struct At {
    /// Whether `point` is an `Instant` rather than a `Position`.
    pub instant: bool,
    pub point: Expr,
    /// The version `body` is typed at, or `None` for the version of the state `point` names.
    pub pins: Option<u64>,
    pub body: Eval,
    /// The heaps and indexes `body` reads.
    pub reads: Arc<plan::Reads>,
}

#[derive(Debug)]
pub struct Lookup {
    pub index: IndexId,
    pub key: Vec<Expr>,
    pub routes: Vec<Fetch>,
}

/// A fetch of an index entry's row from the heap of its constructor.
#[derive(Debug)]
pub struct Fetch {
    pub ctor: u32,
    pub heap: HeapId,
    /// The position in the row of each of the index's key elements that is a field.
    pub key_at: Arc<[Option<usize>]>,
}

#[derive(Debug)]
pub struct Query {
    pub builds: Vec<Build>,
    pub spine: Spine,
    pub sink: Sink,
    pub total: bool,
}

#[derive(Debug)]
pub enum Spine {
    Pipeline(Arc<Pipeline>),
    Union(Vec<Spine>),
    If(Expr, Box<Spine>, Box<Spine>),
    Case(Expr, Arms<Spine>),
    Let(u32, Eval, Box<Spine>),
}

#[derive(Debug)]
pub struct Build {
    pub var: u32,
    pub key: Vec<Expr>,
    pub pipelines: Vec<Arc<Pipeline>>,
}

#[derive(Debug)]
pub struct Pipeline {
    pub source: Source,
    pub chain: Arc<Chain>,
}

#[derive(Debug)]
pub enum Source {
    Unit,
    Scan { heap: HeapId, var: u32 },
}

#[derive(Debug)]
pub struct Chain {
    pub steps: Vec<Step>,
    pub end: End,
}

#[derive(Debug)]
pub enum Step {
    Filter(Expr),
    Bind(u32, Eval),
    Unnest(u32, Expr),
    Probe {
        build: usize,
        key: Vec<Expr>,
        var: u32,
    },
}

#[derive(Debug)]
pub enum End {
    Nothing,
    Emit(Expr),
    Fork(Vec<Arc<Chain>>),
    If(Expr, Arc<Chain>, Arc<Chain>),
    Case(Expr, Arms<Arc<Chain>>),
    Index {
        index: IndexId,
        key: Vec<Expr>,
        var: u32,
        routes: Vec<(Fetch, Arc<Chain>)>,
    },
    /// An `Index` end whose entries' next field also lies within the bounds, each its value and
    /// whether it is included.
    Range {
        index: IndexId,
        key: Vec<Expr>,
        lo: Option<(Expr, bool)>,
        hi: Option<(Expr, bool)>,
        var: u32,
        routes: Vec<(Fetch, Arc<Chain>)>,
    },
}

/// How an aggregate combines its values, chosen for its types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggOp {
    Count,
    SumInt(Base),
    SumDecimal,
    SumF32,
    SumF64,
    /// `wrap` when the result is an `Option`.
    Min {
        wrap: bool,
    },
    Max {
        wrap: bool,
    },
    AvgF32 {
        wrap: bool,
    },
    AvgF64 {
        wrap: bool,
    },
}

#[derive(Debug)]
pub enum Sink {
    Set,
    Exists,
    IsEmpty,
    Agg {
        op: AggOp,
        var: u32,
        body: Eval,
    },
    Fold {
        var: u32,
        body: Eval,
        fold: Fold,
    },
    /// `order` lists, for each field of the group records in name order, which value fills it:
    /// `None` for the key, `Some(None)` for the rows, `Some(Some(i))` for aggregate `i`, which
    /// fills the field `fields[i]`.
    Group {
        var: u32,
        by: Eval,
        aggs: Vec<GroupAgg>,
        order: Vec<Option<Option<usize>>>,
        fields: Vec<String>,
    },
    Top {
        count: Eval,
        keys: Vec<(Eval, bool)>,
        var: u32,
    },
    Present {
        var: u32,
        keys: Vec<(Eval, bool)>,
        take: Option<Eval>,
        after: Option<Eval>,
    },
}

/// A user-defined aggregate: `step` over `state` and `value`, `finish` over `state`.
#[derive(Debug)]
pub struct Fold {
    pub init: Expr,
    pub step: Expr,
    pub finish: Expr,
    pub state: u32,
    pub value: u32,
    pub optional: bool,
}

#[derive(Debug)]
pub struct GroupAgg {
    pub op: AggOp,
    pub row: u32,
    pub filter: Vec<Eval>,
    pub elem: u32,
    pub element: Eval,
    pub body: Eval,
}

#[derive(Debug)]
pub struct Fix {
    pub binds: Vec<FixBind>,
    pub body: Eval,
}

#[derive(Debug)]
pub struct FixBind {
    pub var: u32,
    pub body: Eval,
    pub delta: u32,
    pub step: Option<Eval>,
}

/// What the executor knows of a heap a plan reads.
#[derive(Debug)]
pub(super) struct HeapInfo {
    pub ctor: u32,
    /// How each field of a row converts.
    pub fields: Vec<Conv>,
}

/// A plan compiled for the executor.
#[derive(Debug)]
pub struct Program {
    root: Eval,
    slots: usize,
    /// The most registers one expression has.
    regs: u32,
    heaps: BTreeMap<HeapId, HeapInfo>,
    pub shared: Shared,
    reads: Arc<plan::Reads>,
    /// Each parameter with its name, at the position that is its slot.
    params: Vec<(Var, String)>,
    /// What each operator did over the program's runs, when it is metered.
    meters: Option<Meters>,
}

impl Program {
    /// Returns the program tallying what each of its operators does over its runs.
    pub fn metered(self) -> Program {
        Program {
            meters: Some(Meters::default()),
            ..self
        }
    }

    /// Returns what each operator did over the program's runs so far, when it is metered.
    pub fn tallies(&self, rt: &impl crate::runtime::Runtime) -> Option<Tallies> {
        self.meters.as_ref().map(|m| m.read(rt))
    }

    pub(super) fn meters(&self) -> Option<&Meters> {
        self.meters.as_ref()
    }

    /// Returns the heaps and indexes the program reads.
    pub fn reads(&self) -> &Arc<plan::Reads> {
        &self.reads
    }

    pub fn root(&self) -> &Eval {
        &self.root
    }

    /// Returns the most slots a frame of the program has.
    pub fn slots(&self) -> usize {
        self.slots
    }

    /// Returns the most columns a frame of the program and the registers of one expression over it
    /// have.
    pub(super) fn columns(&self) -> usize {
        self.slots + self.regs as usize
    }

    /// Returns the slot of parameter `v`, `None` when the program has no such parameter.
    fn slot(&self, v: Var) -> Option<u32> {
        let at = self.params.iter().position(|(p, _)| *p == v)?;
        Some(at as u32)
    }

    /// Returns how rows of `heap`, one of the heaps the program reads, convert.
    pub(super) fn heap(&self, heap: HeapId) -> &HeapInfo {
        &self.heaps[&heap]
    }

    /// Returns the program run for `caller`, the value `Caller` denotes if the statement has
    /// one, with each parameter it declares bound to the value `value` gives it.
    ///
    /// Fail with `Broken::UnboundParam` naming a parameter `value` gives no value.
    pub fn bind(
        self: Arc<Self>,
        caller: Option<super::Val>,
        mut value: impl FnMut(Var) -> Option<super::Val>,
    ) -> Result<Bound, Error> {
        let values = self
            .params
            .iter()
            .zip(0..)
            .map(|((v, name), slot)| {
                value(*v)
                    .map(|x| (slot, x))
                    .ok_or_else(|| super::Broken::UnboundParam(name.clone()).into())
            })
            .collect::<Result<_, Error>>()?;
        Ok(Bound {
            program: self,
            caller,
            values,
        })
    }
}

/// A program with a value for each parameter it declares.
#[derive(Debug)]
pub struct Bound {
    program: Arc<Program>,
    caller: Option<super::Val>,
    /// The slot of each parameter, with its value.
    values: Vec<(u32, super::Val)>,
}

/// What a [`Bound`] program held.
pub(super) struct BoundParts {
    pub(super) program: Arc<Program>,
    /// The value `Caller` denotes, if the statement has one.
    pub(super) caller: Option<super::Val>,
    /// The slot of each parameter the program declares, with its value.
    pub(super) values: Vec<(u32, super::Val)>,
}

impl Bound {
    pub(super) fn into_parts(self) -> BoundParts {
        BoundParts {
            program: self.program,
            caller: self.caller,
            values: self.values,
        }
    }
}

struct Lower<'a> {
    c: Compiler<'a>,
    catalog: &'a Catalog,
    /// Where the rows of each constructor hold the key elements of each index fetched by.
    fetched: HashMap<(IndexId, u32), Arc<[Option<usize>]>>,
}

/// Compile `plan`, planned against `schema` and `catalog`, for the executor, looking at `stop` as
/// it goes.
///
/// Errors:
/// - `Spent` when it takes more than is left to the text this thread compiles.
/// - What `stop` fails with.
/// - `Unsupported` when the plan uses a form or primitive the executor does not run.
pub fn compile(
    schema: &Schema,
    catalog: &Catalog,
    plan: &Plan,
    stop: StopCheck<'_>,
) -> Result<Program, Error> {
    let mut l = Lower {
        c: Compiler::new(schema, &plan.terms, stop),
        catalog,
        fetched: HashMap::new(),
    };
    // The parameters stay in scope to the end.
    let _params: Vec<_> = (plan.params().iter()).map(|v| l.c.slots.bind(*v)).collect();
    let root = l.eval(&plan.root)?;
    let reads = plan.reads(catalog);
    let mut infos = BTreeMap::new();
    for h in &reads.heaps {
        let (rel, ctor) = (catalog.heap_of(*h)).expect("a plan reads heaps of its catalog");
        let row = ctor_fields(schema, &schema.relation(rel).elem, ctor);
        let row = row.expect("a relation's element type is a sum");
        l.c.pay(1 + row.len())?;
        let fields = row.iter().map(|(_, t)| conv(schema, t)).collect();
        infos.insert(*h, HeapInfo { ctor, fields });
    }
    Ok(Program {
        root,
        slots: l.c.slots.width(),
        regs: l.c.regs,
        heaps: infos,
        shared: Shared::new(None, Arc::default()),
        reads: Arc::new(reads),
        params: plan
            .params()
            .iter()
            .map(|v| (*v, plan.terms.var_info(*v).name.clone()))
            .collect(),
        meters: None,
    })
}

impl Lower<'_> {
    fn schema(&self) -> &Schema {
        self.c.schema()
    }

    /// Return what `f` compiles with `var` in scope, and the slot of `var`.
    fn binding<T>(
        &mut self,
        var: Var,
        f: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<(u32, T), Error> {
        let next = self.c.slots.next();
        let v = self.c.slots.bind(var);
        let slot = v.slot;
        let out = f(self);
        self.c.slots.unbind(v);
        self.c.slots.release(next);
        Ok((slot, out?))
    }

    fn expr(&mut self, t: Tm) -> Result<Expr, Error> {
        self.c.code(t)
    }

    fn exprs(&mut self, ts: &[Tm]) -> Result<Vec<Expr>, Error> {
        ts.iter().map(|t| self.expr(*t)).collect()
    }

    fn arms<P, Q>(
        &mut self,
        scrut: Tm,
        arms: &[CaseArm<P>],
        mut each: impl FnMut(&mut Self, &P) -> Result<Q, Error>,
    ) -> Result<Arms<Q>, Error> {
        let ty = self.c.terms().ty(scrut).clone();
        let n = ctor_count(self.schema(), &ty);
        self.c.pay(n)?;
        let mut by: Vec<Option<(u32, Q)>> = (0..n).map(|_| None).collect();
        for CaseArm {
            ctor: c,
            var: v,
            body: a,
        } in arms
        {
            by[*c as usize] = Some(self.binding(*v, |l| each(l, a))?);
        }
        Ok(Arms { ty, by })
    }

    fn eval(&mut self, e: &plan::Eval) -> Result<Eval, Error> {
        Ok(match e {
            plan::Eval::Expr(t) => Eval::Expr(self.expr(*t)?),
            plan::Eval::Let(v, a, b) => {
                let a = Box::new(self.eval(a)?);
                let (at, b) = self.binding(*v, |l| l.eval(b))?;
                Eval::Let(at, a, Box::new(b))
            }
            plan::Eval::If(c, a, b) => Eval::If(
                self.expr(*c)?,
                Box::new(self.eval(a)?),
                Box::new(self.eval(b)?),
            ),
            plan::Eval::Case(s, arms) => {
                Eval::Case(self.expr(*s)?, self.arms(*s, arms, Lower::eval)?)
            }
            plan::Eval::Try(a) => Eval::Try(Box::new(self.eval(a)?)),
            plan::Eval::Lookup(lk) => Eval::Lookup(Lookup {
                index: lk.index,
                key: self.exprs(&lk.key)?,
                routes: lk
                    .routes
                    .iter()
                    .map(|(c, h)| self.fetch(lk.index, *c, *h))
                    .collect::<Result<_, _>>()?,
            }),
            plan::Eval::Query(q) => Eval::Query(Arc::new(self.query(q)?)),
            plan::Eval::GroupRows { groups, key } => {
                Eval::GroupRows(self.expr(*groups)?, self.expr(*key)?)
            }
            plan::Eval::At(a) => Eval::At(Box::new(At {
                instant: a.instant,
                point: self.expr(a.point)?,
                pins: a.pins,
                body: self.eval(&a.body)?,
                reads: Arc::new(a.reads(self.catalog)),
            })),
            plan::Eval::Typed(p) => {
                let (schema, catalog) = p.over();
                let program = compile(schema, catalog, p.plan(), self.c.stop())?;
                let args = (p.args().iter())
                    .map(|(v, t)| {
                        Ok(ApartArg {
                            var: v.0,
                            at: program.slot(*v),
                            value: self.expr(*t)?,
                        })
                    })
                    .collect::<Result<_, Error>>()?;
                Eval::Typed(Box::new(TypedRead {
                    program: Arc::new(program),
                    args,
                    schema: Arc::clone(schema),
                    catalog: Arc::clone(catalog),
                }))
            }
            plan::Eval::Fix(f) => Eval::Fix(Box::new(self.fix(f)?)),
        })
    }

    fn fix(&mut self, f: &plan::Fix) -> Result<Fix, Error> {
        let next = self.c.slots.next();
        let scoped: Vec<_> = (f.binds.iter())
            .map(|b| (self.c.slots.bind(b.var), self.c.slots.bind(b.delta)))
            .collect();
        let binds = (f.binds.iter().zip(&scoped))
            .map(|(b, (var, delta))| {
                Ok(FixBind {
                    var: var.slot,
                    body: self.eval(&b.body)?,
                    delta: delta.slot,
                    step: b.step.as_ref().map(|s| self.eval(s)).transpose()?,
                })
            })
            .collect::<Result<_, Error>>()?;
        let body = self.eval(&f.body)?;
        for (var, delta) in scoped.into_iter().rev() {
            self.c.slots.unbind(delta);
            self.c.slots.unbind(var);
        }
        self.c.slots.release(next);
        Ok(Fix { binds, body })
    }

    fn fetch(&mut self, index: IndexId, ctor: u32, heap: HeapId) -> Result<Fetch, Error> {
        if let Some(key_at) = self.fetched.get(&(index, ctor)) {
            let key_at = key_at.clone();
            return Ok(Fetch { ctor, heap, key_at });
        }
        let (rel, held) = (self.catalog.index_of(index)).expect("a plan reads its catalog");
        let held = held.indexes.iter().find(|i| i.id == index);
        let key_at: Arc<[_]> = held
            .expect("a plan reads an index its catalog holds")
            .elements
            .iter()
            .map(|e| match e {
                Element::Field(f) => row_place(self.schema(), rel, ctor, f).map(Some),
                Element::Derived { .. } | Element::Through { .. } => Ok(None),
            })
            .collect::<Result<_, _>>()?;
        self.fetched.insert((index, ctor), key_at.clone());
        Ok(Fetch { ctor, heap, key_at })
    }

    fn query(&mut self, q: &plan::Query) -> Result<Query, Error> {
        let builds = q
            .builds
            .iter()
            .map(|b| {
                let (var, key) = self.binding(b.var, |l| l.exprs(&b.key))?;
                Ok(Build {
                    var,
                    key,
                    pipelines: b
                        .pipelines
                        .iter()
                        .map(|p| self.pipeline(p).map(Arc::new))
                        .collect::<Result<_, Error>>()?,
                })
            })
            .collect::<Result<_, Error>>()?;
        Ok(Query {
            builds,
            spine: self.spine(&q.spine)?,
            sink: self.sink(&q.sink)?,
            total: q.total,
        })
    }

    fn spine(&mut self, s: &plan::Spine) -> Result<Spine, Error> {
        Ok(match s {
            plan::Spine::Pipeline(p) => Spine::Pipeline(Arc::new(self.pipeline(p)?)),
            plan::Spine::Union(ss) => {
                Spine::Union(ss.iter().map(|s| self.spine(s)).collect::<Result<_, _>>()?)
            }
            plan::Spine::If(c, a, b) => Spine::If(
                self.expr(*c)?,
                Box::new(self.spine(a)?),
                Box::new(self.spine(b)?),
            ),
            plan::Spine::Case(sc, arms) => {
                Spine::Case(self.expr(*sc)?, self.arms(*sc, arms, Lower::spine)?)
            }
            plan::Spine::Let(v, e, b) => {
                let e = self.eval(e)?;
                let (at, b) = self.binding(*v, |l| l.spine(b))?;
                Spine::Let(at, e, Box::new(b))
            }
        })
    }

    fn pipeline(&mut self, p: &plan::Pipeline) -> Result<Pipeline, Error> {
        Ok(match &p.source {
            plan::Source::Unit => Pipeline {
                source: Source::Unit,
                chain: self.chain(&p.chain)?,
            },
            plan::Source::Scan { heap, var, .. } => {
                let (var, chain) = self.binding(*var, |l| l.chain(&p.chain))?;
                let source = Source::Scan { heap: *heap, var };
                Pipeline { source, chain }
            }
        })
    }

    fn chain(&mut self, c: &plan::Chain) -> Result<Arc<Chain>, Error> {
        self.c.look()?;
        let next = self.c.slots.next();
        let mut scoped = Vec::new();
        let mut steps = Vec::with_capacity(c.steps.len());
        for s in &c.steps {
            let mut bind = |l: &mut Self, v: Var| {
                let v = l.c.slots.bind(v);
                let slot = v.slot;
                scoped.push(v);
                slot
            };
            steps.push(match s {
                plan::Step::Filter(t) => Step::Filter(self.expr(*t)?),
                plan::Step::Bind(v, e) => {
                    let e = self.eval(e)?;
                    Step::Bind(bind(self, *v), e)
                }
                plan::Step::Unnest(v, t) => {
                    let t = self.expr(*t)?;
                    Step::Unnest(bind(self, *v), t)
                }
                plan::Step::Probe { build, key, var } => Step::Probe {
                    build: build.get() as usize,
                    key: self.exprs(key)?,
                    var: bind(self, *var),
                },
            });
        }
        let end = self.end(&c.end)?;
        for v in scoped.into_iter().rev() {
            self.c.slots.unbind(v);
        }
        self.c.slots.release(next);
        Ok(Arc::new(Chain { steps, end }))
    }

    fn end(&mut self, e: &plan::End) -> Result<End, Error> {
        Ok(match e {
            plan::End::Nothing => End::Nothing,
            plan::End::Emit(t) => End::Emit(self.expr(*t)?),
            plan::End::Fork(cs) => {
                End::Fork(cs.iter().map(|c| self.chain(c)).collect::<Result<_, _>>()?)
            }
            plan::End::If(c, a, b) => End::If(self.expr(*c)?, self.chain(a)?, self.chain(b)?),
            plan::End::Case(s, arms) => {
                End::Case(self.expr(*s)?, self.arms(*s, arms, Lower::chain)?)
            }
            plan::End::Index {
                index,
                key,
                var,
                routes,
            } => {
                let key = self.exprs(key)?;
                let (var, routes) = self.binding(*var, |l| l.routes(*index, routes))?;
                End::Index {
                    index: *index,
                    key,
                    var,
                    routes,
                }
            }
            plan::End::Range {
                index,
                key,
                lo,
                hi,
                var,
                routes,
            } => {
                let key = self.exprs(key)?;
                let (lo, hi) = (self.bound(lo)?, self.bound(hi)?);
                let (var, routes) = self.binding(*var, |l| l.routes(*index, routes))?;
                End::Range {
                    index: *index,
                    key,
                    lo,
                    hi,
                    var,
                    routes,
                }
            }
        })
    }

    fn routes(
        &mut self,
        index: IndexId,
        routes: &[plan::Route],
    ) -> Result<Vec<(Fetch, Arc<Chain>)>, Error> {
        routes
            .iter()
            .map(|r| Ok((self.fetch(index, r.ctor, r.heap)?, self.chain(&r.chain)?)))
            .collect()
    }

    fn bound(&mut self, b: &Option<plan::RangeBound>) -> Result<Option<(Expr, bool)>, Error> {
        b.map(|b| Ok((self.expr(b.value)?, b.inclusive)))
            .transpose()
    }

    fn agg(&self, op: Agg, nonempty: bool, ty: &Ty, body_ty: &Ty) -> Result<AggOp, Error> {
        let s = self.schema();
        let wrap = !nonempty;
        Ok(match op {
            Agg::Count => AggOp::Count,
            Agg::Sum => match base(s, ty) {
                Some(b @ (Base::I8 | Base::I16 | Base::I32 | Base::I64)) => AggOp::SumInt(b),
                Some(Base::Decimal(_)) => AggOp::SumDecimal,
                Some(Base::F32) => AggOp::SumF32,
                Some(Base::F64) => AggOp::SumF64,
                _ => return Err(Error::Unsupported(format!("`sum` of {}", s.show_ty(ty)))),
            },
            Agg::Min => AggOp::Min { wrap },
            Agg::Max => AggOp::Max { wrap },
            Agg::Avg => match base(s, body_ty) {
                Some(Base::F32) => AggOp::AvgF32 { wrap },
                _ => AggOp::AvgF64 { wrap },
            },
            Agg::User(_) => {
                return Err(Error::Unsupported("a user-defined aggregate".into()));
            }
        })
    }

    fn sink(&mut self, s: &plan::Sink) -> Result<Sink, Error> {
        Ok(match s {
            plan::Sink::Set => Sink::Set,
            plan::Sink::Exists => Sink::Exists,
            plan::Sink::IsEmpty => Sink::IsEmpty,
            plan::Sink::Agg {
                op,
                nonempty,
                var,
                body,
                ty,
                body_ty,
            } => {
                let (var, body) = self.binding(*var, |l| l.eval(body))?;
                Sink::Agg {
                    op: self.agg(*op, *nonempty, ty, body_ty)?,
                    var,
                    body,
                }
            }
            plan::Sink::Fold { var, body, fold } => {
                let (var, body) = self.binding(*var, |l| l.eval(body))?;
                let init = self.expr(fold.init)?;
                let (state, (value, (step, finish))) = self.binding(fold.state, |l| {
                    l.binding(fold.value, |l| {
                        Ok((l.expr(fold.step)?, l.expr(fold.finish)?))
                    })
                })?;
                Sink::Fold {
                    var,
                    body,
                    fold: Fold {
                        init,
                        step,
                        finish,
                        state,
                        value,
                        optional: fold.optional,
                    },
                }
            }
            plan::Sink::Group {
                var,
                by,
                rows,
                aggs,
            } => {
                let mut names: Vec<(String, Option<Option<usize>>)> = vec![("key".into(), None)];
                if *rows {
                    names.push(("rows".into(), Some(None)));
                }
                let mut compiled = Vec::new();
                let fields = aggs.iter().map(|a| a.field.clone()).collect();
                for (i, a) in aggs.iter().enumerate() {
                    names.push((a.field.clone(), Some(Some(i))));
                    let (row, (filter, element)) = self.binding(a.row, |l| {
                        let filter = a.filter.iter().map(|f| l.eval(f));
                        Ok((filter.collect::<Result<_, _>>()?, l.eval(&a.element)?))
                    })?;
                    let (elem, body) = self.binding(a.elem, |l| l.eval(&a.body))?;
                    compiled.push(GroupAgg {
                        op: self.agg(a.op, a.nonempty, &a.ty, &a.body_ty)?,
                        row,
                        filter,
                        elem,
                        element,
                        body,
                    });
                }
                names.sort_by(|a, b| a.0.cmp(&b.0));
                let (var, by) = self.binding(*var, |l| l.eval(by))?;
                Sink::Group {
                    var,
                    by,
                    aggs: compiled,
                    order: names.into_iter().map(|(_, o)| o).collect(),
                    fields,
                }
            }
            plan::Sink::Top { count, keys, var } => {
                let count = self.eval(count)?;
                let (var, keys) = self.binding(*var, |l| l.keys(keys))?;
                Sink::Top { count, keys, var }
            }
            plan::Sink::Present {
                var,
                keys,
                take,
                after,
            } => {
                let (var, keys) = self.binding(*var, |l| l.keys(keys))?;
                Sink::Present {
                    var,
                    keys,
                    take: take.as_ref().map(|t| self.eval(t)).transpose()?,
                    after: after.as_ref().map(|t| self.eval(t)).transpose()?,
                }
            }
        })
    }

    fn keys(&mut self, keys: &[(plan::Eval, bool)]) -> Result<Vec<(Eval, bool)>, Error> {
        keys.iter().map(|(k, d)| Ok((self.eval(k)?, *d))).collect()
    }
}

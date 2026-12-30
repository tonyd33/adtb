//! The operators of a compiled program as `explain` shows them.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use adtb_lang::ids::CatCtorId;
use adtb_lang::schema::Schema;
use adtb_lang::types::RelId;

use crate::plan::{Actual, Arm, Node, Pruned, Unnamed, ctor_of};
use crate::plan::{Catalog, Element, HeapId, IndexId, Reads};

use super::ir::{
    AggOp, Arms, Build, Chain, End, Eval, Pipeline, Program, Query, Sink, Source, Spine, Step,
};
use super::memory::Arena;
use super::meter::{Tallies, Tally};
use super::sketch::{Estimates, Sketch};

/// The builder of the operators of programs over one schema and catalog.
#[derive(Clone, Debug)]
pub struct Describe<'a> {
    schema: &'a Schema,
    heaps: BTreeMap<HeapId, (RelId, u32)>,
    indexes: BTreeMap<IndexId, (RelId, usize)>,
    catalog: &'a Catalog,
    from_heaps: BTreeSet<IndexId>,
    estimates: Option<&'a Estimates>,
    /// What the bytes of each operator are taken from as it is made, if anything.
    pub held: Option<&'a RefCell<Arena>>,
}

/// The operators of a program, or why they are not shown.
type Described = Result<Node, Unnamed>;

/// What one program's operators did, when `explain analyze` ran it.
struct Ran<'t>(Option<&'t Tallies>);

impl Ran<'_> {
    fn of<T: 'static>(&self, op: &T) -> Option<Actual> {
        self.0.map(|t| t.of(op).actual())
    }

    fn sum<T: 'static>(&self, ops: &[&T]) -> Option<Actual> {
        self.0.map(|t| {
            let all = ops.iter().fold(Tally::default(), |a, op| a.and(t.of(*op)));
            all.actual()
        })
    }
}

impl<'a> Describe<'a> {
    /// Returns the builder over `schema` and `catalog` that names each of `from_heaps`, the
    /// indexes the store serves from the heaps, as served so.
    pub fn new(
        schema: &'a Schema,
        catalog: &'a Catalog,
        from_heaps: BTreeSet<IndexId>,
    ) -> Describe<'a> {
        let mut heaps = BTreeMap::new();
        let mut indexes = BTreeMap::new();
        for (r, d) in catalog.relations() {
            for (c, h) in &d.heaps {
                heaps.insert(*h, (*r, *c));
            }
            for (i, x) in d.indexes.iter().enumerate() {
                indexes.insert(x.id, (*r, i));
            }
        }
        Describe {
            schema,
            heaps,
            indexes,
            catalog,
            from_heaps,
            estimates: None,
            held: None,
        }
    }

    /// Returns `n` with `actual`, what it did, once its bytes are held.
    fn with(&self, mut n: Node, actual: Option<Actual>) -> Described {
        n.actual = actual;
        let size = n.size();
        let held = self.held.is_none_or(|h| h.borrow_mut().grow(size).is_ok());
        held.then_some(n).ok_or(Unnamed::Unheld)
    }

    /// Returns the builder estimating the rows of each read from `estimates`.
    pub fn estimating(self, estimates: &'a Estimates) -> Describe<'a> {
        Describe {
            estimates: Some(estimates),
            ..self
        }
    }

    /// Returns the rows a probe of the first `keyed` elements of index `i` is estimated to find
    /// in heap `h`, one of the heaps `routed` it reads: the live rows of `h` over the distinct
    /// keys of `routed`, each of their key fields' sketches merged over `routed` and the key's
    /// distinct values taken as their product, at most the rows of `routed`. `None` when a heap
    /// was not gathered or a key element is no field.
    fn per_key(&self, i: IndexId, keyed: usize, routed: &[HeapId], h: HeapId) -> Option<f64> {
        let est = self.estimates?;
        let rows = est.rows(h)? as f64;
        let (r, k) = self.indexes.get(&i)?;
        let elements = self.catalog.relation(*r).indexes[*k]
            .elements
            .get(..keyed)?;
        let mut total = 0;
        for h in routed {
            total += est.rows(*h)?;
        }
        let mut keys = 1.0_f64;
        for e in elements {
            let Element::Field(name) = e else {
                return None;
            };
            let mut merged = Sketch::default();
            for h in routed {
                merged = merged.merged(est.field(*h, name)?);
            }
            keys *= merged.distinct();
        }
        let keys = keys.min(total as f64);
        Some(if keys > 0.0 { rows / keys } else { 0.0 })
    }

    /// Returns the estimate of each route of a probe of the first `keyed` elements of index `i`
    /// into `heaps`, and their sum, `None` when one has none.
    fn routed(
        &self,
        i: IndexId,
        keyed: usize,
        heaps: &[HeapId],
    ) -> (Vec<Option<f64>>, Option<f64>) {
        let each: Vec<Option<f64>> = heaps
            .iter()
            .map(|h| self.per_key(i, keyed, heaps, *h))
            .collect();
        let sum = each.iter().copied().sum::<Option<f64>>();
        (each, sum)
    }

    fn scanned(&self, h: HeapId) -> Option<f64> {
        self.estimates?.rows(h).map(|r| r as f64)
    }

    /// Returns the operators of `program`, each with what it did over the runs `ran` tallies
    /// when given.
    pub fn program(&self, program: &Program, ran: Option<&Tallies>) -> Described {
        let ran = &Ran(ran);
        let root = self.eval(ran, program.root())?;
        Ok(root.reading(self.reads(program.reads())?))
    }

    fn reads(&self, reads: &Reads) -> Result<Vec<String>, Unnamed> {
        let heaps = reads.heaps.iter().map(|h| self.heap(*h));
        heaps
            .chain(reads.indexes.iter().map(|i| self.index(*i)))
            .collect()
    }

    fn heap(&self, h: HeapId) -> Result<String, Unnamed> {
        let (r, c) = self.heaps.get(&h).ok_or(Unnamed::Heap(h))?;
        let rel = self.schema.relation(*r);
        let ctor = &self.schema.ty(rel.elem_def).ctors()[*c as usize].name;
        Ok(format!("{}.{ctor}", rel.name))
    }

    fn index(&self, i: IndexId) -> Result<String, Unnamed> {
        let (r, k) = self.indexes.get(&i).ok_or(Unnamed::Index(i))?;
        let desc = &self.catalog.relation(*r).indexes[*k];
        let elements: Vec<String> = desc
            .elements
            .iter()
            .map(|e| match e {
                Element::Field(f) => f.clone(),
                Element::Derived { index, element } | Element::Through { index, element } => {
                    format!("#{index}.{element}")
                }
            })
            .collect();
        let served = if self.from_heaps.contains(&i) {
            " from the heaps"
        } else {
            ""
        };
        Ok(format!(
            "{} ({}){served}",
            self.schema.relation(*r).name,
            elements.join(", ")
        ))
    }

    /// Returns the catalog id and the name of constructor `c` of relation `r`'s sum; no id when the
    /// catalog does not hold it.
    fn rel_ctor(&self, r: RelId, c: u32) -> (Option<CatCtorId>, String) {
        let def = self.schema.relation(r).elem_def;
        let ty = self.schema.ty(def);
        let id = ty.ctor_at(c).and_then(|k| self.schema.ids().ctor_id(k));
        (id, ty.ctors()[c as usize].name.clone())
    }

    fn heap_ctor(&self, h: HeapId, c: u32) -> Result<(Option<CatCtorId>, String), Unnamed> {
        match self.heaps.get(&h) {
            Some((r, _)) => Ok(self.rel_ctor(*r, c)),
            None => Err(Unnamed::Heap(h)),
        }
    }

    /// Returns the arms of a routing node over `arms`, each child as `child` describes it.
    fn arms<T>(
        &self,
        kind: &str,
        arms: &Arms<T>,
        mut child: impl FnMut(&T) -> Described,
    ) -> Described {
        let mut n = Node::new(kind, "", Vec::new());
        for (c, arm) in arms.by().iter().enumerate() {
            let Some((_, a)) = arm else { continue };
            let c = u32::try_from(c).expect("a sum has fewer than 2^32 constructors");
            let (ctor, name) = ctor_of(self.schema, arms.ty(), c)?;
            let child = child(a)?;
            n.arms.push(Arm { ctor, name, child });
        }
        Ok(n)
    }

    fn eval(&self, ran: &Ran<'_>, e: &Eval) -> Described {
        let n = match e {
            Eval::Expr(_) => Node::new("Compute", "", Vec::new()),
            Eval::Let(_, a, b) => {
                Node::new("Let", "", vec![self.eval(ran, a)?, self.eval(ran, b)?])
            }
            Eval::If(_, a, b) => Node::new("If", "", vec![self.eval(ran, a)?, self.eval(ran, b)?]),
            Eval::Case(_, arms) => {
                self.arms("Route by constructor", arms, |a| self.eval(ran, a))?
            }
            Eval::Try(e) => Node::new("Try", "", vec![self.eval(ran, e)?]),
            Eval::Lookup(l) => {
                let heaps: Vec<HeapId> = l.routes.iter().map(|f| f.heap).collect();
                let (each, sum) = self.routed(l.index, l.key.len(), &heaps);
                let mut n = Node::new("Lookup", self.index(l.index)?, Vec::new()).estimated(sum);
                for (f, e) in l.routes.iter().zip(each) {
                    let fetch = Node::new("Fetch", self.heap(f.heap)?, Vec::new()).estimated(e);
                    let (ctor, name) = self.heap_ctor(f.heap, f.ctor)?;
                    let child = self.with(fetch, ran.of(f))?;
                    n.arms.push(Arm { ctor, name, child });
                }
                n.pruned = self.pruned(l.index, l.routes.iter().map(|f| f.ctor))?;
                n
            }
            Eval::Query(q) => return self.with(self.query(ran, q)?, ran.of(&**q)),
            Eval::GroupRows(..) => Node::new("Rows of a group", "", Vec::new()),
            Eval::At(a) => {
                let point = if a.instant { "at instant" } else { "at commit" };
                let detail = match a.pins {
                    Some(v) => format!("{point}, typed at version {v}"),
                    None => point.to_string(),
                };
                Node::new("Read the past", detail, vec![self.eval(ran, &a.body)?])
                    .reading(self.reads(&a.reads)?)
            }
            Eval::Typed(t) => {
                let (schema, catalog) = t.over();
                let apart = Describe {
                    estimates: self.estimates,
                    held: self.held,
                    ..Describe::new(schema, catalog, self.from_heaps.clone())
                };
                return apart.eval(&Ran(None), t.program().root());
            }
            Eval::Fix(f) => {
                let mut children = Vec::new();
                for b in &f.binds {
                    children.push(match &b.step {
                        Some(step) => self.with(
                            Node::new(
                                "Step",
                                "delta",
                                vec![self.eval(ran, &b.body)?, self.eval(ran, step)?],
                            ),
                            ran.sum(&[&b.body, step]),
                        )?,
                        None => self.with(
                            Node::new("Step", "", vec![self.eval(ran, &b.body)?]),
                            ran.of(&b.body),
                        )?,
                    });
                }
                children.push(self.eval(ran, &f.body)?);
                Node::new("Fixpoint", "", children)
            }
        };
        self.with(n, ran.of(e))
    }

    /// Returns the constructors of the relation of index `i` that no route of `routed` reads,
    /// pruned at compile time.
    fn pruned(
        &self,
        i: IndexId,
        routed: impl Iterator<Item = u32>,
    ) -> Result<Vec<Pruned>, Unnamed> {
        let (r, _) = self.indexes.get(&i).ok_or(Unnamed::Index(i))?;
        let routed: Vec<u32> = routed.collect();
        let rel = self.schema.relation(*r);
        Ok((0..self.schema.ty(rel.elem_def).ctors().len() as u32)
            .filter(|c| !routed.contains(c))
            .map(|c| {
                let (ctor, name) = self.rel_ctor(*r, c);
                Pruned {
                    ctor,
                    name,
                    at_start: false,
                }
            })
            .collect())
    }

    fn build(&self, ran: &Ran<'_>, i: usize, b: &Build) -> Described {
        let pipelines = b.pipelines.iter().map(|p| self.pipeline(ran, p));
        let pipelines = pipelines.collect::<Result<_, _>>()?;
        self.with(Node::new("Build", format!("#{i}"), pipelines), ran.of(b))
    }

    fn query(&self, ran: &Ran<'_>, q: &Query) -> Described {
        let mut children = Vec::new();
        for (i, b) in q.builds.iter().enumerate() {
            children.push(self.build(ran, i, b)?);
        }
        children.push(self.spine(ran, &q.spine)?);
        let role = |kind: &str, detail: &str, e: &Eval| -> Described {
            self.with(Node::new(kind, detail, vec![self.eval(ran, e)?]), ran.of(e))
        };
        let order = |(e, descending): &(Eval, bool)| {
            let detail = if *descending {
                "descending"
            } else {
                "ascending"
            };
            role("Key", detail, e)
        };
        match &q.sink {
            Sink::Set | Sink::Exists | Sink::IsEmpty => {}
            Sink::Agg { body, .. } | Sink::Fold { body, .. } => {
                children.push(role("Body", "", body)?);
            }
            Sink::Group {
                by, aggs, fields, ..
            } => {
                children.push(role("By", "", by)?);
                for (a, field) in aggs.iter().zip(fields) {
                    let mut parts = Vec::new();
                    for f in &a.filter {
                        parts.push(role("Filter", "", f)?);
                    }
                    parts.push(role("Element", "", &a.element)?);
                    parts.push(role("Body", "", &a.body)?);
                    let detail = format!("{} {field}", aggregate(a.op));
                    children
                        .push(self.with(Node::new("Aggregate", detail, parts), ran.of(&a.body))?);
                }
            }
            Sink::Top { count, keys, .. } => {
                children.push(role("Count", "", count)?);
                for k in keys {
                    children.push(order(k)?);
                }
            }
            Sink::Present {
                keys, take, after, ..
            } => {
                for k in keys {
                    children.push(order(k)?);
                }
                if let Some(e) = take {
                    children.push(role("Take", "", e)?);
                }
                if let Some(e) = after {
                    children.push(role("After", "", e)?);
                }
            }
        }
        let (kind, mut detail) = match &q.sink {
            Sink::Set => ("Set", String::new()),
            Sink::Exists => ("Exists", String::new()),
            Sink::IsEmpty => ("Is empty", String::new()),
            Sink::Agg { op, .. } => ("Aggregate", aggregate(*op).to_owned()),
            Sink::Fold { .. } => ("Aggregate", "user-defined".to_string()),
            Sink::Group { aggs, order, .. } => {
                let kept = if order.contains(&Some(None)) {
                    ", keeps rows"
                } else {
                    ""
                };
                ("Group", format!("{} aggregates{kept}", aggs.len()))
            }
            Sink::Top { .. } => ("Top", String::new()),
            Sink::Present { .. } => ("Present", String::new()),
        };
        if q.total {
            detail = match detail.as_str() {
                "" => "total".to_string(),
                d => format!("{d}, total"),
            };
        }
        Ok(Node::new(kind, detail, children))
    }

    fn spine(&self, ran: &Ran<'_>, s: &Spine) -> Described {
        let n = match s {
            Spine::Pipeline(p) => return self.pipeline(ran, p),
            Spine::Union(ss) => {
                let ss = ss.iter().map(|s| self.spine(ran, s));
                Node::new("Union", "", ss.collect::<Result<_, _>>()?)
            }
            Spine::If(_, a, b) => Node::new(
                "If at start",
                "",
                vec![self.spine(ran, a)?, self.spine(ran, b)?],
            ),
            Spine::Case(_, arms) => self.arms("Route at start", arms, |a| self.spine(ran, a))?,
            Spine::Let(_, e, rest) => {
                Node::new("Let", "", vec![self.eval(ran, e)?, self.spine(ran, rest)?])
            }
        };
        self.with(n, ran.of(s))
    }

    fn pipeline(&self, ran: &Ran<'_>, p: &Pipeline) -> Described {
        let source = match &p.source {
            Source::Unit => Node::new("One row", "", Vec::new()),
            Source::Scan { heap, .. } => {
                Node::new("Scan", self.heap(*heap)?, Vec::new()).estimated(self.scanned(*heap))
            }
        };
        let mut chain = self.chain(ran, &p.chain)?;
        chain.insert(0, self.with(source, ran.of(&p.source))?);
        self.with(Node::new("Pipeline", "", chain), ran.of(p))
    }

    /// Returns the operators of `c`, its steps in order and then its end.
    fn chain(&self, ran: &Ran<'_>, c: &Chain) -> Result<Vec<Node>, Unnamed> {
        let mut out = Vec::new();
        for s in &c.steps {
            let n = match s {
                Step::Filter(_) => Node::new("Filter", "", Vec::new()),
                Step::Bind(_, e) => Node::new("Bind", "", vec![self.eval(ran, e)?]),
                Step::Unnest(..) => Node::new("Unnest", "", Vec::new()),
                Step::Probe { build, key, .. } => Node::new(
                    "Probe build",
                    format!("#{build}, {}", keys(key.len())),
                    Vec::new(),
                ),
            };
            out.push(self.with(n, ran.of(s))?);
        }
        out.push(self.with(self.end(ran, &c.end)?, ran.of(&c.end))?);
        Ok(out)
    }

    fn chained(&self, ran: &Ran<'_>, c: &Chain) -> Described {
        self.with(Node::new("Chain", "", self.chain(ran, c)?), ran.of(c))
    }

    fn end(&self, ran: &Ran<'_>, e: &End) -> Described {
        Ok(match e {
            End::Nothing => Node::new("Drop", "", Vec::new()),
            End::Emit(_) => Node::new("Emit", "", Vec::new()),
            End::Fork(cs) => Node::new(
                "Fork",
                "",
                cs.iter()
                    .map(|c| self.chained(ran, c))
                    .collect::<Result<_, _>>()?,
            ),
            End::If(_, a, b) => {
                Node::new("If", "", vec![self.chained(ran, a)?, self.chained(ran, b)?])
            }
            End::Case(_, arms) => {
                self.arms("Route by constructor", arms, |c| self.chained(ran, c))?
            }
            End::Index {
                index, routes, key, ..
            }
            | End::Range {
                index, routes, key, ..
            } => {
                let heaps: Vec<HeapId> = routes.iter().map(|(f, _)| f.heap).collect();
                let (each, sum) = self.routed(*index, key.len(), &heaps);
                let (kind, detail) = match e {
                    End::Range { key, lo, hi, .. } => (
                        "Range probe",
                        format!(
                            "{}, {} equal, {}, {}",
                            self.index(*index)?,
                            keys(key.len()),
                            bound("lower", lo.as_ref().map(|(_, inclusive)| *inclusive)),
                            bound("upper", hi.as_ref().map(|(_, inclusive)| *inclusive))
                        ),
                    ),
                    _ => ("Probe", self.index(*index)?),
                };
                let mut n = Node::new(kind, detail, Vec::new()).estimated(sum);
                for ((f, c), e) in routes.iter().zip(each) {
                    let chain = self.chained(ran, c)?.estimated(e);
                    let (ctor, name) = self.heap_ctor(f.heap, f.ctor)?;
                    n.arms.push(Arm {
                        ctor,
                        name,
                        child: chain,
                    });
                }
                n.pruned = self.pruned(*index, routes.iter().map(|(f, _)| f.ctor))?;
                n
            }
        })
    }
}

fn keys(n: usize) -> String {
    match n {
        1 => "1 key".to_string(),
        n => format!("{n} keys"),
    }
}

/// Returns the text of the `end` bound of a range, inclusive when `inclusive` holds, absent when
/// it is `None`.
fn bound(end: &str, inclusive: Option<bool>) -> String {
    match inclusive {
        None => format!("no {end}"),
        Some(true) => format!("{end} inclusive"),
        Some(false) => format!("{end} exclusive"),
    }
}

fn aggregate(op: AggOp) -> &'static str {
    match op {
        AggOp::Count => "count",
        AggOp::SumInt(_) | AggOp::SumDecimal | AggOp::SumF32 | AggOp::SumF64 => "sum",
        AggOp::Min { .. } => "min",
        AggOp::Max { .. } => "max",
        AggOp::AvgF32 { .. } | AggOp::AvgF64 { .. } => "avg",
    }
}

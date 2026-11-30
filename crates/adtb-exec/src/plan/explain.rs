//! The plan of a statement as `explain` shows it: a tree of operators, as indented text and as
//! a JSON document.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use adtb_lang::ids::CatCtorId;
use adtb_lang::kernel::Agg;
use adtb_lang::schema::Schema;
use adtb_lang::types::{RelId, Ty};

use super::{
    Catalog, Chain, End, Eval, HeapId, IndexId, Pipeline, Plan, Query, RangeBound, Reads, Sink,
    Source, Spine, Step,
};

/// The version of the shape of [`Node::document`].
pub const FORMAT: u32 = 1;

/// One operator of a plan.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Node {
    pub kind: String,
    /// What the operator reads or computes, for people.
    pub detail: String,
    pub children: Vec<Node>,
    /// The arm of each constructor a routing operator routes to, by constructor index.
    pub arms: Vec<Arm>,
    /// The constructors of a read of a sum it reads none of.
    pub pruned: Vec<Pruned>,
    /// The heaps and indexes the plan this node is the root of may read.
    reads: Vec<String>,
    pub actual: Option<Actual>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Arm {
    pub ctor: Option<CatCtorId>,
    pub name: String,
    pub child: Node,
}

/// A constructor a read leaves out, and whether types or parameters pruned it.
#[derive(Clone, Debug, PartialEq)]
pub struct Pruned {
    pub ctor: Option<CatCtorId>,
    pub name: String,
    pub at_start: bool,
}

/// What a run of an operator did.
#[derive(Clone, Debug, PartialEq)]
pub struct Actual {
    pub rows: u64,
    pub loops: u64,
    pub time_us: u64,
    pub storage: String,
}

impl Node {
    pub fn new(kind: &str, detail: impl Into<String>, children: Vec<Node>) -> Node {
        Node {
            kind: kind.to_string(),
            detail: detail.into(),
            children,
            ..Node::default()
        }
    }

    /// Remove from the tree what a run did unless `figures`, and the constructors a read leaves
    /// out unless `constructors`.
    pub fn hide(&mut self, figures: bool, constructors: bool) {
        if !figures {
            self.actual = None;
        }
        if !constructors {
            self.pruned.clear();
        }
        for child in &mut self.children {
            child.hide(figures, constructors);
        }
        for arm in &mut self.arms {
            arm.child.hide(figures, constructors);
        }
    }

    /// Returns the tree as indented text, one operator per line.
    pub fn text(&self) -> String {
        let mut out = String::new();
        self.text_at(0, &mut out);
        out
    }

    fn text_at(&self, depth: usize, out: &mut String) {
        let pad = "  ".repeat(depth);
        let line = match self.detail.as_str() {
            "" => self.kind.clone(),
            d => format!("{} {d}", self.kind),
        };
        writeln!(out, "{pad}{line}").expect("a String takes every write");
        if !self.pruned.is_empty() {
            let names: Vec<String> = self
                .pruned
                .iter()
                .map(|p| format!("{} at {}", p.name, stage(p.at_start)))
                .collect();
            writeln!(out, "{pad}  pruned {}", names.join(", "))
                .expect("a String takes every write");
        }
        if !self.reads.is_empty() {
            writeln!(out, "{pad}  reads {}", self.reads.join(", "))
                .expect("a String takes every write");
        }
        if let Some(a) = &self.actual {
            writeln!(
                out,
                "{pad}  actual rows {} loops {} time {}us",
                a.rows, a.loops, a.time_us
            )
            .expect("a String takes every write");
        }
        for c in &self.children {
            c.text_at(depth + 1, out);
        }
        for a in &self.arms {
            writeln!(out, "{pad}  {} ->", a.name).expect("a String takes every write");
            a.child.text_at(depth + 2, out);
        }
    }

    /// Returns the plan document whose root is this node, `extra` holding further members of
    /// the top-level object, each a name and a JSON value.
    pub fn document(&self, extra: &[(&str, String)]) -> String {
        let mut members = vec![
            ("format".to_string(), FORMAT.to_string()),
            ("release".to_string(), json_text(env!("CARGO_PKG_VERSION"))),
            ("root".to_string(), self.json()),
        ];
        members.extend(extra.iter().map(|(n, v)| ((*n).to_string(), v.clone())));
        object(&members)
    }

    fn json(&self) -> String {
        let mut members = vec![
            ("kind".to_string(), json_text(&self.kind)),
            ("detail".to_string(), json_text(&self.detail)),
            ("estimate".to_string(), "null".to_string()),
            (
                "children".to_string(),
                array(self.children.iter().map(Node::json)),
            ),
        ];
        if !self.arms.is_empty() {
            let arms = self.arms.iter().map(|a| {
                let mut members = ctor_member(a.ctor);
                members.push(("name".to_string(), json_text(&a.name)));
                members.push(("child".to_string(), a.child.json()));
                object(&members)
            });
            members.push(("arms".to_string(), array(arms)));
        }
        let pruned = self.pruned.iter().map(|p| {
            let mut members = ctor_member(p.ctor);
            members.push(("name".to_string(), json_text(&p.name)));
            members.push(("stage".to_string(), json_text(stage(p.at_start))));
            object(&members)
        });
        members.push(("pruned".to_string(), array(pruned)));
        if !self.reads.is_empty() {
            let reads = self.reads.iter().map(|r| json_text(r));
            members.push(("reads".to_string(), array(reads)));
        }
        if let Some(a) = &self.actual {
            members.push((
                "actual".to_string(),
                object(&[
                    ("rows".to_string(), a.rows.to_string()),
                    ("loops".to_string(), a.loops.to_string()),
                    ("time_us".to_string(), a.time_us.to_string()),
                    ("storage".to_string(), json_text(&a.storage)),
                ]),
            ));
        }
        object(&members)
    }
}

fn keys(n: usize) -> String {
    match n {
        1 => "1 key".to_string(),
        n => format!("{n} keys"),
    }
}

fn bound(end: &str, b: Option<RangeBound>) -> String {
    match b {
        None => format!("no {end}"),
        Some(b) if b.inclusive => format!("{end} inclusive"),
        Some(_) => format!("{end} exclusive"),
    }
}

fn stage(at_start: bool) -> &'static str {
    if at_start { "start" } else { "compile" }
}

/// Returns `t` as a JSON string.
pub fn json_text(t: &str) -> String {
    let mut out = String::from("\"");
    for c in t.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => {
                write!(out, "\\u{:04x}", u32::from(c)).expect("a String takes every write");
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Returns the JSON object of `members`, each a name and a JSON value.
pub fn object(members: &[(String, String)]) -> String {
    let ms: Vec<String> = members
        .iter()
        .map(|(n, v)| format!("{}: {v}", json_text(n)))
        .collect();
    format!("{{{}}}", ms.join(", "))
}

fn array(xs: impl Iterator<Item = String>) -> String {
    format!("[{}]", xs.collect::<Vec<_>>().join(", "))
}

/// Returns the `ctor` member of a constructor with catalog id `id`, none without one.
fn ctor_member(id: Option<CatCtorId>) -> Vec<(String, String)> {
    id.map(|c| ("ctor".to_string(), c.raw().to_string()))
        .into_iter()
        .collect()
}

/// Returns the catalog id and the name of constructor `c` of a value of type `ty`, no id for
/// a constructor the catalog does not hold. Fail when `ty` has no constructor `c`.
pub fn ctor_of(schema: &Schema, ty: &Ty, c: u32) -> Result<(Option<CatCtorId>, String), Unnamed> {
    let named = match crate::exec::types::repr(schema, ty) {
        Ty::Data { def, .. } => schema.ty(def).ctors().get(c as usize).map(|k| {
            let id = schema
                .ty(def)
                .ctor_at(c)
                .and_then(|k| schema.ids().ctor_id(k));
            (id, k.name.clone())
        }),
        Ty::Sum { ctors, .. } => ctors.get(c as usize).map(|(n, _)| (None, n.clone())),
        _ => None,
    };
    named.ok_or_else(|| Unnamed::Ctor {
        ty: schema.show_ty(ty),
        ctor: c,
    })
}

/// The builder of the operators of plans over one schema and catalog.
#[derive(Debug)]
pub struct Describe<'a> {
    schema: &'a Schema,
    heaps: BTreeMap<HeapId, (RelId, u32)>,
    indexes: BTreeMap<IndexId, (RelId, usize)>,
    catalog: &'a Catalog,
    from_heaps: BTreeSet<IndexId>,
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
        }
    }

    /// Returns the operators of `plan`.
    pub fn plan(&self, plan: &Plan) -> Described {
        let mut root = self.eval(plan, &plan.root)?;
        root.reads = self.reads(&plan.reads(self.catalog))?;
        Ok(root)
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
                super::Element::Field(f) => f.clone(),
                super::Element::Derived { index, element } => format!("#{index}.{element}"),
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

    fn eval(&self, plan: &Plan, e: &Eval) -> Described {
        Ok(match e {
            Eval::Expr(_) => Node::new("Compute", "", Vec::new()),
            Eval::Let(_, a, b) | Eval::If(_, a, b) => {
                let kind = if matches!(e, Eval::Let(..)) {
                    "Let"
                } else {
                    "If"
                };
                Node::new(kind, "", vec![self.eval(plan, a)?, self.eval(plan, b)?])
            }
            Eval::Case(t, arms) => {
                let ty = plan.terms.ty(*t);
                let mut n = Node::new("Route by constructor", "", Vec::new());
                for (c, _, a) in arms {
                    n.arms
                        .push(arm(ctor_of(self.schema, ty, *c)?, self.eval(plan, a)?));
                }
                n
            }
            Eval::Try(e) => Node::new("Try", "", vec![self.eval(plan, e)?]),
            Eval::Lookup(l) => {
                let mut n = Node::new("Lookup", self.index(l.index)?, Vec::new());
                for (c, h) in &l.routes {
                    let fetch = Node::new("Fetch", self.heap(*h)?, Vec::new());
                    n.arms.push(arm(self.heap_ctor(*h, *c)?, fetch));
                }
                n.pruned = self.pruned(l.index, l.routes.iter().map(|(c, _)| *c))?;
                n
            }
            Eval::Query(q) => self.query(plan, q)?,
            Eval::GroupRows { .. } => Node::new("Rows of a group", "", Vec::new()),
            Eval::At(a) => {
                let point = if a.instant { "at instant" } else { "at commit" };
                let detail = match a.pins {
                    Some(v) => format!("{point}, typed at version {v}"),
                    None => point.to_string(),
                };
                let mut n = Node::new("Read the past", detail, vec![self.eval(plan, &a.body)?]);
                n.reads = self.reads(&a.reads(self.catalog))?;
                n
            }
            Eval::Fix(f) => {
                let mut children = Vec::new();
                for b in &f.binds {
                    children.push(match &b.step {
                        Some(step) => Node::new(
                            "Step",
                            "delta",
                            vec![self.eval(plan, &b.body)?, self.eval(plan, step)?],
                        ),
                        None => Node::new("Step", "", vec![self.eval(plan, &b.body)?]),
                    });
                }
                children.push(self.eval(plan, &f.body)?);
                Node::new("Fixpoint", "", children)
            }
        })
    }

    fn heap_ctor(&self, h: HeapId, c: u32) -> Result<(Option<CatCtorId>, String), Unnamed> {
        match self.heaps.get(&h) {
            Some((r, _)) => Ok(self.rel_ctor(*r, c)),
            None => Err(Unnamed::Heap(h)),
        }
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

    fn query(&self, plan: &Plan, q: &Query) -> Described {
        let mut children = Vec::new();
        for (i, b) in q.builds.iter().enumerate() {
            let pipelines = b.pipelines.iter().map(|p| self.pipeline(plan, p));
            let pipelines = pipelines.collect::<Result<_, _>>()?;
            children.push(Node::new("Build", format!("#{i}"), pipelines));
        }
        children.push(self.spine(plan, &q.spine)?);
        let role = |kind: &str, detail: &str, e: &Eval| -> Described {
            Ok(Node::new(kind, detail, vec![self.eval(plan, e)?]))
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
            Sink::Group { by, aggs, .. } => {
                children.push(role("By", "", by)?);
                for a in aggs {
                    let mut parts = Vec::new();
                    for f in &a.filter {
                        parts.push(role("Filter", "", f)?);
                    }
                    parts.push(role("Element", "", &a.element)?);
                    parts.push(role("Body", "", &a.body)?);
                    let detail = format!("{} {}", aggregate(a.op), a.field);
                    children.push(Node::new("Aggregate", detail, parts));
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
            Sink::Group { rows, aggs, .. } => {
                let kept = if *rows { ", keeps rows" } else { "" };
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

    fn spine(&self, plan: &Plan, s: &Spine) -> Described {
        Ok(match s {
            Spine::Pipeline(p) => self.pipeline(plan, p)?,
            Spine::Union(ss) => {
                let ss = ss.iter().map(|s| self.spine(plan, s));
                Node::new("Union", "", ss.collect::<Result<_, _>>()?)
            }
            Spine::If(_, a, b) => Node::new(
                "If at start",
                "",
                vec![self.spine(plan, a)?, self.spine(plan, b)?],
            ),
            Spine::Case(t, arms) => {
                let ty = plan.terms.ty(*t);
                let mut n = Node::new("Route at start", "", Vec::new());
                for (c, _, a) in arms {
                    n.arms
                        .push(arm(ctor_of(self.schema, ty, *c)?, self.spine(plan, a)?));
                }
                n
            }
            Spine::Let(_, e, rest) => Node::new(
                "Let",
                "",
                vec![self.eval(plan, e)?, self.spine(plan, rest)?],
            ),
        })
    }

    fn pipeline(&self, plan: &Plan, p: &Pipeline) -> Described {
        let source = match &p.source {
            Source::Unit => Node::new("One row", "", Vec::new()),
            Source::Scan { heap, .. } => Node::new("Scan", self.heap(*heap)?, Vec::new()),
        };
        let mut chain = self.chain(plan, &p.chain)?;
        chain.insert(0, source);
        Ok(Node::new("Pipeline", "", chain))
    }

    /// Returns the operators of `c`, its steps in order and then its end.
    fn chain(&self, plan: &Plan, c: &Chain) -> Result<Vec<Node>, Unnamed> {
        let mut out = Vec::new();
        for s in &c.steps {
            out.push(match s {
                Step::Filter(_) => Node::new("Filter", "", Vec::new()),
                Step::Bind(_, e) => Node::new("Bind", "", vec![self.eval(plan, e)?]),
                Step::Unnest(..) => Node::new("Unnest", "", Vec::new()),
                Step::Probe { build, key, .. } => Node::new(
                    "Probe build",
                    format!("#{}, {}", build.0, keys(key.len())),
                    Vec::new(),
                ),
            });
        }
        out.push(self.end(plan, &c.end)?);
        Ok(out)
    }

    fn end(&self, plan: &Plan, e: &End) -> Described {
        let chained = |c: &Chain| -> Described { Ok(Node::new("Chain", "", self.chain(plan, c)?)) };
        Ok(match e {
            End::Nothing => Node::new("Drop", "", Vec::new()),
            End::Emit(_) => Node::new("Emit", "", Vec::new()),
            End::Fork(cs) => Node::new(
                "Fork",
                "",
                cs.iter().map(chained).collect::<Result<_, _>>()?,
            ),
            End::If(_, a, b) => Node::new("If", "", vec![chained(a)?, chained(b)?]),
            End::Case(t, arms) => {
                let ty = plan.terms.ty(*t);
                let mut n = Node::new("Route by constructor", "", Vec::new());
                for (c, _, a) in arms {
                    n.arms.push(arm(ctor_of(self.schema, ty, *c)?, chained(a)?));
                }
                n
            }
            End::Index { index, routes, .. } | End::Range { index, routes, .. } => {
                let (kind, detail) = match e {
                    End::Range { key, lo, hi, .. } => (
                        "Range probe",
                        format!(
                            "{}, {} equal, {}, {}",
                            self.index(*index)?,
                            keys(key.len()),
                            bound("lower", *lo),
                            bound("upper", *hi)
                        ),
                    ),
                    _ => ("Probe", self.index(*index)?),
                };
                let mut n = Node::new(kind, detail, Vec::new());
                for r in routes {
                    n.arms
                        .push(arm(self.heap_ctor(r.heap, r.ctor)?, chained(&r.chain)?));
                }
                n.pruned = self.pruned(*index, routes.iter().map(|r| r.ctor))?;
                n
            }
        })
    }
}

/// The operators of a plan, or what of it explain cannot name.
type Described = Result<Node, Unnamed>;

/// What of a plan explain cannot name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unnamed {
    /// Constructor `ctor` of a value of type `ty`, which has no constructor at that position.
    Ctor { ty: String, ctor: u32 },
    /// A heap no relation of the catalog has.
    Heap(HeapId),
    /// An index no relation of the catalog has.
    Index(IndexId),
}

impl std::fmt::Display for Unnamed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unnamed::Ctor { ty, ctor } => write!(f, "type {ty} has no constructor {ctor}"),
            Unnamed::Heap(h) => write!(f, "heap {} is no heap of a relation", h.0),
            Unnamed::Index(i) => write!(f, "index {} is no index of a relation", i.0),
        }
    }
}

fn arm((ctor, name): (Option<CatCtorId>, String), child: Node) -> Arm {
    Arm { ctor, name, child }
}

fn aggregate(op: Agg) -> &'static str {
    match op {
        Agg::Count => "count",
        Agg::Sum => "sum",
        Agg::Min => "min",
        Agg::Max => "max",
        Agg::Avg => "avg",
        Agg::User(_) => "user-defined",
    }
}

//! The plan of a statement as `explain` shows it: a tree of operators, as indented text and as
//! a JSON document.

use std::fmt::Write;

use adtb_lang::ids::CatCtorId;
use adtb_lang::schema::Schema;
use adtb_lang::types::Ty;

use super::document::Json;
use super::{HeapId, IndexId};

/// The version of the shape of [`Node::document`].
const FORMAT: u32 = 1;

/// About the bytes an operator, or a name listed with it, takes in both the document and the text.
const WRITTEN: usize = 200;

/// One operator of a plan.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Node {
    kind: String,
    /// What the operator reads or computes, for people.
    detail: String,
    pub children: Vec<Node>,
    /// The arm of each constructor a routing operator routes to, by constructor index.
    pub arms: Vec<Arm>,
    /// The constructors of a read of a sum it reads none of.
    pub pruned: Vec<Pruned>,
    /// The heaps and indexes the plan this node is the root of may read.
    reads: Vec<String>,
    /// The rows the operator is estimated to pass on per run, from the statistics of what it
    /// reads.
    estimate: Option<f64>,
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
#[derive(Clone, Debug, Default, PartialEq)]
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

    /// Returns about the bytes this node takes with its part of the document and of the text, the
    /// nodes under it left out.
    pub fn size(&self) -> usize {
        let listed = 1 + self.arms.len() + self.pruned.len() + self.reads.len();
        size_of::<Node>() + 3 * self.detail.len() + listed * WRITTEN
    }

    /// Remove from the tree what a run did unless `figures`, and the constructors a read leaves
    /// out unless `constructors`.
    pub fn hide(&mut self, figures: bool, constructors: bool) {
        if !figures {
            self.actual = None;
            self.estimate = None;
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

    /// Returns this node naming `reads`, the heaps and indexes the plan it is the root of may
    /// read.
    pub fn reading(self, reads: Vec<String>) -> Node {
        Node { reads, ..self }
    }

    /// Returns this node estimated to pass on `estimate` rows per run, none when `None`.
    pub fn estimated(self, estimate: Option<f64>) -> Node {
        Node { estimate, ..self }
    }

    /// Returns the tree as indented text, one operator per line.
    pub fn text(&self) -> String {
        let mut out = String::new();
        self.text_at(0, &mut out);
        out
    }

    fn text_at(&self, depth: usize, out: &mut String) {
        let pad = "  ".repeat(depth);
        let mut line = match self.detail.as_str() {
            "" => self.kind.clone(),
            d => format!("{} {d}", self.kind),
        };
        if let Some(e) = self.estimate {
            write!(line, "  est {}", shown(e)).expect("a String takes every write");
        }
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
        let mut out = String::new();
        object(&mut out, |o| {
            write!(o.member("format"), "{FORMAT}").expect("a String takes every write");
            json_at(env!("CARGO_PKG_VERSION"), o.member("release"));
            self.json_at(o.member("root"));
            for (name, value) in extra {
                o.member(name).push_str(value);
            }
        });
        out
    }

    /// Write this node to the end of `out`, so that a node is written once whatever holds it.
    fn json_at(&self, out: &mut String) {
        object(out, |o| {
            json_at(&self.kind, o.member("kind"));
            json_at(&self.detail, o.member("detail"));
            let estimate = self.estimate.map_or_else(|| "null".to_string(), number);
            o.member("estimate").push_str(&estimate);
            array(o.member("children"), &self.children, Node::json_at);
            if !self.arms.is_empty() {
                array(o.member("arms"), &self.arms, |a, out| {
                    object(out, |o| {
                        o.ctor(a.ctor);
                        json_at(&a.name, o.member("name"));
                        a.child.json_at(o.member("child"));
                    });
                });
            }
            array(o.member("pruned"), &self.pruned, |p, out| {
                object(out, |o| {
                    o.ctor(p.ctor);
                    json_at(&p.name, o.member("name"));
                    json_at(stage(p.at_start), o.member("stage"));
                });
            });
            if !self.reads.is_empty() {
                array(o.member("reads"), &self.reads, |r, out| json_at(r, out));
            }
            if let Some(a) = &self.actual {
                object(o.member("actual"), |o| {
                    for (name, n) in [("rows", a.rows), ("loops", a.loops), ("time_us", a.time_us)]
                    {
                        o.member(name).push_str(&n.to_string());
                    }
                    json_at(&a.storage, o.member("storage"));
                });
            }
        });
    }
}

impl Node {
    /// Returns whether plan document `text`, as [`Node::document`] writes it, holds this node,
    /// each node's estimate and actual left out when `shape`. Returns `None` when `text` is no
    /// document of format [`FORMAT`].
    pub fn written(&self, text: &str, shape: bool) -> Option<bool> {
        let stored = root(text)?;
        let ours = root(&self.document(&[]))?;
        Some(if shape {
            figureless(stored) == figureless(ours)
        } else {
            stored == ours
        })
    }
}

/// Returns the root of plan document `text`, `None` when it is no document of format
/// [`FORMAT`].
fn root(text: &str) -> Option<Json> {
    let Json::Object(top) = super::document::read(text)? else {
        return None;
    };
    let member = |name: &str| top.iter().find(|(n, _)| n == name).map(|(_, v)| v);
    if member("format")?.whole()? != u64::from(FORMAT) {
        return None;
    }
    member("root").cloned()
}

/// Returns `v` with each node's estimate and actual left out.
fn figureless(v: Json) -> Json {
    match v {
        Json::Array(xs) => Json::Array(xs.into_iter().map(figureless).collect()),
        Json::Object(ms) => Json::Object(
            ms.into_iter()
                .filter(|(n, _)| !matches!(n.as_str(), "estimate" | "actual"))
                .map(|(n, v)| (n, figureless(v)))
                .collect(),
        ),
        v => v,
    }
}

/// Returns `x` as a JSON number.
fn number(x: f64) -> String {
    if x.is_finite() {
        format!("{x}")
    } else {
        "null".to_string()
    }
}

/// Returns `x` for people: at most two decimals, trailing zeros dropped.
fn shown(x: f64) -> String {
    let t = format!("{x:.2}");
    let t = t.trim_end_matches('0').trim_end_matches('.');
    t.to_string()
}

fn stage(at_start: bool) -> &'static str {
    if at_start { "start" } else { "compile" }
}

/// Returns `t` as a JSON string.
pub fn json_text(t: &str) -> String {
    let mut out = String::new();
    json_at(t, &mut out);
    out
}

/// Write `t` as a JSON string to the end of `out`.
fn json_at(t: &str, out: &mut String) {
    out.push('"');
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
}

/// A JSON object being written.
struct Object<'o> {
    out: &'o mut String,
    empty: bool,
}

impl Object<'_> {
    /// Begin the member `name`. Returns where its value is written.
    fn member(&mut self, name: &str) -> &mut String {
        if !self.empty {
            self.out.push_str(", ");
        }
        self.empty = false;
        json_at(name, self.out);
        self.out.push_str(": ");
        self.out
    }

    /// Write the `ctor` member of a constructor with catalog id `id`, none without one.
    fn ctor(&mut self, id: Option<CatCtorId>) {
        if let Some(c) = id {
            self.member("ctor").push_str(&c.raw().to_string());
        }
    }
}

/// Write to the end of `out` the JSON object whose members `members` writes.
fn object(out: &mut String, members: impl FnOnce(&mut Object<'_>)) {
    out.push('{');
    members(&mut Object { out, empty: true });
    out.push('}');
}

/// Write to the end of `out` the JSON array of `items`, each as `item` writes it.
fn array<T>(out: &mut String, items: &[T], item: impl Fn(&T, &mut String)) {
    out.push('[');
    for (i, x) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        item(x, out);
    }
    out.push(']');
}

/// Returns the catalog id and the name of constructor `c` of a value of type `ty`, no id for
/// a constructor the catalog does not hold. Fail when `ty` has no constructor `c`.
pub fn ctor_of(schema: &Schema, ty: &Ty, c: u32) -> Result<(Option<CatCtorId>, String), Unnamed> {
    let named = match super::repr(schema, ty) {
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

/// Why explain does not show a plan: what of it it cannot name, or its size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unnamed {
    /// Constructor `ctor` of a value of type `ty`, which has no constructor at that position.
    Ctor { ty: String, ctor: u32 },
    /// A heap no relation of the catalog has.
    Heap(HeapId),
    /// An index no relation of the catalog has.
    Index(IndexId),
    /// Its operators take more than the grant they are made under.
    Unheld,
}

impl std::fmt::Display for Unnamed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unnamed::Ctor { ty, ctor } => write!(f, "type {ty} has no constructor {ctor}"),
            Unnamed::Heap(h) => write!(f, "heap {} is no heap of a relation", h.get()),
            Unnamed::Index(i) => write!(f, "index {} is no index of a relation", i.get()),
            Unnamed::Unheld => write!(f, "its operators pass their grant"),
        }
    }
}

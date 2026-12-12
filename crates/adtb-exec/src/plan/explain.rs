//! The plan of a statement as `explain` shows it: a tree of operators, as indented text and as
//! a JSON document.

use std::fmt::Write;

use adtb_lang::ids::CatCtorId;
use adtb_lang::schema::Schema;
use adtb_lang::types::Ty;

use super::document::Json;
use super::{HeapId, IndexId};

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
            (
                "estimate".to_string(),
                self.estimate.map_or_else(|| "null".to_string(), number),
            ),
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

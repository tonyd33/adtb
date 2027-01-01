use super::{IndexDef, Schema, ScopePart, Uniqueness};
use crate::ast::{CtorSel, Expr, ExprKind, Ident};
use crate::ids::Rule;
use crate::types::RelId;

/// The name of a generated constraint within its module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleName {
    pub module: String,
    pub name: String,
}

impl Schema {
    /// Returns the module of generated constraint `rule` and its canonical name within it.
    ///
    /// Precondition: `rule` is a constraint this schema generates.
    pub fn rule_name(&self, rule: Rule) -> RuleName {
        let of_rel = |rel: RelId| {
            let r = self.relation(rel);
            (self.module(r.module).name.clone(), r.name.as_str())
        };
        match rule {
            Rule::Key(rel) => {
                let (m, r) = of_rel(rel);
                RuleName {
                    module: m,
                    name: format!("{r}.key"),
                }
            }
            Rule::Unique(rel, at) => {
                let (m, _) = of_rel(rel);
                let full = self.unique_name(rel, at);
                let name = full
                    .strip_prefix(&format!("{m}::"))
                    .expect("a unique's name is qualified by its module")
                    .to_string();
                RuleName { module: m, name }
            }
            Rule::Reference(rel, f) => {
                let (m, r) = of_rel(rel);
                let td = self.ty(f.def());
                let field = &td.field_def(f).name;
                match f.ctor().and_then(|c| td.ctor_at(c)) {
                    None => RuleName {
                        module: m,
                        name: format!("{r}.{field}"),
                    },
                    Some(c) => RuleName {
                        module: m,
                        name: format!("{r}.{}.{field}", td.ctor_def(c).name),
                    },
                }
            }
            Rule::Domain(def) => {
                let td = self.ty(def);
                let m = self.module(td.module).name.clone();
                RuleName {
                    module: m,
                    name: format!("{}.domain", td.name),
                }
            }
        }
    }

    /// Returns the canonical constraint name of the unique at `index` of `rel`.
    ///
    /// Precondition: `index` identifies a declared unique of `rel` in this schema.
    pub fn unique_name(&self, rel: RelId, index: usize) -> String {
        self.field_unique_name(rel, index).unwrap_or_else(|| {
            let r = self.relation(rel);
            let id = crate::ids::held_id(self.ids.index_id(rel, index));
            format!("{}::{}.unique#{id}", self.module(r.module).name, r.name)
        })
    }

    /// Returns the canonical constraint name of the unique at `index` of `rel`, `None` when an
    /// element is not a field path.
    pub(crate) fn field_unique_name(&self, rel: RelId, index: usize) -> Option<String> {
        let r = self.relation(rel);
        let ix = &r.indexes[index];
        let paths: Vec<_> = ix.fields.iter().map(field_path).collect::<Option<_>>()?;
        let ctors = self.ty(r.elem_def).ctors();
        let scope: Option<Vec<_>> = ix.scope.as_ref().map(|scope| {
            scope
                .iter()
                .map(|c| ctors[*c as usize].name.as_str())
                .collect()
        });
        Some(canonical_unique_name(
            &self.module(r.module).name,
            &r.name,
            &paths,
            scope.as_deref(),
            ctors.len(),
        ))
    }
}

impl IndexDef {
    /// Returns the index as written: its kind, its elements and the scope its `in` names, a
    /// constructor by its name in `ctors` and a named set by its name in `sets`.
    pub(crate) fn shown(&self, ctors: &[&str], sets: &[&str]) -> String {
        let verb = match (self.unique, self.interval) {
            (Uniqueness::Promised | Uniqueness::Deprecated, _) => "unique",
            (Uniqueness::Plain, true) => "interval index",
            (Uniqueness::Plain, false) => "index",
        };
        let texts: Vec<&str> = (0..self.fields.len()).map(|k| self.text(k)).collect();
        let mut out = format!("{verb} ({})", texts.join(", "));
        let parts: Vec<&str> = self
            .written()
            .unwrap_or_default()
            .iter()
            .map(|p| match p {
                ScopePart::Ctor(c) => ctors[*c as usize],
                ScopePart::Set(k) => sets[*k],
            })
            .collect();
        match parts.as_slice() {
            [] => {}
            [one] => out.push_str(&format!(" in {one}")),
            many => out.push_str(&format!(" in ({})", many.join(" | "))),
        }
        out
    }
}

/// Returns the canonical constraint name of a unique of relation `rel` of module `module` over
/// field paths `paths`, ranging over the constructors named `scope` of the relation's `ctors`
/// constructors, every one when `None`.
pub fn canonical_unique_name(
    module: &str,
    rel: &str,
    paths: &[String],
    scope: Option<&[&str]>,
    ctors: usize,
) -> String {
    let name = format!("{module}::{rel}.unique({})", paths.join(", "));
    let Some(scope) = scope.filter(|scope| scope.len() != ctors) else {
        return name;
    };
    let mut names = scope.to_vec();
    names.sort_unstable();
    let set = match names.as_slice() {
        [one] => (*one).to_owned(),
        many => format!("({})", many.join(" | ")),
    };
    format!("{name} in {set}")
}

/// Returns the field path `e` is, written `f.C.g`.
pub fn field_path(e: &Expr) -> Option<String> {
    match &e.kind {
        ExprKind::Name(q) if q.module.is_none() => Some(q.name.text.clone()),
        ExprKind::Field(x, f) => Some(format!("{}.{}", field_path(x)?, f.text)),
        ExprKind::Select(x, CtorSel::One(c)) => Some(format!("{}.{}", field_path(x)?, c.text)),
        _ => None,
    }
}

/// A step of a path from a field.
pub(crate) enum Seg<'e> {
    Field(&'e Ident),
    Ctor(&'e Ident),
}

/// Returns the root field and the steps after it of `e` when it is a path of fields that selects a constructor.
pub(crate) fn ctor_path(e: &Expr) -> Option<(&Ident, Vec<Seg<'_>>)> {
    let mut segs = Vec::new();
    let mut at = e;
    let root = loop {
        match &at.kind {
            ExprKind::Field(x, f) => {
                segs.push(Seg::Field(f));
                at = x;
            }
            ExprKind::Select(x, CtorSel::One(c)) => {
                segs.push(Seg::Ctor(c));
                at = x;
            }
            ExprKind::Name(q) if q.module.is_none() => break &q.name,
            _ => return None,
        }
    };
    segs.reverse();
    segs.iter()
        .any(|s| matches!(s, Seg::Ctor(_)))
        .then_some((root, segs))
}

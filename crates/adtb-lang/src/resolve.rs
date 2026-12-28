//! Resolve names against scopes and module visibility.

use std::collections::{HashMap, HashSet};

use crate::ast::*;
use crate::schema::{Schema, Scope as RoleScope, TypeName, Unbound, ValueDef};
use crate::types::{ModuleId, RelId, TypeId};

#[cfg(test)]
#[path = "tests/resolve.rs"]
mod tests;

/// Lexical scopes of local names, innermost last.
#[derive(Debug)]
pub struct Scope<T> {
    bound: Vec<(String, T)>,
    /// How many names were bound when each scope but the outermost opened.
    opened: Vec<usize>,
    /// Where `bound` holds each of its first `placed` names, innermost last.
    at: HashMap<String, Vec<usize>>,
    placed: usize,
}

/// The names a lookup compares one at a time.
const NEAR: usize = 32;

impl<T> Default for Scope<T> {
    fn default() -> Self {
        Scope {
            bound: Vec::new(),
            opened: Vec::new(),
            at: HashMap::new(),
            placed: 0,
        }
    }
}

impl<T> Scope<T> {
    pub fn push(&mut self) {
        self.opened.push(self.bound.len());
    }

    pub fn pop(&mut self) {
        let opened = self.opened.pop().expect("a scope is open");
        for (name, _) in self
            .bound
            .drain(opened..)
            .take(self.placed.saturating_sub(opened))
        {
            self.at
                .get_mut(&name)
                .expect("a placed name has its places")
                .pop();
        }
        self.placed = self.placed.min(opened);
    }

    pub(crate) fn depth(&self) -> usize {
        self.opened.len()
    }

    /// Close the scopes opened since [`Scope::depth`] was `depth`.
    pub(crate) fn close_to(&mut self, depth: usize) {
        for _ in depth..self.depth() {
            self.pop();
        }
    }

    pub fn bind(&mut self, name: &str, value: T) {
        self.bound.push((name.to_string(), value));
        if self.bound.len() - self.placed > NEAR {
            for (i, (name, _)) in self.bound.iter().enumerate().skip(self.placed) {
                self.at.entry(name.clone()).or_default().push(i);
            }
            self.placed = self.bound.len();
        }
    }

    /// Returns each name in scope with what its innermost binding binds, innermost first.
    pub fn visible(&self) -> Vec<(&str, &T)> {
        let mut seen = HashSet::new();
        (self.bound.iter().rev())
            .filter(|(n, _)| seen.insert(n.as_str()))
            .map(|(n, v)| (n.as_str(), v))
            .collect()
    }

    pub fn lookup(&self, name: &str) -> Option<&T> {
        let near = self.bound[self.placed..].iter().rev();
        if let Some((_, v)) = near.into_iter().find(|(n, _)| n == name) {
            return Some(v);
        }
        let at = self.at.get(name)?.last()?;
        Some(&self.bound[*at].1)
    }
}

/// The modules a body reads unqualified names from, searched before the prelude, and the
/// declarations of every module a name may find.
#[derive(Clone, Debug)]
pub struct Visible {
    pub modules: Vec<ModuleId>,
    /// `None` lets a name find every declaration.
    scope: Option<RoleScope>,
}

impl Visible {
    pub(crate) fn of(modules: Vec<ModuleId>) -> Visible {
        Visible {
            modules,
            scope: None,
        }
    }

    pub fn module(m: ModuleId) -> Visible {
        Visible::of(vec![m])
    }

    pub(crate) fn scope(&self) -> Option<&RoleScope> {
        self.scope.as_ref()
    }

    /// Every user module, as ad hoc text sees them.
    pub fn all(schema: &Schema) -> Visible {
        Visible {
            modules: (0..schema.modules.len() as u32)
                .map(ModuleId)
                .filter(|&m| !schema.module(m).engine)
                .collect(),
            scope: None,
        }
    }

    /// Returns the visible modules naming only what `scope` holds.
    #[must_use]
    pub(crate) fn scoped(self, scope: Option<RoleScope>) -> Visible {
        Visible { scope, ..self }
    }

    /// Returns the value `name` of module `m` a name may find.
    pub(crate) fn value_in(&self, schema: &Schema, m: ModuleId, name: &str) -> Option<ValueDef> {
        schema.value_in(m, name, self.scope.as_ref())
    }

    /// Returns the type `name` of module `m` a name may find.
    pub(crate) fn type_in(&self, schema: &Schema, m: ModuleId, name: &str) -> Option<TypeId> {
        schema.type_in(m, name, self.scope.as_ref())
    }

    /// Returns each type of module `m` a name may find, by name.
    pub(crate) fn types_of<'a>(
        &'a self,
        schema: &'a Schema,
        m: ModuleId,
    ) -> impl Iterator<Item = (&'a str, TypeId)> + 'a {
        schema
            .module(m)
            .types
            .keys()
            .filter_map(move |n| Some((&**n, self.type_in(schema, m, n)?)))
    }

    pub fn first(&self) -> ModuleId {
        self.modules
            .first()
            .copied()
            .unwrap_or(crate::schema::PRELUDE)
    }
}

/// Returns the value `name` denotes among the modules of `vis`.
///
/// Fail with `Unbound::Poisoned` when it finds none and names a relation variable a refused
/// operator left poisoned.
pub fn lookup_value(schema: &Schema, vis: &Visible, name: &QName) -> Result<ValueDef, Unbound> {
    let missing = |e: String| {
        let modules = match &name.module {
            Some(m) => schema.module_named(&m.text).into_iter().collect(),
            None => vis.modules.clone(),
        };
        let poisoned = modules
            .into_iter()
            .any(|m| schema.poisoned(m, &name.name.text));
        if poisoned {
            Unbound::Poisoned
        } else {
            Unbound::Missing(e)
        }
    };
    if name.module.is_some() {
        return schema
            .lookup_value_in(vis.first(), name, vis.scope.as_ref())
            .map_err(missing);
    }
    let found: Vec<(ModuleId, ValueDef)> = vis
        .modules
        .iter()
        .filter_map(|&m| vis.value_in(schema, m, &name.name.text).map(|v| (m, v)))
        .collect();
    match found.as_slice() {
        [(_, v)] => Ok(*v),
        [] => Err(missing(format!("no `{}` in scope", name.name.text))),
        many => Err(Unbound::Missing(format!(
            "`{}` is declared in modules {}; qualify it",
            name.name.text,
            many.iter()
                .map(|(m, _)| format!("`{}`", schema.module(*m).name))
                .collect::<Vec<_>>()
                .join(" and ")
        ))),
    }
}

/// Returns the relation variable `name` denotes among the modules of `vis`.
///
/// Fail when `name` does not resolve or denotes something other than a relation.
pub fn lookup_relation(schema: &Schema, vis: &Visible, name: &QName) -> Result<RelId, Unbound> {
    match lookup_value(schema, vis, name)? {
        ValueDef::Relation(rel) => Ok(rel),
        _ => Err(Unbound::Missing(format!(
            "`{}` is not a relation",
            name.name.text
        ))),
    }
}

/// Returns the type `name` names among the modules of `vis`.
///
/// Fail with `Unbound::Poisoned` when it finds none and names a type a refused operator left
/// poisoned.
pub fn lookup_type(schema: &Schema, vis: &Visible, name: &QName) -> Result<TypeName, Unbound> {
    let missing = |e: String| {
        let modules = match &name.module {
            Some(m) => schema.module_named(&m.text).into_iter().collect(),
            None => vis.modules.clone(),
        };
        if modules
            .into_iter()
            .any(|m| schema.poisoned_type(m, &name.name.text))
        {
            Unbound::Poisoned
        } else {
            Unbound::Missing(e)
        }
    };
    let scope = vis.scope.as_ref();
    if name.module.is_some() {
        return schema
            .lookup_type_in(vis.first(), name, scope)
            .map_err(missing);
    }
    let found: Vec<ModuleId> = vis
        .modules
        .iter()
        .copied()
        .filter(|&m| vis.type_in(schema, m, &name.name.text).is_some())
        .collect();
    match found.as_slice() {
        [m] => schema.lookup_type_in(*m, name, scope).map_err(missing),
        [] => schema
            .lookup_type_in(crate::schema::PRELUDE, name, scope)
            .map_err(missing),
        _ => Err(Unbound::Missing(format!(
            "type `{}` is declared in several modules; qualify it",
            name.name.text
        ))),
    }
}

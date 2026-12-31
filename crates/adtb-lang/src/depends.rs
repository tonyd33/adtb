//! What each body of a checked program reaches, and which bodies a schema change changes.

use std::collections::{BTreeMap, BTreeSet};

use crate::ast::FnBody;
use crate::check::{AsSchema, Compiled, Judge, Program};
use crate::kernel::{Itself, Named, Tm, alpha_equal_under};
use crate::norm::{Root, RootBody};
use crate::schema::Schema;
use crate::types::{DenialIdx, FnId, RelId, Ty, TypeId};

#[cfg(test)]
#[path = "tests/depends.rs"]
mod tests;

/// Returns each body of `new`, the program of schema `b`, whose meaning may differ from that of
/// the same catalog object in `old`, the program of schema `a`: one with no counterpart in `old`,
/// one whose own body differs from its counterpart's, and one that reaches such a function or
/// aggregate. A host function differs when its code or signature does, and a Wasm function always.
///
/// Bodies are compared up to the names of their variables, each object an old body names by
/// position taken to the position of the same object in `b`.
pub fn changed(old: &Compiled<impl AsSchema>, new: &Compiled<impl AsSchema>) -> BTreeSet<Root> {
    let (a, b) = (old.schema(), new.schema());
    let judge = Judge::new(new);
    let (old, new) = (old.program(), new.program());
    let at = Positions::new(a, b);
    let (before, after) = (by_root(old), by_root(new));
    let mut differs: BTreeSet<Root> = after
        .iter()
        .filter(|&(&root, ts)| {
            let same = counterpart(a, b, root)
                .and_then(|r| before.get(&r))
                .is_some_and(|us| {
                    us.len() == ts.len()
                        && us.iter().zip(ts).all(|(&u, &t)| {
                            alpha_equal_under(
                                old.terms().at(u, &at),
                                new.terms().at(t, &Itself),
                                &|_, _| true,
                            )
                        })
                });
            !same
        })
        .map(|(&root, _)| root)
        .collect();
    for (f, def) in b.functions.iter().enumerate() {
        let f = FnId(f as u32);
        if matches!(def.body, FnBody::Expr(_)) {
            continue;
        }
        let alike = |x: &Ty, y: &Ty| at.ty(x).is_some_and(|x| x.alike(y));
        let same = b
            .ids()
            .function_id(f)
            .and_then(|id| a.ids().function_of(id))
            .is_some_and(|g| {
                let was = a.function(g);
                same_code(&was.body, &def.body)
                    && alike(&was.result, &def.result)
                    && was.params.len() == def.params.len()
                    && was
                        .params
                        .iter()
                        .zip(&def.params)
                        .all(|((_, x), (_, y))| alike(x, y))
            });
        if !same {
            differs.insert(Root::Function(f));
        }
    }
    after
        .iter()
        .filter(|&(root, ts)| {
            differs.contains(root) || !judge.closure(new.terms(), ts).1.is_disjoint(&differs)
        })
        .map(|(&root, _)| root)
        .collect()
}

pub(crate) fn by_root(p: &Program) -> BTreeMap<Root, Vec<Tm>> {
    let mut out: BTreeMap<Root, Vec<Tm>> = BTreeMap::new();
    for RootBody { root, body: t, .. } in p.bodies() {
        out.entry(root).or_default().push(t);
    }
    out
}

/// The position in one schema of each function, aggregate, relation and type of another with the
/// same catalog id. A type has an image only when its constructors are the same in both, in
/// order, and a relation only when its indexes are and its element type's image is its element
/// type.
struct Positions {
    functions: BTreeMap<FnId, FnId>,
    aggregates: BTreeMap<usize, usize>,
    relations: BTreeMap<RelId, RelId>,
    types: BTreeMap<TypeId, TypeId>,
}

impl Named for Positions {
    fn function(&self, f: FnId) -> Option<FnId> {
        self.functions.get(&f).copied()
    }

    fn aggregate(&self, i: u32) -> Option<u32> {
        self.aggregates.get(&(i as usize)).map(|&i| i as u32)
    }

    fn relation(&self, r: RelId) -> Option<RelId> {
        self.relations.get(&r).copied()
    }

    fn def(&self, t: TypeId) -> Option<TypeId> {
        self.types.get(&t).copied()
    }
}

impl Positions {
    fn new(a: &Schema, b: &Schema) -> Positions {
        let (x, y) = (a.ids(), b.ids());
        let functions = y
            .function_ids()
            .filter_map(|(f, id)| Some((x.function_of(id)?, f)))
            .collect();
        let aggregates = y
            .aggregate_ids()
            .filter_map(|(i, id)| Some((x.aggregate_of(id)?, i)))
            .collect();
        let ctors = |s: &Schema, t: TypeId| {
            let names: Vec<String> = s.ty(t).ctors().iter().map(|c| c.name.clone()).collect();
            let ids: Vec<_> = s.ids().type_ctor_ids(t).map(|(_, id)| id).collect();
            (names, ids)
        };
        let types: BTreeMap<TypeId, TypeId> = y
            .type_ids()
            .filter_map(|(t, id)| Some((x.type_of(id)?, t)))
            .filter(|&(s, t)| ctors(a, s) == ctors(b, t))
            .collect();
        let indexes = |s: &Schema, r| s.ids().relation_index_ids(r).collect::<Vec<_>>();
        let relations = y
            .relation_ids()
            .filter_map(|(r, id)| Some((x.relation_of(id)?, r)))
            .filter(|&(r, s)| {
                let (d, e) = (a.relation(r).elem_def, b.relation(s).elem_def);
                types.get(&d) == Some(&e) && indexes(a, r) == indexes(b, s)
            })
            .collect();
        Positions {
            functions,
            aggregates,
            relations,
            types,
        }
    }
}

/// Returns whether host or Wasm body `x` names the same code as `y`. Two Wasm bodies never do:
/// the schema holds no hash of a module's bytes.
pub(crate) fn same_code(x: &FnBody, y: &FnBody) -> bool {
    match (x, y) {
        (
            FnBody::Host {
                name,
                version,
                deterministic,
            },
            FnBody::Host {
                name: n,
                version: v,
                deterministic: d,
            },
        ) => name == n && version == v && deterministic == d,
        _ => false,
    }
}

/// Returns the root of `a` that belongs to the same catalog object as root `root` of `b`.
fn counterpart(a: &Schema, b: &Schema, root: Root) -> Option<Root> {
    let (x, y) = (a.ids(), b.ids());
    match root {
        Root::Function(f) => Some(Root::Function(x.function_of(y.function_id(f)?)?)),
        Root::Aggregate(i) => Some(Root::Aggregate(x.aggregate_of(y.aggregate_id(i)?)?)),
        Root::Constraint(c) => match x.denial_of(y.constraint_id(c)?)? {
            DenialIdx::Constraint(c) => Some(Root::Constraint(c)),
            DenialIdx::Check(_) => None,
        },
        Root::Check(c) => match x.denial_of(y.check_id(c)?)? {
            DenialIdx::Check(c) => Some(Root::Check(c)),
            DenialIdx::Constraint(_) => None,
        },
        Root::IndexField(r, i, j) => {
            let (r, i) = x.index_of(y.index_id(r, i)?)?;
            Some(Root::IndexField(r, i, j))
        }
        Root::ViewIndexField(f, i, j) => {
            let (f, i) = x.view_index_of(y.view_index_id(f, i)?)?;
            Some(Root::ViewIndexField(f, i, j))
        }
        Root::Domain(t) => Some(Root::Domain(x.type_of(y.type_id(t)?)?)),
        Root::Retag(r) => Some(Root::Retag(x.relation_of(y.relation_id(r)?)?)),
        Root::Computed(r, i) => {
            let id = y.computed_id(r, i)?;
            let (at, _) = x.computed_ids().find(|&(_, c)| c == id)?;
            Some(Root::Computed(at.0, at.1))
        }
        Root::Default(r, i) => {
            let id = y.default_id(r, b.relation(r).defaults.get(i)?.field)?;
            let ((r, f), _) = x.default_ids().find(|&(_, d)| d == id)?;
            let i = a.relation(r).defaults.iter().position(|d| d.field == f)?;
            Some(Root::Default(r, i))
        }
        Root::Item(_) | Root::Command(_) | Root::Query => None,
    }
}

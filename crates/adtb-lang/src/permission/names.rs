//! What a role that does not read the schema catalog relations may name in its text.

use std::collections::{BTreeMap, BTreeSet};

use crate::schema::{Committed, Schema, Scope, TypeDefKind};
use crate::types::{CtorSet, FnId, RelId, RelRef, Ty, TypeId};

use super::{EffectiveGrants, Right};

/// The user declarations of a schema a role may name. The prelude and the engine's modules state
/// nothing of a schema and stay nameable.
#[derive(Clone, Debug, Default)]
pub struct Nameable {
    relations: BTreeSet<RelId>,
    /// Relations a field of a nameable type references, which only a parameter's key type names,
    /// each with the constructor selections those fields state.
    referenced: BTreeMap<RelId, BTreeSet<CtorSet>>,
    types: BTreeSet<TypeId>,
    functions: BTreeSet<FnId>,
}

impl Nameable {
    /// Returns what `grants` and the `functions` called by grant let a role name: each relation it
    /// holds any grant on, and the types and constructors those relations reach.
    pub fn of(schema: &Committed, grants: &EffectiveGrants, functions: BTreeSet<FnId>) -> Nameable {
        let mut out = Nameable {
            functions,
            ..Nameable::default()
        };
        for grant in &grants.relations {
            let relation = match &grant.right {
                Right::Read { target, .. }
                | Right::Insert(target)
                | Right::Update { target, .. }
                | Right::Delete(target) => target.relation,
                Right::Retag { relation, .. } => *relation,
            };
            if let Some(rel) = schema.ids().relation_of(relation)
                && out.relations.insert(rel)
            {
                out.reach(schema, schema.relation(rel).elem_def);
            }
        }
        out
    }

    /// Returns these names with `relations` also nameable.
    #[must_use]
    pub fn naming(&self, relations: impl IntoIterator<Item = RelId>) -> Nameable {
        let mut out = self.clone();
        out.relations.extend(relations);
        out
    }

    fn reach(&mut self, schema: &Committed, def: TypeId) {
        if !self.types.insert(def) {
            return;
        }
        let ty = schema.ty(def);
        let fields = ty.header().iter().map(|f| &f.ty);
        let fields = fields.chain(
            ty.ctors()
                .iter()
                .flat_map(|c| c.fields.iter().map(|f| &f.ty)),
        );
        let mut found: Vec<&Ty> = fields.collect();
        if let TypeDefKind::Newtype { base, .. } = &ty.kind {
            found.push(base);
        }
        for t in found {
            self.reach_ty(schema, t);
        }
    }

    fn reach_ty(&mut self, schema: &Committed, ty: &Ty) {
        match ty {
            Ty::Data { def, args, .. } => {
                self.reach(schema, *def);
                for a in args {
                    self.reach_ty(schema, a);
                }
            }
            Ty::Key {
                rel: RelRef::Declared(rel),
                ctors,
            } => {
                let selections = self.referenced.entry(*rel).or_default();
                selections.extend(ctors.committed().cloned());
            }
            Ty::Set(t) | Ty::NonEmpty(t) | Ty::Tag(t) => self.reach_ty(schema, t),
            Ty::Group(a, b) | Ty::Fn(a, b) => {
                self.reach_ty(schema, a);
                self.reach_ty(schema, b);
            }
            Ty::Record(fields) => {
                for (_, t) in fields {
                    self.reach_ty(schema, t);
                }
            }
            Ty::Sum { ctors, .. } => {
                for (_, fields) in ctors {
                    for (_, t) in fields {
                        self.reach_ty(schema, t);
                    }
                }
            }
            Ty::Key {
                rel: RelRef::Ahead(_),
                ..
            }
            | Ty::Base(_)
            | Ty::Param(_)
            | Ty::Unit
            | Ty::Change => {}
            Ty::Open(open) => open.escaped(),
        }
    }

    /// Returns the scope that finds, of the user modules of `schema`, only these names.
    pub fn scope(&self, schema: &Schema) -> Scope {
        Scope::of_user_modules(
            schema,
            self.types.clone(),
            self.relations.clone(),
            self.functions.clone(),
        )
    }

    /// Returns whether a parameter of a role may have type `ty`, which `schema` declares.
    pub fn may_type(&self, schema: &Committed, ty: &Ty) -> bool {
        let open = |module| schema.module(module).engine;
        match ty {
            Ty::Data { def, args, .. } => {
                (self.types.contains(def) || open(schema.ty(*def).module))
                    && args.iter().all(|t| self.may_type(schema, t))
            }
            Ty::Key { rel, ctors } => {
                let rel = schema.declared(*rel);
                self.relations.contains(&rel)
                    || open(schema.relation(rel).module)
                    || self.referenced.get(&rel).is_some_and(|selections| {
                        (ctors.committed()).is_none_or(|c| {
                            selections.contains(c) || schema.covers(RelRef::Declared(rel), c)
                        })
                    })
            }
            Ty::Set(t) | Ty::NonEmpty(t) | Ty::Tag(t) => self.may_type(schema, t),
            Ty::Group(a, b) | Ty::Fn(a, b) => self.may_type(schema, a) && self.may_type(schema, b),
            Ty::Record(fields) => fields.iter().all(|(_, t)| self.may_type(schema, t)),
            Ty::Sum { ctors, .. } => ctors
                .iter()
                .all(|(_, fields)| fields.iter().all(|(_, t)| self.may_type(schema, t))),
            Ty::Base(_) | Ty::Param(_) | Ty::Unit | Ty::Change => true,
            Ty::Open(_) => false,
        }
    }
}

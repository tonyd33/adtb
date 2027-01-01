use std::collections::{BTreeMap, BTreeSet};

use crate::ids::{CatCtorId, CatFieldId, CatRelId, held_id};
use crate::kernel::{Terms, Tm, Var};
use crate::reads::{Charge, ReadSet};
use crate::schema::{Committed, FieldRef, Schema};
use crate::types::*;

mod coverage;
mod grants;
mod names;
mod written;

#[cfg(test)]
pub(crate) mod tests;

pub use coverage::{EffectiveGrant, EffectiveGrants, Mode, Right};
pub use names::Nameable;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Target {
    pub relation: CatRelId,
    pub constructor: CatCtorId,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Requirement {
    ReadConstructor(Target),
    ReadField(Target, CatFieldId),
    /// Read a field only as part of a source record `rejects into` may print whole.
    ReadRejected(Target, CatFieldId),
    Insert(Target),
    Delete(Target),
    UpdateField(Target, CatFieldId),
    Retag {
        relation: CatRelId,
        from: CatCtorId,
        to: CatCtorId,
    },
    ReadFiles,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Requirements {
    required: BTreeSet<Requirement>,
    keys: BTreeSet<(Target, CatFieldId)>,
}

impl Requirements {
    pub fn iter(&self) -> impl Iterator<Item = &Requirement> {
        self.required.iter()
    }

    /// Returns the requirements of reading every field of every constructor of `relations`; a
    /// temp relation requires nothing.
    pub fn whole(schema: &Committed, relations: impl IntoIterator<Item = RelId>) -> Requirements {
        let mut out = Requirements::default();
        for rel in relations
            .into_iter()
            .filter(|&r| schema.temp_id(r).is_none())
        {
            let def = schema.relation(rel).elem_def;
            let relation = held_id(schema.ids().relation_id(rel));
            let td = schema.ty(def);
            for ctor in (0..td.ctors().len() as u32).filter_map(|at| td.ctor_at(at)) {
                let target = Target {
                    relation,
                    constructor: held_id(schema.ids().ctor_id(ctor)),
                };
                out.required.insert(Requirement::ReadConstructor(target));
                let fields = td
                    .field_refs()
                    .filter(|(f, _)| f.ctor().is_none_or(|c| c == ctor.index()));
                for (f, _) in fields {
                    let id = held_id(schema.ids().field_id(f));
                    out.required.insert(Requirement::ReadField(target, id));
                }
            }
        }
        out
    }

    /// Add every requirement of `other`.
    pub fn union(&mut self, other: Requirements) {
        self.required.extend(other.required);
        self.keys.extend(other.keys);
    }

    /// Add reading the rows of constructor `c` of `rel`, with their key; a temp relation requires
    /// nothing.
    ///
    /// Preconditions: `schema` is committed, or gives `rel`, `c` and the key's fields catalog ids.
    fn range(&mut self, schema: &Schema, rel: RelId, c: u32) {
        let Some(target) = target_of(schema, rel, c) else {
            return;
        };
        self.required.insert(Requirement::ReadConstructor(target));
        let td = schema.ty(schema.relation(rel).elem_def);
        for key in &schema.relation(rel).key {
            let f = td
                .field(td.ctor_at(c), key)
                .unwrap_or_else(|| panic!("every constructor of a relation has its key `{key}`"));
            let id = held_id(schema.ids().field_id(f));
            self.keys.insert((target, id));
            self.required.insert(Requirement::ReadField(target, id));
        }
    }

    /// Add reading field `f` of the rows of constructor `c` of `rel`, as `how` states it, and
    /// ranging them; a temp relation requires nothing.
    ///
    /// Preconditions: as [`Requirements::range`], and `f` has a catalog id.
    fn read_field(
        &mut self,
        schema: &Schema,
        rel: RelId,
        c: u32,
        f: FieldRef,
        how: impl FnOnce(Target, CatFieldId) -> Requirement,
    ) {
        self.range(schema, rel, c);
        if let Some(target) = target_of(schema, rel, c) {
            let id = held_id(schema.ids().field_id(f));
            self.required.insert(how(target, id));
        }
    }
}

/// The requirements of reading what some read sets read. Only [`reads`] and the translation of a
/// pinned query's read set build one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadNeeds(Requirements);

impl ReadNeeds {
    pub(crate) fn none() -> ReadNeeds {
        ReadNeeds(Requirements::default())
    }

    pub fn requirements(&self) -> &Requirements {
        &self.0
    }

    /// Add every requirement of `other`.
    pub fn union(&mut self, other: ReadNeeds) {
        self.0.union(other.0);
    }

    /// Add reading the rows of constructor `c` of `rel`, with their key; a temp relation requires
    /// nothing.
    ///
    /// Preconditions: `schema` is committed, or gives `rel`, `c` and the key's fields catalog ids.
    pub(crate) fn range(&mut self, schema: &Schema, rel: RelId, c: u32) {
        self.0.range(schema, rel, c);
    }

    /// Add reading field `f` of the rows of constructor `c` of `rel`, and ranging them; a temp
    /// relation requires nothing.
    ///
    /// Preconditions: as [`ReadNeeds::range`], and `f` has a catalog id.
    pub(crate) fn read_field(&mut self, schema: &Schema, rel: RelId, c: u32, f: FieldRef) {
        self.0.read_field(schema, rel, c, f, Requirement::ReadField);
    }
}

/// Returns the target of constructor `c` of `rel`; `None` for a temp relation.
fn target_of(schema: &Schema, rel: RelId, c: u32) -> Option<Target> {
    if schema.temp_id(rel).is_some() {
        return None;
    }
    let ctor = schema
        .ty(schema.relation(rel).elem_def)
        .ctor_at(c)
        .unwrap_or_else(|| panic!("constructor {c} of a relation's type"));
    Some(Target {
        relation: held_id(schema.ids().relation_id(rel)),
        constructor: held_id(schema.ids().ctor_id(ctor)),
    })
}

/// Returns the requirements of reading what `reads`, a read set over `schema`, reads: each
/// constructor ranged over, followed by reference or with a field read, with its key, and each
/// field read of the rows of each constructor of each relation.
///
/// Preconditions: `schema` is committed.
pub fn reads(schema: &Schema, reads: &ReadSet) -> ReadNeeds {
    let mut out = ReadNeeds::none();
    for (&r, cs) in reads.ranged() {
        for &c in cs {
            out.range(schema, r, c);
        }
    }
    for (r, admits) in reads.references().keys() {
        for c in schema.selected(schema.relation(*r).elem_def, admits) {
            out.range(schema, *r, c);
        }
    }
    for (
        &Charge {
            rel: r,
            ctor: c,
            field: f,
        },
        uses,
    ) in reads.charged()
    {
        let how = if uses.only_rejected() {
            Requirement::ReadRejected
        } else {
            Requirement::ReadField
        };
        out.0.read_field(schema, r, c, f, how);
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidKernel(&'static str),
}

/// Returns each of `reads`, the requirements of what some checked terms read, joined with those
/// of what each of `roots`, their normal terms of `terms` over `schema`, writes.
pub fn needs(
    schema: &Committed,
    terms: &Terms,
    roots: impl IntoIterator<Item = Tm>,
    reads: impl IntoIterator<Item = ReadNeeds>,
) -> Result<Requirements, Error> {
    let mut out = Requirements::default();
    for read in reads {
        out.union(read.0);
    }
    for root in roots {
        out.union(written::writes(schema, terms, root)?);
    }
    Ok(out)
}

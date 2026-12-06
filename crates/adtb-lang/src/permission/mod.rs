use std::collections::{BTreeMap, BTreeSet};

use crate::ids::{CatCtorId, CatFieldId, CatRelId, held_id};
use crate::kernel::{Terms, Tm, Var};
use crate::norm::NormalProgram;
use crate::reads::ReadSet;
use crate::schema::{Committed, FieldRef, Schema};
use crate::types::*;

mod aggregate;
mod coverage;
mod eval;
mod grants;
mod names;
mod shape;
mod value;
mod write;

#[cfg(test)]
pub(crate) mod tests;

pub use coverage::{EffectiveGrant, EffectiveGrants, Mode, Right};
pub use names::Nameable;
use value::{Env, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Target {
    pub relation: CatRelId,
    pub constructor: CatCtorId,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Requirement {
    ReadConstructor(Target),
    ReadField(Target, CatFieldId),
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

    /// Add reading field `f` of the rows of constructor `c` of `rel`, and ranging them; a temp
    /// relation requires nothing.
    ///
    /// Preconditions: as [`Requirements::range`], and `f` has a catalog id.
    fn read_field(&mut self, schema: &Schema, rel: RelId, c: u32, f: FieldRef) {
        self.range(schema, rel, c);
        if let Some(target) = target_of(schema, rel, c) {
            let id = held_id(schema.ids().field_id(f));
            self.required.insert(Requirement::ReadField(target, id));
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
    pub(crate) fn union(&mut self, other: ReadNeeds) {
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
        self.0.read_field(schema, rel, c, f);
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
    for (r, admits) in reads.references() {
        for c in admitted(schema, *r, admits.as_deref()) {
            out.range(schema, *r, c);
        }
    }
    for &(r, c, f) in reads.charged().keys() {
        out.read_field(schema, r, c, f);
    }
    out
}

/// Returns the constructors of `rel` that `admits` names, every one when `None`.
fn admitted(schema: &Schema, rel: RelId, admits: Option<&[u32]>) -> Vec<u32> {
    admits.map_or_else(
        || (0..schema.ty(schema.relation(rel).elem_def).ctors().len() as u32).collect(),
        <[u32]>::to_vec,
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Normalization(crate::norm::Error),
    InvalidKernel(&'static str),
    /// The analysis of one root nests deeper than any may, or its text spent past its allowance.
    TooLarge(Option<crate::limit::Spent>),
}

impl From<crate::limit::Spent> for Error {
    fn from(s: crate::limit::Spent) -> Error {
        Error::TooLarge(Some(s))
    }
}

/// Returns each of `reads`, the requirements of what some checked terms read, joined with those
/// of what each of `roots`, their normal terms of `terms` over `params`, writes, with the
/// functions of `program`, the normal program of `schema`.
pub fn needs(
    schema: &Committed,
    program: &NormalProgram,
    terms: &Terms,
    roots: impl IntoIterator<Item = Tm>,
    params: &[Var],
    reads: impl IntoIterator<Item = ReadNeeds>,
) -> Result<Requirements, Error> {
    let mut out = Requirements::default();
    for read in reads {
        out.union(read.0);
    }
    for root in roots {
        out.union(writes(schema, program, terms, root, params)?);
    }
    Ok(out)
}

/// Returns the requirements of what `root`, a normal term of `terms` over `params`, writes and
/// whether it reads files, with the functions of `program`, the normal program of `schema`.
pub fn writes(
    schema: &Committed,
    program: &NormalProgram,
    terms: &Terms,
    root: Tm,
    params: &[Var],
) -> Result<Requirements, Error> {
    let mut analyzer = Analyzer {
        schema,
        arenas: [terms, program.terms()],
        aggregates: program.aggregates(),
        requirements: Requirements::default(),
        next_id: 0,
        depth: 0,
    };
    let mut env = Env::new();
    for &var in params {
        env.insert(var, analyzer.unknown(&terms.var_info(var).ty));
    }
    analyzer.eval(Arena::Main, root, &env)?;
    Ok(analyzer.requirements)
}

/// The most nested evaluations of one root, within any thread's default stack.
const MAX_EVAL_DEPTH: u32 = 64;

#[derive(Clone, Copy, Debug)]
enum Arena {
    Main,
    Program,
}

struct Analyzer<'a> {
    schema: &'a Committed,
    arenas: [&'a Terms; 2],
    aggregates: &'a [Option<crate::norm::NormalAggregate>],
    requirements: Requirements,
    next_id: u64,
    depth: u32,
}

impl Analyzer<'_> {
    fn terms(&self, arena: Arena) -> &Terms {
        self.arenas[match arena {
            Arena::Main => 0,
            Arena::Program => 1,
        }]
    }

    fn fresh(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn bind_eval(
        &mut self,
        arena: Arena,
        var: Var,
        value: Value,
        body: Tm,
        env: &Env,
    ) -> Result<Value, Error> {
        let mut inner = cloned(env)?;
        inner.insert(var, value);
        self.eval(arena, body, &inner)
    }
}

/// Returns a copy of `env`, charging each binding copied.
fn cloned(env: &Env) -> Result<Env, Error> {
    crate::limit::charge(crate::limit::Pass::Analysis, env.len())?;
    Ok(env.clone())
}

//! What a version enforces, and what of it a later one drops or changes under a bundle that uses it.

use std::collections::BTreeSet;

use adtb_lang::check::Compiled;
use adtb_lang::evolve::Source;
use adtb_lang::reads;
use adtb_lang::schema::Schema;
use adtb_lang::types::{DenialIdx, RelId};

use super::ids::{CatFieldId, CatRelId, ctor_id, field_id, rel_id, relation};
use super::readers::{Kind, Pinned, source_at, unique_ids};
use super::rows::ElementTexts;
use super::{Broken, Error, ctor_count};

/// Returns the catalog ids of the fields `names` of relation `r` of `schema`, `None` when one of
/// them has none.
fn key_fields(schema: &Schema, r: RelId, names: &[String]) -> Option<Vec<CatFieldId>> {
    let def = schema.relation(r).elem_def;
    names.iter().map(|n| field_id(schema, def, 0, n)).collect()
}

/// Returns whether the key `new` of a relation implies its key `old`.
fn implies(new: &[CatFieldId], old: &[CatFieldId]) -> bool {
    new.iter().all(|f| old.contains(f))
}

/// Returns whether the key `schema` gives relation `id` implies the key `old` of it.
fn keeps_key(schema: &Schema, id: CatRelId, old: &[CatFieldId]) -> bool {
    relation(schema, id)
        .and_then(|r| key_fields(schema, r, &schema.relation(r).key))
        .is_some_and(|new| implies(&new, old))
}

/// What a version enforces: a constraint, a check, a unique or the key of a relation.
#[derive(Clone, Debug)]
pub(super) struct Object {
    pub(super) module: String,
    /// That of a unique or a key is its relation followed by its clause.
    pub(super) name: String,
    /// The relation of a check, a unique or a key.
    relation: Option<CatRelId>,
    pub(super) kind: Kind,
}

impl Object {
    /// Returns its kind, where its name does not state it, and its qualified name.
    pub(super) fn shown(&self) -> String {
        let kind = match self.kind {
            Kind::Constraint(_) => "constraint ",
            Kind::Check(_) => "check ",
            Kind::Unique(_) | Kind::Key { .. } => "",
        };
        format!("{kind}{}::{}", self.module, self.name)
    }

    /// Returns whether `other` is this object in another version.
    pub(super) fn is(&self, other: &Object) -> bool {
        match (&self.kind, &other.kind) {
            (Kind::Key { relation: a, .. }, Kind::Key { relation: b, .. }) => a == b,
            (a, b) => a == b,
        }
    }
}

/// Returns what `schema`, the schema of `source`, enforces.
pub(super) fn objects(source: &Source, schema: &Schema) -> Result<Vec<Object>, Error> {
    let ids = schema.ids();
    let on = |m, name: String, relation, kind| Object {
        module: schema.module(m).name.clone(),
        name,
        relation,
        kind,
    };
    let constraints = ids.constraint_ids().map(|(i, id)| {
        let c = schema.constraint(i);
        on(c.module, c.name.clone(), None, Kind::Constraint(id))
    });
    let checks = ids.check_ids().map(|(i, id)| {
        let c = schema.check(i);
        on(
            c.module,
            c.name.clone(),
            Some(rel_id(schema, c.relation)),
            Kind::Check(id),
        )
    });
    let mut out: Vec<Object> = constraints.chain(checks).collect();
    let uniques = unique_ids(schema);
    for (id, spec) in super::indexes(schema, &ElementTexts::of(source, schema)?) {
        let rel = schema.relation(spec.relation);
        let relation = rel_id(schema, spec.relation);
        let kind = if uniques.contains(&id) {
            Kind::Unique(id)
        } else if ids.key_id(spec.relation) == Some(id)
            && let Some(fields) = key_fields(schema, spec.relation, &rel.key)
        {
            Kind::Key { relation, fields }
        } else {
            continue;
        };
        let name = format!("{} {}", rel.name, spec.clause);
        out.push(on(rel.module, name, Some(relation), kind));
    }
    Ok(out)
}

/// An object a live or registering reader relies on that a later version of its log lacks or
/// takes to another meaning.
pub(super) struct Lost {
    pub(super) object: Object,
    /// The names, in the schema it is lost from, of the relations the reader uses and it ranges over.
    pub(super) over: Vec<String>,
    /// The version and the position of the operator that takes it to another meaning, `None` when
    /// the later version lacks it.
    pub(super) redefined: Option<(u64, usize)>,
}

/// What an object ranges over at its version.
struct Ranged {
    /// Each relation it reads, `None` when its reads pass their limit.
    relations: Option<BTreeSet<RelId>>,
    /// The constructor relations its rows are of.
    ctors: Vec<(RelId, u32)>,
}

/// Returns what `o`, an object of the version `at` is the program of, ranges over there, itself or
/// through the functions it calls.
fn ranged(at: &Compiled<Schema>, texts: &ElementTexts, o: &Object) -> Ranged {
    let schema = at.schema();
    let own = o.relation.and_then(|r| relation(schema, r));
    let body = match &o.kind {
        Kind::Constraint(id) | Kind::Check(id) => match schema.ids().denial_of(*id) {
            Some(DenialIdx::Constraint(c)) => at.program().constraint_source(c),
            Some(DenialIdx::Check(c)) => at.program().check_source(c),
            None => None,
        },
        Kind::Unique(_) | Kind::Key { .. } => None,
    };
    let reads = body.map(|b| reads::stored(at, b));
    let mut ctors: Vec<(RelId, u32)> = match (&reads, own) {
        (_, Some(r)) => (0..ctor_count(schema, r)).map(|c| (r, c)).collect(),
        (Some(Ok(reads)), None) => (reads.ranged().iter())
            .flat_map(|(r, cs)| cs.iter().map(|c| (*r, *c)))
            .collect(),
        _ => Vec::new(),
    };
    let scope = match &o.kind {
        Kind::Unique(id) => super::indexes(schema, texts).remove(id).map(|s| s.ctors),
        Kind::Check(id) => (schema.ids().check_ids().find(|(_, c)| c == id))
            .and_then(|(i, _)| schema.check(i).scope.named().cloned()),
        Kind::Constraint(_) | Kind::Key { .. } => None,
    };
    if let Some(scope) = scope {
        ctors.retain(|(_, c)| scope.contains(c));
    }
    let relations = match reads {
        Some(Err(_)) => None,
        Some(Ok(reads)) => Some(reads.reached().iter().copied().chain(own).collect()),
        None => Some(own.into_iter().collect()),
    };
    Ranged { relations, ctors }
}

/// Returns each object of the version `p` pins that `now`, the schema of `source`, lacks, or that a
/// migration past version `since` takes to another meaning. Leaves out one over no relation `p` uses,
/// and one no row is left for: over only relations `now` lacks and constructors a
/// `remove constructor` since removed.
pub(super) fn lost(
    source: &Source,
    now: &Schema,
    p: &Pinned,
    since: u64,
) -> Result<Vec<Lost>, Error> {
    let redefined = source.redefined(since).map_err(super::unresolved)?;
    let changed = |o: &Object| {
        let by = redefined.iter().find(|r| match &o.kind {
            Kind::Constraint(id) | Kind::Check(id) => r.rules.contains(id),
            Kind::Unique(id) => r.indexes.contains(id),
            Kind::Key { .. } => false,
        });
        by.map(|r| (r.version, r.operator))
    };
    let mut out: Vec<(Object, Option<(u64, usize)>)> = lacking(&p.objects, now)
        .into_iter()
        .map(|o| (o, None))
        .collect();
    let left = p
        .objects
        .iter()
        .filter_map(|o| Some((o, Some(changed(o)?))));
    for (o, by) in left {
        if out.iter().all(|(l, _)| l.kind != o.kind) {
            out.push((o.clone(), by));
        }
    }
    if out.is_empty() {
        return Ok(Vec::new());
    }
    let unchecked = |ds| Error::from(Broken::Unchecked(format!("version {}", p.version), ds));
    let at = source_at(source, p.version).ok_or_else(|| unchecked(Vec::new()))?;
    let compiled = at
        .check()
        .map_err(|ds| unchecked(ds.into_iter().map(|d| d.diag).collect()))?;
    let schema = compiled.schema();
    let texts = ElementTexts::of(&at, schema)?;
    let removed = source.removed_ctors().map_err(super::unresolved)?;
    let gone = |&(r, c): &(RelId, u32)| {
        relation(now, rel_id(schema, r)).is_none() || removed.contains(&ctor_id(schema, r, c).raw())
    };
    let used = |r: &RelId| p.uses.contains(&rel_id(schema, *r));
    let name = |r: &RelId| {
        let r = relation(now, rel_id(schema, *r))
            .map_or_else(|| schema.relation(*r), |r| now.relation(r));
        r.name.clone()
    };
    Ok(out
        .into_iter()
        .filter_map(|(object, redefined)| {
            let Ranged { relations, ctors } = ranged(&compiled, &texts, &object);
            if !ctors.is_empty() && ctors.iter().all(gone) {
                return None;
            }
            let over = match relations {
                Some(rs) => rs.iter().filter(|r| used(r)).map(name).collect::<Vec<_>>(),
                None => schema
                    .ids()
                    .relation_ids()
                    .map(|(r, _)| r)
                    .filter(used)
                    .map(|r| name(&r))
                    .collect(),
            };
            (!over.is_empty()).then_some(Lost {
                object,
                over,
                redefined,
            })
        })
        .collect())
}

/// Returns those of `of` that `now` does not enforce, though it has the relation of each unique and
/// key.
pub(super) fn lacking(of: &[Object], now: &Schema) -> Vec<Object> {
    let uniques = unique_ids(now);
    let here = |o: &&Object| o.relation.is_none_or(|r| relation(now, r).is_some());
    let lacked = of.iter().filter(here).filter(|o| match &o.kind {
        Kind::Constraint(id) | Kind::Check(id) => now.ids().denial_of(*id).is_none(),
        Kind::Unique(id) => !uniques.contains(id),
        Kind::Key {
            relation, fields, ..
        } => !keeps_key(now, *relation, fields),
    });
    lacked.cloned().collect()
}

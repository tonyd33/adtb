//! What a version enforces, and what of it a later one drops or changes under a bundle that uses it.

use std::collections::{BTreeMap, BTreeSet};

use adtb_lang::check::{AsSchema, Compiled};
use adtb_lang::evolve::Source;
use adtb_lang::meaning::{Meanings, Promise, Same};
use adtb_lang::reads;
use adtb_lang::schema::{FieldDef, Schema, TypeDefKind, Uniqueness};
use adtb_lang::types::{DenialIdx, RelId, Ty};

use super::ids::{CatFieldId, CatRelId, CatTypeId, ctor_id, field_id, rel_id, relation};
use super::readers::{Kind, Pinned, source_at, unique_ids};
use super::rows::ElementTexts;
use super::{Broken, Error, ctor_count};

/// Returns the catalog ids of the fields `names` of relation `r` of `schema`, `None` when one of
/// them has none.
fn key_fields(schema: &Schema, r: RelId, names: &[String]) -> Option<Vec<CatFieldId>> {
    let def = schema.relation(r).elem_def;
    names.iter().map(|n| field_id(schema, def, 0, n)).collect()
}

/// Returns whether `schema` keeps the key `old` of relation `id`: its key of it, or a unique over
/// every constructor of it, is of fields of `old` alone.
fn keeps_key(schema: &Schema, id: CatRelId, old: &[CatFieldId]) -> bool {
    let Some(r) = relation(schema, id) else {
        return false;
    };
    let rel = schema.relation(r);
    let uniques = rel.indexes.iter().filter(|ix| {
        let over = ix.scope.as_ref().map_or(0, Vec::len);
        ix.unique != Uniqueness::Plain
            && (ix.scope.is_none() || over == ctor_count(schema, r) as usize)
    });
    let fields = uniques.filter_map(|ix| {
        let names = (0..ix.fields.len()).map(|k| ix.stored_field(k).map(str::to_owned));
        names.collect()
    });
    std::iter::once(rel.key.clone())
        .chain(fields)
        .filter_map(|names: Vec<String>| key_fields(schema, r, &names))
        .any(|new| new.iter().all(|f| old.contains(f)))
}

/// What a version enforces: a constraint, a check, a unique, the key of a relation or the domain
/// of a newtype.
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
            Kind::Domain(_) => "domain of ",
            Kind::Unique(_) | Kind::Key { .. } => "",
        };
        format!("{kind}{}::{}", self.module, self.name)
    }

    /// Returns what a body states of it, `None` for a key.
    pub(super) fn promise(&self) -> Option<Promise> {
        Some(match self.kind {
            Kind::Constraint(id) | Kind::Check(id) => Promise::Denial(id),
            Kind::Unique(id) => Promise::Unique(id),
            Kind::Domain(id) => Promise::Domain(id),
            Kind::Key { .. } => return None,
        })
    }

    /// Returns whether `schema`, which enforces it, promises it.
    pub(super) fn promised(&self, schema: &Schema) -> bool {
        self.promise()
            .is_none_or(|p| !schema.is_deprecated(p.stated_by()))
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
    let domains = ids.type_ids().filter_map(|(t, id)| {
        let ty = schema.ty(t);
        let domain = matches!(
            ty.kind,
            TypeDefKind::Newtype {
                domain: Some(_),
                ..
            }
        );
        (domain && !ty.file.is_engine())
            .then(|| on(ty.module, ty.name.clone(), None, Kind::Domain(id)))
    });
    let mut out: Vec<Object> = constraints.chain(checks).chain(domains).collect();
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
    /// Whether the later version has it, in another meaning.
    pub(super) changed: bool,
}

/// What an object ranges over at its version.
struct Ranged {
    /// Each relation it reads, `None` when its reads pass their limit.
    relations: Option<BTreeSet<RelId>>,
    /// The constructor relations its rows are of.
    ctors: Vec<(RelId, u32)>,
}

/// Returns the relations of `schema` whose rows can hold a value of newtype `id`.
fn holding(schema: &Schema, id: CatTypeId) -> Ranged {
    let of = schema.ids().type_of(id);
    let holds = |ty: &Ty| of.is_some_and(|t| schema.reaches(ty, t));
    let mut ctors = Vec::new();
    for (r, _) in schema.ids().relation_ids() {
        let rel = schema.relation(r);
        let ty = schema.ty(rel.elem_def);
        let held = |fs: &[FieldDef]| (fs.iter()).any(|f| holds(&f.ty.subst(rel.elem_args())));
        let every = held(ty.header());
        let of = (ty.ctors().iter().zip(0..)).filter(|(c, _)| every || held(&c.fields));
        ctors.extend(of.map(|(_, c)| (r, c)));
    }
    Ranged {
        relations: Some(ctors.iter().map(|(r, _)| *r).collect()),
        ctors,
    }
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
        Kind::Unique(_) | Kind::Key { .. } | Kind::Domain(_) => None,
    };
    if let Kind::Domain(id) = o.kind {
        return holding(schema, id);
    }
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
        Kind::Constraint(_) | Kind::Key { .. } | Kind::Domain(_) => None,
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

/// Returns those of `of` that mean otherwise in `new` than in `old`, and those the comparison leaves
/// open. Leaves out one `new` lacks.
fn compared(
    old: &Compiled<impl AsSchema>,
    new: &Compiled<impl AsSchema>,
    of: impl Iterator<Item = Promise>,
) -> BTreeMap<Promise, Same> {
    let ids = new.schema().ids();
    let has = |p: &Promise| match *p {
        Promise::Denial(id) => ids.denial_of(id).is_some(),
        Promise::Unique(id) => ids.index_of(id).is_some(),
        Promise::Domain(id) => ids.type_of(id).is_some(),
    };
    let between = Meanings::new(old, new);
    (of.filter(has).map(|p| (p, between.same(p))))
        .filter(|(_, same)| *same != Same::Yes)
        .collect()
}

/// Returns each of `of` the last migration of `next`, from `before` to `now`, takes to another
/// meaning, with the position of the operator that does.
pub(super) fn changing(
    before: &Compiled<impl AsSchema>,
    next: &Source,
    now: &Compiled<impl AsSchema>,
    of: BTreeSet<Promise>,
) -> Result<BTreeMap<Promise, usize>, Error> {
    let differ = compared(before, now, of.into_iter());
    let Some(last) = next.log().last().filter(|_| !differ.is_empty()) else {
        return Ok(BTreeMap::new());
    };
    let of = differ.keys().copied().collect();
    let taken = last.taken(&of).map_err(super::unresolved)?;
    Ok((differ.into_iter())
        .filter_map(|(p, same)| match (taken.get(&p), same) {
            (Some(&at), _) => Some((p, at)),
            (None, Same::No) => Some((p, 0)),
            (None, _) => None,
        })
        .collect())
}

/// Returns each object of the version `p` pins that `now`, the current version of `source`, lacks,
/// or has in another meaning: of `changed` alone, when given. Leaves out one over no relation `p`
/// uses, and one no row is left for: over only relations `now` lacks and constructors a
/// `remove constructor` since removed.
pub(super) fn lost(
    source: &Source,
    now: &Compiled<impl AsSchema>,
    p: &Pinned,
    changed: Option<&BTreeMap<Promise, usize>>,
) -> Result<Vec<Lost>, Error> {
    let dropped = lacking(&p.objects, now.schema());
    let may_differ = |o: &&Object| {
        o.promise()
            .is_some_and(|x| changed.is_none_or(|c| c.contains_key(&x)))
    };
    let kept: Vec<&Object> = p.objects.iter().filter(may_differ).collect();
    if dropped.is_empty() && kept.is_empty() || p.version == source.version() {
        return Ok(Vec::new());
    }
    let unchecked = |ds| Error::from(Broken::Unchecked(format!("version {}", p.version), ds));
    let at = source_at(source, p.version).ok_or_else(|| unchecked(Vec::new()))?;
    let compiled = at
        .check()
        .map_err(|ds| unchecked(ds.into_iter().map(|d| d.diag).collect()))?;
    let differ = compared(&compiled, now, kept.iter().filter_map(|o| o.promise()));
    let differs = |o: &&Object| o.promise().is_some_and(|x| differ.contains_key(&x));
    let kept = kept.into_iter().filter(differs).cloned();
    let out: Vec<(Object, bool)> = (dropped.into_iter().map(|o| (o, false)))
        .chain(kept.map(|o| (o, true)))
        .collect();
    if out.is_empty() {
        return Ok(Vec::new());
    }
    let now = now.schema();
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
    let mut lost: Vec<Lost> = (out.into_iter())
        .filter_map(|(object, changed)| {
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
                changed,
            })
        })
        .collect();
    let open =
        |l: &Lost| l.changed && l.object.promise().map(|x| differ[&x]) == Some(Same::Unclear);
    if changed.is_some() || !lost.iter().any(open) {
        return Ok(lost);
    }
    let of = lost
        .iter()
        .filter(|l| open(l))
        .filter_map(|l| l.object.promise());
    let (of, mut taken): (BTreeSet<Promise>, BTreeSet<Promise>) = (of.collect(), BTreeSet::new());
    for l in source.log().iter().filter(|l| l.number() > p.version) {
        taken.extend(l.taken(&of).map_err(super::unresolved)?.into_keys());
    }
    lost.retain(|l| !open(l) || l.object.promise().is_some_and(|x| taken.contains(&x)));
    Ok(lost)
}

/// Returns those of `of` that `now` does not enforce, though it has the relation of each unique and
/// key.
pub(super) fn lacking(of: &[Object], now: &Schema) -> Vec<Object> {
    let uniques = unique_ids(now);
    let here = |o: &&Object| o.relation.is_none_or(|r| relation(now, r).is_some());
    let lacked = of.iter().filter(here).filter(|o| match &o.kind {
        Kind::Constraint(id) | Kind::Check(id) => now.ids().denial_of(*id).is_none(),
        Kind::Unique(id) => !uniques.contains(id),
        Kind::Domain(_) => false,
        Kind::Key {
            relation, fields, ..
        } => !keeps_key(now, *relation, fields),
    });
    lacked.cloned().collect()
}

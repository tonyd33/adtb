//! Which drops the live readers hold: of each constraint, check, unique and key that a reader's
//! version has and the current one lacks, the last drop.

use std::collections::{BTreeMap, BTreeSet};

use adtb_lang::check::Compiled;
use adtb_lang::evolve::Source;
use adtb_lang::reads;
use adtb_lang::schema::Schema;
use adtb_lang::types::{DenialIdx, RelId};

use crate::mvcc::Transactions;
use crate::runtime::Runtime;
use adtb_store::storage::Pager;

use super::ids::{CatFieldId, CatRelId, ctor_id, rel_id, relation};
use super::pending::{held_key_index, key_fields};
use super::readers::{Kind, Pending, Pinned, Readers, rule_ids, schema_at, source_at, unique_ids};
use super::rows::ElementTexts;
use super::{Broken, Catalog, Error, Rot, ctor_count};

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

    /// Returns whether this is a key of relation `id` that its key `key` implies.
    fn is_key_of(&self, id: CatRelId, key: &[CatFieldId]) -> bool {
        matches!(&self.kind, Kind::Key { relation, fields, .. }
            if *relation == id && implies(key, fields))
    }

    /// Returns whether what `kind` names, held, enforces this object.
    pub(super) fn is_held_by(&self, kind: &Kind) -> bool {
        match kind {
            Kind::Key {
                relation, fields, ..
            } => self.is_key_of(*relation, fields),
            Kind::Constraint(_) | Kind::Check(_) | Kind::Unique(_) => self.kind == *kind,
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
            Kind::Key {
                index: id,
                relation,
                fields,
            }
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
    let (rules, uniques) = (rule_ids(now), unique_ids(now));
    let here = |o: &&Object| o.relation.is_none_or(|r| relation(now, r).is_some());
    let lacked = of.iter().filter(here).filter(|o| match &o.kind {
        Kind::Constraint(id) | Kind::Check(id) => !rules.contains(id),
        Kind::Unique(id) => !uniques.contains(id),
        Kind::Key {
            relation, fields, ..
        } => !keeps_key(now, *relation, fields),
    });
    lacked.cloned().collect()
}

#[expect(dead_code, reason = "goes with the pending drops")]
/// Returns the drops of `before`, what the version before `version` enforces, that `after`, the
/// schema of `version`, makes, and that a live reader of `readers` holds; an old key with an index
/// allocated beside those pending.
pub(super) fn drops(
    readers: &Readers,
    before: &[Object],
    after: &Schema,
    version: u64,
) -> Vec<Pending> {
    let mut pending = readers.pending.clone();
    for mut o in lacking(before, after) {
        let holds = |p: &Pinned| {
            p.version < version && p.objects.iter().any(|relied| relied.is_held_by(&o.kind))
        };
        let holding = readers.live.iter().filter(|(_, p)| holds(p));
        let blocking: BTreeSet<String> = holding.map(|(b, _)| b.clone()).collect();
        if blocking.is_empty() {
            continue;
        }
        if let Kind::Key { index, .. } = &mut o.kind {
            *index = held_key_index(&pending);
        }
        pending.push(Pending {
            module: o.module,
            name: o.name,
            kind: o.kind,
            dropped: version,
            blocking,
        });
    }
    pending.split_off(readers.pending.len())
}

/// Returns why an object is not held again where `e` says so: rows break it, the version it was
/// dropped in or a later one leaves it no image, or its relation is quarantined.
///
/// Fail with any other `e`.
fn unheld_for(e: Error) -> Result<String, Error> {
    match e {
        Error::Refused(why) | Error::RefusedBy { why, .. } | Error::Unaccepted(_, why) => {
            Ok(why.join("; "))
        }
        Error::Quarantined(_, what) => Ok(format!("{what} is quarantined")),
        Error::Corrupt(rot @ Rot::UniqueNotDropped { .. }) => Ok(rot.to_string()),
        Error::Internal(b) if matches!(*b, Broken::KeptConstraint(..) | Broken::Unchecked(..)) => {
            Ok(b.to_string())
        }
        e => Err(e),
    }
}

impl Catalog {
    /// Returns the pending drops with the readers of `live` each waits for: those whose version has
    /// the object and that rely on no later drop of it; and the readers whose version has an object
    /// the current one lacks and no pending drop holds, with only those objects.
    pub(super) fn waiting(
        &self,
        live: BTreeMap<String, Pinned>,
    ) -> (Vec<Pending>, BTreeMap<String, Pinned>) {
        let mut lacked = live;
        for p in lacked.values_mut() {
            p.objects = lacking(&p.objects, self.schema());
        }
        let mut pending = self.readers.pending.clone();
        let mut order: Vec<&mut Pending> = pending.iter_mut().collect();
        order.sort_by_key(|p| std::cmp::Reverse(p.dropped));
        for q in order {
            q.blocking.clear();
            for (bundle, p) in lacked.iter_mut().filter(|(_, p)| p.version < q.dropped) {
                let had = p.objects.len();
                p.objects.retain(|o| !o.is_held_by(&q.kind));
                if p.objects.len() < had {
                    q.blocking.insert(bundle.clone());
                }
            }
        }
        lacked.retain(|_, p| !p.objects.is_empty());
        (pending, lacked)
    }

    /// Returns the last drop of the log that a reader of `live` has the object of.
    fn last_drop(&self, live: BTreeMap<String, Pinned>) -> Result<Option<Pending>, Error> {
        let readers = Readers::new(live, self.readers.pending.clone(), None);
        let at = |v| schema_at(&self.source, v).ok_or_else(|| Error::from(Rot::DropVersion(v)));
        for l in self.source.log().iter().skip(1).rev() {
            let (before, after) = (at(l.number() - 1)?, at(l.number())?);
            let before = objects(l.before(), &before)?;
            let mut drops = drops(&readers, &before, &after, l.number());
            if !drops.is_empty() {
                return Ok(Some(drops.swap_remove(0)));
            }
        }
        Ok(None)
    }

    #[expect(dead_code, reason = "goes with the pending drops")]
    /// Make every pending drop wait for the live readers whose version has its object, and hold
    /// again each such object whose drop took effect. Each drop no reader waits for takes effect,
    /// and the index of each such unique or old key is freed. Returns once this is durable, with
    /// each reader that is live no more, since an object of its version is not held again, and why.
    ///
    /// A pager that writes nothing holds nothing again. Where `replayed`, no object held again is
    /// judged: the rows come after.
    pub(crate) fn settle<R: Runtime>(
        &mut self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        replayed: bool,
    ) -> Result<BTreeMap<String, String>, Error> {
        let (mut lapsed, writes) = (BTreeMap::new(), !pager.opens_unwritten());
        loop {
            let (mut pending, unheld) = self.waiting(self.readers.live.clone());
            if unheld.is_empty() {
                match writes {
                    true => self.unhold(pager, txns, pending, replayed)?,
                    false => self.readers.pending = pending,
                }
                return Ok(lapsed);
            }
            let last = match writes {
                true => self.last_drop(unheld.clone())?,
                false => None,
            };
            let Some(last) = last else {
                for bundle in unheld.into_keys() {
                    self.readers.live.remove(&bundle);
                    lapsed.insert(bundle, "a drop it relies on took effect".to_owned());
                }
                continue;
            };
            let (object, gone) = (last.object(), last.blocking.clone());
            pending.push(last);
            let why = match self.unhold(pager, txns, pending, replayed) {
                Ok(()) => continue,
                Err(e) => unheld_for(e)?,
            };
            for bundle in gone {
                self.readers.live.remove(&bundle);
                lapsed.insert(bundle, format!("{object} is not held again: {why}"));
            }
        }
    }
}

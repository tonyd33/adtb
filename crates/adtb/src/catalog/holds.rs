//! Which drops the live readers hold: of each constraint, check, unique and key that a reader's
//! version has and the current one lacks, the last drop.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::evolve::Source;
use adtb_lang::schema::Schema;
use adtb_lang::types::RelId;

use crate::mvcc::Transactions;
use crate::runtime::Runtime;
use adtb_store::storage::Pager;

use super::ids::{CatFieldId, CatRelId, ctor_id, rel_id, relation};
use super::pending::{held_key_index, key_fields};
use super::readers::{Kind, Pending, Pinned, Readers, enforcing, rule_ids, schema_at, unique_ids};
use super::rows::ElementTexts;
use super::{Broken, Catalog, Checked, Error, Rot, ctor_relations};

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

/// Take out of `of`, what `schema`, the schema of `source`, enforces, what `now`, the schema of
/// `later`, a later version of its log, has no row left for: an object over only relations `now`
/// lacks and constructors a `remove constructor` up to `later` removed. Returns them.
pub(super) fn split_ended(
    of: &mut Vec<Object>,
    source: &Source,
    schema: &Schema,
    later: &Source,
    now: &Schema,
) -> Result<Vec<Object>, Error> {
    let removed = later.removed_ctors().map_err(super::unresolved)?;
    let gone = |&(r, c): &(RelId, u32)| {
        relation(now, rel_id(schema, r)).is_none() || removed.contains(&ctor_id(schema, r, c).raw())
    };
    let every = ctor_relations(schema);
    if !every.iter().any(gone) {
        return Ok(Vec::new());
    }
    let mut over: BTreeMap<Kind, Vec<(RelId, u32)>> = BTreeMap::new();
    for (id, cs) in source.constrained() {
        let cs = cs
            .into_iter()
            .flat_map(|(r, cs)| cs.into_iter().map(move |c| (r, c)));
        over.insert(Kind::Constraint(id), cs.collect());
    }
    for (id, spec) in super::indexes(schema, &ElementTexts::of(source, schema)?) {
        let cs = spec.ctors.iter().map(|&c| (spec.relation, c));
        over.insert(Kind::Unique(id), cs.collect());
    }
    for (i, id) in schema.ids().check_ids() {
        let check = schema.check(i);
        let cs = every.iter().filter(|(r, c)| {
            *r == check.relation && check.scope.named().is_none_or(|cs| cs.contains(c))
        });
        over.insert(Kind::Check(id), cs.copied().collect());
    }
    let ended = of.extract_if(.., |o| match (over.get(&o.kind), o.relation) {
        (Some(over), _) => !over.is_empty() && over.iter().all(gone),
        (None, Some(r)) => relation(now, r).is_none(),
        (None, None) => false,
    });
    Ok(ended.collect())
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

impl Readers {
    /// Returns these readers after a migration of `source` to `next`, holding nothing it leaves no row
    /// for, as [`split_ended`] tells of `held`, the schema held before it.
    pub(super) fn left_by(
        &self,
        source: &Source,
        held: &Schema,
        next: &Checked,
    ) -> Result<Readers, Error> {
        if self.live.is_empty() {
            return Ok(self.clone());
        }
        let base = self.checking_source(source);
        let now = next.schema();
        let ended = split_ended(&mut objects(base, held)?, base, held, &next.source, now)?;
        if ended.is_empty() {
            return Ok(self.clone());
        }
        let stays = |kind: &Kind| match kind {
            Kind::Key { relation: r, .. } => relation(now, *r).is_some(),
            kind => ended.iter().all(|o| o.kind != *kind),
        };
        let mut live = self.live.clone();
        for p in live.values_mut() {
            p.objects.retain(|o| stays(&o.kind));
        }
        let mut pending = self.pending.clone();
        pending.retain(|p| stays(&p.kind));
        let enforced = enforcing(source, &pending)?.map(Arc::new);
        Ok(Readers::new(live, pending, enforced))
    }
}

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

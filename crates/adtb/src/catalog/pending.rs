//! The stored pending drops: a roots row for each pair of a pending-dropped object and a bundle
//! holding it. An open reads from them which objects the file still enforces, and derives the bundles
//! anew from the versions the live ones pin.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::evolve::Source;
use adtb_lang::ids::Stored;
use adtb_lang::norm;
use adtb_lang::schema::Schema;
use adtb_lang::types::RelId;

use crate::key::Entry;
use crate::mvcc::{Scope, Transactions};
use crate::runtime::Runtime;
use adtb_store::storage::{Pager, Pid};

use super::Rot;
use super::admit::Indexing;
use super::ids::{CatFieldId, CatIndexId, ctor_id, field_id, relation, stored};
use super::indexed::Indexes;
use super::readers::{Kind, Pending, Readers, enforcing, rule_ids};
use super::roots::RootsRow;
use super::roots_heap::Roots;
use super::rows::{ElementTexts, IndexSpec};
use super::{
    Broken, Catalog, Change, Error, Migrating, ROOTS, Snapshot, indexes, not_normal, row_key,
};

/// The first index id of an old key held pending. The log allocates index ids below it.
const HELD_KEY_INDEXES: u64 = 1 << 31;

/// Returns the index id for an old key held pending beside the old keys `pending` holds.
pub(super) fn held_key_index(pending: &[Pending]) -> CatIndexId {
    let last = pending
        .iter()
        .filter_map(|p| match &p.kind {
            Kind::Key { index, .. } => Some(*index),
            _ => None,
        })
        .max();
    last.map_or(Stored::new(HELD_KEY_INDEXES).id(), CatIndexId::next)
}

/// Returns the catalog ids of the fields `names` of relation `r` of `schema`, `None` when one of
/// them has none.
pub(super) fn key_fields(schema: &Schema, r: RelId, names: &[String]) -> Option<Vec<CatFieldId>> {
    let def = schema.relation(r).elem_def;
    names.iter().map(|n| field_id(schema, def, 0, n)).collect()
}

/// Returns the names in `schema` of the fields `ids` of relation `r`, `None` when one of them is
/// not a field of it.
fn field_names(schema: &Schema, r: RelId, ids: &[CatFieldId]) -> Option<Vec<String>> {
    let def = schema.relation(r).elem_def;
    ids.iter()
        .map(|id| {
            schema
                .ids()
                .field_of(*id)
                .filter(|f| f.def() == def)
                .map(|f| schema.ty(def).field_def(f).name.clone())
        })
        .collect()
}

/// Returns the relation and the field names in `schema` of old key `kind`, `None` when it has no
/// image there or `kind` is not an old key.
fn old_key(schema: &Schema, kind: &Kind) -> Option<(RelId, Vec<String>)> {
    let Kind::Key {
        relation: rid,
        fields,
        ..
    } = kind
    else {
        return None;
    };
    let r = relation(schema, *rid)?;
    Some((r, field_names(schema, r, fields)?))
}

/// Returns why `schema` leaves each old key of `pending` without an image, naming it and its
/// holders.
pub(super) fn imageless_keys(schema: &Schema, pending: &[Pending]) -> Vec<String> {
    pending
        .iter()
        .filter(|p| matches!(p.kind, Kind::Key { .. }) && old_key(schema, &p.kind).is_none())
        .map(|p| {
            format!(
                "pending-dropped {}, has no image: the migration drops a field of its relation",
                p.shown()
            )
        })
        .collect()
}

/// Returns every index a catalog over `schema`, whose index element texts are `texts`, keeps
/// while the drops of `pending` are pending: the indexes of `schema` and the index of each old key
/// `pending` holds.
///
/// Fail when an old key of `pending` has no image in `schema`.
pub(super) fn kept_indexes(
    schema: &Schema,
    texts: &ElementTexts,
    pending: &[Pending],
) -> Result<BTreeMap<CatIndexId, IndexSpec>, Box<Broken>> {
    let mut out = indexes(schema, texts);
    for p in pending {
        let Kind::Key { index, .. } = &p.kind else {
            continue;
        };
        let (r, fields) = old_key(schema, &p.kind).ok_or_else(|| {
            Box::new(Broken::NoImage {
                module: p.module.clone(),
                name: p.name.clone(),
                index: *index,
            })
        })?;
        out.insert(*index, IndexSpec::key(schema, r, *index, fields));
    }
    Ok(out)
}

/// Add to `pending` that bundle `holder` holds the drop of `kind`, `module::name`, at version
/// `dropped`, as a roots row names it.
pub(super) fn add(
    pending: &mut Vec<Pending>,
    dropped: u64,
    module: String,
    name: String,
    holder: String,
    kind: Kind,
) -> Result<(), Error> {
    let same = |p: &&mut Pending| p.kind == kind;
    match pending.iter_mut().find(same) {
        Some(p) if p.module != module || p.name != name => {
            let (ctor, fields) = RootsRow::Held {
                dropped,
                module,
                name,
                holder,
                kind,
            }
            .parts();
            return Err(Rot::PendingRow { ctor, fields }.into());
        }
        Some(p) if p.dropped != dropped => {
            return Err(Rot::DroppedTwice {
                module,
                name,
                first: p.dropped,
                second: dropped,
            }
            .into());
        }
        Some(p) => {
            p.blocking.insert(holder);
        }
        None => pending.push(Pending {
            module,
            name,
            kind,
            dropped,
            blocking: BTreeSet::from([holder]),
        }),
    }
    Ok(())
}

/// Returns the roots rows holding each drop of `pending` for each of its holders.
fn held_rows(pending: &[Pending]) -> Vec<RootsRow> {
    let mut out = Vec::new();
    for p in pending {
        for holder in &p.blocking {
            out.push(RootsRow::Held {
                dropped: p.dropped,
                module: p.module.clone(),
                name: p.name.clone(),
                holder: holder.clone(),
                kind: p.kind.clone(),
            });
        }
    }
    out
}

/// Write as `m.x` the roots rows of `roots` that take the holds of `was` to those of `now`.
pub(super) fn rewrite<R: Runtime>(
    m: &Migrating<'_, R>,
    roots: &Roots,
    was: &[Pending],
    now: &[Pending],
) -> Result<(), Error> {
    let before = held_rows(was);
    let after = held_rows(now);
    let gone: Vec<RootsRow> = before
        .iter()
        .filter(|r| !after.contains(r))
        .cloned()
        .collect();
    roots.delete(m, &gone)?;
    let added = after.into_iter().filter(|r| !before.contains(r));
    roots.insert(m.pager, m.txns, m.x, roots.admit(added)?)
}

impl Readers {
    /// Returns the readers of a catalog at `source` as it opens: none live, the drops of
    /// `pending` held by the bundles stored with them, and the source that keeps every
    /// pending-dropped object.
    ///
    /// Fail as [`enforcing`] does.
    pub(super) fn reopened(source: &Source, pending: Vec<Pending>) -> Result<Readers, Error> {
        let enforced = enforcing(source, &pending)?.map(Arc::new);
        Ok(Readers::new(BTreeMap::new(), pending, enforced))
    }

    /// Returns these readers of a catalog at `source` as it opens, holding no drop of a unique or
    /// an old key whose index `roots` does not name.
    ///
    /// Fail as [`enforcing`] does.
    pub(super) fn rooted(
        self,
        source: &Source,
        roots: &BTreeMap<CatIndexId, Pid>,
    ) -> Result<Readers, Error> {
        let (pending, rootless) = self.pending.into_iter().partition(|p| match &p.kind {
            Kind::Unique(index) | Kind::Key { index, .. } => roots.contains_key(index),
            Kind::Constraint(_) | Kind::Check(_) => true,
        });
        let mut readers = Readers::reopened(source, pending)?;
        readers.rootless = rootless;
        Ok(readers)
    }

    /// Returns the drops the file holds pending.
    pub(super) fn stored(&self) -> Vec<Pending> {
        self.pending.iter().chain(&self.rootless).cloned().collect()
    }
}

impl Catalog {
    /// Release the live reader of `bundle`. Every pending drop it was the last to hold takes
    /// effect, and the index of each such unique or old key is freed. Returns once the release is
    /// durable.
    ///
    /// Fail with [`Error::Refused`] when no reader of `bundle` is live, and as [`enforcing`]
    /// does for the drops left pending.
    #[cfg(test)]
    pub(crate) fn release<R: Runtime>(
        &mut self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        bundle: &str,
    ) -> Result<(), Error> {
        if !self.readers.live.contains_key(bundle) {
            return Err(Error::Refused(vec![format!("bundle {bundle} is not live")]));
        }
        self.readers.live.remove(bundle);
        self.settle(pager, txns, false).map(drop)
    }

    /// Hold `pending`, those of them a reader waits for, in place of the drops held, durably: free
    /// the index of each unique and old key held no more, and build that of each held anew. Judge
    /// the rows by each object held anew unless `replayed`.
    ///
    /// Fail with [`Error::Refused`] when rows break an object held anew, and as [`enforcing`] does,
    /// holding the drops held before.
    pub(super) fn unhold<R: Runtime>(
        &mut self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        mut pending: Vec<Pending>,
        replayed: bool,
    ) -> Result<(), Error> {
        pending.retain(|p| !p.blocking.is_empty());
        if pending == self.readers.pending && self.readers.rootless.is_empty() {
            return Ok(());
        }
        let kinds = |of: &[Pending]| of.iter().map(|p| p.kind.clone()).collect::<Vec<_>>();
        let same = kinds(&pending) == kinds(&self.readers.pending);
        let (readers, scope) = if same {
            let scope = Scope::Heaps(BTreeSet::from([ROOTS]));
            (self.readers.holding(pending), scope)
        } else {
            let enforced = enforcing(&self.source, &pending)?.map(Arc::new);
            let live = self.readers.live.clone();
            (Readers::new(live, pending, enforced), Scope::Every)
        };
        let mut change = Change::begin(pager, txns, scope)?;
        if !same {
            change = change.mark(self.root)?;
        }
        let before = std::mem::replace(&mut self.readers, readers);
        let indexes = match self.turned(change.writes(), &before, replayed) {
            Ok(indexes) => indexes,
            Err(e) => {
                self.readers = before;
                return Err(change.fail(self, e));
            }
        };
        let landed = change.commit()?;
        self.indexes = indexes;
        self.end_landed(pager, txns, landed);
        Ok(())
    }

    /// Write as `m.x` what takes the drops held from those of `before` to this catalog's, and check
    /// the rows against each object held anew, and it alone, unless `replayed`. Returns the indexes
    /// of this catalog.
    fn turned<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        before: &Readers,
        replayed: bool,
    ) -> Result<Indexes, Error> {
        let indexing = Indexing::new(self, self.version(), &self.readers)?;
        let freed = (self.indexes.iter()).filter(|(id, _)| !indexing.specs().contains_key(id));
        let gone: Vec<RootsRow> = freed.map(|(_, held)| held.root()).collect();
        let (mut indexes, mut named, mut why) = (Vec::new(), Vec::new(), Vec::new());
        for (&id, spec) in indexing.specs() {
            if let Some(held) = self.indexes.get(&id) {
                indexes.push((id, indexing.over(id, held.index.clone())));
                continue;
            }
            let held = indexing.create(m.pager, id)?;
            let keyed = held.index.schema();
            let (mut entries, mut seen) = (Vec::new(), BTreeSet::new());
            for &c in &spec.ctors {
                let ctor = stored(ctor_id(self.schema(), spec.relation, c));
                for v in self.versions(&Snapshot::of(m), spec.relation, c)? {
                    if let Some(key) = row_key(&held.keys, keyed, c, &v.row)? {
                        if spec.unique && !seen.insert(keyed.encode(&key)?) {
                            why = vec![format!("rows share a key of `{}`", spec.clause)];
                        }
                        let tid = v.tid;
                        entries.push(Entry { key, ctor, tid });
                    }
                }
            }
            held.index.fill(m.pager, &entries)?;
            named.push(held.root());
            indexes.push((id, held));
        }
        rewrite(m, &self.roots, &before.stored(), &self.readers.pending)?;
        self.roots.delete(m, &gone)?;
        (self.roots).insert(m.pager, m.txns, m.x, self.roots.admit(named)?)?;
        let (rules, old) = (rule_ids(indexing.held()), before.checking(self.version()));
        let old = old.compiled.committed();
        if !replayed && !rules.is_subset(&rule_ids(old)) {
            let normal = norm::program(self.checking())
                .map_err(|e| not_normal(old, e, |e| Broken::NotNormal(e).into()))?;
            let none = (BTreeSet::new(), BTreeSet::new());
            let broken = self.violations(m, old, &none.0, &none.1, &normal)?;
            why.extend(broken.into_iter().map(|(_, w)| w));
        }
        match why.is_empty() {
            true => Ok(indexes.into_iter().collect()),
            false => Err(Error::Refused(why)),
        }
    }
}

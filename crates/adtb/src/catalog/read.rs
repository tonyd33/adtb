//! The one way a catalog transaction reads the rows of a relation's heaps: at the snapshot of its
//! hold, each heap judged against the pager's marks before it is read.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::sync::Arc;

use adtb_lang::ids::engine_rel;
use adtb_lang::schema::{Committed, Schema};
use adtb_lang::types::RelId;

use crate::exec::Store;
use crate::heap::{self, Heap, Version};
use crate::key::Value;
use crate::mvcc::{Hold, Logged, Reader, Scope, Transactions, Writers, Xid};
use crate::plan;
use crate::runtime::Runtime;
use adtb_store::storage::{PageError, Pager, Quarantine};

use super::hosts::classify;
use super::ids::engine_relation;
use super::oplog::StoredHashes;
use super::structures::{Structures, ctor_named, relation_holder};
use super::validate::unbounded;
use super::{
    Abandoning, Broken, Catalog, Codec, Error, Hash, Migrating, MigrationRow, Rot, VersionHash,
};

/// The rows a scan holds at once.
pub(super) const MORSEL: usize = 64;

/// What a catalog transaction reads: the rows the snapshot of a hold sees, with the writes of a
/// transaction when it names one.
pub(super) struct Snapshot<'s, R: Runtime> {
    pager: &'s Pager<R>,
    txns: &'s Transactions<R>,
    hold: &'s Hold,
    own: Option<Xid>,
}

impl<'s, R: Runtime> Snapshot<'s, R> {
    /// Returns the snapshot of `hold`, with the writes of `own` when it is a transaction.
    pub(super) fn new(
        pager: &'s Pager<R>,
        txns: &'s Transactions<R>,
        hold: &'s Hold,
        own: Option<Xid>,
    ) -> Snapshot<'s, R> {
        Snapshot {
            pager,
            txns,
            hold,
            own,
        }
    }

    /// Returns the snapshot of `m.hold`, without the writes of `m.x`.
    pub(super) fn of(m: &'s Migrating<'_, R>) -> Snapshot<'s, R> {
        Snapshot::new(m.pager, m.txns, &m.hold, None)
    }

    /// Returns the snapshot of `m.hold`, with the writes of `m.x`.
    pub(super) fn writing(m: &'s Migrating<'_, R>) -> Snapshot<'s, R> {
        Snapshot::new(m.pager, m.txns, &m.hold, Some(m.x))
    }

    fn marked(&self, heap: u32) -> bool {
        self.pager.any_quarantined() && self.pager.quarantined().contains(&Quarantine::Heap(heap))
    }

    /// Returns the rows of `heap` this snapshot sees, in heap order.
    fn visible(&self, heap: &Heap) -> Result<Vec<Vec<Value>>, PageError> {
        let reader = self.txns.reader(self.pager, self.hold, self.own);
        let seen = seen(self.pager, &reader, heap)?;
        Ok(seen.into_iter().map(|v| v.row).collect())
    }
}

/// Returns the versions of `heap` that `reader` sees, in heap order. Versions in turn of the same
/// writers are looked up once: at one snapshot they are all seen or none is.
pub(super) fn seen<R: Runtime>(
    pager: &Pager<R>,
    reader: &Reader<Logged<R>>,
    heap: &Heap,
) -> Result<Vec<Version>, PageError> {
    'scan: loop {
        let mut out = Vec::new();
        let mut versions = Vec::new();
        heap.scan(pager, |v| versions.push(v))?;
        let mut last: Option<(Writers, bool)> = None;
        for v in versions {
            let writers = v.header.writers;
            let visible = match last {
                Some((of, visible)) if of == writers => visible,
                _ => {
                    let Some(seen) = v.looked_up(pager, reader.sees(&writers))? else {
                        continue 'scan;
                    };
                    seen.visible()
                }
            };
            last = Some((writers, visible));
            if visible {
                out.push(v);
            }
        }
        return Ok(out);
    }
}

/// Returns whether a row of a ledger's heap is one a removal names, `None` when it does not read
/// as the ledger writes it.
type Named<'a> = dyn Fn(&[Value]) -> Option<bool> + 'a;

impl Structures {
    /// Returns what the snapshot of `hold`, with the writes of `own`, sees of the ledger.
    ///
    /// Fail with [`Error::Quarantined`] naming a heap of the ledger the pager marks, and with
    /// `Corrupt` when a row does not read as the ledger writes it.
    pub(crate) fn ledger_seen<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        hold: &Hold,
        own: Option<Xid>,
    ) -> Result<super::LedgerRead, Error> {
        let ledger = self
            .book()
            .ok_or(Broken::Ledger("the catalog holds a ledger"))?;
        let at = Snapshot::new(pager, txns, hold, own);
        let [descriptors, seals] = ledger.heaps().map(|heap| {
            let id = heap.id().get();
            if at.marked(id) {
                return Err(self.refusal(Quarantine::Heap(id)));
            }
            Ok(at.visible(heap)?)
        });
        super::Ledger::decoded(&descriptors?, &seals?)
    }

    /// Delete, as `x`, each descriptor and seal of `gone` from the ledger the snapshot of `hold`
    /// sees.
    ///
    /// Fail with [`Error::Quarantined`] naming a heap of the ledger the pager marks, and with
    /// `Corrupt` when a row does not read as the ledger writes it or a row of `gone` is not seen.
    pub(crate) fn ledger_remove<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        hold: &Hold,
        x: Xid,
        gone: &super::LedgerRead,
    ) -> Result<(), Error> {
        let ledger = self
            .book()
            .ok_or(Broken::Ledger("the catalog holds a ledger"))?;
        let rot = |detail: &str| Rot::CatalogRow {
            row: "the ledger".to_owned(),
            detail: detail.to_owned(),
        };
        let reader = txns.reader(pager, hold, None);
        let [descriptors, seals] = ledger.heaps();
        let named: [(&Heap, usize, &Named<'_>); 2] = [
            (descriptors, gone.descriptors.len(), &|row| {
                super::Descriptor::decode(row).map(|d| gone.descriptors.contains(&d))
            }),
            (seals, gone.seals.len(), &|row| {
                super::Seal::decode(row).map(|s| gone.seals.contains(&s))
            }),
        ];
        for (h, count, named) in named {
            if count == 0 {
                continue;
            }
            if pager.any_quarantined()
                && pager
                    .quarantined()
                    .contains(&Quarantine::Heap(h.id().get()))
            {
                return Err(self.refusal(Quarantine::Heap(h.id().get())));
            }
            let mut doomed = Vec::new();
            for v in seen(pager, &reader, h)? {
                if named(&v.row)
                    .ok_or_else(|| rot("a row does not read as the ledger writes it"))?
                {
                    doomed.push(v);
                }
            }
            if doomed.len() != count {
                return Err(rot("a row an archive removes is not in the ledger").into());
            }
            for v in doomed {
                ledger.wrote();
                h.delete(pager, heap::WriteTarget::checked(v.tid, v.header), x)
                    .kept(&Abandoning(()))?
                    .unchecked(&Abandoning(()));
            }
        }
        Ok(())
    }
}

impl Catalog {
    /// Returns the rows of relation `r` that `at` sees, each with its constructor index, by
    /// constructor and then in heap order.
    ///
    /// Fail with [`Error::Quarantined`] naming the first constructor relation of `r` the pager
    /// marks.
    pub(super) fn rows<R: Runtime>(
        &self,
        at: &Snapshot<'_, R>,
        r: RelId,
    ) -> Result<Vec<(u32, Vec<Value>)>, Error> {
        let mut out = Vec::new();
        for (&(_, c), heap) in self.heaps.range((r, 0)..=(r, u32::MAX)) {
            self.admit(at, r, c)?;
            out.extend(at.visible(heap)?.into_iter().map(|row| (c, row)));
        }
        Ok(out)
    }

    /// Pass each row of relation `r` that `store` reads to `each`, with its constructor, a page's at a
    /// time and outside the query memory. A failure of the read names `object`.
    ///
    /// Fail as [`Judged::admit`] does for a heap of `r`.
    pub(super) fn each_row<R: Runtime>(
        &self,
        store: &Judged<R>,
        r: RelId,
        object: &str,
        mut each: impl FnMut(u32, Vec<Value>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let grant = unbounded();
        for (&(_, c), heap) in self.heaps.range((r, 0)..=(r, u32::MAX)) {
            let id = plan::HeapId::of(heap.id());
            store.admit(&plan::Reads {
                heaps: BTreeSet::from([id]),
                indexes: BTreeSet::new(),
            })?;
            let (store, failed) = (store.store(), |e| classify(object, e, Broken::Validation));
            for page in store.pages(id).map_err(failed)?.pages().chunks(1) {
                let mut rows = Vec::new();
                let read = store.scan_pages(id, page, MORSEL, &grant, |b| {
                    rows.extend((0..b.len()).map(|i| b.row(i)));
                    Ok(ControlFlow::Continue(()))
                });
                read.map(drop).map_err(failed)?;
                rows.into_iter().try_for_each(|row| each(c, row))?;
            }
        }
        Ok(())
    }

    /// Returns whether the heap of constructor `c` of relation `r` holds a row `at` sees.
    ///
    /// Fail with [`Error::Quarantined`] naming the constructor relation when the pager marks it.
    pub(super) fn holds_any<R: Runtime>(
        &self,
        at: &Snapshot<'_, R>,
        r: RelId,
        c: u32,
    ) -> Result<bool, Error> {
        self.admit(at, r, c)?;
        Ok(!at.visible(self.heap(r, c))?.is_empty())
    }

    /// Returns the versions of the rows of constructor `c` of relation `r` that `at` sees.
    pub(super) fn versions<R: Runtime>(
        &self,
        at: &Snapshot<'_, R>,
        r: RelId,
        c: u32,
    ) -> Result<Vec<Version>, Error> {
        self.admit(at, r, c)?;
        let reader = at.txns.reader(at.pager, at.hold, at.own);
        Ok(seen(at.pager, &reader, self.heap(r, c))?)
    }

    /// Returns the store of queries over this catalog's heaps and indexes at `at`.
    pub(super) fn store<R: Runtime>(&self, at: &Snapshot<'_, R>) -> Judged<R> {
        let reader = at.txns.reader(at.pager, at.hold, at.own);
        Judged {
            store: Arc::new(Store::migrating(reader, self.bindings())),
            structures: Some(self.structures()),
        }
    }

    /// Fail with [`Error::Quarantined`] naming constructor `c` of relation `r` when the pager
    /// marks its heap.
    fn admit<R: Runtime>(&self, at: &Snapshot<'_, R>, r: RelId, c: u32) -> Result<(), Error> {
        let id = self.heap(r, c).id().get();
        if at.marked(id) {
            return Err(self.structures().refusal(Quarantine::Heap(id)));
        }
        Ok(())
    }
}

/// Returns the rows of `heap` in the latest state of a database whose commit log has `damage`.
///
/// Fail with `damage` when a version's writer or deleter has a damaged status page and no
/// commit record in the retained log, so no uncommitted row reads as committed.
pub(super) fn latest<R: Runtime>(
    pager: &Pager<R>,
    txns: &Transactions<R>,
    heap: &Heap,
    damage: PageError,
) -> Result<Vec<Vec<Value>>, Error> {
    let logged = pager.logged_commits();
    'scan: loop {
        let mut versions = Vec::new();
        heap.scan(pager, |v| versions.push(v))?;
        let mut rows = Vec::new();
        for v in versions {
            let live = txns.latest_live(pager, &v.header.writers, &logged);
            let Some(live) = v.looked_up(pager, live)? else {
                continue 'scan;
            };
            if live.ok_or(damage)? {
                rows.push(v.row);
            }
        }
        return Ok(rows);
    }
}

/// The rows of `catalog::migrations` of one file, read as the latest commit holds them, or as
/// the latest state does when the commit log is damaged.
struct Migrations<R: Runtime> {
    pager: Pager<R>,
    txns: Transactions<R>,
    schema: Arc<Committed>,
    heap: Arc<Heap>,
    name: String,
}

/// Returns the failure of a read of the hash of `version`, which no row of `catalog::migrations`
/// of a file whose catalog schema is `schema` and whose heap of it is `heap` stores.
pub(super) fn no_migration(schema: &Schema, heap: &Heap, version: u64) -> Rot {
    let r = engine_relation(schema, engine_rel::MIGRATIONS);
    let holder = relation_holder(schema, r, Quarantine::Heap(heap.id().get()));
    Rot::NoMigration { version, holder }
}

impl<R: Runtime> StoredHashes for Migrations<R> {
    fn read(&self) -> Result<BTreeMap<u64, Hash>, Error> {
        let (pager, txns) = (&self.pager, &self.txns);
        let rows = if let Some(damage) = pager.whole_cause() {
            latest(pager, txns, &self.heap, damage)?
        } else {
            let id = self.heap.id().get();
            let hold = txns.take(Scope::Heaps(BTreeSet::from([id])))?;
            let at = Snapshot::new(pager, txns, &hold, None);
            if at.marked(id) {
                return Err(Error::Quarantined(Quarantine::Heap(id), self.name.clone()));
            }
            at.visible(&self.heap)?
        };
        let codec = Codec::<MigrationRow>::new(&self.schema);
        rows.iter()
            .map(|row| {
                let row = codec.decode(0, row)?;
                Ok((row.version(), *row.hash()))
            })
            .collect()
    }

    fn missing(&self, version: u64) -> Error {
        no_migration(&self.schema, &self.heap, version).into()
    }
}

/// Returns the hashes of the log at `version` of a file whose catalog schema is `schema` and
/// whose heaps are `heaps`, each read from its row of `catalog::migrations` on the first call that
/// needs one.
pub(super) fn stored_hashes<R: Runtime>(
    pager: &Pager<R>,
    txns: &Transactions<R>,
    schema: &Arc<Committed>,
    heaps: &BTreeMap<(RelId, u32), Arc<Heap>>,
    version: u64,
) -> VersionHash {
    let r = engine_relation(schema, engine_rel::MIGRATIONS);
    let migrations = Migrations {
        pager: pager.clone(),
        txns: txns.clone(),
        schema: schema.clone(),
        heap: heaps
            .get(&(r, 0))
            .expect("a catalog has a heap of catalog::migrations")
            .clone(),
        name: ctor_named(schema, r, 0),
    };
    VersionHash::stored(version, Arc::new(migrations))
}

/// The store a catalog query runs over, and the structures whose marks refuse a query reading
/// them.
pub(super) struct Judged<R: Runtime> {
    store: Arc<Store<R>>,
    structures: Option<Structures>,
}

impl<R: Runtime> Judged<R> {
    /// Returns `store` with no mark judged, for `verify`.
    pub(super) fn verifying(store: Arc<Store<R>>) -> Judged<R> {
        Judged {
            store,
            structures: None,
        }
    }

    pub(super) fn store(&self) -> &Arc<Store<R>> {
        &self.store
    }

    /// Fail with [`Error::Quarantined`] naming the first heap of `reads` the pager marks.
    pub(super) fn admit(&self, reads: &plan::Reads) -> Result<(), Error> {
        let Some(structures) = &self.structures else {
            return Ok(());
        };
        let pager = self.store.pager();
        if !pager.any_quarantined() {
            return Ok(());
        }
        let marks = pager.quarantined();
        for id in reads.heaps.iter().map(|h| h.get()) {
            let id = u32::try_from(id).expect("a heap id is a structure id");
            if marks.contains(&Quarantine::Heap(id)) {
                return Err(structures.refusal(Quarantine::Heap(id)));
            }
        }
        Ok(())
    }
}

/// Delete, as `m.x`, one version the snapshot of `m.hold` sees of each row of `rows` from `heap`.
///
/// Precondition: `heap` holds the catalog's own rows or an engine relation's, whose damage marks
/// the database.
pub(super) fn delete_rows<R: Runtime>(
    m: &Migrating<'_, R>,
    heap: &Heap,
    rows: &[Vec<Value>],
) -> Result<(), Error> {
    delete_keyed(m, heap, rows.to_vec(), <[Value]>::to_vec)
}

/// Delete, as `m.x`, one version the snapshot of `m.hold` sees from `heap` of each row whose
/// image under `key` is one of `keys`.
///
/// Precondition: `heap` holds the catalog's own rows or an engine relation's, whose damage marks
/// the database.
pub(super) fn delete_keyed<R: Runtime>(
    m: &Migrating<'_, R>,
    heap: &Heap,
    mut keys: Vec<Vec<Value>>,
    key: impl Fn(&[Value]) -> Vec<Value>,
) -> Result<(), Error> {
    let pager = m.pager;
    if keys.is_empty() {
        return Ok(());
    }
    let reader = m.txns.reader(pager, &m.hold, None);
    'scan: loop {
        let mut versions = Vec::new();
        heap.scan(pager, |v| versions.push(v))?;
        for v in versions {
            let found = key(&v.row);
            let Some(at) = keys.iter().position(|k| *k == found) else {
                continue;
            };
            let Some(seen) = v.looked_up(pager, reader.sees(&v.header.writers))? else {
                continue 'scan;
            };
            if seen.visible() {
                heap.delete(pager, heap::WriteTarget::checked(v.tid, v.header), m.x)
                    .kept(&Abandoning(()))?
                    .unchecked(&Abandoning(()));
                keys.swap_remove(at);
            }
        }
        assert!(keys.is_empty(), "every row deleted is visible: {keys:?}");
        return Ok(());
    }
}

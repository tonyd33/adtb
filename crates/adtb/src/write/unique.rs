//! What a statement learns of the unique indexes its new rows enter. The rows that hold a key come
//! from a probe only once their SIREAD locks are taken, and a version is taken back only once the
//! keys it tells to be free are locked.

use adtb_lang::types::RelId;
use adtb_store::btree::IndexLatched;
use adtb_store::storage::Pid;

use crate::exec::{Footprint, Held, ProbeBounds, Val};
use crate::heap::{self, Flags, Heap, Link, Refused, Slots, Undo};
use crate::key::{Entry, Tid, Value};
use crate::mvcc::{Probe, StatusError, Xid};
use crate::plan::{HeapId, IndexId};
use crate::runtime::Runtime;
use crate::steps::Step;

use super::Error;
use super::eval::Stmt;
use super::schema::{Indexed, Rel};

/// A version that holds a key a statement inserts, read under its SIREAD lock.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Holder {
    ctor: u32,
    heap: HeapId,
    tid: Tid,
}

impl Footprint for Holder {
    fn footprint(&self) -> usize {
        size_of::<Self>()
    }
}

/// What one probe of a unique index finds of a key.
enum Found {
    /// The versions that hold it, none of them written by a running transaction.
    Held(Held<Vec<Holder>>),
    Writing(Xid),
    /// An entry of a constructor the index does not cover.
    Stray(Entry),
    /// An entry naming no version of the heap.
    Unnamed(HeapId, Entry),
    /// A version, in the heap at the TID, whose writer's status the lookup failed.
    Unread(HeapId, Tid, StatusError),
}

impl<R: Runtime> Stmt<'_, R> {
    /// Latch unique index `id` of `rel`, once no running transaction writes a version with the
    /// key of `entry`, an entry to insert for a version of heap `own`. Returns the latch with
    /// the versions that hold the key.
    pub(super) fn holders(
        &self,
        rel: RelId,
        id: IndexId,
        entry: &Entry,
        own: u32,
    ) -> Result<(IndexLatched<'_>, Held<Vec<Holder>>), Error> {
        let xid = self.tx.writer()?;
        let pager = &self.db.pager;
        let index = &self.db.bindings.indexes()[&id].index;
        let mut read: Option<Held<Vec<Holder>>> = None;
        loop {
            let latch = self.db.latches[&id].lock(&self.db.rt);
            let found = self.found(rel, id, entry, own)?;
            match found {
                Found::Held(held)
                    if held.is_empty() || read.as_ref().is_some_and(|r| **r == *held) =>
                {
                    return Ok((latch, held));
                }
                _ => {}
            }
            drop(latch);
            match found {
                Found::Held(held) => {
                    self.read_holders(&held)?;
                    // Probe again under the locks: a write that changed a version before its
                    // lock found no reader to conflict with.
                    read = Some(held);
                }
                Found::Writing(x) => self.wait(xid, x, own)?,
                Found::Stray(e) => return Err(index.refuse_stray(pager, &e).into()),
                Found::Unnamed(heap, e) => {
                    let owner = index.tree().owner();
                    heap::refuse_named(pager, self.heap(heap), e.tid, owner, || {
                        let found = index.probe(pager, &entry.key)?;
                        let named = found.iter().any(|f| (f.ctor, f.tid) == (e.ctor, e.tid));
                        Ok::<_, Error>(named)
                    })?;
                }
                Found::Unread(heap, tid, e) => {
                    let slots = Slots::Versions(self.heap(heap).id().get());
                    match Heap::refuse_unreserved(pager, Pid::of(tid), slots, (), e) {
                        Refused::Page(e) => return Err(e.into()),
                        Refused::Gone => {}
                    }
                }
            }
        }
    }

    /// Returns `holder`'s row, of `rel`.
    pub(super) fn holding(&self, rel: RelId, holder: &Holder) -> Result<Val, Error> {
        let heap = self.heap(holder.heap);
        let version = heap.read(&self.db.pager, holder.tid)?;
        let version = version.expect("a version that holds a key is there");
        Ok(self.row(rel, holder.ctor, &version.row)?)
    }

    /// Record that the statement read that no other row holds a key of a version it is to take
    /// back, in each unique it tells that of: every one when no constraint refused it, else those
    /// whose name comes no later than the least that did, as a row there would have refused first.
    /// A key that refused tells nothing of the keys greater than it.
    ///
    /// Preconditions: none of its changes is taken back, so an insert of one of the keys waits for
    /// the statement's transaction until then.
    pub(super) fn read_free(&self) -> Result<(), Error> {
        let grant = &super::grant::unbounded();
        let check = &|| Ok(());
        let log = self.undo.borrow();
        for (heap, change) in log.iter() {
            let Undo::Kill(tid, _) = change else {
                continue;
            };
            let Some(version) = self.heap(*heap).read(&self.db.pager, *tid)? else {
                continue;
            };
            let (r, c) = self.rel_of(*heap);
            for key in self.keys(r, c, &version.row) {
                let (id, ix, key) = key?;
                let Some(name) = &ix.unique else {
                    continue;
                };
                let told = match &log.refused {
                    Some((least, Some(taken))) if name == least => {
                        self.key_of(r.id, &self.row(r.id, c, &version.row)?)? <= *taken
                    }
                    Some((least, _)) => name <= least,
                    None => true,
                };
                if told {
                    let ctors = &self.db.bindings.indexes()[&id].ctors;
                    let routes = r.routes(ctors.values().copied());
                    let bounds = ProbeBounds { grant, check };
                    self.store.probe(id, &key, &routes, bounds)?;
                }
            }
        }
        Ok(())
    }

    /// Returns the relation whose rows `heap` holds, with the position of their constructor.
    fn rel_of(&self, heap: HeapId) -> (&Rel, u32) {
        let at = |r: &Rel| r.ctors.iter().position(|c| c.heap == heap);
        let found = (self.db.rels.values()).find_map(|r| Some((r, at(r)? as u32)));
        found.expect("a statement writes the heaps of relations")
    }

    /// Returns each index of `r` with an entry for the stored row `row` of constructor `c`, with
    /// the key of the entry.
    pub(super) fn keys<'k>(
        &'k self,
        r: &'k Rel,
        c: u32,
        row: &'k [Value],
    ) -> impl Iterator<Item = Result<(IndexId, &'k Indexed, Vec<Value>), Error>> {
        r.indexes.iter().filter_map(move |(id, ix)| {
            let key = |types: Vec<_>| ix.keys.key(c, row, &types);
            let key = self.store.key_types(*id).and_then(key).transpose()?;
            Some(key.map(|key| (*id, ix, key)).map_err(Error::from))
        })
    }

    /// Record that the statement read each of `held`.
    fn read_holders(&self, held: &[Holder]) -> Result<(), Error> {
        self.db.session.steps.at(Step::VersionRead);
        for h in held {
            let heap = self.heap(h.heap).id().get();
            let mut ser = self.db.session.ser.lock(&self.db.rt);
            ser.read_tuple(self.tx.serial()?, heap, h.tid)?;
        }
        Ok(())
    }

    /// Returns what one probe of unique index `id` finds of the key of `entry`.
    ///
    /// Preconditions: the caller holds the index's latch.
    fn found(&self, rel: RelId, id: IndexId, entry: &Entry, own: u32) -> Result<Found, Error> {
        let xid = self.tx.writer()?;
        let reader = self.reader_as(xid);
        let pager = &self.db.pager;
        let stored = &self.db.bindings.indexes()[&id];
        let mut held: Held<Vec<Holder>> = self.rows_in().held();
        let mut wait = None;
        let entries = stored.index.probe(pager, &entry.key)?;
        for e in entries {
            // A rebuild's scan may have entered this version already.
            if e.ctor == entry.ctor && e.tid == entry.tid {
                continue;
            }
            let Some(&ctor) = stored.ctors.get(&e.ctor) else {
                return Ok(Found::Stray(e));
            };
            let heap = self.rel(rel).ctors[ctor as usize].heap;
            let run = self.heap(heap).hot_run(pager, e.tid)?;
            if run.is_empty() && heap::vacant(pager, self.heap(heap), e.tid)?.is_some() {
                return Ok(Found::Unnamed(heap, e));
            }
            for Link {
                tid, header, flags, ..
            } in run
            {
                let taken_back = flags.contains(Flags::TAKEN_BACK);
                match reader.probe_unique(xid, &header.writers, taken_back, own) {
                    Ok(Probe::Skip) => {}
                    Ok(Probe::Conflict) => held.push(Holder { ctor, heap, tid })?,
                    Ok(Probe::Wait(x)) => wait = Some(x),
                    Ok(Probe::Fail(f)) => return Err(f.into()),
                    Err(e) => return Ok(Found::Unread(heap, tid, e)),
                }
            }
        }
        Ok(wait.map_or(Found::Held(held), Found::Writing))
    }
}

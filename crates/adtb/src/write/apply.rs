use std::collections::BTreeMap;
use std::sync::Arc;

use adtb_lang::schema::Generator;
use adtb_lang::types::RelId;

use crate::exec::{Arena, Footprint, Grant, Held, Val, to_stored};
use crate::heap::{self, Heap, Refused, Successor, Superseded, Unencodable, WriteTarget};
use crate::key::{CtorId, Entry, Tid, Value};
use crate::mvcc::{Logged, Reader, Write, Xid};
use crate::plan::{HeapId, IndexId};
use crate::runtime::Runtime;
use crate::steps::Step;

use adtb_store::storage::Pid;

use super::admit::Admitted;
use super::change::ChangeSet;
use super::eval::Stmt;
use super::keyed::KeyRow;
use super::violation::{Violations, Violator, shared, violate, violate_key};
use super::{Awaited, Broken, Error, OnWait};

/// Returns the write error of heap error `e`, met taking back a version's change.
fn undo_failure(e: heap::Error) -> Error {
    match e {
        heap::Error::TooLarge { .. } => {
            unreachable!("an undo rewrites a version's header in place: {e:?}")
        }
        e => e.into(),
    }
}

/// A heap change a failed statement takes back, with the heap it changed.
pub(super) type Undo = (HeapId, heap::Undo);

/// The heap changes a statement takes back if it fails, charged to a grant.
#[derive(Debug)]
pub(super) struct UndoLog {
    list: Vec<Undo>,
    arena: Arena,
    /// The least constraint that refused the statement.
    pub(super) refused: Option<String>,
}

impl UndoLog {
    pub(super) fn new(grant: &Arc<Grant>) -> UndoLog {
        UndoLog {
            list: Vec::new(),
            arena: grant.arena(),
            refused: None,
        }
    }

    /// Charge room for `n` more changes. Returns the list a heap write records them in.
    ///
    /// Preconditions: the heap write whose changes the list records has not been made.
    pub(super) fn room(&mut self, n: usize) -> Result<&mut Vec<Undo>, Error> {
        self.arena.grow(n * size_of::<Undo>())?;
        Ok(&mut self.list)
    }

    pub(super) fn iter(&self) -> std::slice::Iter<'_, Undo> {
        self.list.iter()
    }

    /// Returns every change, newest first, leaving the log empty.
    fn drain_newest(&mut self) -> impl Iterator<Item = Undo> {
        std::mem::take(&mut self.list).into_iter().rev()
    }
}

impl Footprint for Written<'_> {
    fn footprint(&self) -> usize {
        size_of::<Self>()
    }
}

/// A key of a unique index, encoded.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct UniqueKey {
    rel: RelId,
    index: IndexId,
    key: Vec<u8>,
}

impl Footprint for UniqueKey {
    fn footprint(&self) -> usize {
        self.rel.footprint() + self.index.footprint() + self.key.footprint()
    }
}

/// An entry a statement made: the root of its index, its encoded key, and the constructor and
/// heap of the version it names.
pub(super) struct Entered {
    index: Pid,
    key: Vec<u8>,
    ctor: CtorId,
    heap: u32,
}

impl Footprint for Entered {
    fn footprint(&self) -> usize {
        size_of::<Self>() + self.key.footprint()
    }
}

/// The rows of a statement sharing a key of a unique index, with the unique's name.
type Groups = Held<BTreeMap<UniqueKey, (String, BTreeMap<Val, Val>)>>;

/// The rows a statement deletes, by relation and key, with their constructors.
type Olds<'s> = Held<BTreeMap<(RelId, Val), (u32, &'s Val)>>;

/// A version the statement wrote that needs entries in the indexes over its constructor.
struct Written<'s> {
    rel: RelId,
    ctor: u32,
    tid: Tid,
    row: &'s Val,
}

impl<R: Runtime> Stmt<'_, R> {
    pub(super) fn heap(&self, id: HeapId) -> &Heap {
        &self.db.bindings.heaps()[&id].heap
    }

    pub(super) fn reader_as(&self, me: Xid) -> Reader<Logged<R>> {
        self.db
            .session
            .txns
            .reader(&self.db.pager, self.tx.hold(), Some(me))
    }

    /// Returns `row` as `heap` stores it. Fail as internal when `row` has another number of
    /// fields than the heap's rows.
    pub(super) fn stored(&self, heap: HeapId, row: &Val) -> Result<Vec<Value>, Error> {
        let types = &self.db.bindings.heaps()[&heap].row;
        let fields = row.fields()?;
        if fields.len() != types.len() {
            let arity = Unencodable::Arity {
                expected: types.len(),
                found: fields.len(),
            };
            return Err(Broken::Unencodable(arity).into());
        }
        Ok(types
            .iter()
            .zip(fields)
            .map(|(t, v)| to_stored(t, v))
            .collect::<Result<_, _>>()?)
    }

    /// Returns the TID of the version of `rel`'s row with key `key` the statement read, once no
    /// other running transaction writes it.
    ///
    /// Errors:
    /// - A refusal of the page of a version of `row`, a row of constructor `c` the statement read,
    ///   when its reads no longer see it.
    fn writable(
        &self,
        rel: RelId,
        key: &Val,
        c: u32,
        row: &Val,
    ) -> Result<(u32, WriteTarget), Error> {
        let xid = self.tx.writer()?;
        let reader = self.reader_as(xid);
        loop {
            let Some(KeyRow { ctor: c, tid, .. }) = self.by_key(rel, key)? else {
                self.refuse_unseen(rel, key, c, row)?;
                continue;
            };
            let heap = self.heap(self.rel(rel).ctors[c as usize].heap);
            let Some(version) = heap.read(&self.db.pager, tid)? else {
                match heap.refuse_absent(&self.db.pager, tid) {
                    Some(e) => return Err(e.into()),
                    None => continue,
                }
            };
            let header = version.header;
            let checked = match reader.check_write(xid, &header.writers, heap.id().get()) {
                Ok(checked) => checked,
                Err(e) => match version.refuse(&self.db.pager, e) {
                    Refused::Page(e) => return Err(e.into()),
                    Refused::Gone => continue,
                },
            };
            match checked {
                Write::Proceed => return Ok((c, WriteTarget::checked(tid, header))),
                Write::Wait(x) => self.wait(xid, x, heap.id().get())?,
                Write::Fail(f) => return Err(f.into()),
            }
        }
    }

    /// Wait, as `xid` writing a version of `heap`, for transaction `on` to end, or fail with
    /// `Blocked` when the statement suspends instead. Fail with `Closed` once the engine closes,
    /// with the refusal of a wait for the caller's own transaction, else with what stops the
    /// statement.
    pub(super) fn wait(&self, xid: Xid, on: Xid, heap: u32) -> Result<(), Error> {
        self.db.outside_transaction(on)?;
        if let OnWait::Suspend(rerun) = self.stop.wait {
            return Err(Error::Blocked {
                on: Awaited::Writer { xid: on, heap },
                rerun,
            });
        }
        self.db
            .session
            .waits()
            .wait_pausing(xid, on, heap, || -> Result<(), Error> {
                self.db.rebuild_stopped().map_err(|_| Error::Closed)?;
                self.db
                    .pause_past_close(&self.stop, "another transaction to end")
            })
    }

    /// Wait while an offline rebuild holds writes to any of `rels`, or fail with `Blocked` when
    /// the statement suspends instead. Fail with `Cancelled` once the engine closes.
    fn wait_for_rebuilds(&self, rels: impl Iterator<Item = RelId> + Clone) -> Result<(), Error> {
        let _waiting = self.db.waiting();
        while let Some(holder) = self.db.writes_held_by(rels.clone()) {
            rels.clone()
                .try_for_each(|rel| self.db.outside_own_writes(rel))?;
            self.db.rebuild_stopped()?;
            if let OnWait::Suspend(rerun) = self.stop.wait {
                return Err(Error::Blocked {
                    on: Awaited::Gate(crate::mvcc::Gate::Offline),
                    rerun,
                });
            }
            let what = "a rebuild that holds writes";
            self.db.pause_for_rebuild(holder, &self.stop, what)?;
        }
        Ok(())
    }

    /// Record the statement's write of the version `old` names against the SIREAD locks on it.
    fn superseded(&self, old: Superseded) -> Result<(), Error> {
        self.db.session.steps.at(Step::WriteChanged(old.change()));
        old.check(
            &mut self.db.session.ser.lock(&self.db.rt),
            self.tx.serial()?,
        )?;
        self.db.session.steps.at(Step::WriteChecked);
        Ok(())
    }

    /// Record the rows of `set` the statement inserted, and `entered`, their entries, against the
    /// SIREAD locks on them.
    ///
    /// Preconditions: no constraint refuses the statement, so what is recorded is of versions its
    /// transaction leaves.
    pub(super) fn inserted(&self, set: &ChangeSet, entered: &[Entered]) -> Result<(), Error> {
        let sid = self.tx.serial()?;
        let mut last = None;
        for ((rel, c), _) in set.plus() {
            if last.replace((*rel, *c)) != Some((*rel, *c)) {
                let heap = self.heap(self.rel(*rel).ctors[*c as usize].heap).id();
                let mut ser = self.db.session.ser.lock(&self.db.rt);
                ser.insert_heap(sid, heap.get())?;
            }
        }
        for e in entered {
            let mut ser = self.db.session.ser.lock(&self.db.rt);
            ser.insert_entry(sid, e.index, &e.key, e.ctor, e.heap)?;
        }
        Ok(())
    }

    /// Apply the normalised change set to the heaps and indexes, recording the key and unique
    /// conflicts its new versions meet.
    ///
    /// Postconditions: the statement's reads see every row `set` inserts, two rows of one key
    /// included, and none it deletes. Returns the entries it made, for [`Stmt::inserted`] to
    /// record.
    pub(super) fn apply(
        &self,
        set: &Admitted,
        viol: &mut Violations,
    ) -> Result<Held<Vec<Entered>>, Error> {
        let (plus, minus) = (set.plus(), set.minus());
        let mut entered: Held<Vec<Entered>> = self.rows_in().held();
        if plus.is_empty() && minus.is_empty() {
            return Ok(entered);
        }
        let mut olds: Olds = self.rows_in().held();
        for ((r, c), v) in minus {
            olds.insert((*r, self.key_of(*r, v)?), (*c, v))?;
        }
        self.wait_for_rebuilds(plus.iter().chain(minus).map(|((r, _), _)| *r))?;
        let xid = self.tx.writer()?;
        let mut written: Held<Vec<Written>> = self.rows_in().held();
        for ((rel, d), n) in plus {
            let key = self.key_of(*rel, n)?;
            let old = olds.remove(&(*rel, key.clone()));
            self.write_key(*rel, &key, old, Some((*d, n)), xid, &mut written)?;
        }
        for ((rel, key), old) in olds {
            self.write_key(rel, &key, Some(old), None, xid, &mut written)?;
        }
        for ((r, _), v) in plus {
            let rel = self.rel(*r);
            if rel.generate != Some(Generator::Sequence) || !rel.single_key {
                continue;
            }
            if let Val::Int(k) = self.key_of(*r, v)? {
                self.db.advance_sequence(*r, k)?;
            }
        }
        let mut groups: Groups = self.rows_in().held();
        for w in written.iter() {
            self.entries(w, viol, &mut groups, &mut entered)?;
        }
        for (UniqueKey { rel, index, .. }, (name, group)) in groups.iter() {
            let row = &self.rel(*rel).elem;
            violate(viol, Violator::Unique(*index), name, row, shared([group]))?;
        }
        Ok(entered)
    }

    /// Write the row of key `key` of `rel` that the statement deletes, inserts or replaces,
    /// adding each version that needs index entries to `written`.
    fn write_key<'s>(
        &self,
        rel: RelId,
        key: &Val,
        old: Option<(u32, &Val)>,
        new: Option<(u32, &'s Val)>,
        xid: Xid,
        written: &mut Held<Vec<Written<'s>>>,
    ) -> Result<(), Error> {
        let r = self.rel(rel);
        let pager = &self.db.pager;
        let target = |(c, row): &(u32, &Val)| self.writable(rel, key, *c, row);
        match (&old, &new) {
            (None, None) => {}
            (Some(old), None) => {
                let (c, tid) = target(old)?;
                let heap = r.ctors[c as usize].heap;
                let mut undo = self.undo.borrow_mut();
                let room = undo.room(1)?;
                let old = (self.heap(heap).delete(pager, tid, xid)).record(room, heap, heap)?;
                drop(undo);
                self.superseded(old)?;
            }
            (Some(old @ (c, _)), Some((d, n))) if c == d => {
                let (c, tid) = target(old)?;
                let heap = r.ctors[c as usize].heap;
                let row = self.stored(heap, n)?;
                let h = self.heap(heap);
                let mut judge = self.db.session.txns.judge_now(pager, h.id().get());
                let mut undo = self.undo.borrow_mut();
                let room = undo.room(2)?;
                let (up, old) = h
                    .update_pruning(
                        pager,
                        Successor::of(tid, xid, &row),
                        r.heap_only_fields(c),
                        &mut judge,
                    )
                    .record(room, heap, heap)?;
                drop(undo);
                self.superseded(old)?;
                if !up.heap_only {
                    written.push(Written {
                        rel,
                        ctor: c,
                        tid: up.tid,
                        row: n,
                    })?;
                }
            }
            (Some(old), Some((d, n))) => {
                let (c, tid) = target(old)?;
                let to = r.ctors[*d as usize].heap;
                let row = self.stored(to, n)?;
                let from = r.ctors[c as usize].heap;
                let into = self.heap(to);
                let source = &self.db.bindings.heaps()[&from];
                let mut judge = self.db.session.txns.judge_now(pager, into.id().get());
                let mut undo = self.undo.borrow_mut();
                let room = undo.room(2)?;
                let (at, old) = (source.heap)
                    .retag_pruning(
                        pager,
                        Successor::of(tid, xid, &row),
                        into,
                        &source.sum,
                        &mut judge,
                    )
                    .record(room, from, to)?;
                drop(undo);
                self.superseded(old)?;
                written.push(Written {
                    rel,
                    ctor: *d,
                    tid: at,
                    row: n,
                })?;
            }
            (None, Some((d, n))) => written.push(self.insert(rel, *d, n, xid)?)?,
        }
        Ok(())
    }

    /// Insert row `n` of constructor `d` of `rel` as a new version written by `xid`.
    fn insert<'s>(&self, rel: RelId, d: u32, n: &'s Val, xid: Xid) -> Result<Written<'s>, Error> {
        let heap = self.rel(rel).ctors[d as usize].heap;
        let row = self.stored(heap, n)?;
        let h = self.heap(heap);
        let mut judge = self.db.session.txns.judge_now(&self.db.pager, h.id().get());
        let mut undo = self.undo.borrow_mut();
        let room = undo.room(1)?;
        let tid = h
            .insert_pruning(&self.db.pager, xid, &row, &mut judge)
            .record(room, heap, heap)?;
        drop(undo);
        self.tx.inserted(heap, h, tid)?;
        self.db.session.steps.at(Step::WriteInserted);
        Ok(Written {
            rel,
            ctor: d,
            tid,
            row: n,
        })
    }

    /// Take back every heap change the statement made, newest first, once the keys its outcome
    /// told to be free are read. Its index entries stay, naming versions no snapshot sees.
    ///
    /// Errors:
    /// - A serialization failure, when the read of a key makes one.
    /// - A refusal of an index page, when a key cannot be read.
    /// - A refusal of the page of a version the statement wrote that is not there as the
    ///   statement's.
    pub(super) fn undo(&self) -> Result<(), Error> {
        self.read_free()?;
        for (heap, u) in self.undo.borrow_mut().drain_newest() {
            self.db.session.steps.at(Step::TakeBack);
            (self.heap(heap).take_back(&self.db.pager, u)).map_err(undo_failure)?;
        }
        Ok(())
    }

    /// Insert the entries of written version `w` into every index over its constructor,
    /// checking each unique against the latest committed state.
    fn entries(
        &self,
        w: &Written,
        viol: &mut Violations,
        groups: &mut Groups,
        entered: &mut Held<Vec<Entered>>,
    ) -> Result<(), Error> {
        let r = self.rel(w.rel);
        let heap = r.ctors[w.ctor as usize].heap;
        let own = self.heap(heap).id().get();
        let stored_row = self.stored(heap, w.row)?;
        for (id, ix) in &r.indexes {
            let types = self.store.key_types(*id)?;
            let Some(key) = ix.keys.key(w.ctor, &stored_row, &types)? else {
                continue;
            };
            let stored = &self.db.bindings.indexes()[id];
            let ctor = *stored
                .ctors
                .iter()
                .find(|(_, c)| **c == w.ctor)
                .expect("an index over a constructor holds its id")
                .0;
            let encoded = stored.index.schema().encode(&key)?;
            let entry = Entry {
                key,
                ctor,
                tid: w.tid,
            };
            let latch = match &ix.unique {
                None => self.db.latches[id].lock(&self.db.rt),
                Some(name) => {
                    let (latch, holders) = self.holders(w.rel, *id, &entry, own)?;
                    if ix.desc.id == r.key_index && !holders.is_empty() {
                        violate_key(viol, name, w.rel, self.key_of(w.rel, w.row)?)?;
                    } else if !holders.is_empty() {
                        let mut rows = vec![(self.key_of(w.rel, w.row)?, w.row.clone())];
                        for h in holders.iter() {
                            let row = self.holding(w.rel, h)?;
                            rows.push((self.key_of(w.rel, &row)?, row));
                        }
                        let shared = UniqueKey {
                            rel: w.rel,
                            index: *id,
                            key: encoded.clone(),
                        };
                        groups.alter(shared, |(n, group)| {
                            n.clone_from(name);
                            group.extend(rows);
                        })?;
                    }
                    latch
                }
            };
            stored.index.insert(&self.db.pager, &entry)?;
            drop(latch);
            entered.push(Entered {
                index: stored.index.tree().root(),
                key: encoded,
                ctor,
                heap: own,
            })?;
        }
        Ok(())
    }
}

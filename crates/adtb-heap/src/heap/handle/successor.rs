use std::borrow::Borrow;

use crate::key::{Tid, Value};
use crate::mvcc::Xid;
use crate::runtime::Runtime;
use crate::steps::Change;
use crate::storage::{Pager, Pid};

use super::super::version::{Flags, Header};
use super::super::write::{HeapWrite, Took};
use super::super::{Error, Superseded, Undo, Undoable, WriteTarget};
use super::{Heap, Judge, Updated, version_bytes};

impl Heap {
    /// Write `row` as the successor `xid` makes of the version at `at`, and point that version at
    /// it, pruning by `judge` a page found without room before looking further. Returns the
    /// successor and the old version, with the changes that take the update back.
    ///
    /// The successor is heap-only when it fits on the old version's page and no field listed in
    /// `indexed`, the key fields of every index over this heap's constructor, changes.
    #[expect(clippy::too_many_arguments, reason = "group its arguments")]
    pub fn update_pruning<R: Runtime>(
        &self,
        pager: &Pager<R>,
        at: impl Into<WriteTarget>,
        xid: Xid,
        row: &[Value],
        indexed: &[usize],
        judge: &mut Judge<'_>,
    ) -> Undoable<(Updated, Superseded)> {
        (self.put_successor(pager, at.into(), xid, row, indexed, Some(judge)))
            .unwrap_or_else(Undoable::failed)
    }

    #[expect(clippy::too_many_arguments, reason = "group its arguments")]
    pub(super) fn put_successor<R: Runtime>(
        &self,
        pager: &Pager<R>,
        target: WriteTarget,
        xid: Xid,
        row: &[Value],
        indexed: &[usize],
        mut judge: Option<&mut Judge<'_>>,
    ) -> Result<Undoable<(Updated, Superseded)>, Error> {
        let at = target.tid;
        let (old_row, pointers) = loop {
            let raw = self.raw(pager, at)?;
            let Some(old) = raw else {
                target.check(self.id(), None)?;
                panic!("{at:?} holds no version of heap {}", self.id);
            };
            target.check(self.id(), Some(Header::read(&old)))?;
            match self.decode(pager, &old)? {
                Ok(decoded) => break decoded,
                Err(bad) => self.refuse_bad(pager, Pid(at.page()), (), bad)?,
            }
        };
        let keys_kept = indexed.iter().all(|&i| old_row[i] == row[i]);
        let (body, held) = self.body(pager, xid, row, &pointers)?;
        let version = version_bytes(Header::new(xid), &body);
        let o = Pid(at.page());
        let mut tries = 0;
        while keys_kept && tries < 2 {
            let mut write = HeapWrite::new(pager);
            write.latch(&[(self, o)])?;
            if let Some(t) = self.try_put(write.stage(), pager, o, &version, Flags::HEAP_ONLY)? {
                self.supersede(
                    write.stage(),
                    pager,
                    target,
                    |w| w.superseded_by(xid),
                    Some(t),
                    Flags::HOT_UPDATED,
                )?;
                let committed = write.commit(Took::HeapOnly(self, o), &held);
                let updated = Updated {
                    tid: t,
                    heap_only: true,
                };
                let change = Change::Update { heap_only: true };
                return Undoable::committed(
                    (committed, self.id()),
                    (updated, self.superseded(at, change)),
                    Some(Undo::Restore(at, xid)),
                    Some(Undo::Kill(t, xid)),
                );
            }
            tries += 1;
            drop(write);
            if !self
                .prune_full(pager, o, judge.as_deref_mut())
                .map_err(|e| e.of_heap(self.id()))?
            {
                break;
            }
        }
        loop {
            let n = self.candidate(pager, version.len())?;
            let mut write = HeapWrite::new(pager);
            write.latch(&[(self, o), (self, n)])?;
            if let Some(t) = self.try_put(write.stage(), pager, n, &version, Flags::NONE)? {
                self.supersede(
                    write.stage(),
                    pager,
                    target,
                    |w| w.superseded_by(xid),
                    Some(t),
                    Flags::NONE,
                )?;
                let committed = write.commit(Took::Found(self, n), &held);
                let updated = Updated {
                    tid: t,
                    heap_only: false,
                };
                let change = Change::Update { heap_only: false };
                return Undoable::committed(
                    (committed, self.id()),
                    (updated, self.superseded(at, change)),
                    Some(Undo::Restore(at, xid)),
                    Some(Undo::Kill(t, xid)),
                );
            }
            drop(write);
            if n != o
                && self
                    .prune_full(pager, n, judge.as_deref_mut())
                    .map_err(|e| e.of_heap(self.id()))?
            {
                continue;
            }
            self.refused(pager, n).map_err(|e| e.of_heap(self.id()))?;
        }
    }

    /// Move the row whose version is at `at` into heap `to` of `sum`, the heaps of every
    /// constructor of this heap's relation, as `row`, written by `xid`, pruning a page of `to`
    /// found without room by `judge`, a judge of `to`'s versions, before looking further. Returns
    /// the new version's TID and the old version, with the changes that take the retag back.
    ///
    /// The new version has the retagged-in flag; the old one gets `xid` as its deleter, the moved
    /// flag and `next` naming the new one. Each out-of-line value of `row` is written to `to`'s
    /// store.
    ///
    /// Fail with [`Error::OtherSum`] when `sum` lacks this heap or `to`.
    ///
    /// Panics:
    /// - `to` is this heap.
    #[expect(clippy::too_many_arguments, reason = "group its arguments")]
    pub fn retag_pruning<R: Runtime, H: Borrow<Heap>>(
        &self,
        pager: &Pager<R>,
        at: impl Into<WriteTarget>,
        xid: Xid,
        (to, sum): (&Heap, &[H]),
        row: &[Value],
        judge: &mut Judge<'_>,
    ) -> Undoable<(Tid, Superseded)> {
        let holds = |h: &Heap| sum.iter().any(|s| s.borrow().id == h.id);
        if !(holds(self) && holds(to)) {
            let (from, to) = (self.id, to.id);
            return Undoable::failed(Error::OtherSum { from, to });
        }
        (self.put_moved(pager, at.into(), xid, to, row, Some(judge)))
            .unwrap_or_else(Undoable::failed)
    }

    #[expect(clippy::too_many_arguments, reason = "group its arguments")]
    pub(super) fn put_moved<R: Runtime>(
        &self,
        pager: &Pager<R>,
        target: WriteTarget,
        xid: Xid,
        to: &Heap,
        row: &[Value],
        mut judge: Option<&mut Judge<'_>>,
    ) -> Result<Undoable<(Tid, Superseded)>, Error> {
        assert_ne!(self.id, to.id, "a retag moves a row to another heap");
        let at = target.tid;
        let Some(old) = self.raw(pager, at)? else {
            target.check(self.id(), None)?;
            panic!("{at:?} holds no version of heap {}", self.id);
        };
        target.check(self.id(), Some(Header::read(&old)))?;
        let (body, held) = to.body(pager, xid, row, &[])?;
        let version = version_bytes(Header::new(xid), &body);
        let o = Pid(at.page());
        loop {
            let n = to.candidate(pager, version.len())?;
            let mut write = HeapWrite::new(pager);
            write.latch(&[(self, o), (to, n)])?;
            if let Some(t) = to.try_put(write.stage(), pager, n, &version, Flags::RETAGGED_IN)? {
                self.supersede(
                    write.stage(),
                    pager,
                    target,
                    |w| w.superseded_by(xid),
                    Some(t),
                    Flags::MOVED,
                )?;
                let committed = write.commit(Took::Found(to, n), &held);
                return Undoable::committed(
                    (committed, self.id()),
                    (t, self.superseded(at, Change::Retag)),
                    Some(Undo::Restore(at, xid)),
                    Some(Undo::Kill(t, xid)),
                );
            }
            drop(write);
            if to
                .prune_full(pager, n, judge.as_deref_mut())
                .map_err(|e| e.of_heap(self.id()))?
            {
                continue;
            }
            to.refused(pager, n).map_err(|e| e.of_heap(self.id()))?;
        }
    }
}

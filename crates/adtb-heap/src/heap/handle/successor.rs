use crate::key::{Tid, Value};
use crate::mvcc::Xid;
use crate::runtime::Runtime;
use crate::steps::Change;
use crate::storage::{Pager, Pid};

use super::super::version::{Flags, Header};
use super::super::write::{HeapWrite, Took};
use super::super::{Error, Superseded, Undo, Undoable, WriteTarget};
use super::{Heap, Judge, Put, Updated, version_bytes};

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
        let (format, old_row, pointers) = loop {
            let raw = self.raw(pager, at)?;
            let Some((format, _, old)) = raw else {
                target.check(self.id(), None)?;
                panic!("{at:?} holds no version of heap {}", self.id);
            };
            target.check(self.id(), Some(Header::read(&old)))?;
            match self.decode(pager, format, &old)? {
                Ok((row, pointers)) => break (format, row, pointers),
                Err(bad) => self.refuse_bad(pager, Pid(at.page()), (), bad)?,
            }
        };
        let old_row = self.upgrade(format, old_row);
        let keys_kept = indexed.iter().all(|&i| old_row[i] == row[i]);
        let (body, held) = self.body(pager, xid, row, &pointers)?;
        let version = version_bytes(Header::new(xid), &body);
        let o = Pid(at.page());
        let mut tries = 0;
        while keys_kept && tries < 2 {
            let pre = self.preconvert(pager, o, xid)?;
            let mut write = HeapWrite::new(pager);
            write.latch(&[(self, o)])?;
            match self.try_put(write.stage(), pager, o, &version, Flags::HEAP_ONLY, pre)? {
                Put::Done(t, c) => {
                    self.supersede(
                        write.stage(),
                        pager,
                        target,
                        |w| w.superseded_by(xid),
                        Some(t),
                        Flags::HOT_UPDATED,
                    )?;
                    let retain = [&held[..], &c.gained].concat();
                    let committed = write.commit(Took::HeapOnly(self, o), &retain, &c.dropped);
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
                Put::Stale => continue,
                Put::Full => tries += 1,
            }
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
            let pre = self.preconvert(pager, n, xid)?;
            let mut write = HeapWrite::new(pager);
            write.latch(&[(self, o), (self, n)])?;
            match self.try_put(write.stage(), pager, n, &version, Flags::NONE, pre)? {
                Put::Done(t, c) => {
                    self.supersede(
                        write.stage(),
                        pager,
                        target,
                        |w| w.superseded_by(xid),
                        Some(t),
                        Flags::NONE,
                    )?;
                    let retain = [&held[..], &c.gained].concat();
                    let committed = write.commit(Took::Found(self, n), &retain, &c.dropped);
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
                Put::Stale => continue,
                Put::Full => {}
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

    /// Move the row whose version is at `at` into heap `to` as `row`, written by `xid`, pruning a
    /// page of `to` found without room by `judge`, a judge of `to`'s versions, before looking
    /// further. Returns the new version's TID and the old version, with the changes that take the
    /// retag back.
    ///
    /// The new version has the retagged-in flag; the old one gets `xid` as its deleter, the moved
    /// flag and `next` naming the new one. Out-of-line values `row` shares with the old version
    /// keep their pointers.
    ///
    /// Panics:
    /// - `to` is this heap or belongs to another sum.
    #[expect(clippy::too_many_arguments, reason = "group its arguments")]
    pub fn retag_pruning<R: Runtime>(
        &self,
        pager: &Pager<R>,
        at: impl Into<WriteTarget>,
        xid: Xid,
        to: &Heap,
        row: &[Value],
        judge: &mut Judge<'_>,
    ) -> Undoable<(Tid, Superseded)> {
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
        assert_eq!(self.large, to.large, "a retag stays within one sum");
        let at = target.tid;
        let pointers = loop {
            let raw = self.raw(pager, at)?;
            let Some((format, _, old)) = raw else {
                target.check(self.id(), None)?;
                panic!("{at:?} holds no version of heap {}", self.id);
            };
            target.check(self.id(), Some(Header::read(&old)))?;
            match self.pointers(format, &old) {
                Ok(pointers) => break pointers,
                Err(_) => self.refuse_row(pager, Pid(at.page()), ())?,
            }
        };
        let (body, held) = to.body(pager, xid, row, &pointers)?;
        let version = version_bytes(Header::new(xid), &body);
        let o = Pid(at.page());
        loop {
            let n = to.candidate(pager, version.len())?;
            let pre = to.preconvert(pager, n, xid)?;
            let mut write = HeapWrite::new(pager);
            write.latch(&[(self, o), (to, n)])?;
            match to.try_put(write.stage(), pager, n, &version, Flags::RETAGGED_IN, pre)? {
                Put::Done(t, c) => {
                    self.supersede(
                        write.stage(),
                        pager,
                        target,
                        |w| w.superseded_by(xid),
                        Some(t),
                        Flags::MOVED,
                    )?;
                    let retain = [&held[..], &c.gained].concat();
                    let committed = write.commit(Took::Found(to, n), &retain, &c.dropped);
                    return Undoable::committed(
                        (committed, self.id()),
                        (t, self.superseded(at, Change::Retag)),
                        Some(Undo::Restore(at, xid)),
                        Some(Undo::Kill(t, xid)),
                    );
                }
                Put::Stale => continue,
                Put::Full => {}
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

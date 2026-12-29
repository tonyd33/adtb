use crate::key::Tid;
use crate::mvcc::{Writers, Xid};
use crate::runtime::Runtime;
use crate::steps::Change;
use crate::storage::{PageError, PageExclusive, Pager, Pid, Shape};

use super::super::page::{HeapPage, Owned, Slot};
use super::super::version::{Flags, Header};
use super::super::write::{HeapWrite, Rank};
use super::super::{Error, Superseded, Undo, Undoable, WriteTarget};
use super::Heap;

impl Heap {
    /// Mark the version at `at` deleted by `xid`. Returns the version, with the change that takes
    /// the delete back.
    pub fn delete<R: Runtime>(
        &self,
        pager: &Pager<R>,
        at: impl Into<WriteTarget>,
        xid: Xid,
    ) -> Undoable<Superseded> {
        self.put_deleter(pager, at.into(), xid)
            .unwrap_or_else(Undoable::failed)
    }

    fn put_deleter<R: Runtime>(
        &self,
        pager: &Pager<R>,
        target: WriteTarget,
        xid: Xid,
    ) -> Result<Undoable<Superseded>, Error> {
        let mut write = HeapWrite::new(pager);
        write.latch(&[(self, Pid::of(target.tid))])?;
        self.supersede(
            write.stage(),
            pager,
            target,
            |w| w.superseded_by(xid),
            None,
            Flags::NONE,
        )?;
        let committed = write.commit_in_place();
        let old = self.superseded(target.tid, Change::Delete);
        Undoable::committed(
            committed,
            self.id(),
            old,
            Some(Undo::Restore(target.tid, xid)),
            None,
        )
    }

    /// Take back `undo`, a change the caller's running transaction made to a version of this
    /// heap: delete the version it inserted, or clear the deleter it set with that version's
    /// `next` and successor flags. Refuse the version's page as out of frame, changing nothing,
    /// when the page holds no version of this heap there or `undo`'s transaction is not its
    /// inserter or deleter as `undo` says.
    pub fn take_back<R: Runtime>(&self, pager: &Pager<R>, undo: Undo) -> Result<(), Error> {
        let tid = undo.tid();
        let pid = Pid::of(tid);
        let mut write = HeapWrite::new(pager);
        write.latch(&[(self, pid)])?;
        let copy = write.stage().read(pager, Rank::Heap(pid))?;
        let header = self.header_at(&copy, tid).filter(|h| match undo {
            Undo::Kill(_, xid) | Undo::KillHeapOnly(_, xid) => h.writers.inserted_by(xid),
            Undo::Restore(_, xid) => h.writers.deleted_by(xid),
        });
        let Some(header) = header else {
            let shape = self.fault(&copy).unwrap_or(Shape::Frame);
            return Err(write.stage().refuse(pid, shape).into());
        };
        let target = WriteTarget::checked(tid, header);
        let stage = write.stage();
        match undo {
            Undo::Kill(_, xid) | Undo::KillHeapOnly(_, xid) => {
                let deleted = |w: Writers| w.superseded_by(xid);
                self.supersede(stage, pager, target, deleted, None, Flags::TAKEN_BACK)?;
            }
            Undo::Restore(..) => {
                self.supersede(stage, pager, target, Writers::cleared, None, Flags::NONE)?;
            }
        }
        write.commit_in_place().map_err(|f| f.of_heap(self.id()))?;
        Ok(())
    }

    /// Refuse the page of `tid` when, under its exclusive latch, it holds no version of this heap
    /// at `tid`: as out of the shape [`Heap::fault`] finds, or else out of frame. Returns `None`
    /// when it holds one: the caller reads it again.
    pub fn refuse_absent<R: Runtime>(&self, pager: &Pager<R>, tid: Tid) -> Option<PageError> {
        let judge = |p: &PageExclusive<'_, R>| {
            let absent = self.header_at(p, tid).is_none();
            absent.then(|| self.fault(p).unwrap_or(Shape::Frame))
        };
        pager.refuse_if(Pid::of(tid), judge)
    }

    /// Returns the header of the version at `tid` on `page`, if it is a page of this heap holding
    /// one there.
    fn header_at(&self, page: &impl Owned, tid: Tid) -> Option<Header> {
        let page = HeapPage::any(page).filter(|p| p.owner() == self.id)?;
        match page.get(usize::from(tid.slot())) {
            Slot::Normal { at, .. } => Some(Header::read(&page[at])),
            _ => None,
        }
    }
}

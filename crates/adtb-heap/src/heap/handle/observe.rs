//! The calls of a heap only tests and the test surface make.

use super::*;
use crate::heap::{Successor, Tested};
use crate::storage;

/// One position of a heap's directory, as a test prints it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Laid {
    /// A position that names no page.
    Hole,
    /// A page and what each of its slots holds, with the header of each version.
    Page {
        pid: Pid,
        kind: Option<PageKind>,
        format: u16,
        flagged: bool,
        mapped: bool,
        slots: Vec<(Slot, Option<Header>)>,
    },
}

impl Heap {
    /// Returns each position of the heap's directory in order, with the page it names: the
    /// page's kind and row format, whether its header flags it all-visible, whether the
    /// visibility map has its bit set, and its slots. A page whose slot table does not fit it
    /// lists no slots.
    pub fn layout<R: Runtime>(&self, pager: &Pager<R>) -> Result<Vec<Laid>, PageError> {
        let mut out = Vec::new();
        for leaf in self.space.check(pager)?.leaves {
            let Some((pid, _)) = leaf else {
                out.push(Laid::Hole);
                continue;
            };
            let guard = pager.read(pid)?;
            let page = HeapPage::any(&guard);
            let slots = page.map_or_else(Vec::new, |page| {
                (0..page.slot_count())
                    .map(|s| match page.get(s) {
                        Slot::Normal { flags, at } => {
                            let header = Header::read(&page[at.clone()]);
                            (Slot::Normal { flags, at }, Some(header))
                        }
                        slot => (slot, None),
                    })
                    .collect()
            });
            let (kind, format) = (storage::kind(&guard), storage::format(&guard));
            let flagged = page.is_some_and(HeapPage::all_visible);
            drop(guard);
            out.push(Laid::Page {
                pid,
                kind: PageKind::from_u16(kind),
                format,
                flagged,
                mapped: self.all_visible(pager, pid)?,
                slots,
            });
        }
        Ok(out)
    }

    /// Returns the pointers the version at `tid` holds, if a version of this heap is there.
    pub fn pointers_at<R: Runtime>(
        &self,
        pager: &Pager<R>,
        tid: Tid,
    ) -> Result<Option<Vec<Pointer>>, PageError> {
        loop {
            let Some(bytes) = self.raw(pager, tid)? else {
                return Ok(None);
            };
            match self.pointers(&bytes) {
                Ok(pointers) => return Ok(Some(pointers)),
                Err(_) => self.refuse_row(pager, Pid::of(tid), ())?,
            }
        }
    }

    /// Returns whether the header of page `pid` has the all-visible flag set.
    pub fn flagged_all_visible<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pid: Pid,
    ) -> Result<bool, PageError> {
        Ok(HeapPage::any(&pager.read(pid)?).is_some_and(HeapPage::all_visible))
    }

    /// Update as [`Heap::update_pruning`] does, pruning nothing.
    pub fn update<R: Runtime>(
        &self,
        pager: &Pager<R>,
        at: impl Into<WriteTarget>,
        xid: Xid,
        row: &[Value],
        indexed: &[usize],
    ) -> Result<Updated, Error> {
        let put = self.put_successor(pager, Successor::of(at, xid, row), indexed, None)?;
        Ok(put.kept(&Tested)?.0)
    }

    /// Copy `v` as [`Heap::copy_version_pruning`] does, pruning nothing.
    pub fn copy_version<R: Runtime>(
        &self,
        held: &Vacuuming<'_, R>,
        from: &Heap,
        v: &Version,
    ) -> Result<Option<Tid>, Error> {
        self.put_copy(held, from, v, None)
    }

    /// Insert `row` as [`Heap::insert_pruning`] does, pruning nothing.
    pub fn insert<R: Runtime>(
        &self,
        pager: &Pager<R>,
        xid: Xid,
        row: &[Value],
    ) -> Result<Tid, Error> {
        self.put_version(pager, xid, self.encoded(row)?, None)?
            .kept(&Tested)
    }

    /// Move the row whose version is at `at` into heap `to` as [`Heap::retag_pruning`] does,
    /// pruning nothing.
    pub fn retag<R: Runtime>(
        &self,
        pager: &Pager<R>,
        at: impl Into<WriteTarget>,
        xid: Xid,
        to: &Heap,
        row: &[Value],
    ) -> Result<Tid, Error> {
        let put = self.put_moved(pager, Successor::of(at, xid, row), to, None)?;
        Ok(put.kept(&Tested)?.0)
    }
}

use std::ops::Deref;

use crate::key::{Tid, Value};
use crate::mvcc::{Writers, Xid};
use crate::runtime::Runtime;
use crate::storage::{Pager, Stamp};

use super::super::page::{HeapPage, HeapPageMut, Owned, Slot};
use super::super::row::Pointer;
use super::super::version::{Flags, HEADER_LEN, Header};
use super::super::write::{Failed, HeapWrite, Rank, Took};
use super::super::{Abandons, Error, Refused};
use super::{Heap, Judge, tid, version_bytes};

/// A version ready to put, and the pointers of its out-of-line values.
pub(super) struct Ready {
    pub(super) version: Vec<u8>,
    pub(super) held: Vec<Pointer>,
}

impl Heap {
    /// Insert the rows of `rows` as `xid`, in order, each as [`Heap::insert_pruning`] inserts one,
    /// writing the versions one page takes in turn in one update, and call `placed` with each row
    /// and its TID once its page is written. Stop at the first error `rows` or `placed` gives,
    /// taking nothing back, as `_writer` does.
    ///
    /// Postcondition: a row is taken from `rows` only once every row before it is encoded, and the
    /// encoded versions waiting to be put are shorter than a page but for the last one encoded.
    pub fn insert_all_pruning<R: Runtime, V: AsRef<[Value]>, E: From<Error>>(
        &self,
        pager: &Pager<R>,
        xid: Xid,
        rows: impl IntoIterator<Item = Result<V, E>>,
        judge: &mut Judge<'_>,
        mut placed: impl FnMut(V, Tid) -> Result<(), E>,
        _writer: &impl Abandons,
    ) -> Result<(), E> {
        let mut rows = rows.into_iter();
        let mut ready: Vec<Ready> = Vec::new();
        let mut waiting: Vec<V> = Vec::new();
        loop {
            let mut bytes: usize = ready.iter().map(|r| r.version.len()).sum();
            while bytes < self.page_size {
                let Some(row) = rows.next() else { break };
                let row = row?;
                let (body, held) = self.body(pager, xid, row.as_ref(), &[])?;
                let version = version_bytes(Header::new(xid), &body);
                bytes += version.len();
                ready.push(Ready { version, held });
                waiting.push(row);
            }
            let Some((first, rest)) = ready.split_first() else {
                return Ok(());
            };
            let (tids, committed) = self.put_run(pager, first, rest, Some(&mut *judge))?;
            committed.map_err(|f| f.of_heap(self.id()))?;
            ready.drain(..tids.len());
            for (row, t) in waiting.drain(..tids.len()).zip(tids) {
                placed(row, t)?;
            }
        }
    }

    /// Put `first` on a page found for it, pruning by `judge` a page found without room before
    /// looking further, then each of `rest` in turn until one does not fit that page, all in one
    /// write. Returns the TIDs of the versions put and the commit's failure after its update wrote
    /// them, if it failed.
    pub(super) fn put_run<R: Runtime>(
        &self,
        pager: &Pager<R>,
        first: &Ready,
        rest: &[Ready],
        mut judge: Option<&mut Judge<'_>>,
    ) -> Result<(Vec<Tid>, Result<(), Failed>), Error> {
        loop {
            let pid = self.candidate(pager, first.version.len())?;
            let mut write = HeapWrite::new(pager);
            write.latch(&[(self, pid)])?;
            if let Some(t) = self.try_put(write.stage(), pager, pid, &first.version, Flags::NONE)? {
                let mut tids = vec![t];
                let mut retain = first.held.clone();
                let copy = write.stage().page(pager, Rank::Heap(pid))?;
                let mut page = HeapPageMut::any(copy);
                for Ready { version, held } in rest {
                    let Some(slot) = (page.as_mut()).and_then(|p| p.insert(version, Flags::NONE))
                    else {
                        break;
                    };
                    tids.push(tid(pid, slot));
                    retain.extend(held.iter().cloned());
                }
                return match write.commit(Took::Found(self, pid), &retain) {
                    Err(f) if !f.written() => Err(f.of_heap(self.id())),
                    committed => Ok((tids, committed)),
                };
            }
            let xid = Header::read(&first.version).writers.inserter();
            let whole = holds_only(&*write.stage().page(pager, Rank::Heap(pid))?, self.id, xid);
            drop(write);
            let gone = |e: Refused| e.of_heap(self.id());
            if !whole
                && self
                    .prune_full(pager, pid, judge.as_deref_mut())
                    .map_err(gone)?
            {
                continue;
            }
            self.refused(pager, pid).map_err(gone)?;
        }
    }
}

impl Heap {
    /// Returns the stamp of field `field` of the version at `tid`, which its inserter's commit
    /// fills with its position, `None` when the field is no `Position` the row's fixed part holds.
    ///
    /// Precondition: the caller's running transaction inserted the version at `tid`.
    pub fn stamp(&self, tid: Tid, field: usize) -> Option<Stamp> {
        let at = self.layout.position_at(field)?;
        Some(Stamp::new(tid, at, inserted_body))
    }
}

/// Returns whether `page` is a page of heap `id` whose every slot holds a version `xid` inserted
/// and none deleted, of which pruning frees nothing while `xid` runs.
fn holds_only(page: &impl Owned, id: u32, xid: Xid) -> bool {
    HeapPage::any(page).is_some_and(|p| {
        p.owner() == id
            && (0..p.slot_count()).all(|s| {
                matches!(p.get(s), Slot::Normal { at, .. }
                    if Header::read(&p[at.clone()]).writers == Writers::inserted(xid))
            })
    })
}

/// A page's bytes and their owner.
struct Raw<'a>(&'a [u8], u32);

impl Deref for Raw<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.0
    }
}

impl Owned for Raw<'_> {
    fn owner(&self) -> u32 {
        self.1
    }
}

/// Returns the offset in `page`, owned by `owner`, of the body of the version in `slot`, `None`
/// unless the page is a heap page whose slot holds a version `xid` inserted.
fn inserted_body(page: &[u8], owner: u32, slot: u16, xid: u64) -> Option<usize> {
    let raw = Raw(page, owner);
    let Slot::Normal { at, .. } = HeapPage::any(&raw)?.get(usize::from(slot)) else {
        return None;
    };
    let header = Header::read(&page[at.clone()]);
    (header.writers.inserter().get() == xid).then_some(at.start + HEADER_LEN)
}

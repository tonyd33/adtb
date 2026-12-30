use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::key::{Tid, Value};
use crate::mvcc::{Fate, StatusError, Writers, Xid};
use crate::runtime::Runtime;
use crate::steps::Change;
use crate::storage::{
    PageError, PageExclusive, PageKind, PageShared, Pager, Pid, Shape, Stopped, Undecoded,
};
use crate::vacuum::Vacuuming;

use super::blame::unchanged;
use super::dir::planted;
use super::dir::{Space, need_category, page_category, root_of};
use super::large::{self, LargeStore, Liar};
use super::page::{Arrangement, HeapPage, HeapPageMut, Kinded, Owned, PageCopy, Slot};
use super::row::{FieldType, Layout, POINTER_LEN, Pointer, Stored, value_limit};
use super::stage::Stage;
use super::version::{Flags, HEADER_LEN, Header};
use super::vm::Vm;
use super::write::{HeapWrite, Rank, Took};
use super::{Error, Refused, Superseded, Undo, Undoable, WriteTarget};
use super::{chain, prune};

mod decode;
mod deleters;
mod encoded;
mod heap_no;
mod limits;
mod put;
mod successor;

use decode::Bad;
pub use encoded::EncodedRow;
pub use heap_no::HeapNo;
pub use limits::{Oversize, RowLimits};
use limits::{TooLong, arrangement_of, smallest};
use put::Ready;

#[cfg(any(test, feature = "testing"))]
mod observe;
#[cfg(any(test, feature = "testing"))]
pub use observe::Laid;

/// A stored row and the pointers of its out-of-line values.
type Decoded = (Vec<Value>, Vec<Pointer>);

/// A row version as a heap returns it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub tid: Tid,
    pub header: Header,
    pub flags: Flags,
    pub row: Vec<Value>,
}

impl Version {
    /// Returns the failure of a status lookup for a writer of this version, refusing its page as
    /// out of frame when the writer is not reserved and, under the page's exclusive latch, the
    /// version is still there. Returns [`Refused::Gone`] when it is not.
    pub fn refuse<R: Runtime>(&self, pager: &Pager<R>, e: StatusError) -> Refused {
        if let StatusError::Page(e) = e {
            return Refused::Page(e);
        }
        self.refuse_frame(pager)
    }

    /// Refuse the version's page as out of frame when, under its exclusive latch, the version is
    /// still there as read. Returns [`Refused::Gone`] when it is not.
    pub fn refuse_frame<R: Runtime>(&self, pager: &Pager<R>) -> Refused {
        let judge = |p: &PageExclusive<'_, R>| {
            let page = HeapPage::any(p)?;
            let Slot::Normal { at, .. } = page.get(usize::from(self.tid.slot())) else {
                return None;
            };
            (Header::read(&page[at]) == self.header).then_some(Shape::Frame)
        };
        unreserved(pager.refuse_if(Pid::of(self.tid), judge))
    }

    /// Returns the outcome of a status lookup for a writer of this version, refusing its page as
    /// [`Version::refuse`] does when the lookup failed. Returns `None` when the version is no
    /// longer on its page: the caller reads its versions again.
    pub fn looked_up<T, R: Runtime>(
        &self,
        pager: &Pager<R>,
        found: Result<T, StatusError>,
    ) -> Result<Option<T>, PageError> {
        match found.map_err(|e| self.refuse(pager, e)) {
            Ok(found) => Ok(Some(found)),
            Err(Refused::Page(e)) => Err(e),
            Err(Refused::Gone) => Ok(None),
        }
    }
}

fn unreserved(refused: Option<PageError>) -> Refused {
    refused.map_or(Refused::Gone, Refused::Page)
}

/// The owner of a page and what its slots hold, as that owner stores them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slots {
    /// Versions of the heap of this id, each behind a version header.
    Versions(u32),
    /// Chunks of the large-value store of this id.
    Chunks(u32),
}

/// Returns whether a slot of `page`, a page of the owner `slots` names, read as `slots`, names
/// `xid` as a writer.
fn names_writer(page: &impl Owned, slots: Slots, xid: Xid) -> bool {
    let (Slots::Versions(owner) | Slots::Chunks(owner)) = slots;
    let Some(page) = HeapPage::any(page).filter(|p| p.owner() == owner) else {
        return false;
    };
    (0..page.slot_count()).any(|slot| {
        let Slot::Normal { at, .. } = page.get(slot) else {
            return false;
        };
        let bytes = &page[at];
        match slots {
            Slots::Versions(_) => (bytes.len() >= HEADER_LEN)
                .then(|| Header::read(bytes).writers)
                .is_some_and(|w| w.inserted_by(xid) || w.deleted_by(xid)),
            Slots::Chunks(_) => large::chunk_writer(bytes) == Some(xid),
        }
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Updated {
    pub tid: Tid,
    /// The new version is on the old one's page and needs no index entries.
    pub heap_only: bool,
}

/// One version of a chain, as [`super::walk`] finds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Link {
    pub tid: Tid,
    /// The heap holding the version.
    pub heap: HeapNo,
    pub header: Header,
    pub flags: Flags,
}

/// What [`Heap::prune`] did to a page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    /// Slots emptied: versions freed, and dead slots and redirects no longer needed.
    pub freed: usize,
    /// Versions whose aborted deleter was cleared.
    pub cleared: usize,
    /// The page's all-visible bit is set.
    pub all_visible: bool,
    /// The page held nothing and left the heap.
    pub removed: bool,
}

/// Returns the fate of a version from its writers, for pruning.
pub(super) type Judge<'a> = dyn FnMut(&Writers) -> Result<Fate, StatusError> + 'a;

/// A page of a heap whose format byte names another row format.
#[derive(Debug)]
pub(super) struct OutOfFormat;

/// A page as [`Heap::page`] returns it.
pub(super) type Viewed<'g> = Result<Option<HeapPage<'g>>, OutOfFormat>;

/// A read of a page under a shared latch.
pub(super) type Read<R> = for<'p> fn(&'p Pager<R>, Pid) -> Result<PageShared<'p>, PageError>;

/// A version of a heap, by its TID, header and flags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Headed {
    pub tid: Tid,
    pub header: Header,
    pub flags: Flags,
}

/// The row versions of one constructor relation.
pub struct Heap {
    id: u32,
    page_size: usize,
    /// The longest value a row holds.
    value_limit: u64,
    space: Space,
    large: LargeStore,
    layout: Layout,
    arrangement: Arrangement,
    /// The page that took the last insert, 0 for none.
    hint: AtomicU64,
}

impl std::fmt::Debug for Heap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Heap")
            .field("id", &self.id)
            .field("root", &self.space.root())
            .finish_non_exhaustive()
    }
}

fn version_bytes(header: Header, body: &[u8]) -> Vec<u8> {
    let mut out = vec![0; HEADER_LEN];
    header.write(&mut out);
    out.extend_from_slice(body);
    out
}

pub(super) fn tid(pid: Pid, slot: usize) -> Tid {
    Tid::new(pid.get(), slot as u16).expect("48-bit page id")
}

impl Heap {
    pub(super) fn space(&self) -> &Space {
        &self.space
    }

    /// Create an empty heap with id `id` whose rows have fields `row`, and the empty store of its
    /// out-of-line values, with id `store`.
    pub fn create<R: Runtime>(
        pager: &Pager<R>,
        id: u32,
        store: u32,
        row: Vec<FieldType>,
    ) -> Result<Heap, Error> {
        Heap::create_with_fanout(pager, id, store, row, planted::fanout(pager.page_size()))
    }

    /// Create an empty heap `id` and its store `store` in one update, the heap's directory pages
    /// holding `fanout` entries each.
    pub fn create_with_fanout<R: Runtime>(
        pager: &Pager<R>,
        id: u32,
        store: u32,
        row: Vec<FieldType>,
        fanout: u16,
    ) -> Result<Heap, Error> {
        let layout = Layout::new(row);
        let arrangement = arrangement_of(&layout, pager.page_size())?;
        let mut new = pager.reserve();
        let roots = [
            new.page(1, PageKind::FreeSpaceMap, store)?,
            new.page(1, PageKind::VisibilityMap, id)?,
            new.page(1, PageKind::FreeSpaceMap, id)?,
        ];
        let [store_root, vm, root] = roots;
        pager.update_with(new, &roots, |p| {
            root_of(p[0], planted::fanout(pager.page_size()), None);
            root_of(p[2], fanout, Some(vm));
        })?;
        let (space, large) = (Space::open(id, root), LargeStore::open(store, store_root));
        Ok(Heap::assemble(pager, id, space, large, layout, arrangement))
    }

    /// Open the heap `id` whose directory root is `root`, whose rows have fields `row`, and whose
    /// out-of-line values are in `large`.
    ///
    /// Precondition: `large` is the store [`Heap::create`] made for this heap.
    pub fn open<R: Runtime>(
        pager: &Pager<R>,
        id: u32,
        root: Pid,
        row: Vec<FieldType>,
        large: LargeStore,
    ) -> Result<Heap, Error> {
        let layout = Layout::new(row);
        let arrangement = arrangement_of(&layout, pager.page_size())?;
        Ok(Heap::assemble(
            pager,
            id,
            Space::open(id, root),
            large,
            layout,
            arrangement,
        ))
    }

    fn assemble<R: Runtime>(
        pager: &Pager<R>,
        id: u32,
        space: Space,
        large: LargeStore,
        layout: Layout,
        arrangement: Arrangement,
    ) -> Heap {
        Heap {
            id,
            page_size: pager.page_size(),
            value_limit: value_limit(pager),
            space,
            large,
            layout,
            arrangement,
            hint: AtomicU64::new(0),
        }
    }

    pub fn id(&self) -> HeapNo {
        HeapNo::from_raw(self.id)
    }

    /// Returns the root page of the heap's directory, which never changes.
    pub fn root(&self) -> Pid {
        self.space.root()
    }

    pub fn large(&self) -> LargeStore {
        self.large
    }

    /// Release `held`, then return the failure of a status lookup for a writer of a version or
    /// chunk on page `pid`, whose slots hold `slots`: the damage of a status page as it is, and
    /// for a writer not reserved, page `pid` refused as out of frame while, under its exclusive
    /// latch, a slot of it names that writer. Returns [`Refused::Gone`] when no slot does.
    /// No write of the engine names a writer that is not reserved, so a caller reading the page
    /// again meets `Gone` at most once for each slot naming one that the page held.
    ///
    /// Precondition: `held` is every latch or lock the caller holds.
    pub fn refuse_unreserved<R: Runtime>(
        pager: &Pager<R>,
        pid: Pid,
        slots: Slots,
        held: impl Sized,
        e: StatusError,
    ) -> Refused {
        drop(held);
        let xid = match e {
            StatusError::Page(e) => return Refused::Page(e),
            StatusError::Unreserved(xid) => xid,
        };
        let judge = |p: &PageExclusive<'_, R>| names_writer(p, slots, xid).then_some(Shape::Frame);
        unreserved(pager.refuse_if(pid, judge))
    }

    /// Returns the field types of the heap's rows.
    pub fn row_type(&self) -> Vec<FieldType> {
        self.layout.fields().to_vec()
    }

    /// Returns every page of the heap, in directory order.
    pub fn pages<R: Runtime>(&self, pager: &Pager<R>) -> Result<Vec<Pid>, PageError> {
        self.space.pages(pager)
    }

    /// Returns the bytes of the version at `tid`, if a version of this heap is there. Refuse its
    /// page when its format byte names another row format.
    fn raw<R: Runtime>(&self, pager: &Pager<R>, tid: Tid) -> Result<Option<Vec<u8>>, PageError> {
        let pid = Pid::of(tid);
        loop {
            let guard = pager.read(pid)?;
            let page = match self.page(&guard) {
                Ok(Some(page)) => page,
                Ok(None) if self.fault(&guard).is_none() => return Ok(None),
                _ => {
                    self.refuse_fault(pager, pid, guard)?;
                    continue;
                }
            };
            let Slot::Normal { at, .. } = page.get(usize::from(tid.slot())) else {
                return Ok(None);
            };
            return Ok(Some(page[at].to_vec()));
        }
    }

    /// Returns the version at `tid`, if a version of this heap is there. Its out-of-line values
    /// are read while its page is held under a shared latch.
    pub fn read<R: Runtime>(
        &self,
        pager: &Pager<R>,
        tid: Tid,
    ) -> Result<Option<Version>, PageError> {
        let pid = Pid::of(tid);
        loop {
            let guard = pager.read_formatted(pid)?;
            let page = match self.page(&guard) {
                Ok(Some(page)) => page,
                Ok(None) if self.fault(&guard).is_none() => return Ok(None),
                _ => {
                    self.refuse_fault(pager, pid, guard)?;
                    continue;
                }
            };
            let Slot::Normal { flags, at } = page.get(usize::from(tid.slot())) else {
                return Ok(None);
            };
            let bytes = &page[at];
            let (row, _) = match self.decode(pager, bytes)? {
                Ok(decoded) => decoded,
                Err(bad) => {
                    self.refuse_bad(pager, pid, guard, bad)?;
                    continue;
                }
            };
            return Ok(Some(Version {
                tid,
                header: Header::read(bytes),
                flags,
                row,
            }));
        }
    }

    /// Call `f` on every version of the heap, in directory order and then slot order. Each page's
    /// versions are decoded while it is held under a shared latch, and `f` sees them after the
    /// latch is released.
    pub fn scan<R: Runtime>(
        &self,
        pager: &Pager<R>,
        f: impl FnMut(Version),
    ) -> Result<(), PageError> {
        self.scan_pages(pager, &self.pages(pager)?, f)
    }

    /// Call `f` on every version on `pages`, a range of what [`Heap::pages`] returned, in their
    /// order and then slot order, as [`Heap::scan`] does. A page no longer of the heap is skipped,
    /// and refused while the directory still names it.
    pub fn scan_pages<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pages: &[Pid],
        f: impl FnMut(Version),
    ) -> Result<(), PageError> {
        self.scan_where(pager, pages, |_| Ok(true), f)
    }

    fn scan_where<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pages: &[Pid],
        wanted: impl Fn(&[u8]) -> Result<bool, Undecoded>,
        mut f: impl FnMut(Version),
    ) -> Result<(), PageError> {
        for &pid in pages {
            let found = self.viewed(pager, Pager::read_formatted, pid, |page| {
                page.map_or(Ok(Ok(None)), |p| {
                    Ok(self.versions_where(pager, pid, p, &wanted)?.map(Some))
                })
            })?;
            let Some(found) = found else {
                self.space.refuse_misnamed(pager, pid)?;
                continue;
            };
            found.into_iter().for_each(&mut f);
        }
        Ok(())
    }

    /// Call `f` on each version whose row's first field holds one of `ctors`, or is no sum with a
    /// payload, as [`Heap::scan`] does on every one. A row of another constructor is not decoded, so one that
    /// does not decode is not refused.
    pub fn scan_ctors<R: Runtime>(
        &self,
        pager: &Pager<R>,
        ctors: &[u32],
        f: impl FnMut(Version),
    ) -> Result<(), PageError> {
        let wanted = |version: &[u8]| {
            let body = version.get(HEADER_LEN..).ok_or(Undecoded::Cut)?;
            let (fixed, _) = self.layout.split(body)?;
            let ctor = self.layout.first_ctor(fixed)?;
            Ok(ctor.is_none_or(|c| ctors.contains(&c)))
        };
        self.scan_where(pager, &self.pages(pager)?, wanted, f)
    }

    /// Returns `page` as a heap page of this heap, or `None` when it is a page of another owner
    /// or kind or its slot table does not fit it. Fails when it is a page of this heap whose
    /// format byte names another row format.
    pub(super) fn page<'g>(&self, page: &'g impl Owned) -> Viewed<'g> {
        match Kinded::of(page)
            .filter(|k| k.owner() == self.id)
            .map(Kinded::framed)
        {
            Some(Err(Shape::Format)) => Err(OutOfFormat),
            page => Ok(page.and_then(Result::ok)),
        }
    }

    /// Returns what `f` makes of page `pid`, read by `read` under a shared latch, as
    /// [`Heap::page`] returns it. Refuse the page while its format byte names another row format,
    /// and what [`Heap::refuse_bad`] blames while `f` fails with a [`Bad`], reading the page again
    /// after each refusal.
    pub(super) fn viewed<R: Runtime, T>(
        &self,
        pager: &Pager<R>,
        read: Read<R>,
        pid: Pid,
        mut f: impl FnMut(Option<HeapPage<'_>>) -> Result<Result<T, Bad>, PageError>,
    ) -> Result<T, PageError> {
        loop {
            let guard = read(pager, pid)?;
            let Ok(page) = self.page(&guard) else {
                self.refuse_fault(pager, pid, guard)?;
                continue;
            };
            match f(page)? {
                Ok(found) => return Ok(found),
                Err(bad) => self.refuse_bad(pager, pid, guard, bad)?,
            }
        }
    }

    /// Returns `page` as a heap page of this heap to change, as [`Heap::page`] does.
    fn page_mut<'g>(&self, page: &'g mut PageCopy) -> Result<Option<HeapPageMut<'g>>, OutOfFormat> {
        Ok(match self.page(&*page)? {
            Some(_) => HeapPageMut::any(page),
            None => None,
        })
    }

    /// Returns the body of `row`, its large values out of line and written
    /// by `xid`, and the pointers it holds.
    ///
    /// A variable-width field equal to a value one of `reuse` points at keeps that pointer. Others
    /// move out of line, largest first, while the version exceeds a quarter of a page.
    ///
    /// Fail with [`super::Unencodable::Heap`] when another heap encoded `row`.
    fn body<R: Runtime>(
        &self,
        pager: &Pager<R>,
        xid: Xid,
        row: EncodedRow,
        reuse: &[Pointer],
    ) -> Result<(Vec<u8>, Vec<Pointer>), Error> {
        let (fixed_part, vars) = row.parts(self).map_err(Error::Unencodable)?;
        let mut known: Vec<Option<Option<Vec<u8>>>> = vec![None; reuse.len()];
        let mut stored = Vec::with_capacity(vars.len());
        for bytes in vars {
            let mut s = None;
            for (k, p) in reuse.iter().enumerate() {
                if p.len != bytes.len() as u64 {
                    continue;
                }
                if known[k].is_none() {
                    known[k] = Some(self.large.read(pager, *p)?.ok());
                }
                if known[k].as_ref().and_then(Option::as_deref) == Some(&bytes[..]) {
                    s = Some(Stored::Out(*p));
                    break;
                }
            }
            stored.push(s.unwrap_or(Stored::Inline(bytes)));
        }
        self.check_lengths(stored.iter().map(Stored::len))?;
        while HEADER_LEN + self.layout.body_len(&stored) > self.page_size / 4 {
            let largest = stored
                .iter()
                .enumerate()
                .filter_map(|(j, s)| match s {
                    Stored::Inline(b) if b.len() > POINTER_LEN => Some((b.len(), j)),
                    _ => None,
                })
                .max();
            let Some((_, j)) = largest else { break };
            let Stored::Inline(bytes) = &stored[j] else {
                unreachable!()
            };
            stored[j] = Stored::Out(self.large.write(pager, xid, self.id(), bytes)?);
        }
        let held = stored
            .iter()
            .filter_map(|s| match s {
                Stored::Out(p) => Some(*p),
                Stored::Inline(_) => None,
            })
            .collect();
        Ok((self.layout.assemble(&fixed_part, &stored), held))
    }

    fn check_lengths(&self, lengths: impl Iterator<Item = usize>) -> Result<(), Error> {
        let least = smallest(&self.layout, self.arrangement, self.page_size, lengths);
        Ok(least.map_err(|TooLong { len, limit }| Oversize::Row { len, limit })?)
    }

    /// Returns `page`, the copy of page `pid` that `stage` holds, as a page of this heap that its
    /// directory names, the directory read under the latches `stage` holds. Refuse the page
    /// through `stage` when its format byte names another row format.
    fn listed<'g, 'p, R: Runtime>(
        &self,
        stage: &mut Stage<'p, R>,
        pager: &'p Pager<R>,
        pid: Pid,
        page: &'g impl Owned,
    ) -> Result<Option<HeapPage<'g>>, PageError> {
        let Ok(page) = self.page(page) else {
            return Err(stage.refuse(pid, Shape::Format));
        };
        let Some(page) = page else {
            return Ok(None);
        };
        let named = self.space.names(pager, page.position(), pid, stage.top())?;
        Ok(named.then_some(page))
    }

    /// Insert `version` on page `pid`, which `stage` holds. Returns `None` when the page cannot
    /// take it or is no longer a page of the heap.
    fn try_put<'p, R: Runtime>(
        &self,
        stage: &mut Stage<'p, R>,
        pager: &'p Pager<R>,
        pid: Pid,
        version: &[u8],
        flags: Flags,
    ) -> Result<Option<Tid>, Error> {
        let mut page = stage.read(pager, Rank::Heap(pid))?;
        if self.listed(stage, pager, pid, &page)?.is_none() {
            return Ok(None);
        }
        let mut heap_page = HeapPageMut::any(&mut page).expect("a listed page is a heap page");
        let Some(slot) = heap_page.insert(version, flags) else {
            return Ok(None);
        };
        stage.put(pager, Rank::Heap(pid), page.into_bytes())?;
        Ok(Some(tid(pid, slot)))
    }

    /// Make `pid` the page the heap's next insert tries first.
    pub(super) fn hint_at(&self, pid: Pid) {
        self.hint.store(pid.get(), Ordering::Relaxed);
    }

    /// Stop the heap's next insert trying `pid` first.
    pub(super) fn forget_hint(&self, pid: Pid) {
        self.hint
            .compare_exchange(pid.get(), 0, Ordering::Relaxed, Ordering::Relaxed)
            .ok();
    }

    /// Correct the directory entry of `pid`, a page of the heap that could not take a version, to
    /// its actual category.
    fn refused<R: Runtime>(&self, pager: &Pager<R>, pid: Pid) -> Result<(), Refused> {
        self.forget_hint(pid);
        drop(pager.read_formatted(pid)?);
        let mut write = HeapWrite::new(pager);
        write.latch(&[(self, pid)])?;
        let page = write.stage().read(pager, Rank::Heap(pid))?;
        if self.listed(write.stage(), pager, pid, &page)?.is_none() {
            return Ok(());
        }
        Ok(write.commit_refused(self, pid)?)
    }

    /// Returns a page that may take a version needing `need` bytes: the last page that took an
    /// insert, a page whose entry promises the room, or a new page.
    fn candidate<R: Runtime>(&self, pager: &Pager<R>, need: usize) -> Result<Pid, Error> {
        let hint = self.hint.load(Ordering::Relaxed);
        if hint != 0 {
            return Ok(Pid::from_raw(hint));
        }
        let need = need_category(self.arrangement.need(need), self.page_size);
        let room = self.space.room(pager, need, self.arrangement)?;
        room.ok_or(Error::NoDirectory)
    }

    /// Replace the writers of the version at `at`, whose page `stage` holds, by `writers` applied
    /// to them; set its `next` and replace its successor flags by `successor`.
    fn supersede<'p, R: Runtime>(
        &self,
        stage: &mut Stage<'p, R>,
        pager: &'p Pager<R>,
        at: impl Into<WriteTarget>,
        writers: impl FnOnce(Writers) -> Writers,
        next: Option<Tid>,
        successor: Flags,
    ) -> Result<(), Error> {
        let target = at.into();
        let at = target.tid;
        let copy = stage.page(pager, Rank::Heap(Pid::of(at)))?;
        let slot = usize::from(at.slot());
        let Ok(page) = self.page_mut(copy) else {
            return Err(stage.refuse(Pid::of(at), Shape::Format).into());
        };
        let held = page.and_then(|page| {
            let content = page.view().get(slot);
            match content {
                Slot::Normal { flags, at } => Some((page, flags, at)),
                _ => None,
            }
        });
        let (mut page, flags, range) = target.check(self.id(), held, |(page, _, range)| {
            Header::read(&page.view()[range.clone()])
        })?;
        let mut header = Header::read(&page.view()[range.clone()]);
        header.writers = writers(header.writers);
        header.next = next;
        header.write(page.version_mut(range));
        let flags = flags
            .without(Flags::MOVED)
            .without(Flags::HOT_UPDATED)
            .with(successor);
        page.set_flags(slot, flags);
        Ok(())
    }

    /// Returns every version of the heap, in directory order and then slot order. A page that is
    /// not a page of this heap with sound slots is skipped.
    pub fn headers<R: Runtime>(&self, pager: &Pager<R>) -> Result<Vec<Headed>, PageError> {
        let mut out = Vec::new();
        for pid in self.space.pages(pager)? {
            self.viewed(pager, Pager::read, pid, |page| {
                if let Some(page) = page.filter(|p| p.check().is_empty()) {
                    for slot in 0..page.slot_count() {
                        if let Slot::Normal { flags, at } = page.get(slot) {
                            out.push(Headed {
                                tid: tid(pid, slot),
                                header: Header::read(&page[at]),
                                flags,
                            });
                        }
                    }
                }
                Ok(Ok(()))
            })?;
        }
        Ok(out)
    }

    /// Returns the pointer of every out-of-line value a version of the heap holds, or `None` if
    /// a page the directory names is not a page of this heap with sound slots.
    pub fn out_of_line<R: Runtime>(
        &self,
        pager: &Pager<R>,
    ) -> Result<Option<Vec<Pointer>>, PageError> {
        let mut out = Vec::new();
        for pid in self.space.pages(pager)? {
            let held = self.viewed(pager, Pager::read, pid, |page| {
                Ok(page.filter(|p| p.check().is_empty()).map_or(Ok(None), |p| {
                    self.held_on(p).map(Some).map_err(|_| Bad::Page)
                }))
            })?;
            let Some(held) = held else {
                return Ok(None);
            };
            out.extend(held);
        }
        Ok(Some(out))
    }

    pub(super) fn vm<'p, R: Runtime>(
        &self,
        stage: &mut Stage<'p, R>,
        pager: &'p Pager<R>,
    ) -> Result<Vm, Refused> {
        loop {
            match self.space.vm(stage, pager)? {
                Some(root) => return Ok(Vm::open(root, self.id, self.space.root())),
                None => {
                    if let Some(e) = self.space.refuse_root(stage, pager) {
                        return Err(e);
                    }
                }
            }
        }
    }

    /// Returns whether the visibility map has the bit of page `pid` set: every version on it is
    /// visible to every snapshot.
    pub fn all_visible<R: Runtime>(&self, pager: &Pager<R>, pid: Pid) -> Result<bool, PageError> {
        loop {
            let mut stage = Stage::new();
            let vm = self.vm(&mut stage, pager).map_err(unchanged)?;
            match vm.get(&mut stage, pager, pid) {
                Err(Refused::Gone) => {}
                got => return got.map_err(unchanged),
            }
        }
    }

    /// Returns whether `tid` names a slot of this heap holding a version, a dead mark or a
    /// redirect.
    pub fn holds<R: Runtime>(&self, pager: &Pager<R>, tid: Tid) -> Result<bool, PageError> {
        self.viewed(pager, Pager::read, Pid::of(tid), |page| {
            Ok(Ok(page.is_some_and(|p| {
                p.get(usize::from(tid.slot())) != Slot::Unused
            })))
        })
    }

    /// Returns the slots of page `pid` whose index entries must be deleted before pruning can free
    /// them: those named by index entries whose chain on the page holds no version `judge` keeps.
    /// A page no longer of this heap has none, refused while the directory still names it.
    pub fn dead_slots<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pid: Pid,
        mut judge: impl FnMut(&Writers) -> Result<Fate, StatusError>,
    ) -> Result<Vec<u16>, PageError> {
        loop {
            let copy = self.viewed(pager, Pager::read_formatted, pid, |page| {
                Ok(Ok(page.map(HeapPage::to_copy)))
            })?;
            let Some(page) = copy.as_ref().and_then(HeapPage::any) else {
                self.space.refuse_misnamed(pager, pid)?;
                return Ok(Vec::new());
            };
            if !self.space.names(pager, page.position(), pid, None)? {
                return Ok(Vec::new());
            }
            let fates = match prune::judge(page, &mut judge) {
                Ok(fates) => fates,
                Err(e) => {
                    match Heap::refuse_unreserved(pager, pid, Slots::Versions(self.id), (), e) {
                        Refused::Page(e) => return Err(e),
                        Refused::Gone => continue,
                    }
                }
            };
            let plan = prune::plan(page, pid.get(), &fates, &|_| false);
            return Ok(plan.dead.into_iter().map(|s| s as u16).collect());
        }
    }

    /// Prune page `pid` under its exclusive latch, judging each version by `judge`, in one update.
    ///
    /// Versions `judge` removes are freed when no index entry names them and left as dead slots
    /// otherwise; the slots in `cleaned`, whose index entries are gone, are freed. A chain of
    /// heap-only versions whose leading versions are removed keeps its first slot as a redirect.
    /// Versions whose deleter aborted have their deleter, `next` and successor flags cleared.
    /// When `mark` holds, the page's all-visible bit is set if every version left is judged
    /// all-visible and no dead slot is left. The directory entry takes the page's free space. A
    /// page left empty leaves the directory and is freed in the same pager update. Each
    /// out-of-line value a freed version pointed at is counted one version fewer afterwards; a
    /// pointer whose head [`LargeStore::liar`] blames on the pointer refuses this page. A page
    /// no longer of this heap is left alone.
    ///
    /// Panics:
    /// - A slot in `cleaned` still leads to a version `judge` keeps.
    pub fn prune<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pid: Pid,
        judge: impl FnMut(&Writers) -> Result<Fate, StatusError>,
        cleaned: &[u16],
        mark: bool,
    ) -> Result<Pruned, Refused> {
        if mark {
            self.vm(&mut Stage::new(), pager)?.extend(pager, pid)?;
        }
        let mut write = HeapWrite::new(pager);
        write.latch(&[(self, pid)])?;
        let copy = write.stage().read(pager, Rank::Heap(pid))?;
        let Some(page) = self.listed(write.stage(), pager, pid, &copy)? else {
            return Ok(Pruned::default());
        };
        let fates = match prune::judge(page, judge) {
            Ok(fates) => fates,
            Err(StatusError::Page(e)) => return Err(e.into()),
            Err(StatusError::Unreserved(_)) => {
                return Err(write.stage().refuse(pid, Shape::Frame).into());
            }
        };
        let plan = prune::plan(page, pid.get(), &fates, &|s| cleaned.contains(&(s as u16)));
        let mut out = page.to_copy();
        prune::apply(
            &mut HeapPageMut::any(&mut out).expect("a copy of a heap page is a heap page"),
            &plan,
        );
        let mut released = Vec::new();
        for (s, _) in &plan.release {
            if let Slot::Normal { at, .. } = page.get(*s) {
                match self.pointers(&page[at]) {
                    Ok(pointers) => released.extend(pointers),
                    Err(cause) => return Err(write.stage().refuse(pid, Shape::Row(cause)).into()),
                }
            }
        }
        for p in &released {
            let head = write
                .stage()
                .read_any(pager, Rank::Store(Pid::of(p.first)))?;
            if let Some(Liar::Namer { .. }) = self.large.liar(pager, &head, p.first, Some(true)) {
                let shape = Shape::Row(Undecoded::Pointer);
                return Err(write.stage().refuse(pid, shape).into());
            }
        }
        let visible = if mark {
            plan.all_visible
        } else {
            page.all_visible() && out == copy
        };
        let removed = write.commit_pruned(self, pid, out, visible, &released)?;
        Ok(Pruned {
            freed: plan
                .release
                .iter()
                .filter(|(_, c)| *c == Slot::Unused)
                .count(),
            cleared: plan.clear.len(),
            all_visible: visible && !removed,
            removed,
        })
    }

    /// Insert `row` as a version written by `xid`, pruning by `judge` a page found without room
    /// before looking further. Returns its TID, with the change that takes the insert back.
    ///
    /// Panics:
    /// - `row` is not a row of the heap's row type.
    pub fn insert_pruning<R: Runtime>(
        &self,
        pager: &Pager<R>,
        xid: Xid,
        row: &[Value],
        judge: &mut Judge<'_>,
    ) -> Undoable<Tid> {
        self.encoded(row)
            .and_then(|row| self.put_version(pager, xid, row, Some(judge)))
            .unwrap_or_else(Undoable::failed)
    }

    /// Insert `row` as [`Heap::insert_pruning`] does. Fail when another heap encoded it.
    pub fn insert_encoded<R: Runtime>(
        &self,
        pager: &Pager<R>,
        xid: Xid,
        row: EncodedRow,
        judge: &mut Judge<'_>,
    ) -> Undoable<Tid> {
        (self.put_version(pager, xid, row, Some(judge))).unwrap_or_else(Undoable::failed)
    }

    /// Insert a copy of `v`, a version of `from` read at `v.tid`, with no successor, and flag the
    /// original kept, both in one update, pruning by `judge` a page found without room before
    /// looking further. Returns the copy's TID, or `None`, copying nothing, when `from` no longer
    /// holds that version.
    ///
    /// Panic if `from` is this heap or `v.row` is not a row of the heap's row type.
    pub fn copy_version_pruning<R: Runtime>(
        &self,
        held: &Vacuuming<'_, R>,
        from: &Heap,
        v: &Version,
        judge: &mut Judge<'_>,
    ) -> Result<Option<Tid>, Error> {
        self.put_copy(held, from, v, Some(judge))
    }

    fn put_copy<R: Runtime>(
        &self,
        held: &Vacuuming<'_, R>,
        from: &Heap,
        v: &Version,
        mut judge: Option<&mut Judge<'_>>,
    ) -> Result<Option<Tid>, Error> {
        let pager = held.pager();
        assert_ne!(self.id, from.id, "a version is copied to another heap");
        let mut header = v.header;
        header.next = None;
        let writer = header.writers.copy_writer();
        let (body, held) = self.body(pager, writer, self.encoded(&v.row)?, &[])?;
        let version = version_bytes(header, &body);
        let o = Pid::of(v.tid);
        loop {
            let n = self.candidate(pager, version.len())?;
            let mut write = HeapWrite::new(pager);
            write.latch(&[(from, o), (self, n)])?;
            if !from.mark_kept(write.stage(), pager, v)? {
                return Ok(None);
            }
            if let Some(t) = self.try_put(write.stage(), pager, n, &version, Flags::NONE)? {
                write
                    .commit(Took::Found(self, n), &held)
                    .map_err(|e| e.of_heap(self.id()))?;
                return Ok(Some(t));
            }
            drop(write);
            if self
                .prune_full(pager, n, judge.as_deref_mut())
                .map_err(|e| e.of_heap(self.id()))?
            {
                continue;
            }
            self.refused(pager, n).map_err(|e| e.of_heap(self.id()))?;
        }
    }

    /// Flag the version `v` names kept on its page in `stage`. Returns false, changing nothing,
    /// when the page no longer holds a version there written as `v.header` says.
    fn mark_kept<'p, R: Runtime>(
        &self,
        stage: &mut Stage<'p, R>,
        pager: &'p Pager<R>,
        v: &Version,
    ) -> Result<bool, PageError> {
        let copy = stage.page(pager, Rank::Heap(Pid::of(v.tid)))?;
        let Ok(page) = self.page_mut(copy) else {
            return Err(stage.refuse(Pid::of(v.tid), Shape::Format));
        };
        let Some(mut page) = page else {
            return Ok(false);
        };
        let slot = usize::from(v.tid.slot());
        let Slot::Normal { flags, at } = page.view().get(slot) else {
            return Ok(false);
        };
        let h = Header::read(&page.view()[at]);
        if h.writers != v.header.writers {
            return Ok(false);
        }
        page.set_flags(slot, flags.with(Flags::KEPT));
        Ok(true)
    }

    fn put_version<R: Runtime>(
        &self,
        pager: &Pager<R>,
        xid: Xid,
        row: EncodedRow,
        judge: Option<&mut Judge<'_>>,
    ) -> Result<Undoable<Tid>, Error> {
        let (body, held) = self.body(pager, xid, row, &[])?;
        let ready = Ready {
            version: version_bytes(Header::new(xid), &body),
            held,
        };
        let (tids, committed) = self.put_run(pager, &ready, &[], judge)?;
        Undoable::committed(
            committed,
            self.id(),
            tids[0],
            None,
            Some(Undo::Kill(tids[0], xid)),
        )
    }

    /// Prune `pid` by `judge`, if there is one, as [`Heap::prune`] does. Returns whether pruning
    /// freed a slot.
    fn prune_full<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pid: Pid,
        judge: Option<&mut Judge<'_>>,
    ) -> Result<bool, Refused> {
        let Some(judge) = judge else {
            return Ok(false);
        };
        let done = self.prune(pager, pid, judge, &[], false)?;
        Ok(done.freed > 0 && !done.removed)
    }

    fn superseded(&self, tid: Tid, change: Change) -> Superseded {
        Superseded {
            heap: self.id(),
            tid,
            change,
        }
    }

    /// Returns each directory page with an entry that promises less than its child holds, with
    /// what it promises too little. A crash may leave them; [`Heap::settle_directory`] mends them.
    pub fn unsettled<R: Runtime>(&self, pager: &Pager<R>) -> Result<Vec<(Pid, String)>, PageError> {
        Ok(self.space.check(pager)?.unsettled)
    }

    /// Set every inner directory entry to what its child holds, each in an update of its own.
    pub fn settle_directory<R: Runtime>(&self, pager: &Pager<R>) -> Result<(), PageError> {
        self.space.settle(pager)
    }

    /// Returns each page of the heap, its directory or its visibility map found wrong, with what
    /// is wrong with it, leaving out [`Heap::unsettled`] directory entries.
    pub fn check<R: Runtime>(&self, pager: &Pager<R>) -> Result<Vec<(Pid, String)>, PageError> {
        let check = self.space.check(pager)?;
        let mut problems = check.problems;
        let marked = loop {
            let Some(vm) = self.space.vm(&mut Stage::new(), pager).map_err(unchanged)? else {
                if !self.space.is_placeholder() {
                    problems.push((self.root(), "names no visibility map".into()));
                }
                return Ok(problems);
            };
            match Vm::open(vm, self.id, self.space.root()).marked(pager) {
                Err(Refused::Gone) => {}
                marked => break marked.map_err(unchanged)?,
            }
        };
        let mut marked: BTreeSet<Pid> = marked.into_iter().collect();
        for (position, leaf) in check.leaves.into_iter().enumerate() {
            let Some((pid, cat)) = leaf else {
                continue;
            };
            let copy = PageCopy::of(&pager.read(pid)?);
            let Some(kinded) = Kinded::of(&copy).filter(|k| k.owner() == self.id) else {
                problems.push((pid, "is not a page of the heap".to_owned()));
                continue;
            };
            let page = match kinded.check() {
                Ok(page) => page,
                Err(layout) => {
                    problems.extend(layout.into_iter().map(|what| (pid, what)));
                    continue;
                }
            };
            if page.position() as usize != position {
                problems.push((pid, format!("records position {}", page.position())));
            }
            let actual = page_category(page, self.page_size);
            if cat != actual {
                problems.push((
                    pid,
                    format!("has category {cat} in the directory, {actual} on the page"),
                ));
            }
            if marked.remove(&pid) && !page.all_visible() {
                problems.push((
                    pid,
                    "is all-visible in the visibility map but not on the page".into(),
                ));
            }
            for slot in 0..page.slot_count() {
                match page.get(slot) {
                    Slot::Redirect(to)
                        if !matches!(page.get(usize::from(to)), Slot::Normal { .. }) =>
                    {
                        problems.push((pid, format!("slot {slot} redirects to an empty slot")));
                    }
                    Slot::Dead if page.all_visible() => {
                        problems.push((pid, format!("is all-visible and has dead slot {slot}")));
                    }
                    _ => {}
                }
            }
            let links = chain::link_faults(page, pid.get());
            problems.extend(links.into_iter().map(|what| (pid, what)));
        }
        for pid in marked {
            problems.push((
                pid,
                "is marked all-visible but is not a page of the heap".to_owned(),
            ));
        }
        Ok(problems)
    }

    /// Returns every page the heap owns: its directory's, its own and its visibility map's.
    pub fn owned_pages<R: Runtime>(&self, pager: &Pager<R>) -> Result<Vec<Pid>, PageError> {
        self.space.owned(pager)
    }

    /// Returns the pages of [`Heap::owned_pages`]. A directory or map page out of shape stops the
    /// walk.
    pub fn held_pages<R: Runtime>(&self, pager: &Pager<R>) -> Result<Vec<Pid>, Stopped> {
        self.space.held(pager)
    }
}

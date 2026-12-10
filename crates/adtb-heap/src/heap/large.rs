use std::collections::{BTreeMap, BTreeSet};

use crate::faults::{self, Step};
use crate::key::Tid;
use crate::mvcc::{StatusError, Xid};
use crate::runtime::Runtime;
use crate::storage::{
    LATCHES_PER_THREAD, Lsn, PageError, PageExclusive, Pager, Pid, Shape, Stopped, Undecoded, Walk,
    kind_fault, lsn,
};
use crate::vacuum::Vacuuming;

use super::dir::planted::fanout;
use super::dir::{Above, Fit, Space, need_category, page_category};
use super::page::{Arrangement, HeapPage, HeapPageMut, Kinded, Owned, PageCopy, Slot};
use super::row::{Pointer, value_limit};
use super::slotted;
use super::stage::Stage;
use super::version::{Flags, HEADER_LEN, tid_bits, tid_from_bits};
use super::write::{HeapWrite, Rank};
use super::{Error, Heap, HeapNo, Refused, Slots};

const NEXT: usize = 0;
pub(super) const WRITER: usize = 8;
pub(super) const COUNT: usize = 16;
const ROLE: usize = 20;
const BYTES: usize = 24;

/// The store pages one update of [`Retained::retain_apart`] latches, beside the two heap pages
/// an update or a retag holds.
const COUNTED_PAGES: usize = LATCHES_PER_THREAD - 2;

/// The counts [`Retained::retain_apart`] raised ahead of the update that writes the versions
/// they count. Dropped before [`Retained::written`], it counts each one off again, each in an
/// update of its own; a release that fails there leaves its head counting one more version
/// than point at it.
///
/// Precondition: the thread holds no heap or store latch when it is dropped.
#[must_use = "a count raised for a version never written leaves its value unfreed"]
pub(super) struct Retained<'p, R: Runtime> {
    pager: &'p Pager<R>,
    store: LargeStore,
    counted: Vec<Pointer>,
}

impl<R: Runtime> Retained<'_, R> {
    /// Count one more version pointing at each of `pointers`, in updates of their own, each
    /// latching at most [`COUNTED_PAGES`] store pages in page id order while latches up to
    /// `floor` are held. On failure the counts already raised stay held here.
    ///
    /// Precondition: the versions pointing at `pointers` are written by a later update.
    pub(super) fn retain_apart(
        &mut self,
        floor: Option<Rank>,
        pointers: &[Pointer],
    ) -> Result<(), Refused> {
        let mut heads = pointers.to_vec();
        heads.sort_by_key(|p| (p.first.page(), p.first.slot()));
        let by_page: Vec<&[Pointer]> = heads
            .chunk_by(|a, b| a.first.page() == b.first.page())
            .collect();
        for pages in by_page.chunks(COUNTED_PAGES) {
            let mut write = HeapWrite::above(self.pager, floor);
            for &p in pages.iter().copied().flatten() {
                self.store.retain(write.stage(), self.pager, p)?;
            }
            if let Some(e) = faults::injected(Step::Retain) {
                return Err(e.into());
            }
            match write.commit_store(self.pager.reserve(), Above::default()) {
                Err(f) if !f.written() => return Err(f.into()),
                finished => {
                    self.counted.extend(pages.iter().copied().flatten());
                    finished?;
                }
            }
        }
        Ok(())
    }

    /// Keep the counts: the versions they count are written.
    pub(super) fn written(mut self) {
        self.counted.clear();
    }
}

impl<R: Runtime> Drop for Retained<'_, R> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        for &p in &self.counted {
            self.store.release(self.pager, p).ok();
        }
    }
}

const HEAD: u32 = 0;
const TAIL: u32 = 1;

const _: () = assert!(
    BYTES <= HEADER_LEN,
    "every slot of a framed page holds a chunk header"
);

#[cfg(test)]
type TailHook = Box<dyn FnOnce(Tid, &mut [u8])>;

#[cfg(test)]
std::thread_local! {
    /// What the calling thread's next chunk insert that makes a chunk a tail runs on the staged
    /// copy of that chunk's page, given the chunk's TID.
    static BEFORE_TAIL: std::cell::RefCell<Option<TailHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `hook` once on the calling thread, at its next chunk insert that makes a chunk a tail, on
/// the staged copy of that chunk's page before the chunk is changed.
#[cfg(test)]
pub(super) fn before_next_tail(hook: impl FnOnce(Tid, &mut [u8]) + 'static) {
    BEFORE_TAIL.with(|b| *b.borrow_mut() = Some(Box::new(hook)));
}

/// Why a value's chunks do not decode, when the blame lies with the pointer naming it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Misnamed;

/// The header of one chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Chunk {
    pub next: Option<Tid>,
    /// The transaction that wrote the chunk.
    pub writer: Xid,
    /// The first chunk of a value, the one a pointer names; every other chunk is named by the
    /// chunk before it.
    pub head: bool,
    /// The number of versions that point at the value, kept in its first chunk.
    pub count: u32,
}

fn chunk(tuple: &[u8]) -> Chunk {
    let u64_at = |at: usize| u64::from_le_bytes(tuple[at..at + 8].try_into().unwrap());
    let u32_at = |at: usize| u32::from_le_bytes(tuple[at..at + 4].try_into().unwrap());
    Chunk {
        next: tid_from_bits(u64_at(NEXT)),
        writer: Xid(u64_at(WRITER)),
        head: u32_at(ROLE) == HEAD,
        count: u32_at(COUNT),
    }
}

/// Returns the writer of `tuple` read as a chunk, `None` when it is too short to be one.
pub(super) fn chunk_writer(tuple: &[u8]) -> Option<Xid> {
    (tuple.len() >= BYTES).then(|| chunk(tuple).writer)
}

fn set_chunk(tuple: &mut [u8], c: Chunk) {
    tuple[NEXT..NEXT + 8].copy_from_slice(&c.next.map_or(0, tid_bits).to_le_bytes());
    tuple[WRITER..WRITER + 8].copy_from_slice(&c.writer.0.to_le_bytes());
    tuple[COUNT..COUNT + 4].copy_from_slice(&c.count.to_le_bytes());
    let role = if c.head { HEAD } else { TAIL };
    tuple[ROLE..ROLE + 4].copy_from_slice(&role.to_le_bytes());
}

/// What [`LargeStore::check_chunks`] found.
#[derive(Debug, Default)]
pub struct ChunkCheck {
    /// Each page found wrong, with what is wrong with it.
    pub problems: Vec<(Pid, String)>,
    /// Each head counting more versions than point at it, with its count and the number that
    /// do.
    pub overcounted: Vec<(Tid, u32, u32)>,
}

/// Returns whether `c` heads a value of no version that `writer` wrote.
fn freeable(c: Chunk, writer: Xid) -> bool {
    c.head && c.count == 0 && c.writer == writer
}

/// Returns `page` as a page of store `owner`.
fn store_page(page: &impl Owned, owner: u32) -> Option<HeapPage<'_>> {
    HeapPage::any(page).filter(|p| p.owner() == owner)
}

/// Returns the chunk header in slot `slot` of `page`, if it is a page of store `owner` with a
/// chunk there.
fn chunk_at(page: &impl Owned, owner: u32, slot: usize) -> Option<Chunk> {
    tuple_at(page, owner, slot).map(chunk)
}

/// Returns the chunk tuple in slot `slot` of `page`, if it is a page of store `owner` with a
/// chunk there.
fn tuple_at(page: &impl Owned, owner: u32, slot: usize) -> Option<&[u8]> {
    tuple_in(store_page(page, owner)?, slot)
}

/// Returns the chunk tuple in slot `slot` of `page`, a page of the store.
fn tuple_in(page: HeapPage<'_>, slot: usize) -> Option<&[u8]> {
    match page.get(slot) {
        Slot::Normal { at, .. } => Some(&page.bytes()[at]),
        _ => None,
    }
}

/// Who is wrong when a pointer names a chunk that the page it names does not hold as named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Liar {
    /// The named page, out of this shape.
    Named(Shape),
    /// The page holding the pointer. When `claimed`, the named page's header claims the store and
    /// the named page may be wrong as well.
    Namer { claimed: bool },
}

/// What vouches for a pointer before the chunk it names is read.
#[derive(Clone, Copy, Debug)]
pub(super) enum Vouched {
    /// A read of the same call found the chunk it names, or the store's own walk named its page.
    ByRead,
    /// Nothing, in an open that does or does not check every page it reads in.
    No { checked: bool },
}

/// Returns who is wrong when slot `slot` of `page`, named by a pointer `vouched` vouches for,
/// holds no chunk of store `owner` in the role `head` gives, any role for `None`. Returns `None`
/// when it holds one. The named page is wrong when its header claims the store and its slots are
/// out of frame, when a read vouched for the pointer, or when its header claims nothing of the
/// store in an open that does not check its reads, since its copy may be stale; the page holding
/// the pointer is wrong otherwise.
fn liar(
    page: &impl Owned,
    owner: u32,
    slot: usize,
    head: Option<bool>,
    vouched: Vouched,
) -> Option<Liar> {
    let found = chunk_at(page, owner, slot).filter(|c| head.is_none_or(|h| c.head == h));
    if found.is_some() {
        return None;
    }
    let claimed = Kinded::of(page).is_some_and(|k| k.owner() == owner);
    let named = Liar::Named(chunk_fault(page, owner, slot).unwrap_or(Shape::Frame));
    Some(match vouched {
        _ if claimed && HeapPage::any(page).is_none() => named,
        Vouched::ByRead | Vouched::No { checked: false } if !claimed => named,
        Vouched::ByRead => named,
        Vouched::No { .. } => Liar::Namer { claimed },
    })
}

/// Returns how `page` is out of shape where slot `slot` holds a chunk of store `owner`.
fn chunk_fault(page: &impl Owned, owner: u32, slot: usize) -> Option<Shape> {
    let Some(kinded) = Kinded::of(page) else {
        return Some(kind_fault(page));
    };
    if kinded.owner() != owner {
        return Some(Shape::Owner);
    }
    tuple_at(page, owner, slot)
        .is_none()
        .then(|| kinded.framed().err().unwrap_or(Shape::Frame))
}

/// Change the chunk at `tid` on `page`, a page of store `owner`, by `f`, unless `f` refuses it.
/// Returns false when no chunk is there or `f` refuses it, leaving the page unchanged.
fn update_chunk(
    page: &mut PageCopy,
    owner: u32,
    tid: Tid,
    f: impl FnOnce(&mut Chunk) -> bool,
) -> bool {
    let Some(mut c) = chunk_at(page, owner, usize::from(tid.slot())) else {
        return false;
    };
    if !f(&mut c) {
        return false;
    }
    let mut page = HeapPageMut::any(page).expect("tuple_at found a chunk");
    let Slot::Normal { at, .. } = page.view().get(usize::from(tid.slot())) else {
        unreachable!("tuple_at found a chunk");
    };
    set_chunk(page.version_mut(at), c);
    true
}

fn tid(pid: Pid, slot: usize) -> Tid {
    Tid::new(pid.0, slot as u16).expect("48-bit page id")
}

/// The large-value store of one heap, which [`Heap::create`] makes with it.
///
/// Its pages are slotted heap pages owned by the store's id. Each tuple is a chunk of one value:
/// the TID of the next chunk, zero for the last, the writer, the count and role, then bytes.
///
/// Invariants:
///
/// - A value's first chunk is a head whose count is the number of versions pointing at it;
///   every later chunk is a tail named by exactly one chunk's `next`.
/// - Every page holding a head of count 0 is touched in the store's directory.
/// - Only versions of its heap point at its values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LargeStore {
    space: Space,
}

impl LargeStore {
    /// Create an empty store; `id` comes from the heap id space.
    pub(super) fn create<R: Runtime>(pager: &Pager<R>, id: u32) -> Result<LargeStore, PageError> {
        let fanout = fanout(pager.page_size());
        Ok(LargeStore {
            space: Space::create(pager, id, fanout, None)?,
        })
    }

    pub fn open(id: u32, root: Pid) -> LargeStore {
        LargeStore {
            space: Space::open(id, root),
        }
    }

    pub fn id(&self) -> u32 {
        self.space.owner()
    }

    /// Returns the root page of the store's directory.
    pub fn root(&self) -> Pid {
        self.space.root()
    }

    /// Returns every page of the store, in directory order.
    #[cfg(any(test, feature = "testing"))]
    pub fn pages<R: Runtime>(&self, pager: &Pager<R>) -> Result<Vec<Pid>, PageError> {
        self.space.pages(pager)
    }

    /// Store `bytes`, written by `xid` to a version of heap `heap`, and return the pointer to them,
    /// its head of count 0.
    ///
    /// Chunks are written last first, each in an update of its own that also makes the chunk
    /// written before it a tail, so a crash leaves a head of count 0 on a touched page.
    pub(crate) fn write<R: Runtime>(
        &self,
        pager: &Pager<R>,
        (xid, heap): (Xid, HeapNo),
        bytes: &[u8],
    ) -> Result<Pointer, Error> {
        let limit = value_limit(pager);
        if bytes.len() as u64 > limit {
            return Err(Error::TooLarge {
                len: bytes.len(),
                limit: limit as usize,
            });
        }
        let room = slotted::max_version(pager.page_size()) - BYTES;
        let mut next = None;
        for piece in bytes.chunks(room).rev() {
            let mut tuple = vec![0; BYTES];
            set_chunk(
                &mut tuple,
                Chunk {
                    next,
                    writer: xid,
                    head: true,
                    count: 0,
                },
            );
            tuple.extend_from_slice(piece);
            next = Some(self.insert(pager, &tuple, next, heap)?);
        }
        Ok(Pointer {
            len: bytes.len() as u64,
            first: next.expect("an out-of-line value is not empty"),
        })
    }

    /// Insert `tuple` on some page, making the chunk at `tail` a tail in the same update, for a
    /// version of heap `heap`.
    fn insert<R: Runtime>(
        &self,
        pager: &Pager<R>,
        tuple: &[u8],
        tail: Option<Tid>,
        heap: HeapNo,
    ) -> Result<Tid, Error> {
        let size = pager.page_size();
        let need = need_category(Arrangement::Slotted.need(tuple.len()), size);
        loop {
            let room = self.space.room(pager, need, Arrangement::Slotted)?;
            let pid = room.ok_or(Error::NoDirectory)?;
            drop(pager.read_formatted(pid)?);
            let mut write = HeapWrite::new(pager);
            let stage = write.stage();
            let mut pids = vec![pid];
            pids.extend(tail.map(|t| Pid(t.page())));
            pids.sort();
            pids.dedup();
            for &p in &pids {
                stage.page(pager, Rank::Store(p))?;
            }
            let floor = stage.top();
            let copy = stage.page(pager, Rank::Store(pid))?;
            // A page found by an unlatched search may have been freed since.
            let Some(position) = store_page(copy, self.id()).map(HeapPage::position) else {
                continue;
            };
            if !self.space.names(pager, position, pid, floor)? {
                continue;
            }
            let mut page = HeapPageMut::any(copy).expect("a page of the store is a heap page");
            let Some(slot) = page.insert(tuple, Flags::NONE) else {
                drop(write);
                self.refused(pager, pid).map_err(|e| e.of_heap(heap))?;
                continue;
            };
            if let Some(t) = tail {
                #[cfg(test)]
                if let Some(hook) = BEFORE_TAIL.with(|b| b.borrow_mut().take()) {
                    hook(t, stage.page(pager, Rank::Store(Pid(t.page())))?);
                }
                self.update(stage, pager, t, |c| {
                    c.head = false;
                    true
                })?;
            }
            let above =
                (self.space.reflect(stage, pager, pid, Fit::Chunk)).map_err(|e| e.of_heap(heap))?;
            write
                .commit_store(pager.reserve(), above)
                .map_err(|f| f.of_heap(heap))?;
            return Ok(tid(pid, slot));
        }
    }

    /// Set the directory entry of `pid`, a page that could not take a chunk, from the page. Leave
    /// a page no longer of the store alone.
    pub(super) fn refused<R: Runtime>(&self, pager: &Pager<R>, pid: Pid) -> Result<(), Refused> {
        let mut fix = HeapWrite::new(pager);
        let copy = fix.stage().page(pager, Rank::Store(pid))?;
        if store_page(copy, self.id()).is_none() {
            return Ok(());
        }
        let above = self.space.reflect(fix.stage(), pager, pid, Fit::Category)?;
        Ok(fix.commit_store(pager.reserve(), above)?)
    }

    /// Returns the pages a sweep reads: those touched since the sweep that last left them, in
    /// position order.
    #[cfg(any(test, feature = "testing"))]
    pub fn touched<R: Runtime>(&self, pager: &Pager<R>) -> Result<Vec<Pid>, PageError> {
        Ok(self
            .space
            .touched(pager)?
            .into_iter()
            .map(|(_, p)| p)
            .collect())
    }

    /// Returns the value `pointer` names, or [`Misnamed`] when its chunks end, with no next chunk,
    /// at another length than `pointer.len`, or the chunk it names is not a head on a page of the
    /// store. Refuse a page whose header claims the store but whose slots are out of frame, or
    /// claims nothing of the store in an open that does not check its reads, the
    /// page of a chunk holding no bytes as [`Undecoded::Cut`], of a chunk reaching `pointer.len`
    /// while naming a next chunk as [`Undecoded::Trailing`], and of a chunk naming no tail on a
    /// page of the store as [`Undecoded::Pointer`].
    pub(super) fn read<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pointer: Pointer,
    ) -> Result<Result<Vec<u8>, Misnamed>, PageError> {
        let len = pointer.len as usize;
        let vouched = Vouched::No {
            checked: pager.checks_reads(),
        };
        'read: loop {
            let mut out = Vec::new();
            let mut namer: Option<(Tid, Vec<u8>)> = None;
            let mut at = pointer.first;
            loop {
                let (pid, slot) = (Pid(at.page()), usize::from(at.slot()));
                let page = pager.read(pid)?;
                let head = Some(namer.is_none());
                let liar = liar(&page, self.id(), slot, head, vouched);
                let Some(tuple) = tuple_at(&page, self.id(), slot).filter(|_| liar.is_none())
                else {
                    drop(page);
                    match (liar, namer) {
                        (Some(Liar::Named(_)), _) => {
                            self.refuse_named(pager, at, head, vouched)?;
                        }
                        (_, None) => return Ok(Err(Misnamed)),
                        (_, Some((t, named))) => {
                            self.refuse_tuple(pager, t, &named, Undecoded::Pointer)?;
                        }
                    }
                    continue 'read;
                };
                let (bytes, next) = (&tuple[BYTES..], chunk(tuple).next);
                let end = out.len() + bytes.len();
                let cut = match next {
                    _ if bytes.is_empty() => Some(Undecoded::Cut),
                    Some(_) if end >= len => Some(Undecoded::Trailing),
                    None if end != len => return Ok(Err(Misnamed)),
                    _ => None,
                };
                if let Some(cause) = cut {
                    let seen = tuple.to_vec();
                    drop(page);
                    self.refuse_tuple(pager, at, &seen, cause)?;
                    continue 'read;
                }
                out.extend_from_slice(bytes);
                let Some(next) = next else {
                    return Ok(Ok(out));
                };
                namer = Some((at, tuple.to_vec()));
                at = next;
            }
        }
    }

    /// Returns the chunk `pointer` or a chunk of its value names on a page whose header claims the
    /// store but which holds no chunk there in the role named, with the chunk naming it, `None`
    /// for the pointer itself. Returns `None` when none does or the value is wrong elsewhere.
    /// Refuse nothing.
    pub(super) fn named_unheld<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pointer: Pointer,
    ) -> Result<Option<(Tid, Option<Tid>)>, PageError> {
        let (mut at, mut namer, mut seen) = (pointer.first, None, BTreeSet::new());
        while seen.insert(at) {
            let page = pager.read(Pid(at.page()))?;
            match self.liar(pager, &page, at, Some(namer.is_none())) {
                Some(Liar::Namer { claimed: true }) => return Ok(Some((at, namer))),
                Some(_) => return Ok(None),
                None => {}
            }
            let Some(next) =
                chunk_at(&page, self.id(), usize::from(at.slot())).and_then(|c| c.next)
            else {
                return Ok(None);
            };
            (at, namer) = (next, Some(at));
        }
        Ok(None)
    }

    /// Returns the chunk of the value `pointer` names that holds its byte `at`, its last chunk
    /// when `at` is past its end, and the chunk's tuple. Returns `None` when a chunk is gone.
    ///
    /// Precondition: [`LargeStore::read`] read the value whole, and it has not changed since.
    pub(super) fn holding<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pointer: Pointer,
        at: usize,
    ) -> Result<Option<(Tid, Vec<u8>)>, PageError> {
        let (mut tid, mut end) = (pointer.first, 0);
        loop {
            let page = pager.read_formatted(Pid(tid.page()))?;
            let Some(tuple) = tuple_at(&page, self.id(), usize::from(tid.slot())) else {
                return Ok(None);
            };
            end += tuple.len() - BYTES;
            match chunk(tuple).next {
                Some(next) if end <= at => tid = next,
                _ => return Ok(Some((tid, tuple.to_vec()))),
            }
        }
    }

    /// Refuse the page of the chunk at `at` as [`Shape::Row`] of `cause` when, under its exclusive
    /// latch, that chunk still holds `tuple`. Returns `Ok` when it changed since: the caller reads
    /// it again.
    ///
    /// Precondition: the caller holds no latch on that page.
    pub(super) fn refuse_tuple<R: Runtime>(
        &self,
        pager: &Pager<R>,
        at: Tid,
        tuple: &[u8],
        cause: Undecoded,
    ) -> Result<(), PageError> {
        let slot = usize::from(at.slot());
        let judge = |p: &PageExclusive<'_, R>| {
            (tuple_at(p, self.id(), slot) == Some(tuple)).then_some(Shape::Row(cause))
        };
        pager.refuse_if(Pid(at.page()), judge).map_or(Ok(()), Err)
    }

    /// Returns the TID and header of every chunk of the value `pointer` names, first to last.
    #[cfg(test)]
    pub(crate) fn chunks<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pointer: Pointer,
    ) -> Result<Vec<(Tid, Chunk)>, PageError> {
        let mut out = Vec::new();
        let mut at = Some(pointer.first);
        while let Some(t) = at {
            let (pid, slot) = (Pid(t.page()), usize::from(t.slot()));
            let page = pager.read_formatted(pid)?;
            let Some(c) = chunk_at(&page, self.id(), slot) else {
                drop(page);
                self.refuse_named(pager, t, None, Vouched::ByRead)?;
                continue;
            };
            out.push((t, c));
            at = c.next;
        }
        Ok(out)
    }

    /// Count one more version pointing at `pointer`, in `stage`, latching its head's page.
    fn retain<'p, R: Runtime>(
        &self,
        stage: &mut Stage<'p, R>,
        pager: &'p Pager<R>,
        pointer: Pointer,
    ) -> Result<(), PageError> {
        self.update(stage, pager, pointer.first, |c| {
            c.count += 1;
            c.head
        })
    }

    /// Change the chunk at `tid` by `f` in `stage`, latching its page. Refuses the page when no
    /// chunk is there or `f` refuses it: every caller's pointer was vouched for by a read of the
    /// same call or the store's own walk, so [`liar`] blames the page.
    fn update<'p, R: Runtime>(
        &self,
        stage: &mut Stage<'p, R>,
        pager: &'p Pager<R>,
        tid: Tid,
        f: impl FnOnce(&mut Chunk) -> bool,
    ) -> Result<(), PageError> {
        let pid = Pid(tid.page());
        let copy = stage.page(pager, Rank::Store(pid))?;
        let liar = liar(
            copy,
            self.id(),
            usize::from(tid.slot()),
            None,
            Vouched::ByRead,
        );
        if update_chunk(copy, self.id(), tid, f) {
            return Ok(());
        }
        let shape = match liar {
            Some(Liar::Named(shape)) => shape,
            Some(Liar::Namer { .. }) | None => Shape::Frame,
        };
        Err(stage.refuse(pid, shape))
    }

    /// Refuse the page of `at` as out of shape when, under its exclusive latch, [`liar`] still
    /// finds it wrong about the chunk a pointer `vouched` vouches for names there in the role
    /// `head` gives. Returns `Ok` when it does not: the caller reads it again.
    fn refuse_named<R: Runtime>(
        &self,
        pager: &Pager<R>,
        at: Tid,
        head: Option<bool>,
        vouched: Vouched,
    ) -> Result<(), PageError> {
        let slot = usize::from(at.slot());
        let judge = |p: &PageExclusive<'_, R>| match liar(p, self.id(), slot, head, vouched) {
            Some(Liar::Named(shape)) => Some(shape),
            _ => None,
        };
        pager.refuse_if(Pid(at.page()), judge).map_or(Ok(()), Err)
    }

    /// Returns who is wrong when the page of `at`, as `page` holds it, holds no chunk in the role
    /// `head` gives where a pointer nothing vouches for names one, `None` when it holds one.
    pub(super) fn liar(
        &self,
        pager: &Pager<impl Runtime>,
        page: &impl Owned,
        at: Tid,
        head: Option<bool>,
    ) -> Option<Liar> {
        let vouched = Vouched::No {
            checked: pager.checks_reads(),
        };
        liar(page, self.id(), usize::from(at.slot()), head, vouched)
    }

    /// Count one version fewer pointing at `pointer`, in an update of its own. A head left at
    /// count 0 is freed by a later [`LargeStore::sweep`].
    pub(crate) fn release<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pointer: Pointer,
    ) -> Result<(), Refused> {
        let pid = Pid(pointer.first.page());
        let mut write = HeapWrite::new(pager);
        let stage = write.stage();
        let mut left = 0;
        self.update(stage, pager, pointer.first, |c| {
            let pointed = c.head && c.count > 0;
            c.count = c.count.saturating_sub(1);
            left = c.count;
            pointed
        })?;
        let page = stage.page(pager, Rank::Store(pid))?;
        let mut above = Above::default();
        if left == 0 {
            let position = HeapPage::any(page)
                .expect("a page holding a chunk")
                .position();
            above = self.space.touch(stage, pager, pid, position, true)?;
        }
        Ok(write.commit_store(pager.reserve(), above)?)
    }

    /// Settle the store's directory, then free every value whose head on a touched page has count
    /// 0 and whose writer `resolved` accepts, and unmark each touched page left with no head of
    /// count 0, ending early once `between` returns false after a chunk or a page. Returns the
    /// number of chunks freed, and whether it stopped early.
    ///
    /// Each step frees one chunk and makes the next one a head of count 0, in one update, so a
    /// crash leaves the rest of the value for the next sweep.
    ///
    /// End the sweep where a change of it is abandoned, leaving the rest to the next sweep.
    pub fn sweep<R: Runtime>(
        &self,
        held: &Vacuuming<'_, R>,
        resolved: impl FnMut(Xid) -> Result<bool, StatusError>,
        between: &mut dyn FnMut() -> bool,
    ) -> Result<Walk, PageError> {
        let mut freed = 0;
        match self.sweep_counting(held, resolved, between, &mut freed) {
            Ok(walk) => Ok(walk),
            Err(Refused::Page(e)) => Err(e),
            Err(Refused::Gone) => Ok(Walk::Done(freed)),
        }
    }

    fn sweep_counting<R: Runtime>(
        &self,
        held: &Vacuuming<'_, R>,
        mut resolved: impl FnMut(Xid) -> Result<bool, StatusError>,
        between: &mut dyn FnMut() -> bool,
        freed: &mut usize,
    ) -> Result<Walk, Refused> {
        let pager = held.pager();
        self.space.settle(pager)?;
        for (position, pid) in self.space.touched(pager)? {
            let page = PageCopy::of(&pager.read_formatted(pid)?);
            let Some(store) = store_page(&page, self.id()) else {
                self.space.refuse_misnamed(pager, pid)?;
                continue;
            };
            let mut pending = false;
            for slot in 0..store.slot_count() {
                let Some(c) = tuple_in(store, slot).map(chunk) else {
                    continue;
                };
                if !c.head || c.count > 0 {
                    continue;
                }
                let done = match resolved(c.writer) {
                    Ok(done) => done,
                    Err(e) => {
                        match Heap::refuse_unreserved(pager, (pid, Slots::Chunks(self.id())), (), e)
                        {
                            Refused::Page(e) => return Err(e.into()),
                            Refused::Gone => continue,
                        }
                    }
                };
                if !done {
                    pending = true;
                    continue;
                }
                match self.free_value(pager, tid(pid, slot), c.writer, between)? {
                    Walk::Done(n) => *freed += n,
                    Walk::Stopped(n) => return Ok(Walk::Stopped(*freed + n)),
                }
            }
            if !pending {
                self.settle(pager, pid, position)?;
            }
            if !between() {
                return Ok(Walk::Stopped(*freed));
            }
        }
        Ok(Walk::Done(*freed))
    }

    /// Free the value whose head is at `at`, written by `writer`, one chunk at a time, calling
    /// `between` after each chunk and ending once it returns false. Returns the number of chunks
    /// freed, and whether it stopped early.
    fn free_value<R: Runtime>(
        &self,
        pager: &Pager<R>,
        mut at: Tid,
        writer: Xid,
        between: &mut dyn FnMut() -> bool,
    ) -> Result<Walk, Refused> {
        let mut freed = 0;
        loop {
            let here = Pid(at.page());
            let (next, tuple) = {
                let page = pager.read_formatted(here)?;
                match tuple_at(&page, self.id(), usize::from(at.slot())) {
                    Some(t) if freeable(chunk(t), writer) => (chunk(t).next, t.to_vec()),
                    _ => return Ok(Walk::Done(freed)),
                }
            };
            if let Some(n) = next {
                let liar = self.liar(pager, &pager.read(Pid(n.page()))?, n, Some(false));
                let vouched = Vouched::No {
                    checked: pager.checks_reads(),
                };
                match liar {
                    Some(Liar::Named(_)) => self.refuse_named(pager, n, Some(false), vouched)?,
                    Some(Liar::Namer { .. }) => {
                        self.refuse_tuple(pager, at, &tuple, Undecoded::Pointer)?;
                    }
                    None => {}
                }
                if liar.is_some() {
                    continue;
                }
                self.touch_page(pager, Pid(n.page()))?;
            }
            let mut write = HeapWrite::new(pager);
            let stage = write.stage();
            let mut pids = vec![here];
            pids.extend(next.map(|n| Pid(n.page())));
            pids.sort();
            pids.dedup();
            for &p in &pids {
                stage.page(pager, Rank::Store(p))?;
            }
            let copy = stage.page(pager, Rank::Store(here))?;
            if chunk_at(copy, self.id(), usize::from(at.slot()))
                .is_none_or(|c| !c.head || c.count > 0)
            {
                return Ok(Walk::Done(freed));
            }
            let mut page = HeapPageMut::any(copy).expect("a page holding a chunk is a heap page");
            page.release(usize::from(at.slot()), &Slot::Unused);
            page.compact();
            let position = page.view().position();
            let empty = page.view().is_empty();
            if let Some(n) = next {
                self.update(stage, pager, n, |c| {
                    c.head = true;
                    c.count = 0;
                    true
                })?;
            }
            let mut gone = pager.reserve();
            let above = if empty {
                gone.free(here);
                self.space.vacate(stage, pager, here, position)?
            } else {
                self.space.reflect(stage, pager, here, Fit::Category)?
            };
            write.commit_store(gone, above)?;
            freed += 1;
            if !between() {
                return Ok(Walk::Stopped(freed));
            }
            let Some(n) = next else {
                return Ok(Walk::Done(freed));
            };
            at = n;
        }
    }

    /// Mark store page `pid` touched, in an update of its own.
    fn touch_page<R: Runtime>(&self, pager: &Pager<R>, pid: Pid) -> Result<(), Refused> {
        let mut write = HeapWrite::new(pager);
        let stage = write.stage();
        let Some(position) = Kinded::of(stage.page(pager, Rank::Store(pid))?).map(Kinded::position)
        else {
            return Ok(());
        };
        let above = self.space.touch(stage, pager, pid, position, true)?;
        Ok(write.commit_store(pager.reserve(), above)?)
    }

    /// Returns a [`Retained`] that has counted nothing yet.
    pub(super) fn retained<R: Runtime>(self, pager: &Pager<R>) -> Retained<'_, R> {
        Retained {
            pager,
            store: self,
            counted: Vec::new(),
        }
    }

    /// Unmark touched page `pid` at `position` if it holds no head of count 0.
    fn settle<R: Runtime>(&self, pager: &Pager<R>, pid: Pid, position: u32) -> Result<(), Refused> {
        let mut write = HeapWrite::new(pager);
        let stage = write.stage();
        let copy = stage.page(pager, Rank::Store(pid))?;
        let Some(page) = store_page(copy, self.id()).filter(|p| p.position() == position) else {
            return Ok(());
        };
        let waiting = (0..page.slot_count())
            .filter_map(|s| tuple_in(page, s).map(chunk))
            .any(|c| c.head && c.count == 0);
        if !waiting {
            let above = self.space.touch(stage, pager, pid, position, false)?;
            write.commit_store(pager.reserve(), above)?;
        }
        Ok(())
    }

    /// Set the count of the head at `head` to `count`, marking its page touched when the count
    /// is 0. Refuses the page when no head is at `head`.
    pub(crate) fn recount<R: Runtime>(
        &self,
        pager: &Pager<R>,
        head: Tid,
        count: u32,
    ) -> Result<(), Refused> {
        let pid = Pid(head.page());
        self.set_counts(HeapWrite::new(pager), pager, pid, &[(head.slot(), count)])
    }

    /// Set the count of the head at `head` to `count`, as [`LargeStore::recount`] does. Plants
    /// a count for a test.
    #[doc(hidden)]
    #[cfg(any(test, feature = "testing"))]
    pub fn plant_count<R: Runtime>(
        &self,
        pager: &Pager<R>,
        head: Tid,
        count: u32,
    ) -> Result<(), Refused> {
        self.recount(pager, head, count)
    }

    /// Lower the count of each head on page `pid` that `heads` names by its slot to the count
    /// it gives, in one update, unless an update of the page was logged at or after `since`.
    /// Returns how many heads it lowered, none of a head that counts no more than its count, or
    /// `None` when the page changed. Refuses the page when no head is at a slot of `heads`.
    pub(crate) fn lower_unchanged<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pid: Pid,
        heads: &[(u16, u32)],
        since: Lsn,
    ) -> Result<Option<usize>, Refused> {
        let mut write = HeapWrite::new(pager);
        let page = write.stage().page(pager, Rank::Store(pid))?;
        if lsn(page) >= since {
            return Ok(None);
        }
        let mut lower = Vec::new();
        for &(slot, count) in heads {
            let Some(chunk) = chunk_at(page, self.id(), usize::from(slot)) else {
                let shape = match liar(page, self.id(), usize::from(slot), None, Vouched::ByRead) {
                    Some(Liar::Named(shape)) => shape,
                    Some(Liar::Namer { .. }) | None => Shape::Frame,
                };
                return Err(write.stage().refuse(pid, shape).into());
            };
            if chunk.head && chunk.count > count {
                lower.push((slot, count));
            }
        }
        if lower.is_empty() {
            return Ok(Some(0));
        }
        self.set_counts(write, pager, pid, &lower)?;
        Ok(Some(lower.len()))
    }

    fn set_counts<'p, R: Runtime>(
        &self,
        mut write: HeapWrite<'p, '_, R>,
        pager: &'p Pager<R>,
        pid: Pid,
        heads: &[(u16, u32)],
    ) -> Result<(), Refused> {
        let stage = write.stage();
        for &(slot, count) in heads {
            let head = tid(pid, usize::from(slot));
            self.update(stage, pager, head, |c| {
                c.count = count;
                c.head
            })?;
        }
        let page = stage.page(pager, Rank::Store(pid))?;
        let mut above = Above::default();
        if heads.iter().any(|&(_, count)| count == 0) {
            let position = HeapPage::any(page)
                .expect("a page holding a chunk")
                .position();
            above = self.space.touch(stage, pager, pid, position, true)?;
        }
        Ok(write.commit_store(pager.reserve(), above)?)
    }

    /// Returns every chunk of the store's pages that pass their own check, by TID.
    fn checked_chunks<R: Runtime>(
        &self,
        pager: &Pager<R>,
    ) -> Result<BTreeMap<Tid, Chunk>, PageError> {
        let mut chunks = BTreeMap::new();
        for pid in self.space.pages(pager)? {
            let guard = pager.read_formatted(pid)?;
            let Some(page) = store_page(&guard, self.id()).filter(|p| p.check().is_empty()) else {
                continue;
            };
            for slot in 0..page.slot_count() {
                if let Some(c) = tuple_in(page, slot).map(chunk) {
                    chunks.insert(tid(pid, slot), c);
                }
            }
        }
        Ok(chunks)
    }

    /// Returns the writer of every chunk of the store's pages that pass their own check, by TID.
    pub fn writers<R: Runtime>(&self, pager: &Pager<R>) -> Result<Vec<(Tid, Xid)>, PageError> {
        Ok(self
            .checked_chunks(pager)?
            .into_iter()
            .map(|(t, c)| (t, c.writer))
            .collect())
    }

    /// Returns what is wrong with the store's chunks, `versions` being the number of versions
    /// that point at each head: a head counting fewer versions than point at it, a head of
    /// count 0 on a page not touched, a tail named by no chunk or by several, and a `next` that
    /// names no tail. A head counting more versions than point at it is returned apart, with
    /// its count and the number pointing at it.
    pub fn check_chunks<R: Runtime>(
        &self,
        pager: &Pager<R>,
        versions: &BTreeMap<Tid, u32>,
    ) -> Result<ChunkCheck, PageError> {
        let touched: BTreeSet<Pid> = self.space.check(pager)?.touched.into_iter().collect();
        let chunks = self.checked_chunks(pager)?;
        let mut named: BTreeMap<Tid, u32> = BTreeMap::new();
        let mut found = ChunkCheck::default();
        for (&t, c) in &chunks {
            if let Some(n) = c.next {
                *named.entry(n).or_default() += 1;
                if chunks.get(&n).is_none_or(|nc| nc.head) {
                    found
                        .problems
                        .push((Pid(t.page()), format!("chunk {} names no tail", t.slot())));
                }
            }
        }
        for (&t, c) in &chunks {
            let pid = Pid(t.page());
            let refs = versions.get(&t).copied().unwrap_or(0);
            if c.head {
                if c.count < refs {
                    found.problems.push((
                        pid,
                        format!(
                            "head {} counts {} versions, {refs} point at it",
                            t.slot(),
                            c.count
                        ),
                    ));
                } else if c.count > refs {
                    found.overcounted.push((t, c.count, refs));
                }
                if c.count == 0 && !touched.contains(&pid) {
                    found.problems.push((
                        pid,
                        format!("head {} of no version is not to be swept", t.slot()),
                    ));
                }
            } else if named.get(&t).copied().unwrap_or(0) != 1 {
                found.problems.push((
                    pid,
                    format!(
                        "tail {} is named by {} chunks",
                        t.slot(),
                        named.get(&t).copied().unwrap_or(0)
                    ),
                ));
            }
        }
        for t in versions.keys() {
            if chunks.get(t).is_none_or(|c| !c.head) {
                found.problems.push((
                    Pid(t.page()),
                    format!("slot {} is pointed at and holds no head", t.slot()),
                ));
            }
        }
        Ok(found)
    }

    /// Returns every page of the store's directory and every page it names.
    pub fn owned_pages<R: Runtime>(&self, pager: &Pager<R>) -> Result<Vec<Pid>, PageError> {
        self.space.owned(pager)
    }

    /// Returns every page the store owns as [`LargeStore::owned_pages`] does, for a walk mapping
    /// damage to its holder: a directory page it cannot follow stops the walk as a shape,
    /// recording no damage.
    pub fn held_pages<R: Runtime>(&self, pager: &Pager<R>) -> Result<Vec<Pid>, Stopped> {
        self.space.held(pager)
    }

    /// Returns each directory page with an entry that promises less than its child holds, with
    /// what it promises too little. A crash may leave them; [`LargeStore::settle_directory`]
    /// mends them.
    pub fn unsettled<R: Runtime>(&self, pager: &Pager<R>) -> Result<Vec<(Pid, String)>, PageError> {
        Ok(self.space.check(pager)?.unsettled)
    }

    /// Leave an inner directory entry promising less than its child holds, as
    /// [`Space::unsettle`] does. Returns whether it found one to change.
    #[cfg(any(test, feature = "testing"))]
    pub fn unsettle<R: Runtime>(&self, pager: &Pager<R>) -> Result<bool, PageError> {
        self.space.unsettle(pager)
    }

    /// Set every inner directory entry to what its child holds, each in an update of its own.
    pub fn settle_directory<R: Runtime>(&self, pager: &Pager<R>) -> Result<(), PageError> {
        self.space.settle(pager)
    }

    /// Returns each page of the store found wrong, with what is wrong with it, leaving out
    /// [`LargeStore::unsettled`] directory entries.
    pub fn check<R: Runtime>(&self, pager: &Pager<R>) -> Result<Vec<(Pid, String)>, PageError> {
        let check = self.space.check(pager)?;
        let mut problems = check.problems;
        for (position, leaf) in check.leaves.into_iter().enumerate() {
            let Some((pid, cat)) = leaf else {
                continue;
            };
            let copy = PageCopy::of(&pager.read_formatted(pid)?);
            let ours = Kinded::of(&copy)
                .filter(|k| k.owner() == self.id() && k.position() as usize == position);
            let Some(kinded) = ours else {
                problems.push((pid, format!("is not page {position} of the store")));
                continue;
            };
            let layout = kinded.check();
            if !layout.is_empty() {
                problems.extend(layout.into_iter().map(|what| (pid, what)));
                continue;
            }
            let page = kinded.framed().expect("a page whose slots check is framed");
            let actual = page_category(page, pager.page_size());
            if cat != actual {
                problems.push((
                    pid,
                    format!("has category {cat} in the directory, {actual} on the page"),
                ));
            }
        }
        Ok(problems)
    }
}

use std::ops::{Deref, DerefMut, Range};

use crate::runtime::Runtime;
use crate::storage::{
    self, HEADER_LEN, PageExclusive, PageKind, PageShared, Pid, Reservation, Shape,
};

use super::version::Flags;
use super::{fixed, slotted};

/// The row format of every heap and store page.
pub(super) const FORMAT: u16 = 1;

pub(super) const CONTENTS: usize = HEADER_LEN;
const POSITION: usize = CONTENTS;
const PAGE_FLAGS: usize = 20;
const ALL_VISIBLE: u16 = 1;

pub(super) fn align8(n: usize) -> usize {
    n.div_ceil(8) * 8
}

/// Returns the `N` bytes of `bytes` from `at`.
pub(super) fn array_at<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    std::array::from_fn(|i| bytes[at + i])
}

pub(super) fn u16_at(page: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(array_at(page, at))
}

pub(super) fn u32_at(page: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(array_at(page, at))
}

pub(super) fn u64_at(page: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(array_at(page, at))
}

/// Returns the page the link stored at `at` names, `None` for [`Pid::NONE`].
pub(super) fn link_at(page: &[u8], at: usize) -> Option<Pid> {
    let pid = Pid::from_le_bytes(array_at(page, at));
    (pid != Pid::NONE).then_some(pid)
}

/// What a slot of a heap page holds.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub enum Slot {
    Unused,
    /// A version, at the byte range `at` of the page.
    Normal {
        flags: Flags,
        at: Range<usize>,
    },
    /// Pruned, and still named by index entries.
    Dead,
    /// Pruned; the next live version of its heap-only chain is the slot named, on this page.
    Redirect(u16),
}

/// How a heap page arranges its versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Arrangement {
    /// Every slot is `width` bytes at a fixed offset.
    Fixed {
        width: usize,
    },
    Slotted,
}

impl Arrangement {
    pub(super) fn kind(self) -> PageKind {
        match self {
            Arrangement::Fixed { .. } => PageKind::HeapFixed,
            Arrangement::Slotted => PageKind::HeapSlotted,
        }
    }

    /// Returns the free bytes a page needs to take a version of `len` bytes.
    pub(super) fn need(self, len: usize) -> usize {
        match self {
            Arrangement::Fixed { width } => width,
            Arrangement::Slotted => align8(len),
        }
    }

    /// Format the contents of `page` as an empty page at `position` of its heap's directory.
    pub(super) fn init(self, page: &mut [u8], position: u32) {
        match self {
            Arrangement::Fixed { width } => fixed::init(page, width),
            Arrangement::Slotted => slotted::init(page),
        }
        page[POSITION..POSITION + 4].copy_from_slice(&position.to_le_bytes());
    }
}

/// A page whose header names its owner: a latched page or a copy of one.
pub(super) trait Owned: Deref<Target = [u8]> {
    fn owner(&self) -> u32;
}

impl Owned for PageShared<'_> {
    fn owner(&self) -> u32 {
        PageShared::owner(self)
    }
}

impl<R: Runtime> Owned for PageExclusive<'_, R> {
    fn owner(&self) -> u32 {
        PageExclusive::owner(self)
    }
}

/// A copy of a page with the owner the page's header named when it was copied, which its bytes
/// name when it yields them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PageCopy {
    owner: u32,
    bytes: Vec<u8>,
}

impl PageCopy {
    pub(super) fn of(page: &impl Owned) -> PageCopy {
        PageCopy::over(page, page.to_vec())
    }

    /// Returns `bytes` as the new contents of `page`.
    pub(super) fn over(page: &impl Owned, bytes: Vec<u8>) -> PageCopy {
        PageCopy {
            owner: page.owner(),
            bytes,
        }
    }

    /// Returns `bytes` as the contents of `pid`, which `new` reserves.
    pub(super) fn reserved<R: Runtime>(
        new: &Reservation<'_, R>,
        pid: Pid,
        bytes: Vec<u8>,
    ) -> PageCopy {
        PageCopy {
            owner: new.owner(pid),
            bytes,
        }
    }

    /// Replace the copy's contents by `bytes`.
    pub(super) fn replace(&mut self, bytes: Vec<u8>) {
        self.bytes = bytes;
    }

    #[cfg(any(test, feature = "testing"))]
    pub(super) fn owned_by(owner: u32, bytes: Vec<u8>) -> PageCopy {
        PageCopy { owner, bytes }
    }

    pub(super) fn into_bytes(mut self) -> Vec<u8> {
        storage::set_owner(&mut self.bytes, self.owner);
        self.bytes
    }
}

impl Deref for PageCopy {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl DerefMut for PageCopy {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.bytes
    }
}

impl Owned for PageCopy {
    fn owner(&self) -> u32 {
        self.owner
    }
}

/// A page of a heap kind, whatever its slot table holds.
#[derive(Clone, Copy, Debug)]
pub(super) struct Kinded<'g> {
    bytes: &'g [u8],
    owner: u32,
    arrangement: Arrangement,
}

impl<'g> Kinded<'g> {
    pub(super) fn of(page: &'g impl Owned) -> Option<Kinded<'g>> {
        arrangement(page).map(|arrangement| Kinded {
            bytes: page,
            owner: page.owner(),
            arrangement,
        })
    }

    pub(super) fn owner(self) -> u32 {
        self.owner
    }

    /// Returns the page's index in its heap's directory.
    pub(super) fn position(self) -> u32 {
        position(self.bytes)
    }

    /// Returns what is wrong with the page: its format byte, or else its slots.
    pub(super) fn problems(self) -> Vec<String> {
        let format = storage::format(self.bytes);
        if format != FORMAT {
            return vec![format!("names row format {format}")];
        }
        match self.arrangement {
            Arrangement::Fixed { .. } => fixed::check(self.bytes),
            Arrangement::Slotted => slotted::check(self.bytes),
        }
    }

    /// Returns the page as a heap page, or each thing wrong with it as
    /// [`Kinded::problems`] states it.
    pub(super) fn check(self) -> Result<HeapPage<'g>, Vec<String>> {
        let problems = self.problems();
        if !problems.is_empty() {
            return Err(problems);
        }
        self.framed()
            .map_err(|shape| vec![format!("is out of shape as {shape:?}")])
    }

    /// Returns the page as a heap page, or how it is out of shape: its format byte names another
    /// row format, or its slot table does not fit the page.
    pub(super) fn framed(self) -> Result<HeapPage<'g>, Shape> {
        if storage::format(self.bytes) != FORMAT {
            return Err(Shape::Format);
        }
        framed(self.bytes, self.arrangement)
            .then_some(HeapPage {
                bytes: self.bytes,
                owner: self.owner,
                arrangement: self.arrangement,
            })
            .ok_or(Shape::Frame)
    }
}

/// A heap page of either arrangement in the row format of heap pages whose slot table fits the
/// page: each version or chunk it names lies in the page and is at least a version header long.
/// [`Kinded::framed`] alone makes one from a page's bytes.
#[derive(Clone, Copy, Debug)]
pub(super) struct HeapPage<'g> {
    bytes: &'g [u8],
    owner: u32,
    arrangement: Arrangement,
}

impl Deref for HeapPage<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.bytes
    }
}

impl<'g> HeapPage<'g> {
    /// Returns `page` as a heap page of any owner.
    pub(super) fn any(page: &'g impl Owned) -> Option<HeapPage<'g>> {
        Kinded::of(page)?.framed().ok()
    }

    pub(super) fn owner(self) -> u32 {
        self.owner
    }

    pub(super) fn bytes(self) -> &'g [u8] {
        self.bytes
    }

    pub(super) fn to_copy(self) -> PageCopy {
        PageCopy {
            owner: self.owner,
            bytes: self.bytes.to_vec(),
        }
    }

    /// Returns what is wrong with the slots of the page.
    pub(super) fn check(self) -> Vec<String> {
        Kinded {
            bytes: self.bytes,
            owner: self.owner,
            arrangement: self.arrangement,
        }
        .problems()
    }

    pub(super) fn arrangement(self) -> Arrangement {
        self.arrangement
    }

    /// Returns the page's index in its heap's directory.
    pub(super) fn position(self) -> u32 {
        position(self.bytes)
    }

    /// Returns whether the page header's all-visible flag is set.
    pub(super) fn all_visible(self) -> bool {
        storage::flags(self.bytes) & ALL_VISIBLE != 0
    }

    /// Returns whether no slot of the page holds anything.
    pub(super) fn is_empty(self) -> bool {
        (0..self.slot_count()).all(|s| self.get(s) == Slot::Unused)
    }

    pub(super) fn slot_count(self) -> usize {
        match self.arrangement() {
            Arrangement::Fixed { .. } => fixed::count(self.bytes),
            Arrangement::Slotted => slotted::count(self.bytes),
        }
    }

    pub(super) fn get(self, slot: usize) -> Slot {
        match self.arrangement() {
            Arrangement::Fixed { .. } => fixed::get(self.bytes, slot),
            Arrangement::Slotted => slotted::get(self.bytes, slot),
        }
    }

    /// Returns the bytes free for new versions.
    pub(super) fn free(self) -> usize {
        match self.arrangement() {
            Arrangement::Fixed { .. } => fixed::free(self.bytes),
            Arrangement::Slotted => slotted::free(self.bytes),
        }
    }
}

/// A heap page, as [`HeapPage`], open to change.
#[derive(Debug)]
pub(super) struct HeapPageMut<'g> {
    bytes: &'g mut [u8],
    owner: u32,
    arrangement: Arrangement,
}

impl<'g> HeapPageMut<'g> {
    /// Returns `page` as a heap page of any owner, open to change.
    pub(super) fn any(page: &'g mut PageCopy) -> Option<HeapPageMut<'g>> {
        let owner = page.owner;
        let arrangement = HeapPage::any(&*page)?.arrangement;
        Some(HeapPageMut {
            bytes: &mut page.bytes,
            owner,
            arrangement,
        })
    }

    pub(super) fn view(&self) -> HeapPage<'_> {
        HeapPage {
            bytes: self.bytes,
            owner: self.owner,
            arrangement: self.arrangement,
        }
    }

    /// Returns the bytes `at`, a range of a version [`HeapPage::get`] returned.
    pub(super) fn version_mut(&mut self, at: Range<usize>) -> &mut [u8] {
        &mut self.bytes[at]
    }

    pub(super) fn set_all_visible(&mut self, on: bool) {
        let flags = storage::flags(self.bytes);
        let flags = if on {
            flags | ALL_VISIBLE
        } else {
            flags & !ALL_VISIBLE
        };
        self.bytes[PAGE_FLAGS..PAGE_FLAGS + 2].copy_from_slice(&flags.to_le_bytes());
    }

    pub(super) fn set_flags(&mut self, slot: usize, flags: Flags) {
        match self.view().arrangement() {
            Arrangement::Fixed { .. } => fixed::set_flags(self.bytes, slot, flags),
            Arrangement::Slotted => slotted::set_flags(self.bytes, slot, flags),
        }
    }

    /// Write `version` into a free slot. Returns the slot, or `None` if the page lacks the room.
    pub(super) fn insert(&mut self, version: &[u8], flags: Flags) -> Option<usize> {
        match self.view().arrangement() {
            Arrangement::Fixed { .. } => fixed::insert(self.bytes, version, flags),
            Arrangement::Slotted => slotted::insert(self.bytes, version, flags),
        }
    }

    /// Move a slotted page's tuples together at its end. A fixed-slot page is left as it is.
    pub(super) fn compact(&mut self) {
        if self.view().arrangement() == Arrangement::Slotted {
            slotted::compact(self.bytes);
        }
    }

    /// Empty slot `slot`, leaving it unused, dead or a redirect as `content` says.
    ///
    /// Panic if `content` is a version, or a dead slot or redirect on a fixed-slot page.
    pub(super) fn release(&mut self, slot: usize, content: &Slot) {
        let page = &mut *self.bytes;
        match (self.arrangement, content) {
            (Arrangement::Fixed { .. }, Slot::Unused) => fixed::release(page, slot),
            (Arrangement::Slotted, Slot::Unused) => slotted::release(page, slot, None),
            (Arrangement::Slotted, Slot::Dead) => {
                slotted::release(page, slot, Some(slotted::Content::Dead));
            }
            (Arrangement::Slotted, Slot::Redirect(to)) => {
                slotted::release(page, slot, Some(slotted::Content::Redirect(*to)));
            }
            (a, c) => panic!("a {a:?} page cannot release a slot to {c:?}"),
        }
    }
}

/// Returns each slot of `page` in order, `None` for a page of no heap kind or whose slot table does
/// not fit it.
#[cfg(any(test, feature = "testing"))]
pub fn slots_of(page: &[u8]) -> Option<Vec<Slot>> {
    Some(match arrangement(page).filter(|&a| framed(page, a))? {
        Arrangement::Fixed { .. } => (0..fixed::count(page))
            .map(|s| fixed::get(page, s))
            .collect(),
        Arrangement::Slotted => (0..slotted::count(page))
            .map(|s| slotted::get(page, s))
            .collect(),
    })
}

/// Returns whether the slot table of `page`, a page of `arrangement`, fits the page.
fn framed(page: &[u8], arrangement: Arrangement) -> bool {
    match arrangement {
        Arrangement::Fixed { .. } => fixed::framed(page),
        Arrangement::Slotted => slotted::framed(page),
    }
}

/// Returns the arrangement of a page of a heap kind, `None` for a page of another kind.
fn arrangement(page: &[u8]) -> Option<Arrangement> {
    match PageKind::from_u16(storage::kind(page))? {
        PageKind::HeapFixed => Some(Arrangement::Fixed {
            width: fixed::width(page),
        }),
        PageKind::HeapSlotted => Some(Arrangement::Slotted),
        _ => None,
    }
}

fn position(page: &[u8]) -> u32 {
    u32_at(page, POSITION)
}

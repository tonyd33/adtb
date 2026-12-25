use std::collections::{BTreeMap, BTreeSet};

use crate::runtime::Runtime;
use crate::storage::evidence::FileCopy;

pub(super) use self::owner::{Allocation, Hold};
use super::error::Damage;
use super::page::{self, FIRST_EDITABLE, HEADER_LEN, PageKind, Verdict};
use super::pager::{PageError, PageExclusive, Pager};
use super::record::{Edit, Record};
use super::recovery::Replaying;
use super::{Lsn, Pid};

/// What the allocation bitmap says of a page.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Bitmapped {
    Allocated,
    Free,
    /// Its bitmap page is refused.
    Unknown(PageError),
}

/// Unchanged runs shorter than this between two changed ones are logged as changed.
const MERGE_GAP: usize = 16;

/// Returns the edits that turn `old` into `new`.
pub(crate) fn diff(old: &[u8], new: &[u8]) -> Vec<Edit> {
    let mut edits: Vec<Edit> = Vec::new();
    let mut i = 0;
    while i < new.len() {
        i = first_difference(old, new, i);
        if i == new.len() {
            break;
        }
        let start = i;
        let mut end = i + 1;
        let mut j = end;
        while j < new.len() && j - end < MERGE_GAP {
            if old[j] != new[j] {
                end = j + 1;
            }
            j += 1;
        }
        edits.push(Edit {
            offset: start as u32,
            bytes: new[start..end].to_vec(),
        });
        i = end;
    }
    edits
}

/// The bytes compared at once.
const STRIDE: usize = 64;

/// Returns the first index from `i` where `old` and `new` differ, or `new.len()`.
fn first_difference(old: &[u8], new: &[u8], mut i: usize) -> usize {
    let word = |b: &[u8], at: usize| {
        u64::from_ne_bytes(b[at..at + 8].try_into().expect("the range is 8 bytes long"))
    };
    while i + STRIDE <= new.len() && old[i..i + STRIDE] == new[i..i + STRIDE] {
        i += STRIDE;
    }
    while i + 8 <= new.len() && word(old, i) == word(new, i) {
        i += 8;
    }
    while i < new.len() && old[i] == new[i] {
        i += 1;
    }
    i
}

impl<R: Runtime> PageExclusive<'_, R> {
    /// Change the page through `f` as [`PageExclusive::update`] does when `f` succeeds. Returns
    /// what `f` returns; on an error the page and the log are unchanged.
    pub fn try_update<T, E>(&mut self, f: impl FnOnce(&mut [u8]) -> Result<T, E>) -> Result<T, E> {
        let mut copy = self.to_vec();
        let made = f(&mut copy)?;
        let edits = diff(self, &copy);
        self.change(edits);
        Ok(made)
    }
}

impl<R: Runtime> Pager<R> {
    /// Run `f` with exclusive latches on `pids`, taken in page order, passing them in the order
    /// given.
    pub(crate) fn with_latched<'s, T>(
        &'s self,
        pids: &[Pid],
        f: impl FnOnce(&'s Self, &mut [&mut PageExclusive<'s, R>]) -> T,
    ) -> Result<T, PageError> {
        self.with_latched_by(pids, |pid| self.exclusive(pid), f)
    }

    /// Run `f` as [`Pager::with_latched`] does, taking each latch through `latch`.
    pub(crate) fn with_latched_by<'s, T>(
        &'s self,
        pids: &[Pid],
        latch: impl Fn(Pid) -> Result<PageExclusive<'s, R>, PageError>,
        f: impl FnOnce(&'s Self, &mut [&mut PageExclusive<'s, R>]) -> T,
    ) -> Result<T, PageError> {
        let distinct: BTreeSet<Pid> = pids.iter().copied().collect();
        assert_eq!(
            distinct.len(),
            pids.len(),
            "a page appears twice in one change"
        );
        assert!(
            pids.len() <= self.pool_frames(),
            "a change needs more frames than the pool has"
        );
        let mut held: BTreeMap<Pid, PageExclusive<'s, R>> = BTreeMap::new();
        for &pid in &distinct {
            held.insert(pid, latch(pid)?);
        }
        let mut ordered: Vec<PageExclusive<'s, R>> =
            pids.iter().map(|p| held.remove(p).unwrap()).collect();
        let mut refs: Vec<&mut PageExclusive<'s, R>> = ordered.iter_mut().collect();
        Ok(f(self, &mut refs))
    }

    /// Returns the number of pages one allocation bitmap page covers.
    fn bitmap_span(&self) -> u64 {
        ((self.page_size() - HEADER_LEN) * 8) as u64
    }

    /// Returns the bitmap page that covers group `g` of [`Self::bitmap_span`] pages.
    fn bitmap_page(&self, g: u64) -> Pid {
        Pid::from_raw((g * self.bitmap_span()).max(Pid::FIRST_DATA.get()))
    }

    /// Returns whether `pid` is an allocation bitmap page.
    pub(crate) fn is_bitmap_page(&self, pid: Pid) -> bool {
        pid == self.bitmap_page(pid.get() / self.bitmap_span())
    }

    /// Count every group the file reaches into as started. Returns the pages the file holds.
    ///
    /// Preconditions: recovery has written every page the log holds.
    pub(super) fn count_file_groups(&self, replaying: &Replaying) -> u64 {
        let pages = self.file_pages();
        let group = pages.saturating_sub(1) / self.bitmap_span();
        self.allocation().replayed_through(replaying, group + 1);
        pages
    }

    /// Refuse each page the allocation bitmap marks allocated past the end of the file, the first
    /// bitmap page when the file ends before it, the last bitmap page the file holds when that
    /// holds no bitmap, and each later bitmap page with an expected LSN as a blank copy of it.
    ///
    /// Preconditions: recovery has written every page the log holds and armed the read-in gate,
    /// and the file holds `pages`.
    pub(crate) fn refuse_cut_pages(&self, pages: u64) {
        let span = self.bitmap_span();
        let group = pages.saturating_sub(1) / span;
        self.refuse_cut_group(pages, group);
        let end = self.evidence().expected_end();
        let later = (group + 1..).map(|g| self.bitmap_page(g));
        for map in later.take_while(|m| m.get() < end) {
            let blank = FileCopy {
                lsn: Lsn::MIN,
                verdict: Verdict::Blank,
            };
            if let Some(damage) = self.judge(map, blank).refused() {
                self.damage(map, damage);
            }
        }
    }

    fn refuse_cut_group(&self, pages: u64, group: u64) {
        let map = self.bitmap_page(group);
        if map.get() >= pages {
            self.damage(map, Damage::Checksum);
            return;
        }
        let Ok(bits) = self.read_map(group).map(|map| map.bits()) else {
            return;
        };
        for pid in bits.allocated().filter(|pid| pid.get() >= pages) {
            self.damage(pid, Damage::Checksum);
        }
    }

    /// Allocate a free page, set its header to `format`, `kind` and `owner`, and zero its contents.
    ///
    /// Fail, allocating nothing, if an allocation bitmap page it reads is damaged.
    ///
    /// Postconditions:
    ///
    /// - The page was free, and is now marked allocated in the same batch that formats it.
    pub fn allocate(&self, format: u16, kind: PageKind, owner: u32) -> Result<Pid, PageError> {
        let mut new = self.reserve();
        let pid = new.page(format, kind, owner)?;
        self.update_with(new, &[pid], |_| {})?;
        Ok(pid)
    }

    /// Returns an empty reservation of free pages, for one [`Pager::update_with`] to allocate.
    pub fn reserve(&self) -> Reservation<'_, R> {
        Reservation {
            pager: self,
            pages: Vec::new(),
            freed: Vec::new(),
            past_unreadable: false,
        }
    }

    /// Returns a free page no allocator or reservation holds, held as reserved. A page the device
    /// could not read is skipped, and so is the group of a bitmap page it could not read when
    /// `past_unreadable`, the next search starting from the lowest group searched.
    fn hold_free_page(&self, past_unreadable: bool) -> Result<Pid, PageError> {
        let mut state = self.allocation().lock(self.rt());
        let (from, mut g) = (state.group(), state.group());
        loop {
            let (map, bits) = match self.read_map(g) {
                Ok(map) => (map.pid(), map.bits()),
                Err(e) if past_unreadable && e.damage == Damage::Unreadable => {
                    g += 1;
                    continue;
                }
                Err(e) => return Err(e),
            };
            let taken = |pid: Pid| {
                pid < Pid::FIRST_DATA
                    || pid == map
                    || state.is_held(pid)
                    || self.evidence().read_failed(pid)
            };
            let Some(pid) = bits.free().find(|&p| !taken(p)) else {
                g += 1;
                continue;
            };
            state.hold(if past_unreadable { from } else { g }, pid);
            return Ok(pid);
        }
    }

    /// Apply `changes` to their pages and log them, every page or none.
    ///
    /// Returns the LSN of the last record logged. Fails, changing nothing, if a page is damaged.
    ///
    /// Panic if a page appears twice, if the pool cannot hold every page at once, or if an
    /// edit writes the page's LSN or checksum or past its end.
    #[cfg(any(test, feature = "testing"))]
    pub fn change(&self, changes: &[(Pid, Vec<Edit>)]) -> Result<Lsn, PageError> {
        let pids: Vec<Pid> = changes.iter().map(|(p, _)| *p).collect();
        let edits: Vec<Vec<Edit>> = changes.iter().map(|(_, e)| e.clone()).collect();
        self.with_latched(&pids, |pager, guards| pager.apply(guards, edits, None))
    }

    /// Modify `pids` together through `f`, which sees a copy of every page at once, and log what
    /// changed.
    ///
    /// Returns the LSN of the last record logged. Fails, calling nothing, if a page is damaged.
    ///
    /// Panic if `f` changes a page's LSN or checksum, or as [`Pager::change`] does.
    pub fn update<F>(&self, pids: &[Pid], f: F) -> Result<Lsn, PageError>
    where
        F: FnOnce(&mut [&mut [u8]]),
    {
        self.with_latched(pids, |pager, guards| {
            let edits = edits_by(guards.iter().map(|g| &***g), f);
            pager.apply(guards, edits, None)
        })
    }

    /// Change several pages under their exclusive latches through `f`, which sees a copy of
    /// each, logging every record in one batch.
    pub fn update_all<F>(&self, guards: &mut [&mut PageExclusive<'_, R>], f: F) -> Lsn
    where
        F: FnOnce(&mut [&mut [u8]]),
    {
        let edits = edits_by(guards.iter().map(|g| &***g), f);
        self.apply(guards, edits, None)
    }

    /// Change several pages under their exclusive latches through `f`, as
    /// [`Pager::update_all`] does, and log the commit record of transaction `xid` after the page
    /// records, in the same batch.
    ///
    /// Returns the LSN of the commit record.
    #[cfg(test)]
    pub fn commit_all<F>(&self, xid: u64, guards: &mut [&mut PageExclusive<'_, R>], f: F) -> Lsn
    where
        F: FnOnce(&mut [&mut [u8]]),
    {
        let edits = edits_by(guards.iter().map(|g| &***g), f);
        self.apply(guards, edits, Some(self.commit_record(xid)))
    }

    /// Change `pids` through `f` as [`Pager::update`] does, allocating every page of `new` in the
    /// same batch: each is marked in the allocation bitmap and formatted, header set and contents
    /// zero, before `f` sees it.
    ///
    /// Returns the LSN of the last record.
    ///
    /// Errors:
    /// - A page is damaged, allocating and changing nothing.
    ///
    /// Panics:
    /// - A page of `new` is missing from `pids`.
    pub fn update_with<F>(
        &self,
        new: Reservation<'_, R>,
        pids: &[Pid],
        f: F,
    ) -> Result<Lsn, PageError>
    where
        F: FnOnce(&mut [&mut [u8]]),
    {
        for r in &new.pages {
            assert!(
                pids.contains(&r.pid),
                "reserved {:?} is not among the pages changed",
                r.pid
            );
        }
        self.update_with_tail(new, pids, f, None)
    }

    /// Change `pids` as [`Pager::update_with`] does, logging `tail` after them in the same batch.
    pub(crate) fn update_with_tail<F>(
        &self,
        new: Reservation<'_, R>,
        pids: &[Pid],
        f: F,
        tail: Option<Record>,
    ) -> Result<Lsn, PageError>
    where
        F: FnOnce(&mut [&mut [u8]]),
    {
        let mut f = Some(f);
        let mut tail = Some(tail);
        let latch = |pid| match new.pages.iter().any(|r| r.pid == pid) {
            true => Ok(new.latch(pid)),
            false => self.exclusive(pid),
        };
        self.with_latched_by(pids, latch, |pager, guards| {
            pager.allocating(&new, guards, f.take().unwrap(), tail.take().unwrap())
        })?
    }

    /// Change the pages under `guards` through `f` as [`Pager::update_all`] does, allocating every
    /// page of `new` in the same batch as [`Pager::update_with`] does.
    ///
    /// Panics:
    /// - A page of `new` has no guard among `guards`.
    pub fn update_all_with<'p, F>(
        &'p self,
        new: Reservation<'_, R>,
        guards: &mut [&mut PageExclusive<'p, R>],
        f: F,
    ) -> Result<Lsn, PageError>
    where
        F: FnOnce(&mut [&mut [u8]]),
    {
        for r in &new.pages {
            assert!(
                guards.iter().any(|g| g.pid() == r.pid),
                "reserved {:?} is not among the pages changed",
                r.pid
            );
        }
        self.allocating(&new, guards, f, None)
    }

    /// Mark and format the pages of `new`, apply `f` to the pages under `guards`, and log all of
    /// it in one batch.
    fn allocating<'p, F>(
        &'p self,
        new: &Reservation<'_, R>,
        guards: &mut [&mut PageExclusive<'p, R>],
        f: F,
        tail: Option<Record>,
    ) -> Result<Lsn, PageError>
    where
        F: FnOnce(&mut [&mut [u8]]),
    {
        let span = self.bitmap_span();
        let mut state = self.allocation().lock(self.rt());
        let mut groups: Vec<u64> = new
            .pages
            .iter()
            .map(|r| r.pid.get() / span)
            .chain(new.freed.iter().map(|p| p.get() / span))
            .collect();
        groups.sort_unstable();
        groups.dedup();
        let mut maps = Vec::new();
        for &g in &groups {
            maps.push(self.latch_map(g)?);
        }
        let mut copies: Vec<Vec<u8>> = guards.iter().map(|g| g.to_vec()).collect();
        for (copy, g) in copies.iter_mut().zip(guards.iter()) {
            if let Some(r) = new.pages.iter().find(|r| r.pid == g.pid()) {
                copy[FIRST_EDITABLE..HEADER_LEN]
                    .copy_from_slice(&page::header_edit(r.format, r.kind, r.owner, 0));
                copy[HEADER_LEN..].fill(0);
            }
        }
        let mut views: Vec<&mut [u8]> = copies.iter_mut().map(Vec::as_mut_slice).collect();
        f(&mut views);
        let mut edits: Vec<Vec<Edit>> = guards
            .iter()
            .zip(&copies)
            .map(|(g, new)| diff(g, new))
            .collect();
        for (map, &g) in maps.iter().zip(&groups) {
            let owned = new
                .pages
                .iter()
                .map(|r| r.pid)
                .filter(|p| p.get() / span == g);
            let freed = || new.freed.iter().copied().filter(|p| p.get() / span == g);
            edits.push(map.changed(owned, freed()));
            if freed().next().is_some() {
                state.lower_group(g);
            }
        }
        let mut all: Vec<&mut PageExclusive<'p, R>> = Vec::new();
        for g in guards.iter_mut() {
            all.push(g);
        }
        for m in &mut maps {
            all.push(m.latch());
        }
        let lsn = self.apply_freeing(&mut all, edits, Some(new), &mut [], tail);
        state.committed(new.allocated(), groups.last().map(|g| g + 1));
        Ok(lsn)
    }

    /// Mark `pid` free. Its contents stay until it is allocated again.
    ///
    /// Preconditions: nothing refers to `pid`, and it is allocated.
    pub fn free(&self, pid: Pid) -> Result<Lsn, PageError> {
        let mut new = self.reserve();
        new.free(pid);
        self.update_with(new, &[], |_| {})
    }

    /// Returns what the allocation bitmap says of `pid`.
    pub(crate) fn bitmapped(&self, pid: Pid) -> Bitmapped {
        let span = self.bitmap_span();
        let map = self.bitmap_page(pid.get() / span);
        if pid == map || pid < Pid::FIRST_DATA {
            return Bitmapped::Allocated;
        }
        match self.read_map(pid.get() / span) {
            Ok(page) if !page.is_formatted() || !page.is_set(pid) => Bitmapped::Free,
            Ok(_) => Bitmapped::Allocated,
            Err(e) => Bitmapped::Unknown(e),
        }
    }

    /// Enter that the frame of `pid`, read in now from a copy below its expected LSN, is
    /// unchained when the allocation bitmap calls the page free. Returns whether it does.
    pub(super) fn admit_unchained(&self, pid: Pid) -> bool {
        let free = self.bitmapped(pid) == Bitmapped::Free;
        if free {
            self.dirty_table().read_unchained(pid);
        }
        free
    }

    /// Returns every page the allocation bitmap marks allocated, in order, leaving out the pages
    /// the pager owns itself: the file header copies, the bitmap's pages, the quarantine marks'
    /// page, the damage list's pages and the page LSN map's pages.
    ///
    /// Fail if an allocation bitmap page or a map page is refused.
    pub fn allocated(&self) -> Result<Vec<Pid>, PageError> {
        let marks = self.quarantine_page();
        let lists = self.evidence().list_pages();
        let mut out = Vec::new();
        for g in 0.. {
            let page = self.read_map(g)?;
            if !page.is_formatted() {
                break;
            }
            let bitmap = page.pid();
            out.extend(
                (page.allocated()).filter(|&p| p != bitmap && p != marks && p >= Pid::FIRST_DATA),
            );
        }
        // A list page allocated after the first read is named or moving by the second, and one
        // freed before the second was named or replaced at the first.
        let lists_after = self.evidence().list_pages();
        // A map page is linked in the batch that allocates it and never freed, so the map read now
        // names each one a bitmap page read before shows.
        let map = self.map_pages()?;
        out.retain(|p| !lists.contains(p) && !lists_after.contains(p) && !map.contains(p));
        Ok(out)
    }
}

/// Free pages held for one [`Pager::update_with`] or [`Pager::update_all_with`], which marks
/// them allocated, and allocated pages it frees. Dropping the reservation unused gives the free
/// pages back and frees nothing; nothing was logged.
pub struct Reservation<'a, R: Runtime> {
    pager: &'a Pager<R>,
    pages: Vec<Reserved>,
    freed: Vec<Pid>,
    past_unreadable: bool,
}

#[derive(Debug)]
struct Reserved {
    pid: Pid,
    format: u16,
    kind: PageKind,
    owner: u32,
}

impl<R: Runtime> std::fmt::Debug for Reservation<'_, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reservation")
            .field("pages", &self.pages)
            .field("freed", &self.freed)
            .finish()
    }
}

impl<'a, R: Runtime> Reservation<'a, R> {
    /// Returns this reservation holding each later page past every bitmap group whose bitmap page
    /// the device cannot read, growing the file when no other group has a free page.
    pub(super) fn past_unreadable(mut self) -> Self {
        self.past_unreadable = true;
        self
    }

    /// Hold a free page, to be formatted with `format`, `kind` and `owner` when allocated.
    ///
    /// Errors:
    /// - An allocation bitmap page is damaged.
    pub fn page(&mut self, format: u16, kind: PageKind, owner: u32) -> Result<Pid, PageError> {
        let pid = self.pager.hold_free_page(self.past_unreadable)?;
        self.pages.push(Reserved {
            pid,
            format,
            kind,
            owner,
        });
        Ok(pid)
    }

    /// Free `pid` in the update this reservation is given to. Its contents stay until it is
    /// allocated again.
    ///
    /// Preconditions: `pid` is allocated, and nothing refers to it once the update is applied.
    ///
    /// Panics:
    /// - `pid` is a file header or allocation bitmap page.
    pub fn free(&mut self, pid: Pid) {
        let g = pid.get() / self.pager.bitmap_span();
        assert!(
            pid != self.pager.bitmap_page(g) && pid >= Pid::FIRST_DATA,
            "{pid:?} is not an allocatable page"
        );
        self.freed.push(pid);
    }

    /// Returns the exclusive latch on `pid`, read without the file as [`Reservation::image`]
    /// formats it when not resident. Latch a page reserved here only this way.
    ///
    /// Postconditions, which allocation relies on:
    /// - Only this latch gives a page a blank frame. A reader other than the reservation meets
    ///   the page as any free page, and waits on this latch while it is held.
    /// - The allocation that commits `pid` logs its first change as an unchained full-page
    ///   image, so nothing of the free page's contents or evidence judges the new page.
    ///
    /// Panic if `pid` is not reserved here.
    pub fn latch(&self, pid: Pid) -> PageExclusive<'a, R> {
        let r = self.reserved(pid);
        let header = page::header_edit(r.format, r.kind, r.owner, 0);
        self.pager.latch_blank(pid, &header)
    }

    /// Returns the owner allocation formats `pid` with.
    ///
    /// Panic if `pid` is not reserved here.
    pub fn owner(&self, pid: Pid) -> u32 {
        self.reserved(pid).owner
    }

    /// Returns the pages this reservation allocates.
    pub(super) fn allocated(&self) -> impl Iterator<Item = Pid> + '_ {
        self.pages.iter().map(|r| r.pid)
    }

    /// Returns the pages this reservation frees.
    pub(super) fn freed(&self) -> &[Pid] {
        &self.freed
    }

    fn reserved(&self, pid: Pid) -> &Reserved {
        self.pages
            .iter()
            .find(|r| r.pid == pid)
            .unwrap_or_else(|| panic!("{pid:?} is not reserved here"))
    }

    /// Returns the contents of page `pid` as allocation will format it, from offset
    /// [`FIRST_EDITABLE`].
    ///
    /// Panics:
    /// - `pid` is not reserved here.
    pub fn image(&self, pid: Pid) -> Vec<u8> {
        let r = self.reserved(pid);
        let mut out = vec![0; self.pager.page_size()];
        out[FIRST_EDITABLE..HEADER_LEN]
            .copy_from_slice(&page::header_edit(r.format, r.kind, r.owner, 0));
        out
    }
}

impl<R: Runtime> Drop for Reservation<'_, R> {
    fn drop(&mut self) {
        let mut state = self.pager.allocation().lock(self.pager.rt());
        for r in &self.pages {
            state.release(r.pid, Hold::Reservation);
        }
    }
}

mod gate {
    use std::ops::Deref;

    use crate::runtime::Runtime;
    use crate::storage::Pid;
    use crate::storage::error::Shape;
    use crate::storage::page::{self, FIRST_EDITABLE, HEADER_LEN, PageKind};
    use crate::storage::pager::{PageError, PageExclusive, PageShared, Pager};
    use crate::storage::record::Edit;

    /// The bitmap page of one group under a latch, judged sound under it: a bitmap page, or blank
    /// in a group no batch has started. Only [`Pager::read_map`] and [`Pager::latch_map`] make one.
    pub(super) struct SoundMap<G> {
        page: G,
        pid: Pid,
        first: u64,
    }

    /// A copy of the bits of a [`SoundMap`], taken under its latch.
    pub(super) struct Bits {
        bits: Vec<u8>,
        first: u64,
    }

    /// Returns each page of the group from `first` that `bits` marks allocated, or free when not
    /// `allocated`, in order.
    fn marked(bits: &[u8], first: u64, allocated: bool) -> impl Iterator<Item = Pid> + '_ {
        let none = if allocated { 0 } else { u8::MAX };
        (bits.iter().zip((first..).step_by(8)))
            .filter(move |&(&byte, _)| byte != none)
            .flat_map(move |(&byte, at)| {
                (0..8)
                    .filter(move |i| (byte >> i & 1 == 1) == allocated)
                    .map(move |i| Pid::from_raw(at + i))
            })
    }

    impl Bits {
        /// Returns each page the bitmap marks allocated, in order.
        pub(super) fn allocated(&self) -> impl Iterator<Item = Pid> + '_ {
            marked(&self.bits, self.first, true)
        }

        /// Returns each page the bitmap marks free, in order.
        pub(super) fn free(&self) -> impl Iterator<Item = Pid> + '_ {
            marked(&self.bits, self.first, false)
        }
    }

    impl<G: Deref<Target = [u8]>> SoundMap<G> {
        pub(super) fn pid(&self) -> Pid {
            self.pid
        }

        /// Returns whether the page holds a bitmap, `false` for a blank page of a group no batch
        /// has started, which marks every page free.
        pub(super) fn is_formatted(&self) -> bool {
            page::kind(&self.page) == PageKind::AllocationBitmap as u16
        }

        /// Returns whether the bitmap marks `pid`, a page of its group, allocated.
        pub(super) fn is_set(&self, pid: Pid) -> bool {
            let i = pid.get() - self.first;
            self.page[HEADER_LEN..][(i / 8) as usize] >> (i % 8) & 1 == 1
        }

        /// Returns each page the bitmap marks allocated, in order.
        pub(super) fn allocated(&self) -> impl Iterator<Item = Pid> + '_ {
            marked(&self.page[HEADER_LEN..], self.first, true)
        }

        pub(super) fn bits(&self) -> Bits {
            Bits {
                bits: self.page[HEADER_LEN..].to_vec(),
                first: self.first,
            }
        }
    }

    impl<'p, R: Runtime> SoundMap<PageExclusive<'p, R>> {
        /// Returns the edits that format the page as a bitmap page, mark the page itself and
        /// `allocated` allocated, and mark `freed` free.
        ///
        /// Panic if a page of `freed` is not marked allocated.
        pub(super) fn changed(
            &self,
            allocated: impl Iterator<Item = Pid>,
            freed: impl Iterator<Item = Pid>,
        ) -> Vec<Edit> {
            let mut bits = self.page.to_vec();
            bits[FIRST_EDITABLE..HEADER_LEN].copy_from_slice(&page::header_edit(
                1,
                PageKind::AllocationBitmap,
                0,
                0,
            ));
            for p in std::iter::once(self.pid).chain(allocated) {
                let i = (p.get() - self.first) as usize;
                bits[HEADER_LEN + i / 8] |= 1 << (i % 8);
            }
            for p in freed {
                let i = (p.get() - self.first) as usize;
                let byte = &mut bits[HEADER_LEN + i / 8];
                assert!(*byte >> (i % 8) & 1 == 1, "{p:?} is not allocated");
                *byte &= !(1 << (i % 8));
            }
            super::diff(&self.page, &bits)
        }

        pub(super) fn latch(&mut self) -> &mut PageExclusive<'p, R> {
            &mut self.page
        }
    }

    impl<R: Runtime> Pager<R> {
        /// Returns how `page` is out of shape as the bitmap page of group `g`: neither a bitmap
        /// page nor blank in a group no batch has started.
        fn bitmap_fault(&self, page: &[u8], g: u64) -> Option<Shape> {
            let sound = page::kind(page) == PageKind::AllocationBitmap as u16
                || g >= self.allocation().started() && page::blank(page);
            (!sound).then(|| page::kind_fault(page))
        }

        /// Returns `page`, latched as the bitmap page of group `g`, as sound, or with how it is
        /// out of shape.
        fn judged<G: Deref<Target = [u8]>>(
            &self,
            page: G,
            g: u64,
        ) -> Result<SoundMap<G>, (G, Shape)> {
            match self.bitmap_fault(&page, g) {
                Some(shape) => Err((page, shape)),
                None => Ok(SoundMap {
                    page,
                    pid: self.bitmap_page(g),
                    first: g * self.bitmap_span(),
                }),
            }
        }

        /// Returns the bitmap page of group `g` under a shared latch. Refuses it, from then on,
        /// when the group was started and the page holds no bitmap under its exclusive latch.
        pub(super) fn read_map(&self, g: u64) -> Result<SoundMap<PageShared<'_>>, PageError> {
            let map = self.bitmap_page(g);
            loop {
                let page = self.read(map)?;
                match self.judged(page, g) {
                    Ok(sound) => return Ok(sound),
                    Err((page, _)) => drop(page),
                }
                if let Some(e) = self.refuse_if(map, |p| self.bitmap_fault(p, g)) {
                    return Err(e);
                }
            }
        }

        /// Returns the bitmap page of group `g` under its exclusive latch, refusing it under that
        /// latch when the group was started and the page holds no bitmap.
        pub(super) fn latch_map(
            &self,
            g: u64,
        ) -> Result<SoundMap<PageExclusive<'_, R>>, PageError> {
            let page = self.exclusive(self.bitmap_page(g))?;
            self.judged(page, g)
                .map_err(|(page, shape)| page.refuse(shape))
        }
    }
}

mod owner {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};

    use adtb_sys::lock::{Lock, LockGuard};

    use crate::runtime::Runtime;
    use crate::storage::Pid;
    use crate::storage::recovery::Replaying;

    /// What allocators share: under the allocation lock, the lowest bitmap group that may have a
    /// free page and the free pages held; beside it, the bitmap groups a batch has started.
    ///
    /// The allocation lock is held across the search for a free page, which latches and may read
    /// in a bitmap page, and across marking pages allocated, which applies the batch. A holder of
    /// a reserved page's latch takes it to latch the page blank or end that latch.
    ///
    /// Invariants:
    ///
    /// - A free page is held while its reservation or a blank latch of it lives, and released
    ///   once neither does.
    /// - The started count only rises. A batch counts its groups only once it is in the log and
    ///   while their bitmap pages are latched, so a checkpoint that captures a lower count finds
    ///   those pages dirty and its redo point covers the batch.
    #[derive(Debug)]
    pub(in crate::storage) struct Allocation {
        state: Lock<State>,
        started: AtomicU64,
    }

    #[derive(Debug, Default)]
    struct State {
        group: u64,
        held: BTreeMap<Pid, Holds>,
    }

    /// What holds a free page.
    #[derive(Debug, Default)]
    struct Holds {
        reservation: bool,
        blank: bool,
    }

    /// One holder of a free page.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(in crate::storage) enum Hold {
        /// The reservation holding it, until the reservation drops.
        Reservation,
        /// The blank latch of it, until an allocation of it commits or the latch drops.
        Blank,
    }

    /// The allocation lock, held.
    pub(in crate::storage) struct AllocGuard<'a> {
        owner: &'a Allocation,
        state: LockGuard<'a, State>,
    }

    impl Allocation {
        /// Returns the state of a file whose header counts `started` groups, holding no page.
        pub(in crate::storage) fn new(started: u64) -> Allocation {
            Allocation {
                state: Lock::ranked(crate::ranks::ALLOCATION, State::default()),
                started: AtomicU64::new(started),
            }
        }

        pub(in crate::storage) fn lock<R: Runtime>(&self, rt: &R) -> AllocGuard<'_> {
            AllocGuard {
                owner: self,
                state: self.state.lock(rt),
            }
        }

        /// Returns the bitmap groups a batch has started, without the allocation lock.
        pub(in crate::storage) fn started(&self) -> u64 {
            self.started.load(Ordering::Acquire)
        }

        /// Count every group below `groups` as started, as recovery found the file.
        pub(in crate::storage) fn replayed_through(&self, _: &Replaying, groups: u64) {
            self.started.fetch_max(groups, Ordering::Release);
        }
    }

    impl AllocGuard<'_> {
        /// Returns the lowest bitmap group that may have a free page.
        pub(in crate::storage) fn group(&self) -> u64 {
            self.state.group
        }

        /// Returns whether a reservation or a blank latch holds `pid`.
        pub(in crate::storage) fn is_held(&self, pid: Pid) -> bool {
            self.state.held.contains_key(&pid)
        }

        /// Returns whether a blank latch holds `pid`.
        pub(in crate::storage) fn is_blank(&self, pid: Pid) -> bool {
            self.state.held.get(&pid).is_some_and(|h| h.blank)
        }

        /// Hold `pid`, a free page of group `g`, for a reservation, and search from `g` next.
        pub(in crate::storage) fn hold(&mut self, g: u64, pid: Pid) {
            self.state.group = g;
            let holds = self.state.held.entry(pid).or_default();
            holds.reservation = true;
        }

        /// Search from group `g` next when it is lower: a batch freed a page in it.
        pub(in crate::storage) fn lower_group(&mut self, g: u64) {
            self.state.group = self.state.group.min(g);
        }

        /// Hold `pid` by its blank latch too.
        ///
        /// Panic if no reservation holds `pid`.
        pub(in crate::storage) fn blank(&mut self, pid: Pid) {
            let holds = self.state.held.get_mut(&pid);
            let holds = holds.filter(|h| h.reservation);
            holds.expect("only a reserved page is latched blank").blank = true;
        }

        /// Stop holding `pid` by `hold`, releasing it once nothing holds it.
        pub(in crate::storage) fn release(&mut self, pid: Pid, hold: Hold) {
            let Some(holds) = self.state.held.get_mut(&pid) else {
                return;
            };
            match hold {
                Hold::Reservation => holds.reservation = false,
                Hold::Blank => holds.blank = false,
            }
            if !holds.reservation && !holds.blank {
                self.state.held.remove(&pid);
            }
        }

        /// End the blank latches of `allocated`, which a logged batch allocated, and count every
        /// group below `started` as started.
        ///
        /// Preconditions: the batch is in the log and the caller latches the bitmap page of each
        /// group it allocated in or freed from.
        pub(in crate::storage) fn committed(
            &mut self,
            allocated: impl Iterator<Item = Pid>,
            started: Option<u64>,
        ) {
            for pid in allocated {
                self.release(pid, Hold::Blank);
            }
            if let Some(started) = started {
                self.owner.started.fetch_max(started, Ordering::Release);
            }
        }
    }
}

/// Returns the edits `f` makes to copies of `pages`.
pub(super) fn edits_by<'p, F>(pages: impl Iterator<Item = &'p [u8]>, f: F) -> Vec<Vec<Edit>>
where
    F: FnOnce(&mut [&mut [u8]]),
{
    let originals: Vec<&[u8]> = pages.collect();
    let mut copies: Vec<Vec<u8>> = originals.iter().map(|p| p.to_vec()).collect();
    let mut views: Vec<&mut [u8]> = copies.iter_mut().map(Vec::as_mut_slice).collect();
    f(&mut views);
    originals
        .iter()
        .zip(&copies)
        .map(|(old, new)| diff(old, new))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::Allocation;
    use crate::storage::recovery::replaying_for_test;
    use crate::storage::tests::Bed;

    #[test]
    fn the_started_count_never_falls() {
        let rt = Bed::new("alloc-started").rt();
        let alloc = Allocation::new(4);
        alloc.lock(&rt).committed(std::iter::empty(), None);
        assert_eq!(4, alloc.started());
        alloc.lock(&rt).committed(std::iter::empty(), Some(7));
        assert_eq!(7, alloc.started());
        alloc.lock(&rt).committed(std::iter::empty(), Some(3));
        assert_eq!(7, alloc.started());
        alloc.replayed_through(&replaying_for_test(), 5);
        assert_eq!(7, alloc.started());
        alloc.replayed_through(&replaying_for_test(), 9);
        assert_eq!(9, alloc.started());
    }
}

//! The page LSN map: the last LSN of each page whose records the log no longer holds, in a radix
//! tree of `height` levels. A leaf holds one LSN per page; an interior page holds, for each
//! child, its pid and the least LSN it may have. A zero word holds nothing.

use std::collections::{BTreeMap, BTreeSet};

use crate::runtime::Runtime;

use super::block::{LogImage, LogSource, Mode, scan};
use super::error::Damage;
use super::page::{self, HEADER_LEN, PageKind};
use super::pager::{PageError, Pager};
use super::record::{MapRoot, Record};
use super::recovery::Replaying;
use super::{Lsn, Pid};

const FORMAT: u16 = 1;

/// A visit of a map page: its pid, bytes, level and the first page it covers.
type Visit<'v> = dyn FnMut(Pid, &[u8], u32, u64) + 'v;

/// The page LSN map's root, `None` while the file has no map, and the pages known to be its own:
/// the roots it had, each page the open's read of the map reached and each child those pages
/// name, and each page made for it since.
#[derive(Default)]
pub(super) struct Mapped {
    root: Option<MapRoot>,
    pages: BTreeSet<Pid>,
}

impl Mapped {
    pub(super) fn root(&self) -> Option<MapRoot> {
        self.root
    }

    /// Make `root` the map's root, keeping its page as the map's.
    pub(super) fn rooted(&mut self, root: MapRoot) {
        self.pages.insert(root.root);
        self.root = Some(root);
    }

    /// Make `lsn` the root's LSN when `pid` is the root.
    pub(super) fn changed(&mut self, pid: Pid, lsn: Lsn) {
        if let Some(map) = self.root.as_mut()
            && map.root == pid
        {
            map.lsn = lsn;
        }
    }
}

fn word(page: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(
        page[HEADER_LEN + 8 * i..HEADER_LEN + 8 * i + 8]
            .try_into()
            .unwrap(),
    )
}

fn set_word(page: &mut [u8], i: usize, v: u64) {
    page[HEADER_LEN + 8 * i..HEADER_LEN + 8 * i + 8].copy_from_slice(&v.to_le_bytes());
}

impl<R: Runtime> Pager<R> {
    /// Returns the page LSN map's root, `None` while the file has no map.
    pub(super) fn map_root(&self) -> Option<MapRoot> {
        self.mapped(|m| m.root)
    }

    /// Make `map` the page LSN map's root, as recovery found it.
    pub(super) fn recover_map_root(&self, _: &Replaying, map: Option<MapRoot>) {
        self.mapped(|m| match map {
            Some(root) => m.rooted(root),
            None => m.root = None,
        });
    }

    fn per_leaf(&self) -> u64 {
        ((self.page_size() - HEADER_LEN) / 8) as u64
    }

    fn fanout(&self) -> u64 {
        ((self.page_size() - HEADER_LEN) / 16) as u64
    }

    /// Returns the number of pages a map page at `level` covers, saturating.
    fn reach(&self, level: u32) -> u64 {
        self.per_leaf()
            .saturating_mul(self.fanout().saturating_pow(level - 1))
    }

    /// Returns the bytes of map page `pid`. Refuse it, marking nothing, when it fails its
    /// checksum, is no map page, its LSN is below `expected`, the LSN its parent gives it, or it
    /// cannot be read.
    fn map_page(&self, pid: Pid, expected: Lsn) -> Result<Vec<u8>, PageError> {
        let misfit =
            |p: &[u8]| (page::kind(p) != PageKind::LsnMap as u16).then(|| page::kind_fault(p));
        loop {
            let page = self.read(pid)?.to_vec();
            if misfit(&page).is_some() {
                if let Some(e) = self.refuse_if(pid, |p| misfit(p)) {
                    return Err(e);
                }
                continue;
            }
            if page::lsn(&page) < expected {
                let found = page::lsn(&page);
                return Err(self.damage(pid, Damage::Stale { expected, found }));
            }
            return Ok(page);
        }
    }

    /// Check the map's root against the LSN the checkpoint or the last fold gave it.
    ///
    /// Fail with the root's refusal.
    pub(super) fn check_map(&self) -> Result<(), PageError> {
        match self.map_root() {
            Some(m) => self.map_page(m.root, m.lsn).map(drop),
            None => Ok(()),
        }
    }

    /// Returns whether `pid` is a page of the map, as [`Mapped`] knows them, reading no page.
    pub(super) fn holds_map_page(&self, pid: Pid) -> bool {
        self.mapped(|m| m.pages.contains(&pid))
    }

    /// Returns every page of the map. Fail with the first map page refused.
    pub fn map_pages(&self) -> Result<Vec<Pid>, PageError> {
        let mut out = Vec::new();
        self.walk(false, &mut |pid, _, _, _| out.push(pid))?;
        Ok(out)
    }

    /// Returns the map's entry of every page it covers, by pid, zero for none, keeping each page
    /// read and each child an interior page read names as the map's. Read on past a refused map
    /// page to the rest of the map, failing with the first refused.
    pub(crate) fn map_entries(&self) -> Result<Vec<Lsn>, PageError> {
        let mut out = Vec::new();
        let mut pages = BTreeSet::new();
        let per_leaf = self.per_leaf() as usize;
        let fanout = self.fanout() as usize;
        let read = self.walk(true, &mut |pid, page, level, base| {
            pages.insert(pid);
            if level > 1 {
                let children = (0..fanout).map(|slot| Pid(word(page, 2 * slot)));
                pages.extend(children.filter(|&c| c != Pid(0)));
            } else {
                let base = base as usize;
                out.resize(out.len().max(base + per_leaf), Lsn(0));
                for i in 0..per_leaf {
                    out[base + i] = Lsn(word(page, i));
                }
            }
        });
        self.mapped(|m| m.pages.extend(pages));
        read.map(|()| out)
    }

    /// Visit each page of the map, failing with the first map page refused. Go on past a refused
    /// page to the rest of the map when `past`, else stop at it.
    fn walk(&self, past: bool, visit: &mut Visit<'_>) -> Result<(), PageError> {
        let map = self.map_root();
        match map {
            Some(m) => self.subtree((m.root, m.lsn), m.height, 0, past, visit),
            None => Ok(()),
        }
    }

    fn subtree(
        &self,
        (pid, expected): (Pid, Lsn),
        level: u32,
        base: u64,
        past: bool,
        visit: &mut Visit<'_>,
    ) -> Result<(), PageError> {
        let page = self.map_page(pid, expected)?;
        visit(pid, &page, level, base);
        if level == 1 {
            return Ok(());
        }
        let span = self.reach(level - 1);
        let mut first = None;
        for slot in 0..self.fanout() as usize {
            let child = Pid(word(&page, 2 * slot));
            if child != Pid(0) {
                let (lsn, at) = (Lsn(word(&page, 2 * slot + 1)), base + slot as u64 * span);
                if let Err(e) = self.subtree((child, lsn), level - 1, at, past, visit) {
                    if !past {
                        return Err(e);
                    }
                    first.get_or_insert(e);
                }
            }
        }
        first.map_or(Ok(()), Err)
    }

    /// Raise the map's entry of each page of `last` to its LSN, adding levels above the root
    /// until it reaches the highest. A page at or past the file's end no longer exists, and is
    /// dropped. Returns that end.
    pub(crate) fn fold(&self, last: &BTreeMap<Pid, Lsn>) -> Result<u64, PageError> {
        let end = self.file_pages();
        let entries: Vec<(u64, Lsn)> = last
            .iter()
            .filter(|(p, _)| p.0 < end)
            .map(|(p, l)| (p.0, *l))
            .collect();
        let Some(&(top, _)) = entries.last() else {
            return Ok(end);
        };
        let map = self.map_root();
        let mut map = match map {
            Some(m) => m,
            None => self.grown(None)?,
        };
        while self.reach(map.height) <= top {
            map = self.grown(Some(map))?;
        }
        self.fold_into(map.root, map.lsn, map.height, &entries)?;
        Ok(end)
    }

    /// Raise the folded expected LSN of each page of `last` below `end` to its LSN, once a
    /// checkpoint names the map that holds them, dropping the gate's later LSN of a page when it
    /// is no longer later.
    pub(crate) fn absorb_folded(&self, last: &BTreeMap<Pid, Lsn>, end: u64) {
        self.evidence().absorb_folded(last, end);
    }

    /// Returns a new root one level above `below`, holding it as its first child, or a leaf
    /// root, made in the batch of the record naming it.
    fn grown(&self, below: Option<MapRoot>) -> Result<MapRoot, PageError> {
        let mut new = self.reserve();
        let root = new.page(FORMAT, PageKind::LsnMap, 0)?;
        let height = below.map_or(1, |b| b.height + 1);
        let tail = Record::MapRoot { root, height };
        let link = |p: &mut [&mut [u8]]| {
            if let Some(b) = below {
                set_word(p[0], 0, b.root.0);
                set_word(p[0], 1, b.lsn.0);
            }
        };
        self.update_with_tail(new, &[root], link, Some(tail))?;
        Ok(MapRoot {
            root,
            lsn: page::lsn(&self.read(root)?),
            height,
        })
    }

    /// Raise the entries of `entries`, ascending by pid, under map page `pid` at `level`, making
    /// each missing child in the batch that links it. Returns the page's LSN after.
    fn fold_into(
        &self,
        pid: Pid,
        expected: Lsn,
        level: u32,
        entries: &[(u64, Lsn)],
    ) -> Result<Lsn, PageError> {
        let page = self.map_page(pid, expected)?;
        if level == 1 {
            let per = self.per_leaf();
            self.update(&[pid], |p| {
                for &(at, lsn) in entries {
                    let i = (at % per) as usize;
                    set_word(p[0], i, word(p[0], i).max(lsn.0));
                }
            })?;
            return Ok(page::lsn(&self.read(pid)?));
        }
        let span = self.reach(level - 1);
        for group in entries.chunk_by(|a, b| a.0 / span == b.0 / span) {
            let slot = (group[0].0 / span % self.fanout()) as usize;
            let mut child = Pid(word(&page, 2 * slot));
            let below = Lsn(word(&page, 2 * slot + 1));
            if child == Pid(0) {
                let mut new = self.reserve();
                child = new.page(FORMAT, PageKind::LsnMap, 0)?;
                self.update_with(new, &[pid, child], |p| set_word(p[0], 2 * slot, child.0))?;
                self.mapped(|m| m.pages.insert(child));
            }
            let lsn = self.fold_into(child, below, level - 1, group)?;
            self.update(&[pid], |p| set_word(p[0], 2 * slot + 1, lsn.0))?;
        }
        Ok(page::lsn(&self.read(pid)?))
    }
}

/// Returns the LSN of the last record of each page in the batches of `img` before `floor`, or
/// `None` when they cannot be read whole.
pub(crate) fn folded<S: LogSource>(
    img: &mut LogImage<S>,
    floor: u64,
) -> Option<BTreeMap<Pid, Lsn>> {
    let first = img.first_batch()?;
    let block = img.block;
    let mut last = BTreeMap::new();
    let mut whole = true;
    let s = scan(img, first, Mode::Verify, |batch, _| {
        if batch.start.0 >= floor {
            return;
        }
        let Ok(records) = batch.records(block) else {
            whole = false;
            return;
        };
        for (lsn, record) in records {
            if let Some((pid, _)) = record.page() {
                last.insert(pid, lsn);
            }
        }
    });
    let damaged = s.findings.iter().any(|f| f.lsn.0 < floor);
    (whole && !damaged && s.resumed == 0 && s.end.0 >= floor).then_some(last)
}

use crate::runtime::Runtime;
use crate::storage::{self, PageError, PageKind, Pager, Pid, Shape};

use super::Refused;
use super::blame::{Blame, Holds};
use super::page::{CONTENTS, Owned, PageCopy, link_at, u16_at};
use super::stage::Stage;
use super::write::{Level, Rank};

const LEVEL: usize = CONTENTS;
const BODY: usize = CONTENTS + 8;

/// Returns the number of page ids one leaf of a map over pages of `page_size` bytes covers.
fn span(page_size: usize) -> u64 {
    ((page_size - BODY) * 8) as u64
}

/// Returns the number of children an inner page of a map over pages of `page_size` bytes holds.
fn fanout(page_size: usize) -> u64 {
    ((page_size - BODY) / 8) as u64
}

fn level(node: &[u8]) -> u32 {
    u32::from(u16_at(node, LEVEL))
}

/// Returns how `node` is out of shape as a map page of `owner`, one level below `parent` when it
/// has one.
pub(super) fn misshapen(node: &impl Owned, owner: u32, parent: Option<u32>) -> Option<Shape> {
    if storage::kind(node) != PageKind::VisibilityMap as u16 {
        Some(storage::kind_fault(node))
    } else if node.owner() != owner {
        Some(Shape::Owner)
    } else {
        parent
            .is_some_and(|l| level(node) + 1 != l)
            .then_some(Shape::Frame)
    }
}

/// Returns whether map page `node` names `pid` as a child.
pub(super) fn names(node: &[u8], pid: Pid) -> bool {
    (0..fanout(node.len()) as usize).any(|i| child(node, i) == Some(pid))
}

/// Returns every page of the map rooted at `root`, the root first, each read by `read` with the
/// page naming it and that page's level, `None` for the root.
pub(super) fn walk<E>(
    root: Pid,
    mut read: impl FnMut(Pid, Option<(Pid, u32)>) -> Result<Vec<u8>, E>,
) -> Result<Vec<Pid>, E> {
    let mut out = Vec::new();
    let mut todo = vec![(root, None)];
    while let Some((at, parent)) = todo.pop() {
        let node = read(at, parent)?;
        out.push(at);
        let l = level(&node);
        if l > 0 {
            let children = (0..fanout(node.len()) as usize).filter_map(|i| child(&node, i));
            todo.extend(children.rev().map(|c| (c, Some((at, l)))));
        }
    }
    Ok(out)
}

fn set_level(node: &mut [u8], level: u32) {
    node[LEVEL..LEVEL + 2].copy_from_slice(&(level as u16).to_le_bytes());
}

/// Returns the number of page ids a node at `level` covers.
pub(super) fn reach(page_size: usize, level: u32) -> u64 {
    span(page_size).saturating_mul(fanout(page_size).saturating_pow(level))
}

/// Returns the child of a node at `level`, above the leaves, on the path to `pid`.
pub(super) fn child_index(page_size: usize, level: u32, pid: Pid) -> usize {
    (pid.get() / reach(page_size, level - 1) % fanout(page_size)) as usize
}

/// Returns the bit of `pid` in its leaf.
pub(super) fn bit_index(page_size: usize, pid: Pid) -> u64 {
    pid.get() % span(page_size)
}

fn child(node: &[u8], i: usize) -> Option<Pid> {
    link_at(node, BODY + 8 * i)
}

fn set_child(node: &mut [u8], i: usize, pid: Pid) {
    node[BODY + 8 * i..BODY + 8 * i + 8].copy_from_slice(&pid.get().to_le_bytes());
}

pub(super) fn bit(leaf: &[u8], i: u64) -> bool {
    leaf[BODY + (i / 8) as usize] >> (i % 8) & 1 == 1
}

/// Returns the index of every set bit of a leaf, in order.
pub(super) fn set_bits(leaf: &[u8]) -> impl Iterator<Item = u64> {
    words(leaf).enumerate().flat_map(|(at, word)| {
        std::iter::successors((word != 0).then_some(word), |rest| {
            Some(rest & (rest - 1)).filter(|&next| next != 0)
        })
        .map(move |rest| at as u64 * 64 + u64::from(rest.trailing_zeros()))
    })
}

/// Returns the bits of a leaf eight bytes at a time, the last word zero-filled past the page.
fn words(leaf: &[u8]) -> impl Iterator<Item = u64> {
    leaf[BODY..].chunks(8).map(|bytes| {
        let mut word = [0; 8];
        word[..bytes.len()].copy_from_slice(bytes);
        u64::from_le_bytes(word)
    })
}

fn set_bit(leaf: &mut [u8], i: u64, on: bool) {
    let byte = &mut leaf[BODY + (i / 8) as usize];
    let mask = 1 << (i % 8);
    *byte = if on { *byte | mask } else { *byte & !mask };
}

/// The visibility map of one heap: one all-visible bit per page id, in a radix tree of
/// visibility map pages owned by the heap. The root page never moves.
///
/// Invariants:
///
/// - A leaf (level 0) covers `span` consecutive page ids from a multiple of `span`; bit `i` of
///   its body is the bit of the `i`th. An inner page at level `l` lists up to `fanout` children
///   at level `l - 1`, zero for one not yet added.
/// - The root at level `l` covers page ids from 0 below `span * fanout^l`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Vm {
    root: Pid,
    owner: u32,
    /// The directory root naming `root`.
    named_by: Pid,
}

impl Vm {
    /// Returns the root of a new empty map of `owner`.
    pub(super) fn create<R: Runtime>(pager: &Pager<R>, owner: u32) -> Result<Pid, PageError> {
        pager.allocate(1, PageKind::VisibilityMap, owner)
    }

    pub(super) fn open(root: Pid, owner: u32, named_by: Pid) -> Vm {
        Vm {
            root,
            owner,
            named_by,
        }
    }

    /// Returns the map's root as `stage` holds it, or as the pager does, read without latching
    /// it. Refuse the directory root naming it, as [`Vm::refuse`] does, when it is not a map page
    /// of the heap, failing as [`Refused::Gone`] when the directory root no longer names it.
    fn top<'p, R: Runtime>(
        &self,
        stage: &mut Stage<'p, R>,
        pager: &'p Pager<R>,
    ) -> Result<PageCopy, Refused> {
        let node = stage.read(pager, Rank::Vm(self.root))?;
        let Some(shape) = misshapen(&node, self.owner, None) else {
            return Ok(node);
        };
        Err(self
            .refuse(stage, pager, self.named_by, shape, self.root)
            .unwrap_or(Refused::Gone))
    }

    /// Returns the shape map page `at` is out of, `None` when it is a map page of the heap at
    /// `level`, at any level for `None`, latching it in `stage` and unstaging it when it is not.
    fn latch_shape<'p, R: Runtime>(
        &self,
        stage: &mut Stage<'p, R>,
        pager: &'p Pager<R>,
        at: Pid,
        level: Option<u32>,
    ) -> Result<Option<Shape>, Refused> {
        let shape = misshapen(stage.page(pager, Rank::Vm(at))?, self.owner, level);
        if shape.is_some() {
            stage.unstage(at);
        }
        Ok(shape)
    }

    /// Returns the map's root, latched and staged in `stage`. Refuse the directory root naming
    /// it, as [`Vm::refuse`] does, when it is not a map page of the heap, failing as
    /// [`Refused::Gone`] when the directory root no longer names it.
    fn root_latched<'s, 'p, R: Runtime>(
        &self,
        stage: &'s mut Stage<'p, R>,
        pager: &'p Pager<R>,
    ) -> Result<&'s mut PageCopy, Refused> {
        if let Some(shape) = self.latch_shape(stage, pager, self.root, None)? {
            return Err(self
                .refuse(stage, pager, self.named_by, shape, self.root)
                .unwrap_or(Refused::Gone));
        }
        Ok(stage.page(pager, Rank::Vm(self.root))?)
    }

    /// Returns map page `at`, latched and staged in `stage`. Refuse `parent`, the map page naming
    /// it, and its level, as [`Vm::refuse`] does, when `at` is not a map page of the heap one
    /// level below it. Returns `None` when `parent` changed before its refusal.
    fn latched<'s, 'p, R: Runtime>(
        &self,
        stage: &'s mut Stage<'p, R>,
        pager: &'p Pager<R>,
        at: Pid,
        parent: Pid,
        level: u32,
    ) -> Result<Option<&'s mut PageCopy>, Refused> {
        if let Some(shape) = self.latch_shape(stage, pager, at, Some(level))? {
            return self
                .refuse(stage, pager, parent, shape, at)
                .map_or(Ok(None), Err);
        }
        Ok(Some(stage.page(pager, Rank::Vm(at))?))
    }

    /// Refuse `blamed`, the page naming map page `named`, which is out of `shape`, as
    /// [`Blame::refuse`] does while `blamed` still names `named`. Returns `None` when it no longer
    /// does: the caller reads again from the root.
    fn refuse<'p, R: Runtime>(
        &self,
        stage: &mut Stage<'p, R>,
        pager: &'p Pager<R>,
        blamed: Pid,
        shape: Shape,
        named: Pid,
    ) -> Option<Refused> {
        let rank = if blamed == self.named_by {
            Rank::Dir {
                level: Level::Root,
                pid: blamed,
            }
        } else {
            Rank::Vm(blamed)
        };
        Blame::new(rank, shape, Holds::Names(named)).refuse(stage, pager)
    }

    /// Returns map page `pid` as `stage` holds it, or as the pager does, read without latching it.
    /// Refuse `parent`, the map page naming it, as [`Vm::refuse`] does when `pid` is not a map
    /// page of the heap one level below it, returning `None` when `parent` changed before.
    ///
    /// Precondition: the caller holds no latch on `parent` outside `stage`.
    fn child<'p, R: Runtime>(
        &self,
        stage: &mut Stage<'p, R>,
        pager: &'p Pager<R>,
        pid: Pid,
        parent: Pid,
        level: u32,
    ) -> Result<Option<PageCopy>, Refused> {
        let node = stage.read_any(pager, Rank::Vm(pid))?;
        let Some(shape) = misshapen(&node, self.owner, Some(level)) else {
            return Ok(Some(node));
        };
        match self.refuse(stage, pager, parent, shape, pid) {
            Some(e) => Err(e),
            None => Ok(None),
        }
    }

    /// Returns the leaf covering `pid`, if one exists, as `stage` holds the map.
    fn leaf<'p, R: Runtime>(
        &self,
        stage: &mut Stage<'p, R>,
        pager: &'p Pager<R>,
        pid: Pid,
    ) -> Result<Option<Pid>, Refused> {
        let size = pager.page_size();
        'leaf: loop {
            let mut node = self.top(stage, pager)?;
            if pid.get() >= reach(size, level(&node)) {
                return Ok(None);
            }
            let mut at = self.root;
            while level(&node) > 0 {
                let Some(c) = child(&node, child_index(size, level(&node), pid)) else {
                    return Ok(None);
                };
                let Some(below) = self.child(stage, pager, c, at, level(&node))? else {
                    continue 'leaf;
                };
                (at, node) = (c, below);
            }
            return Ok(Some(at));
        }
    }

    /// Returns whether the bit of `pid` is set.
    pub(super) fn get<'p, R: Runtime>(
        &self,
        stage: &mut Stage<'p, R>,
        pager: &'p Pager<R>,
        pid: Pid,
    ) -> Result<bool, Refused> {
        let Some(leaf) = self.leaf(stage, pager, pid)? else {
            return Ok(false);
        };
        let i = bit_index(pager.page_size(), pid);
        Ok(bit(&stage.read(pager, Rank::Vm(leaf))?, i))
    }

    /// Set or clear the bit of `pid` in `stage`, latching its leaf.
    ///
    /// Precondition: to set a bit, [`Vm::extend`] has added the path to `pid`.
    ///
    /// Panics:
    /// - A bit to set has no leaf.
    pub(super) fn put<'p, R: Runtime>(
        &self,
        stage: &mut Stage<'p, R>,
        pager: &'p Pager<R>,
        pid: Pid,
        on: bool,
    ) -> Result<(), Refused> {
        loop {
            let Some(leaf) = self.leaf(stage, pager, pid)? else {
                assert!(!on, "the visibility map has no leaf for {pid:?}");
                return Ok(());
            };
            let fresh = !stage.holds(leaf);
            let node = stage.page(pager, Rank::Vm(leaf))?;
            // The root may have grown above the leaf it was when looked up.
            if level(node) != 0 {
                if fresh {
                    stage.unstage(leaf);
                }
                continue;
            }
            set_bit(node, bit_index(pager.page_size(), pid), on);
            return Ok(());
        }
    }

    /// Add the map pages the path to `pid` lacks, each under the latch of the page that links
    /// it and in an update of its own. Fail as [`Refused::Gone`] when the directory root no
    /// longer names the map's root.
    pub(super) fn extend<R: Runtime>(&self, pager: &Pager<R>, pid: Pid) -> Result<(), Refused> {
        let size = pager.page_size();
        loop {
            let mut stage = Stage::new();
            let root = self.root_latched(&mut stage, pager)?;
            let l = level(root);
            if pid.get() < reach(size, l) {
                break;
            }
            let mut new = pager.reserve();
            let moved = new.page(1, PageKind::VisibilityMap, self.owner)?;
            let contents = root[CONTENTS..].to_vec();
            root[CONTENTS..].fill(0);
            set_level(root, l + 1);
            set_child(root, 0, moved);
            stage.put_reserved(&new, moved, new.image(moved));
            stage.page(pager, Rank::Vm(moved))?[CONTENTS..].copy_from_slice(&contents);
            stage.commit_with(pager, new)?;
        }
        let (mut at, mut parent) = (self.root, None);
        loop {
            let mut stage = Stage::new();
            let node = match parent {
                None => self.root_latched(&mut stage, pager)?,
                Some((p, l)) => match self.latched(&mut stage, pager, at, p, l)? {
                    Some(node) => node,
                    None => {
                        (at, parent) = (self.root, None);
                        continue;
                    }
                },
            };
            let l = level(node);
            if l == 0 {
                return Ok(());
            }
            let i = child_index(size, l, pid);
            parent = Some((at, l));
            if let Some(c) = child(node, i) {
                at = c;
                continue;
            }
            let mut new = pager.reserve();
            let c = new.page(1, PageKind::VisibilityMap, self.owner)?;
            set_child(node, i, c);
            stage.put_reserved(&new, c, new.image(c));
            set_level(stage.page(pager, Rank::Vm(c))?, l - 1);
            stage.commit_with(pager, new)?;
            at = c;
        }
    }

    /// Returns every page id whose bit is set, in order. Fail as [`Refused::Gone`] when the
    /// directory root no longer names the map's root.
    pub(super) fn marked<R: Runtime>(&self, pager: &Pager<R>) -> Result<Vec<Pid>, Refused> {
        loop {
            if let Some(out) = self.marked_once(pager)? {
                return Ok(out);
            }
        }
    }

    /// Returns what [`Vm::marked`] returns, or `None` when a map page naming another changed under
    /// the walk.
    fn marked_once<R: Runtime>(&self, pager: &Pager<R>) -> Result<Option<Vec<Pid>>, Refused> {
        let size = pager.page_size();
        let mut out = Vec::new();
        let mut todo = vec![(self.root, 0, None)];
        while let Some((at, base, parent)) = todo.pop() {
            let node = match parent {
                None => self.top(&mut Stage::new(), pager)?.into_bytes(),
                Some((p, l)) => match self.child(&mut Stage::new(), pager, at, p, l)? {
                    Some(node) => node.into_bytes(),
                    None => return Ok(None),
                },
            };
            let l = level(&node);
            if l == 0 {
                let set: u32 = words(&node).map(u64::count_ones).sum();
                out.reserve(set as usize);
                out.extend(set_bits(&node).map(|i| Pid::from_raw(base + i)));
                continue;
            }
            let below = reach(size, l - 1);
            let children: Vec<_> = (0..fanout(size) as usize)
                .filter_map(|i| {
                    child(&node, i).map(|c| (c, base + i as u64 * below, Some((at, l))))
                })
                .collect();
            todo.extend(children.into_iter().rev());
        }
        Ok(Some(out))
    }
}

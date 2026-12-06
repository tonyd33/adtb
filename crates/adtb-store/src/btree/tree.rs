use std::collections::VecDeque;
use std::ops::Bound;

use crate::key::{DecodeError, EncodeError};
use crate::runtime::Runtime;
use crate::steps;
use crate::storage::{PageError, PageExclusive, PageOptimistic, Pager, Pid, Shape, Walk};

use super::leaf;
use super::node::{self, Bounds, FORMAT, Item, Malformed, Node, NodeMut, kind_of};

/// A B-link tree of byte strings ordered by `memcmp`, rooted at a page that
/// never moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BTree {
    root: Pid,
    owner: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Page(PageError),
    Rot(Rot),
    /// An entry is longer than a page allows.
    TooLong {
        len: usize,
        max: usize,
    },
    /// A key does not encode under its index's key schema.
    Key(EncodeError),
}

/// Stored state of a tree that contradicts the tree: a page that is not one of its nodes, an
/// entry that does not decode, or a root a fill finds holding an entry or a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rot {
    /// A page of the tree is not a node of it, or breaks the tree's order.
    Malformed(Pid),
    /// A stored entry does not decode under its index's key schema, and this leaf, whose range
    /// holds it, no longer holds it under its exclusive latch.
    Entry(Pid, DecodeError),
    /// A fill met this root holding an entry or a link.
    NotEmpty(Pid),
}

impl From<PageError> for Error {
    fn from(e: PageError) -> Error {
        Error::Page(e)
    }
}

/// Returns the failure naming `pid` as no node of its tree.
pub(super) fn malformed(pid: Pid) -> Error {
    Error::Rot(Rot::Malformed(pid))
}

/// Returns the map of a fault of page `pid` read as a node to the failure naming it.
pub(super) fn node_fault(pid: Pid) -> impl Fn(Malformed) -> Error + Copy {
    move |Malformed| malformed(pid)
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Page(e) => write!(f, "{e}"),
            Error::Rot(r) => write!(f, "{r}"),
            Error::TooLong { len, max } => write!(
                f,
                "an entry of {len} bytes is longer than the {max} a page holds"
            ),
            Error::Key(e) => write!(f, "{e}"),
        }
    }
}

impl std::fmt::Display for Rot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Rot::Malformed(pid) => write!(f, "page {} is not a node of its tree", pid.0),
            Rot::Entry(pid, e) => write!(f, "an entry on page {} does not decode: {e}", pid.0),
            Rot::NotEmpty(pid) => {
                write!(f, "the root page {} of a tree to fill is not empty", pid.0)
            }
        }
    }
}

/// What an inserter knows of a tree's entries, consulted when a leaf fills.
pub trait Entries {
    /// Returns whether `entry` may be deleted to make room.
    fn dead(&mut self, entry: &[u8]) -> bool;

    /// Returns the length of `entry`'s key, or `None` to keep the entry
    /// whole. Entries sharing a key are kept once, followed by their
    /// remainders.
    ///
    /// No key is a proper prefix of another.
    fn key_len(&self, entry: &[u8]) -> Option<usize>;
}

/// Entries kept whole, none dead.
struct Whole;

impl Entries for Whole {
    fn dead(&mut self, _: &[u8]) -> bool {
        false
    }

    fn key_len(&self, _: &[u8]) -> Option<usize> {
        None
    }
}

/// Which keys a descent seeks: the key itself, or those just below it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    At,
    Before,
}

enum Step {
    Right(Pid, Vec<u8>),
    Down(Pid),
    Here,
}

/// What came of refusing a page a descent found out of shape.
enum Reached {
    Refused(PageError),
    /// The page, or the page that led to it, changed before the fault could be judged again.
    Changed,
    /// The root is a node of the tree but not the page the descent expects.
    Unjudged,
}

/// The page at a level whose range held a key when it was read, and the page
/// passed at each level above it, root first.
#[derive(Debug)]
pub(super) struct Descent {
    pub(super) pid: Pid,
    pub(super) stack: Vec<Pid>,
    /// The first page passed by a right link whose downlink was not in its
    /// parent.
    pub(super) incomplete: Option<Split>,
}

/// A page whose downlink is not in its parent, its level and low key, and the
/// page passed at each level above it on the way to it.
#[derive(Debug)]
pub(super) struct Split {
    pub(super) pid: Pid,
    pub(super) level: u16,
    pub(super) low: Vec<u8>,
    pub(super) stack: Vec<Pid>,
}

/// The optimistic reads of one page tried before a read takes its shared
/// latch.
const OPTIMISTIC_TRIES: usize = 4;

#[cfg(any(test, feature = "testing"))]
std::thread_local! {
    /// What the calling thread's next [`BTree::refuse_holding`] runs between its first descent
    /// and its refusal.
    static BEFORE_STRAY_REFUSAL: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `hook` once on the calling thread, at its next [`BTree::refuse_holding`], after its first
/// descent and before it latches the leaf reached.
#[cfg(any(test, feature = "testing"))]
pub fn before_next_stray_refusal(hook: impl FnOnce() + 'static) {
    BEFORE_STRAY_REFUSAL.with(|b| *b.borrow_mut() = Some(Box::new(hook)));
}

pub(super) fn node_of(page: &[u8], owner: u32) -> Result<Node<'_>, Malformed> {
    Node::new(page)
        .ok()
        .filter(|n| n.owner() == owner)
        .ok_or(Malformed)
}

/// Returns what `f` makes of a validated read of node `pid`, and an
/// optimistic guard taken no later than the read, whose validation shows the
/// page unchanged since.
///
/// `f` sees a copy taken by an optimistic read; after a few failed
/// validations it sees the page under a shared latch.
fn observe<'p, R: Runtime, T>(
    pager: &'p Pager<R>,
    owner: u32,
    pid: Pid,
    f: impl Fn(&Node) -> Result<T, Malformed>,
) -> Result<(Result<T, Malformed>, PageOptimistic<'p, R>), PageError> {
    let apply = |page: &[u8]| node_of(page, owner).and_then(|n| f(&n));
    for _ in 0..OPTIMISTIC_TRIES {
        let read = pager.optimistic(pid)?;
        let result = read.read(apply);
        if read.validate() {
            if result.is_err() {
                drop(pager.read_formatted(pid)?);
            }
            return Ok((result, read));
        }
    }
    let page = pager.read_formatted(pid)?;
    let read = pager.optimistic(pid)?;
    Ok((apply(&page), read))
}

/// Returns what `f` makes of node `pid`, refusing a page that is not a node
/// of `owner`.
pub(super) fn visit<R: Runtime, T>(
    pager: &Pager<R>,
    owner: u32,
    pid: Pid,
    f: impl Fn(&Node) -> Result<T, Malformed>,
) -> Result<T, Error> {
    observe(pager, owner, pid, f)?.0.map_err(node_fault(pid))
}

/// Returns the node of a page under a latch, refusing a page that is not a
/// node of `owner`.
fn latched<'a>(page: &'a [u8], pid: Pid, owner: u32) -> Result<Node<'a>, Error> {
    node_of(page, owner).map_err(node_fault(pid))
}

/// Returns whether `n` is a live page at `level` whose low key is at or below
/// `key`.
fn holds_from(n: &Node, key: &[u8], level: u16) -> Result<bool, Malformed> {
    Ok(!n.deleted() && n.level() == level && n.above_low(key)?)
}

/// Returns whether `n`, reached by the right link of a page whose high key is `high`, has that
/// key as its low key. Returns true when `n` was not reached by a right link.
fn follows(n: &Node, high: Option<&[u8]>) -> Result<bool, Malformed> {
    match high {
        None => Ok(true),
        Some(h) => Ok(n.low()? == Some(h)),
    }
}

/// Returns whether `shape` is a fault of a page's own bytes, not of the page naming it.
fn own_fault(shape: Shape) -> bool {
    matches!(shape, Shape::Frame | Shape::Format | Shape::Kind)
}

/// Returns whether `n` names page `pid` as its right sibling or as a child.
fn names(n: &Node, pid: Pid) -> bool {
    n.right() == Some(pid) || (0..n.count()).any(|i| n.child(i) == Ok(pid))
}

/// Returns a copy of the latched node `g` with its mark of a missing downlink cleared.
fn marked_complete<R: Runtime>(g: &PageExclusive<'_, R>) -> Result<Vec<u8>, Error> {
    let (copy, ()) = node::edit(g, |n| {
        n.set_incomplete(false);
        Ok(())
    })
    .map_err(node_fault(g.pid()))?;
    Ok(copy)
}

/// Returns a copy of the latched node `g` marked as unlinked from its tree.
fn marked_deleted<R: Runtime>(g: &PageExclusive<'_, R>) -> Result<Vec<u8>, Error> {
    let (copy, ()) = node::edit(g, |n| {
        n.set_deleted();
        Ok(())
    })
    .map_err(node_fault(g.pid()))?;
    Ok(copy)
}

/// Returns the shortest prefix of `right` above `left`.
///
/// Preconditions: `left` is below `right`.
pub(super) fn separator(left: &[u8], right: &[u8]) -> Vec<u8> {
    let common = left.iter().zip(right).take_while(|(a, b)| a == b).count();
    right[..(common + 1).min(right.len())].to_vec()
}

/// Returns the slot that splits `items` into two halves, each holding at
/// least one item: of about equal bytes, or, when the new item at slot `at`
/// lands past every other on the rightmost page of its level, just before
/// the item it follows.
fn split_point(items: &[Item], at: usize, rightmost: bool) -> usize {
    if rightmost && at == items.len() - 1 && at >= 2 {
        return at - 1;
    }
    let total: usize = items.iter().map(Item::cost).sum();
    let mut left = 0;
    let mut s = 0;
    while s < items.len() && left * 2 < total {
        left += items[s].cost();
        s += 1;
    }
    s.clamp(1, items.len() - 1)
}

#[cfg(any(test, feature = "testing"))]
impl BTree {
    /// Returns the page reached as [`BTree::descend`] reaches it.
    pub fn descend_tested<R: Runtime>(
        &self,
        pager: &Pager<R>,
        from: Pid,
        key: &[u8],
        level: u16,
    ) -> Result<Pid, Error> {
        Ok(self.descend(pager, from, key, level)?.pid)
    }

    /// Refuse the leaf holding `entry` as [`Shape::Stray`] as [`BTree::refuse_holding`] does.
    pub fn refuse_holding_tested<R: Runtime>(&self, pager: &Pager<R>, entry: &[u8]) -> Error {
        self.refuse_holding(pager, entry, Shape::Stray)
    }
}

impl BTree {
    /// Allocate an empty tree whose pages carry `owner`.
    pub fn create<R: Runtime>(pager: &Pager<R>, owner: u32) -> Result<BTree, PageError> {
        let root = pager.allocate(FORMAT, kind_of(0), owner)?;
        Ok(BTree { root, owner })
    }

    pub fn open(root: Pid, owner: u32) -> BTree {
        BTree { root, owner }
    }

    pub fn root(&self) -> Pid {
        self.root
    }

    pub fn owner(&self) -> u32 {
        self.owner
    }

    /// Returns the root's level, which is the number of levels above the
    /// leaves.
    pub fn height<R: Runtime>(&self, pager: &Pager<R>) -> Result<u16, Error> {
        visit(pager, self.owner, self.root, |n| Ok(n.level())).map_err(|e| self.refused(pager, e))
    }

    /// Returns `e` with the page it names malformed refused when, under that page's exclusive
    /// latch, its own bytes put it out of frame or format, or put the root out of any shape.
    ///
    /// Preconditions: the caller holds no latch on a page of the tree.
    fn refused<R: Runtime>(&self, pager: &Pager<R>, e: Error) -> Error {
        let Error::Rot(Rot::Malformed(pid)) = e else {
            return e;
        };
        let own = |p: &PageExclusive<'_, R>| {
            node::shape(p, self.owner).filter(|s| pid == self.root || own_fault(*s))
        };
        match pager.refuse_if(pid, own) {
            Some(refused) => Error::Page(refused),
            None => e,
        }
    }

    /// Returns the longest entry a tree over pages of `page_size` bytes holds.
    pub fn max_entry_len(page_size: usize) -> usize {
        node::capacity(page_size) / 5 - node::item_cost(0, 1)
    }

    /// Returns the descent from page `from` to the page at `level` whose
    /// range holds `key`.
    ///
    /// Each page is read on its own and checked to be a live page of the
    /// tree, at the level expected, whose low key is at or below `key`. A
    /// page that fails the check while the page that led to it is unchanged
    /// is malformed; otherwise the id that led to it was stale, and the
    /// descent starts again from the root.
    pub(super) fn descend<R: Runtime>(
        &self,
        pager: &Pager<R>,
        from: Pid,
        key: &[u8],
        level: u16,
    ) -> Result<Descent, Error> {
        Ok(self
            .descend_to(pager, from, key, level, Side::At, |_| Ok(()))?
            .0)
    }

    /// Returns the page at `level` whose range holds the keys just below
    /// `key`: the one whose high key is `key`, if a page's low key is.
    fn descend_before<R: Runtime>(
        &self,
        pager: &Pager<R>,
        key: &[u8],
        level: u16,
    ) -> Result<Pid, Error> {
        Ok(self
            .descend_to(pager, self.root, key, level, Side::Before, |_| Ok(()))?
            .0
            .pid)
    }

    /// Returns the descent [`BTree::descend`] makes, or for `Side::Before`
    /// the one to the keys just below `key`, and what `f` makes of the page
    /// it ends at, from the same read.
    #[expect(clippy::too_many_lines, reason = "split it below the threshold")]
    #[expect(clippy::too_many_arguments, reason = "group its arguments")]
    fn descend_to<R: Runtime, T>(
        &self,
        pager: &Pager<R>,
        from: Pid,
        key: &[u8],
        level: u16,
        side: Side,
        f: impl Fn(&Node) -> Result<T, Malformed>,
    ) -> Result<(Descent, T), Error> {
        let mut start = from;
        'descent: loop {
            let mut pid = start;
            let mut expected: Option<u16> = None;
            let mut stack = Vec::new();
            let mut low: Option<Vec<u8>> = None;
            let mut incomplete = None;
            let mut came_from: Option<(Pid, PageOptimistic<'_, R>)> = None;
            loop {
                let judge = |n: &Node| {
                    let at = n.level();
                    let (from_low, past_high) = match side {
                        Side::At => (n.above_low(key)?, n.beyond(key)?),
                        Side::Before => (
                            n.low()?.is_none_or(|l| l < key),
                            n.high()?.is_some_and(|h| h < key),
                        ),
                    };
                    if n.deleted()
                        || at < level
                        || expected.is_some_and(|e| e != at)
                        || !from_low
                        || !follows(n, low.as_deref())?
                    {
                        return Ok(None);
                    }
                    let mut found = None;
                    let step = if past_high {
                        let high = n.high()?.ok_or(Malformed)?.to_vec();
                        Step::Right(n.right().ok_or(Malformed)?, high)
                    } else if at == level {
                        found = Some(f(n)?);
                        Step::Here
                    } else {
                        let child = match side {
                            Side::At => n.child_for(key)?,
                            Side::Before => {
                                n.child(n.search(key, true)?.checked_sub(1).ok_or(Malformed)?)?
                            }
                        };
                        Step::Down(child)
                    };
                    Ok(Some((step, n.incomplete(), at, found)))
                };
                let read = observe(pager, self.owner, pid, judge);
                let (step, marked, at, found, guard) = match read {
                    Ok((Ok(Some((step, marked, at, found))), guard)) => {
                        (step, marked, at, found, guard)
                    }
                    Ok((_, _)) | Err(_)
                        if came_from.as_ref().is_some_and(|(_, g)| !g.validate()) =>
                    {
                        start = self.root;
                        continue 'descent;
                    }
                    Ok((_, _)) if came_from.is_none() && pid != self.root => {
                        start = self.root;
                        continue 'descent;
                    }
                    Ok((_, _)) => {
                        let fits = |n: &Node| judge(n).map(|s| s.is_some());
                        match self.refuse_reached(pager, pid, came_from.as_ref(), fits) {
                            Reached::Refused(e) => return Err(Error::Page(e)),
                            Reached::Changed => {
                                start = self.root;
                                continue 'descent;
                            }
                            Reached::Unjudged => return Err(malformed(pid)),
                        }
                    }
                    Err(e) => return Err(Error::Page(e)),
                };
                if marked
                    && incomplete.is_none()
                    && let Some(low) = &low
                {
                    incomplete = Some(Split {
                        pid,
                        level: at,
                        low: low.clone(),
                        stack: stack.clone(),
                    });
                }
                came_from = Some((pid, guard));
                match step {
                    Step::Right(p, high) => {
                        pid = p;
                        expected = Some(at);
                        low = Some(high);
                    }
                    Step::Down(c) => {
                        pager.steps().at(steps::Step::Descended);
                        stack.push(pid);
                        pid = c;
                        expected = Some(at - 1);
                        low = None;
                    }
                    Step::Here => {
                        let descent = Descent {
                            pid,
                            stack,
                            incomplete,
                        };
                        return Ok((
                            descent,
                            found.expect("the page a descent ends at is judged"),
                        ));
                    }
                }
            }
        }
    }

    /// Refuse page `pid`, which a descent reached from `from`, the page and validated read that
    /// led to it, `None` for the root, when a read of it found it out of shape or failing `fits`.
    ///
    /// A page out of frame or format by its own bytes, or the root out of any shape, is refused
    /// itself, judged under its exclusive latch while `from` is unchanged. Any other fault refuses
    /// `from`, judged under its exclusive latch to name `pid` while a validated read of `pid` still
    /// finds the fault.
    ///
    /// Preconditions: the caller holds no latch on `pid` or on `from`'s page.
    fn refuse_reached<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pid: Pid,
        from: Option<&(Pid, PageOptimistic<'_, R>)>,
        fits: impl Fn(&Node) -> Result<bool, Malformed>,
    ) -> Reached {
        let owner = self.owner;
        let changed = std::cell::Cell::new(false);
        let own = |p: &PageExclusive<'_, R>| {
            let shape = node::shape(p, owner).filter(|s| from.is_none() || own_fault(*s));
            if shape.is_some() && from.is_some_and(|(by, g)| *by != pid && !g.validate()) {
                changed.set(true);
                return None;
            }
            shape
        };
        if let Some(e) = pager.refuse_if(pid, own) {
            return Reached::Refused(e);
        }
        if changed.get() {
            return Reached::Changed;
        }
        let Some((by, _)) = from else {
            return Reached::Unjudged;
        };
        let fault = |page: &[u8]| match node::shape(page, owner) {
            Some(shape) => Some(shape),
            None => match node_of(page, owner).and_then(|n| fits(&n)) {
                Ok(true) => None,
                _ => Some(Shape::Frame),
            },
        };
        let named = |p: &PageExclusive<'_, R>| {
            let names = node_of(p, owner).is_ok_and(|n| names(&n, pid));
            let shape = if !names {
                None
            } else if *by == pid {
                fault(p)
            } else {
                pager.try_optimistic(pid).and_then(|seen| {
                    let shape = seen.read(fault);
                    seen.validate().then_some(shape).flatten()
                })
            };
            if shape.is_none() {
                changed.set(true);
            }
            shape
        };
        match pager.refuse_if(*by, named) {
            Some(e) => Reached::Refused(e),
            None => Reached::Changed,
        }
    }

    /// Returns the exclusive latch on the page at `level` whose range holds
    /// `key`, found from page `from`, which is at or above that level, and
    /// the first page passed by a right link without a downlink.
    fn latch<'p, R: Runtime>(
        &self,
        pager: &'p Pager<R>,
        from: Pid,
        key: &[u8],
        level: u16,
    ) -> Result<(PageExclusive<'p, R>, Option<Split>), Error> {
        let descent = self.descend(pager, from, key, level)?;
        let (g, passed) = self.claim(pager, descent.pid, key, level)?;
        Ok((g, descent.incomplete.or(passed)))
    }

    /// Returns the exclusive latch on the page at `level` whose range holds
    /// `key`, starting at page `pid`, and the first page passed by a right
    /// link without a downlink.
    ///
    /// The latches are taken one at a time, moving right along the level; a page
    /// found unlinked, or no longer at or left of `key`, sends the search
    /// back to the root.
    fn claim<'p, R: Runtime>(
        &self,
        pager: &'p Pager<R>,
        mut pid: Pid,
        key: &[u8],
        level: u16,
    ) -> Result<(PageExclusive<'p, R>, Option<Split>), Error> {
        let mut passed = None;
        let mut low: Option<Vec<u8>> = None;
        loop {
            let g = pager.exclusive(pid)?;
            let next = match node_of(&g, self.owner) {
                Ok(n)
                    if holds_from(&n, key, level).unwrap_or(false)
                        && follows(&n, low.as_deref()).unwrap_or(false) =>
                {
                    if n.incomplete()
                        && passed.is_none()
                        && let Some(low) = low.take()
                    {
                        passed = Some(Split {
                            pid,
                            level,
                            low,
                            stack: Vec::new(),
                        });
                    }
                    match n.beyond(key) {
                        Ok(false) => return Ok((g, passed)),
                        Ok(true) => match (n.right(), n.high()) {
                            (Some(r), Ok(Some(h))) => Some((r, h.to_vec())),
                            _ => return Err(malformed(pid)),
                        },
                        Err(Malformed) => return Err(malformed(pid)),
                    }
                }
                _ => None,
            };
            drop(g);
            match next {
                Some((right, high)) => {
                    pid = right;
                    low = Some(high);
                }
                None => {
                    pid = self.descend(pager, self.root, key, level)?.pid;
                    low = None;
                }
            }
        }
    }

    /// Returns what `f` makes of the leaf whose range holds `key`, read on
    /// its own and checked to hold it.
    fn at_leaf<R: Runtime, T>(
        &self,
        pager: &Pager<R>,
        key: &[u8],
        f: impl Fn(&Node) -> Result<T, Malformed>,
    ) -> Result<T, Error> {
        Ok(self.descend_to(pager, self.root, key, 0, Side::At, f)?.1)
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn contains<R: Runtime>(&self, pager: &Pager<R>, entry: &[u8]) -> Result<bool, Error> {
        self.at_leaf(pager, entry, |n| leaf::contains(n, entry))
    }

    /// Returns the leaf whose range holds `entry`, `None` when it does not hold `entry`.
    #[cfg(any(test, feature = "testing"))]
    pub fn leaf_holding<R: Runtime>(
        &self,
        pager: &Pager<R>,
        entry: &[u8],
    ) -> Result<Option<Pid>, Error> {
        let (descent, held) = self.descend_to(pager, self.root, entry, 0, Side::At, |n| {
            leaf::contains(n, entry)
        })?;
        Ok(held.then_some(descent.pid))
    }

    /// Refuse the leaf whose range holds `entry` as out of `shape`, judged under its exclusive
    /// latch to hold `entry`, descending again while a split has moved `entry` off the leaf
    /// reached. Returns the refusal, the error reaching the leaf, or [`Rot::Malformed`] naming a
    /// leaf whose range holds `entry` and which does not hold it.
    ///
    /// Preconditions: the caller holds no latch on a page of the tree, and no write removes
    /// `entry` from the tree.
    pub(super) fn refuse_holding<R: Runtime>(
        &self,
        pager: &Pager<R>,
        entry: &[u8],
        shape: Shape,
    ) -> Error {
        let owner = self.owner;
        loop {
            let pid = match self.descend(pager, self.root, entry, 0) {
                Ok(descent) => descent.pid,
                Err(e) => return e,
            };
            #[cfg(any(test, feature = "testing"))]
            if let Some(hook) = BEFORE_STRAY_REFUSAL.with(|b| b.borrow_mut().take()) {
                hook();
            }
            let moved = std::cell::Cell::new(false);
            let judge = |p: &PageExclusive<'_, R>| {
                let n = node_of(p, owner).ok()?;
                if n.deleted() || !n.is_leaf() || n.beyond(entry).ok()? {
                    moved.set(true);
                    return None;
                }
                leaf::contains(&n, entry).ok()?.then_some(shape)
            };
            match pager.refuse_if(pid, judge) {
                Some(e) => return Error::Page(e),
                None if moved.get() => {}
                None => return malformed(pid),
            }
        }
    }

    /// Insert `entry`, first finishing each split whose page the descent
    /// reaches by a right link without a downlink. Returns false, changing no
    /// entry, if it is already in the tree.
    pub fn insert<R: Runtime>(&self, pager: &Pager<R>, entry: &[u8]) -> Result<bool, Error> {
        self.insert_with(pager, entry, &mut Whole)
    }

    /// Insert `entry` as [`BTree::insert`] does. A leaf that would otherwise
    /// split first loses every entry `entries` judges dead, and keeps each run
    /// of entries sharing a key once, as a posting of their remainders; it
    /// splits only if that leaves too little room.
    ///
    /// `entries` is consulted under the leaf's exclusive latch.
    pub fn insert_with<R: Runtime>(
        &self,
        pager: &Pager<R>,
        entry: &[u8],
        entries: &mut impl Entries,
    ) -> Result<bool, Error> {
        self.inserted(pager, entry, entries)
            .map_err(|e| self.refused(pager, e))
    }

    fn inserted<R: Runtime>(
        &self,
        pager: &Pager<R>,
        entry: &[u8],
        entries: &mut impl Entries,
    ) -> Result<bool, Error> {
        let max = BTree::max_entry_len(pager.page_size());
        if entry.len() > max {
            return Err(Error::TooLong {
                len: entry.len(),
                max,
            });
        }
        loop {
            let descent = self.descend(pager, self.root, entry, 0)?;
            if let Some(split) = descent.incomplete {
                self.finish(pager, split)?;
                continue;
            }
            let (leaf, passed) = self.claim(pager, descent.pid, entry, 0)?;
            let pid = leaf.pid();
            let n = latched(&leaf, pid, self.owner)?;
            if leaf::contains(&n, entry).map_err(node_fault(pid))? {
                drop(leaf);
                self.finish_all(pager, passed)?;
                return Ok(false);
            }
            self.add_to_leaf(pager, leaf, entry, entries, descent.stack)?;
            self.finish_all(pager, passed)?;
            return Ok(true);
        }
    }

    /// Add `entry`, which leaf `g` lacks and whose range holds it, cleaning
    /// and packing the leaf if it is full, and splitting it up the levels of
    /// `stack` if that is not enough.
    fn add_to_leaf<'p, R: Runtime>(
        &self,
        pager: &'p Pager<R>,
        mut g: PageExclusive<'p, R>,
        entry: &[u8],
        entries: &mut impl Entries,
        mut stack: Vec<Pid>,
    ) -> Result<(), Error> {
        let pid = g.pid();
        let malformed = node_fault(pid);
        let done = g
            .try_update(|p| leaf::insert(&mut NodeMut::new(p)?, entry))
            .map_err(malformed)?;
        if done {
            return Ok(());
        }
        let cap = leaf::posting_cap(pager.page_size());
        let n = latched(&g, pid, self.owner)?;
        let items = n.items().map_err(malformed)?;
        let (kept, _) = leaf::retain(&items, |e| !entries.dead(e));
        let packed = leaf::dedup(&kept, &|e| entries.key_len(e), cap);
        let packed = if n.fits(&packed).map_err(malformed)? {
            packed
        } else {
            kept
        };
        if packed != items {
            let done = g
                .try_update(|p| {
                    let mut n = NodeMut::new(p)?;
                    n.rebuild(&packed)?;
                    leaf::insert(&mut n, entry)
                })
                .map_err(malformed)?;
            if done {
                return Ok(());
            }
        }
        let mut items = latched(&g, pid, self.owner)?.items().map_err(malformed)?;
        let at = leaf::add(&mut items, entry, cap).index();
        if let Some((sep, q)) = self.split_page(pager, &mut g, 0, &items, at, None)? {
            drop(g);
            let from = stack.pop().unwrap_or(self.root);
            let (parent, passed) = self.latch(pager, from, &sep, 1)?;
            self.put(pager, parent, 1, stack, Item::link(sep, q))?;
            self.finish_all(pager, passed)?;
        }
        Ok(())
    }

    /// Split the leaf holding `entry` in two, leaving the new right page without its downlink as
    /// a crash between a split and its finish leaves it. Returns the new page, or `None` when that
    /// leaf is the root or holds fewer than two entries.
    #[cfg(any(test, feature = "testing"))]
    pub fn split_unfinished<R: Runtime>(
        &self,
        pager: &Pager<R>,
        entry: &[u8],
    ) -> Result<Option<Pid>, Error> {
        let pid = self.descend(pager, self.root, entry, 0)?.pid;
        if pid == self.root {
            return Ok(None);
        }
        let mut g = pager.exclusive(pid)?;
        let items = latched(&g, pid, self.owner)?
            .items()
            .map_err(node_fault(pid))?;
        if items.len() < 2 {
            return Ok(None);
        }
        let at = items.len() / 2;
        let split = self.split_page(pager, &mut g, 0, &items, at, None)?;
        Ok(split.map(|(_, q)| q))
    }

    /// Finish `split`, if there is one.
    fn finish_all<R: Runtime>(&self, pager: &Pager<R>, split: Option<Split>) -> Result<(), Error> {
        if let Some(s) = split {
            self.finish(pager, s)?;
        }
        Ok(())
    }

    /// Insert the downlink of `split`'s page into its parent's level. Returns
    /// false if another thread had.
    pub(super) fn finish<R: Runtime>(&self, pager: &Pager<R>, split: Split) -> Result<bool, Error> {
        let mut stack = split.stack;
        let from = stack.pop().unwrap_or(self.root);
        let level = split.level + 1;
        let (parent, passed) = self.latch(pager, from, &split.low, level)?;
        let added = self.put(
            pager,
            parent,
            level,
            stack,
            Item::link(split.low, split.pid),
        )?;
        self.finish_all(pager, passed)?;
        Ok(added)
    }

    /// Delete `entry`. Returns false if it was not in the tree.
    ///
    /// A leaf the delete empties is unlinked and freed when it has a left
    /// sibling under the same parent and is not the rightmost of its level.
    #[cfg(any(test, feature = "testing"))]
    pub fn delete<R: Runtime>(&self, pager: &Pager<R>, entry: &[u8]) -> Result<bool, Error> {
        self.deleted(pager, entry)
            .map_err(|e| self.refused(pager, e))
    }

    #[cfg(any(test, feature = "testing"))]
    fn deleted<R: Runtime>(&self, pager: &Pager<R>, entry: &[u8]) -> Result<bool, Error> {
        let leaf = self.descend(pager, self.root, entry, 0)?.pid;
        let (mut g, passed) = self.claim(pager, leaf, entry, 0)?;
        let pid = g.pid();
        let malformed = node_fault(pid);
        let n = latched(&g, pid, self.owner)?;
        let place = leaf::find(&n, entry).map_err(malformed)?;
        if !place.found {
            drop(g);
            self.finish_all(pager, passed)?;
            return Ok(false);
        }
        let last = leaf::len(&n).map_err(malformed)? == 1;
        let emptied = last.then(|| n.low().map(|l| l.map(<[u8]>::to_vec)));
        g.try_update(|p| leaf::remove(&mut NodeMut::new(p)?, place))
            .map_err(malformed)?;
        drop(g);
        if let Some(low) = emptied.transpose().map_err(malformed)? {
            self.unlink(pager, low.as_deref())?;
        }
        self.finish_all(pager, passed)?;
        Ok(true)
    }

    /// Delete every entry `keep` refuses, walking the leaves left to right and changing each in
    /// one update. Returns the number of entries deleted, and whether it stopped early.
    ///
    /// Each leaf is judged and changed under its exclusive latch, which is released before the
    /// next leaf's is taken; a leaf left empty is unlinked as [`BTree::delete`] unlinks one. An
    /// entry a concurrent writer inserts during the walk may be left unjudged. After each leaf,
    /// holding no latch, it calls `between` and ends once that returns false.
    pub fn retain<R: Runtime>(
        &self,
        pager: &Pager<R>,
        keep: impl FnMut(&[u8]) -> bool,
        between: &mut dyn FnMut() -> bool,
    ) -> Result<Walk, Error> {
        self.retained(pager, keep, between)
            .map_err(|e| self.refused(pager, e))
    }

    fn retained<R: Runtime>(
        &self,
        pager: &Pager<R>,
        mut keep: impl FnMut(&[u8]) -> bool,
        between: &mut dyn FnMut() -> bool,
    ) -> Result<Walk, Error> {
        let mut from: Vec<u8> = Vec::new();
        let mut deleted = 0;
        loop {
            let leaf = self.descend(pager, self.root, &from, 0)?.pid;
            let (mut g, _) = self.claim(pager, leaf, &from, 0)?;
            let pid = g.pid();
            let malformed = node_fault(pid);
            let n = latched(&g, pid, self.owner)?;
            let (kept, gone) = leaf::retain(&n.items().map_err(malformed)?, &mut keep);
            let high = n.high().map_err(malformed)?.map(<[u8]>::to_vec);
            let low = n.low().map_err(malformed)?.map(<[u8]>::to_vec);
            let emptied = kept.is_empty();
            if gone > 0 {
                g.try_update(|p| NodeMut::new(p)?.rebuild(&kept))
                    .map_err(malformed)?;
                deleted += gone;
            }
            drop(g);
            if emptied {
                self.unlink(pager, low.as_deref())?;
            }
            let Some(h) = high else {
                return Ok(Walk::Done(deleted));
            };
            if !between() {
                return Ok(Walk::Stopped(deleted));
            }
            from = h;
        }
    }

    /// Unlink the empty leaf whose low key is `low`, `None` for the leftmost,
    /// from its parent and its siblings, and free it, in one change. Returns
    /// whether it did.
    ///
    /// The leaf's range goes to its left sibling under the same parent,
    /// whose high key becomes the leaf's. If there is none, or it has no room
    /// for that key, the range goes to the right sibling, whose low key and
    /// separator in the parent become the leaf's; the left sibling, under
    /// this parent or the one before, then only takes the leaf's right link.
    /// It latches the parent, then the left sibling, then the leaf and its right
    /// sibling. Does nothing if the leaf is no longer empty, is the rightmost
    /// of its level, lacks its downlink, or is its parent's only child, or if
    /// neither sibling can take its range. Fail with `Malformed` naming the page under the leaf's
    /// downlink when it is not a leaf.
    fn unlink<R: Runtime>(&self, pager: &Pager<R>, low: Option<&[u8]>) -> Result<bool, Error> {
        if self.height(pager)? == 0 {
            return Ok(false);
        }
        let key = low.unwrap_or_default();
        let (mut parent, passed) = self.latch(pager, self.root, key, 1)?;
        let ppid = parent.pid();
        let done = match self.unlink_under(pager, &mut parent, low) {
            Err(Error::Rot(Rot::Malformed(p))) if p == ppid => {
                Err(Error::Page(parent.refuse(Shape::Frame)))
            }
            done => {
                drop(parent);
                done
            }
        };
        self.finish_all(pager, passed)?;
        done
    }

    /// Returns [`Rot::Malformed`] naming `parent` for a fault judged under its latch.
    #[expect(clippy::too_many_lines, reason = "split it below the threshold")]
    fn unlink_under<'p, R: Runtime>(
        &self,
        pager: &'p Pager<R>,
        parent: &mut PageExclusive<'p, R>,
        low: Option<&[u8]>,
    ) -> Result<bool, Error> {
        let key = low.unwrap_or_default();
        let ppid = parent.pid();
        let pm = node_fault(ppid);
        let pn = latched(parent, ppid, self.owner)?;
        let j = pn.search(key, true).map_err(pm)?;
        if j >= pn.count() || pn.key(j).map_err(pm)? != key {
            return Ok(false);
        }
        if low.is_none() && pn.low().map_err(pm)?.is_some() {
            return Ok(false);
        }
        let lpid = pn.child(j).map_err(pm)?;
        let next_link = if j + 1 < pn.count() {
            Some((
                pn.child(j + 1).map_err(pm)?,
                pn.key(j + 1).map_err(pm)?.to_vec(),
            ))
        } else {
            None
        };
        let first = j == 0;
        let mut left = match low {
            None => None,
            Some(low) => match self.left_of(pager, (ppid, &pn), j, lpid, low)? {
                Some(x) => Some(x),
                None => return Ok(false),
            },
        };
        let mut leaf = pager.exclusive(lpid)?;
        let ln = latched(&leaf, lpid, self.owner)?;
        if !ln.is_leaf() {
            return Err(malformed(ppid));
        }
        let lf = node::fences(&ln).map_err(node_fault(lpid))?;
        let (Some(rpid), Some(lhigh)) = (lf.right, lf.high) else {
            return Ok(false);
        };
        if ln.count() > 0 || ln.incomplete() {
            return Ok(false);
        }
        let mut freed = pager.reserve();
        freed.free(lpid);
        if let Some(x) = left.as_mut().filter(|_| !first) {
            let xpid = x.pid();
            let xm = node_fault(xpid);
            let xn = latched(x, xpid, self.owner)?;
            let xf = node::fences(&xn).map_err(xm)?;
            let shrinks = xf.high.as_ref().map_or(0, Vec::len);
            if xn.room().map_err(xm)? + shrinks >= lhigh.len() {
                let x_items = xn.items().map_err(xm)?;
                let (unlinked, ()) = node::edit(parent, |n| {
                    n.remove(j);
                    Ok(())
                })
                .map_err(pm)?;
                let deleted = marked_deleted(&leaf)?;
                pager.update_all_with(freed, &mut [parent, x, &mut leaf], |p| {
                    p[0].copy_from_slice(&unlinked);
                    let bounds = Bounds {
                        high: Some(&lhigh),
                        right: Some(rpid),
                        ..xf.bounds()
                    };
                    node::build(p[1], 0, &x_items, bounds);
                    p[2].copy_from_slice(&deleted);
                })?;
                return Ok(true);
            }
        }
        let Some((next, sep)) = next_link.filter(|(c, k)| *c == rpid && *k == lhigh) else {
            return Ok(false);
        };
        let mut right = pager.exclusive(next)?;
        let rn = latched(&right, next, self.owner)?;
        let rm = node_fault(next);
        let grows = key.len().saturating_sub(sep.len());
        if rn.incomplete() || rn.room().map_err(rm)? < grows {
            return Ok(false);
        }
        let r_items = rn.items().map_err(rm)?;
        let rf = node::fences(&rn).map_err(rm)?;
        let x_page = match &left {
            Some(x) => {
                let xpid = x.pid();
                let xn = latched(x, xpid, self.owner)?;
                let xm = node_fault(xpid);
                Some((xn.items().map_err(xm)?, node::fences(&xn).map_err(xm)?))
            }
            None => None,
        };
        let (relinked, ()) = node::edit(parent, |n| {
            n.remove(j + 1);
            let mut items = n.view().items()?;
            items[j].child = Some(next);
            n.rebuild(&items)
        })
        .map_err(pm)?;
        let deleted = marked_deleted(&leaf)?;
        let mut pages: Vec<&mut PageExclusive<'p, R>> = vec![parent, &mut leaf, &mut right];
        pages.extend(left.as_mut());
        pager.update_all_with(freed, &mut pages, |p| {
            p[0].copy_from_slice(&relinked);
            p[1].copy_from_slice(&deleted);
            let r_bounds = Bounds { low, ..rf.bounds() };
            node::build(p[2], 0, &r_items, r_bounds);
            if let Some((x_items, xf)) = &x_page {
                let x_bounds = Bounds {
                    right: Some(next),
                    ..xf.bounds()
                };
                node::build(p[3], 0, x_items, x_bounds);
            }
        })?;
        Ok(true)
    }

    /// Returns the exclusive latch on the leaf whose right link names `lpid`,
    /// the child at slot `j` of the latched `parent`, given by page id and
    /// node, with low key `low`, or `None` if the leaf at the parent's first
    /// slot has no such left neighbour now.
    ///
    /// For a later slot, walks right from the child before it under the same
    /// parent; for the first, finds the neighbour under the parent's left
    /// sibling by a descent to the keys just below `low`. Refuses, under its
    /// latch, a leaf of the walk whose right link passes `low` without naming
    /// `lpid` or names a page whose low key is not its high key.
    fn left_of<'p, R: Runtime>(
        &self,
        pager: &'p Pager<R>,
        parent: (Pid, &Node),
        j: usize,
        lpid: Pid,
        low: &[u8],
    ) -> Result<Option<PageExclusive<'p, R>>, Error> {
        let (ppid, pn) = parent;
        let pm = node_fault(ppid);
        if j == 0 {
            let start = self.descend_before(pager, low, 0)?;
            let x = pager.exclusive(start)?;
            let xn = latched(&x, start, self.owner)?;
            let high = xn.high().map_err(node_fault(start))?;
            let linked = !xn.deleted() && xn.level() == 0 && xn.right() == Some(lpid);
            return Ok((linked && high == Some(low)).then_some(x));
        }
        let mut x = pager.exclusive(pn.child(j - 1).map_err(pm)?)?;
        loop {
            let xpid = x.pid();
            let xn = latched(&x, xpid, self.owner)?;
            let step = match (xn.right(), xn.high()) {
                (Some(r), _) if r == lpid => None,
                (Some(r), Ok(high)) if high < Some(low) => Some((r, high.map(<[u8]>::to_vec))),
                _ => return Err(Error::Page(x.refuse(Shape::Frame))),
            };
            let Some((r, high)) = step else {
                return Ok(Some(x));
            };
            let next = pager.exclusive(r)?;
            let follows = latched(&next, r, self.owner)
                .is_ok_and(|n| follows(&n, high.as_deref()).unwrap_or(false));
            if !follows {
                drop(next);
                return Err(Error::Page(x.refuse(Shape::Frame)));
            }
            x = next;
        }
    }

    /// Insert the downlink `item` into inner page `g` at `level`, which holds
    /// its key under an exclusive latch, splitting pages up the levels of
    /// `stack` as they fill. Returns false if another thread added the
    /// downlink first.
    ///
    /// Each change that adds a downlink clears the mark of the page it names,
    /// under that page's latch, and is skipped if another thread cleared it
    /// first. Each page a split adds below the root is marked until its own
    /// downlink is added. A split releases its latches before latching the
    /// parent level, so latches are taken top-down and left to right. A page
    /// without a downlink passed on the way to a parent is finished last.
    fn put<'p, R: Runtime>(
        &self,
        pager: &'p Pager<R>,
        mut g: PageExclusive<'p, R>,
        mut level: u16,
        mut stack: Vec<Pid>,
        mut item: Item,
    ) -> Result<bool, Error> {
        let mut first = true;
        let mut passed = Vec::new();
        let added = loop {
            let c = item.child.expect("a downlink names a child");
            let mut child = pager.exclusive(c)?;
            let cn = latched(&child, c, self.owner)?;
            let same = cn.low().map_err(node_fault(c))? == Some(item.key.as_slice());
            if !cn.incomplete() || cn.deleted() || cn.level() + 1 != level || !same {
                break !first;
            }
            let pid = g.pid();
            let malformed = node_fault(pid);
            let n = latched(&g, pid, self.owner)?;
            let i = n.search(&item.key, true).map_err(malformed)?;
            if n.room().map_err(malformed)? >= item.cost() {
                let (linked, ()) = node::edit(&g, |n| n.insert(i, &item)).map_err(malformed)?;
                let completed = marked_complete(&child)?;
                pager.update_all(&mut [&mut g, &mut child], |p| {
                    p[0].copy_from_slice(&linked);
                    p[1].copy_from_slice(&completed);
                });
                break true;
            }
            let mut items = n.items().map_err(malformed)?;
            items.insert(i, item.clone());
            let Some((sep, q)) =
                self.split_page(pager, &mut g, level, &items, i, Some(&mut child))?
            else {
                break true;
            };
            drop((child, g));
            first = false;
            let from = stack.pop().unwrap_or(self.root);
            level += 1;
            let (parent, skipped) = self.latch(pager, from, &sep, level)?;
            passed.extend(skipped);
            g = parent;
            item = Item::link(sep, q);
        };
        drop(g);
        for split in passed {
            self.finish(pager, split)?;
        }
        Ok(added)
    }

    /// Split page `g` at `level` to hold `items`, the item at `at` among
    /// them new, clearing the mark of the downlink's child `below` in the same
    /// change. Returns the separator and the new right page, which is marked
    /// until its downlink is added, or `None` when `g` is the root, whose
    /// halves move to two new pages under it.
    #[expect(clippy::too_many_arguments, reason = "group its arguments")]
    fn split_page<'p, R: Runtime>(
        &self,
        pager: &'p Pager<R>,
        g: &mut PageExclusive<'p, R>,
        level: u16,
        items: &[Item],
        at: usize,
        below: Option<&mut PageExclusive<'p, R>>,
    ) -> Result<Option<(Vec<u8>, Pid)>, Error> {
        let pid = g.pid();
        let n = latched(g, pid, self.owner)?;
        let f = node::fences(&n).map_err(node_fault(pid))?;
        let s = split_point(items, at, f.right.is_none());
        let sep = if level == 0 {
            separator(&items[s - 1].last(), &items[s].first())
        } else {
            items[s].first()
        };
        let (left, upper) = items.split_at(s);
        let completed = below.as_deref().map(marked_complete).transpose()?;
        let complete = |p: &mut [&mut [u8]], at: usize| {
            if let Some(c) = &completed {
                p[at].copy_from_slice(c);
            }
        };
        if pid == self.root {
            let mut new = pager.reserve();
            let a = new.page(FORMAT, kind_of(level), self.owner)?;
            let b = new.page(FORMAT, kind_of(level), self.owner)?;
            let root = [Item::link(Vec::new(), a), Item::link(sep.clone(), b)];
            let mut ga = new.latch(a);
            let mut gb = new.latch(b);
            let mut pages: Vec<&mut PageExclusive<'p, R>> = vec![g, &mut ga, &mut gb];
            pages.extend(below);
            pager.update_all_with(new, &mut pages, |p| {
                let a_bounds = Bounds {
                    low: None,
                    high: Some(&sep),
                    right: Some(b),
                };
                let b_bounds = Bounds {
                    low: Some(&sep),
                    high: None,
                    right: None,
                };
                let root_bounds = Bounds {
                    low: None,
                    high: None,
                    right: None,
                };
                node::build(p[1], level, left, a_bounds);
                node::build(p[2], level, upper, b_bounds);
                node::build(p[0], level + 1, &root, root_bounds);
                complete(p, 3);
            })?;
            return Ok(None);
        }
        let mut new = pager.reserve();
        let q = new.page(FORMAT, kind_of(level), self.owner)?;
        let mut gq = new.latch(q);
        let mut pages: Vec<&mut PageExclusive<'p, R>> = vec![g, &mut gq];
        pages.extend(below);
        pager.update_all_with(new, &mut pages, |p| {
            let left_bounds = Bounds {
                high: Some(&sep),
                right: Some(q),
                ..f.bounds()
            };
            let upper_bounds = Bounds {
                low: Some(&sep),
                ..f.bounds()
            };
            node::build(p[0], level, left, left_bounds);
            node::build_incomplete(p[1], level, upper, upper_bounds);
            complete(p, 2);
        })?;
        Ok(Some((sep, q)))
    }

    /// Returns a cursor over the entries between `lo` and `hi`.
    pub fn range(&self, lo: Bound<&[u8]>, hi: Bound<&[u8]>) -> Cursor {
        let from = match lo {
            Bound::Included(x) | Bound::Excluded(x) => x.to_vec(),
            Bound::Unbounded => Vec::new(),
        };
        Cursor {
            tree: *self,
            resume: Some(from),
            after: lo.map(<[u8]>::to_vec),
            hi: hi.map(<[u8]>::to_vec),
            buffered: VecDeque::new(),
        }
    }

    /// Returns a cursor over the entries that start with `prefix`.
    pub fn prefix(&self, prefix: &[u8]) -> Cursor {
        let end = prefix_end(prefix);
        self.range(Bound::Included(prefix), end.as_ref().map(Vec::as_slice))
    }
}

/// Returns the bound just past every byte string that starts with `prefix`.
pub fn prefix_end(prefix: &[u8]) -> Bound<Vec<u8>> {
    let Some(last) = prefix.iter().rposition(|&b| b != 0xFF) else {
        return Bound::Unbounded;
    };
    let mut end = prefix[..=last].to_vec();
    end[last] += 1;
    Bound::Excluded(end)
}

fn below(x: &[u8], hi: &Bound<Vec<u8>>) -> bool {
    match hi {
        Bound::Included(h) => x <= h.as_slice(),
        Bound::Excluded(h) => x < h.as_slice(),
        Bound::Unbounded => true,
    }
}

/// An ascending walk over a range of a tree's entries, one leaf at a time.
///
/// Between leaves it holds a key, the high key of the last leaf read, and
/// never a page id.
#[derive(Debug)]
pub struct Cursor {
    tree: BTree,
    /// The key the next leaf is found by, or `None` past the last leaf.
    resume: Option<Vec<u8>>,
    /// Entries at or below this bound have been returned or are out of range.
    after: Bound<Vec<u8>>,
    hi: Bound<Vec<u8>>,
    buffered: VecDeque<Vec<u8>>,
}

impl Cursor {
    /// Returns the next entry in the range, or `None` past its end.
    pub fn next<R: Runtime>(&mut self, pager: &Pager<R>) -> Result<Option<Vec<u8>>, Error> {
        loop {
            if let Some(e) = self.buffered.pop_front() {
                self.after = Bound::Excluded(e.clone());
                return Ok(Some(e));
            }
            let Some(from) = self.resume.take() else {
                return Ok(None);
            };
            let (entries, resume) = self.tree.at_leaf(pager, &from, |n| {
                let mut entries = Vec::new();
                for e in leaf::entries(n)? {
                    let past = match &self.after {
                        Bound::Included(x) => e >= *x,
                        Bound::Excluded(x) => e > *x,
                        Bound::Unbounded => true,
                    };
                    if !past {
                        continue;
                    }
                    if !below(&e, &self.hi) {
                        return Ok((entries, None));
                    }
                    entries.push(e);
                }
                let high = n.high()?.filter(|h| below(h, &self.hi));
                Ok((entries, high.map(<[u8]>::to_vec)))
            })?;
            self.buffered = entries.into();
            self.resume = resume;
        }
    }

    /// Returns every entry left in the range.
    pub fn collect<R: Runtime>(mut self, pager: &Pager<R>) -> Result<Vec<Vec<u8>>, Error> {
        let mut out = Vec::new();
        while let Some(e) = self.next(pager)? {
            out.push(e);
        }
        Ok(out)
    }
}

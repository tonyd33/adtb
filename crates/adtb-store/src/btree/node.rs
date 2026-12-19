use std::cmp::Ordering;

use crate::storage::{
    FIRST_EDITABLE, HEADER_LEN, PageKind, Pid, Shape, flags, format, header_edit, kind, kind_fault,
    owner,
};

pub(crate) const FORMAT: u16 = 2;

const RIGHT: usize = HEADER_LEN;
const COUNT: usize = 32;
const LEVEL: usize = 34;
const USED: usize = 36;
const HIGH: usize = 38;
const LOW: usize = 40;
const SLOTS: usize = 42;

const INCOMPLETE_SPLIT: u16 = 1 << 1;
const DELETED: u16 = 1 << 2;

const SLOT: usize = 2;
const LEN: usize = 2;
const CHILD: usize = 8;
const POSTING: u16 = 1 << 15;
const COUNT_LEN: usize = 2;

/// A page whose bytes are not a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Malformed;

/// A read-only view of a leaf or inner page.
///
/// Layout from offset 24: the right sibling's page id (0 for none), the slot
/// count, the level (0 for a leaf), the size of the cell area, which ends at
/// the page's end, the offset of the high key's cell and of the low key's
/// cell (0 for none), then one 2-byte cell offset per slot in key order. A
/// cell is a 2-byte key length and the key, followed in an inner page by the
/// child's page id. A leaf cell whose length has its top bit set is a
/// posting: its key is followed by a 2-byte count and that many remainders,
/// each a 1-byte length and its bytes, in increasing order, and it stands for
/// the entries that are its key followed by each remainder. Every field is
/// little-endian. A page of zero contents is
/// an empty leaf with no right sibling and no fences. Bit 1 of the header's
/// flags marks a page whose downlink is not yet in its parent, and bit 2 a
/// page unlinked from its tree.
#[derive(Clone, Copy, Debug)]
pub(super) struct Node<'a> {
    page: &'a [u8],
    count: usize,
    level: u16,
}

pub(super) fn kind_of(level: u16) -> PageKind {
    if level == 0 {
        PageKind::IndexLeaf
    } else {
        PageKind::IndexInner
    }
}

fn u16_at(page: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([page[at], page[at + 1]])
}

fn put_u16(page: &mut [u8], at: usize, v: usize) {
    let v = u16::try_from(v).expect("a page field fits in 16 bits");
    page[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

fn cell_len(key: usize, level: u16) -> usize {
    LEN + key + if level == 0 { 0 } else { CHILD }
}

/// Returns the bytes one item of `key` bytes takes in a page at `level`,
/// slot included.
pub(super) fn item_cost(key: usize, level: u16) -> usize {
    SLOT + cell_len(key, level)
}

/// Returns the bytes of a page available to slots, cells and the fence keys.
pub(super) fn capacity(page_size: usize) -> usize {
    page_size - SLOTS
}

impl<'a> Node<'a> {
    pub(super) fn new(page: &'a [u8]) -> Result<Node<'a>, Malformed> {
        if page.len() < SLOTS {
            return Err(Malformed);
        }
        let count = usize::from(u16_at(page, COUNT));
        let level = u16_at(page, LEVEL);
        let used = usize::from(u16_at(page, USED));
        if format(page) != FORMAT
            || kind(page) != kind_of(level) as u16
            || SLOTS + count * SLOT + used > page.len()
        {
            return Err(Malformed);
        }
        Ok(Node { page, count, level })
    }

    pub(super) fn level(&self) -> u16 {
        self.level
    }

    pub(super) fn is_leaf(&self) -> bool {
        self.level == 0
    }

    pub(super) fn count(&self) -> usize {
        self.count
    }

    pub(super) fn page_size(&self) -> usize {
        self.page.len()
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "a node reads page bytes; an owner its caller passes from the guard would remove it"
    )]
    pub(super) fn owner(&self) -> u32 {
        owner(self.page)
    }

    /// Returns whether the page's downlink is not yet in its parent.
    pub(super) fn incomplete(&self) -> bool {
        flags(self.page) & INCOMPLETE_SPLIT != 0
    }

    /// Returns whether the page was unlinked from its tree.
    pub(super) fn deleted(&self) -> bool {
        flags(self.page) & DELETED != 0
    }

    pub(super) fn right(&self) -> Option<Pid> {
        let mut p = [0; CHILD];
        p.copy_from_slice(&self.page[RIGHT..RIGHT + CHILD]);
        let p = Pid::from_le_bytes(p);
        (p != Pid::NONE).then_some(p)
    }

    fn cells_start(&self) -> usize {
        self.page.len() - usize::from(u16_at(self.page, USED))
    }

    fn free(&self) -> usize {
        self.cells_start() - SLOTS - self.count * SLOT
    }

    fn key_at(&self, at: usize) -> Result<&'a [u8], Malformed> {
        if at < self.cells_start() || at + LEN > self.page.len() {
            return Err(Malformed);
        }
        let len = usize::from(u16_at(self.page, at) & !POSTING);
        self.page.get(at + LEN..at + LEN + len).ok_or(Malformed)
    }

    /// Returns the bytes of the cell at `at`.
    fn cell_size(&self, at: usize) -> Result<usize, Malformed> {
        let key = self.key_at(at)?;
        let head = LEN + key.len();
        if u16_at(self.page, at) & POSTING == 0 {
            return Ok(head + if self.is_leaf() { 0 } else { CHILD });
        }
        let mut p = at + head;
        let n = self.page.get(p..p + COUNT_LEN).ok_or(Malformed)?;
        let n = usize::from(u16::from_le_bytes([n[0], n[1]]));
        p += COUNT_LEN;
        for _ in 0..n {
            p += 1 + usize::from(*self.page.get(p).ok_or(Malformed)?);
        }
        if p > self.page.len() {
            return Err(Malformed);
        }
        Ok(p - at)
    }

    /// Returns the remainders of the posting cell at `at`, or `None` for a
    /// cell that is not a posting, `Malformed` when they are none or do not
    /// increase.
    fn rest_at(&self, at: usize) -> Result<Option<Vec<&'a [u8]>>, Malformed> {
        let rest = self.stored_rest_at(at)?;
        if rest
            .as_ref()
            .is_some_and(|r| r.windows(2).any(|w| w[0] >= w[1]))
        {
            return Err(Malformed);
        }
        Ok(rest)
    }

    /// Returns the remainders of the posting cell at `at` in their stored
    /// order, or `None` for a cell that is not a posting, `Malformed` when
    /// they are none.
    fn stored_rest_at(&self, at: usize) -> Result<Option<Vec<&'a [u8]>>, Malformed> {
        let key = self.key_at(at)?;
        if u16_at(self.page, at) & POSTING == 0 {
            return Ok(None);
        }
        if !self.is_leaf() {
            return Err(Malformed);
        }
        let mut p = at + LEN + key.len();
        let n = self.page.get(p..p + COUNT_LEN).ok_or(Malformed)?;
        let n = usize::from(u16::from_le_bytes([n[0], n[1]]));
        p += COUNT_LEN;
        let mut rest = Vec::with_capacity(n.min(self.page.len()));
        for _ in 0..n {
            let len = usize::from(*self.page.get(p).ok_or(Malformed)?);
            rest.push(self.page.get(p + 1..p + 1 + len).ok_or(Malformed)?);
            p += 1 + len;
        }
        if rest.is_empty() {
            return Err(Malformed);
        }
        Ok(Some(rest))
    }

    fn slot(&self, i: usize) -> Result<usize, Malformed> {
        if i >= self.count {
            return Err(Malformed);
        }
        Ok(usize::from(u16_at(self.page, SLOTS + i * SLOT)))
    }

    pub(super) fn high(&self) -> Result<Option<&'a [u8]>, Malformed> {
        match usize::from(u16_at(self.page, HIGH)) {
            0 => Ok(None),
            at => self.key_at(at).map(Some),
        }
    }

    /// Returns the low key: every key of the page is at or above it, and the
    /// page's left sibling has it as its high key.
    pub(super) fn low(&self) -> Result<Option<&'a [u8]>, Malformed> {
        match usize::from(u16_at(self.page, LOW)) {
            0 => Ok(None),
            at => self.key_at(at).map(Some),
        }
    }

    /// Returns whether `x` is at or above the low key.
    pub(super) fn above_low(&self, x: &[u8]) -> Result<bool, Malformed> {
        Ok(self.low()?.is_none_or(|l| x >= l))
    }

    /// Returns the entry of slot `i` in a leaf, or the key of its posting, or
    /// its separator in an inner page.
    pub(super) fn key(&self, i: usize) -> Result<&'a [u8], Malformed> {
        self.key_at(self.slot(i)?)
    }

    /// Returns the remainders of slot `i` if it is a posting, `Malformed` when
    /// they are none or do not increase.
    pub(super) fn rest(&self, i: usize) -> Result<Option<Vec<&'a [u8]>>, Malformed> {
        self.rest_at(self.slot(i)?)
    }

    /// Returns the remainders of slot `i` in their stored order if it is a
    /// posting, `Malformed` when they are none.
    pub(super) fn stored_rest(&self, i: usize) -> Result<Option<Vec<&'a [u8]>>, Malformed> {
        self.stored_rest_at(self.slot(i)?)
    }

    pub(super) fn child(&self, i: usize) -> Result<Pid, Malformed> {
        if self.is_leaf() {
            return Err(Malformed);
        }
        let at = self.slot(i)?;
        let key = self.key_at(at)?;
        if u16_at(self.page, at) & POSTING != 0 {
            return Err(Malformed);
        }
        let end = at + LEN + key.len();
        let mut child = [0; CHILD];
        child.copy_from_slice(self.page.get(end..end + CHILD).ok_or(Malformed)?);
        Ok(Pid::from_le_bytes(child))
    }

    /// Returns the first slot whose key is not below `x`, or after it when
    /// `inclusive` is false.
    pub(super) fn search(&self, x: &[u8], inclusive: bool) -> Result<usize, Malformed> {
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let below = match self.key(mid)?.cmp(x) {
                Ordering::Less => true,
                Ordering::Equal => !inclusive,
                Ordering::Greater => false,
            };
            if below {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }

    /// Returns whether `x` is at or above the high key, so that it belongs to
    /// a page to the right.
    pub(super) fn beyond(&self, x: &[u8]) -> Result<bool, Malformed> {
        Ok(self.high()?.is_some_and(|h| x >= h))
    }

    /// Returns the child of an inner page that covers `x`.
    pub(super) fn child_for(&self, x: &[u8]) -> Result<Pid, Malformed> {
        self.child(self.search(x, false)?.saturating_sub(1))
    }

    /// Returns the bytes free for items once the cell area is compacted.
    pub(super) fn room(&self) -> Result<usize, Malformed> {
        let mut live = 0;
        for i in 0..self.count {
            live += self.cell_size(self.slot(i)?)?;
        }
        let high = self.high()?.map_or(0, |h| LEN + h.len());
        let low = self.low()?.map_or(0, |l| LEN + l.len());
        capacity(self.page.len())
            .checked_sub(self.count * SLOT + live + high + low)
            .ok_or(Malformed)
    }

    /// Returns the item of slot `i`, `Malformed` when it is a posting whose remainders do not
    /// increase.
    pub(super) fn item(&self, i: usize) -> Result<Item, Malformed> {
        let key = self.key(i)?.to_vec();
        match self.rest(i)? {
            Some(rest) => {
                Item::posting(key, rest.into_iter().map(<[u8]>::to_vec).collect()).ok_or(Malformed)
            }
            None if self.is_leaf() => Ok(Item::entry(key)),
            None => Ok(Item::link(key, self.child(i)?)),
        }
    }

    pub(super) fn items(&self) -> Result<Vec<Item>, Malformed> {
        (0..self.count).map(|i| self.item(i)).collect()
    }

    /// Returns whether `items` fit in the page beside its fence keys.
    pub(super) fn fits(&self, items: &[Item]) -> Result<bool, Malformed> {
        let f = fences(self)?;
        let fences: usize = [f.low, f.high]
            .iter()
            .flatten()
            .map(|k| LEN + k.len())
            .sum();
        Ok(items.iter().map(Item::cost).sum::<usize>() + fences <= capacity(self.page.len()))
    }
}

/// An entry of a leaf, a posting of a leaf, or a separator and its child in
/// an inner page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Item {
    key: Vec<u8>,
    child: Option<Pid>,
    /// The remainders of a posting, in increasing order, each at most 255
    /// bytes; empty for any other item, and for every item of an inner page.
    rest: Vec<Vec<u8>>,
}

/// Returns how `x` compares with `key` followed by `rest`.
pub(super) fn cmp_joined(x: &[u8], key: &[u8], rest: &[u8]) -> Ordering {
    if x.len() < key.len() {
        return match x.cmp(&key[..x.len()]) {
            Ordering::Equal => Ordering::Less,
            o => o,
        };
    }
    match x[..key.len()].cmp(key) {
        Ordering::Equal => x[key.len()..].cmp(rest),
        o => o,
    }
}

/// Returns `x`'s remainder after `key`, if `x` starts with `key` and the
/// remainder is short enough to be a posting's.
pub(super) fn remainder<'a>(x: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    x.strip_prefix(key)
        .filter(|r| r.len() <= usize::from(u8::MAX))
}

impl Item {
    pub(super) fn entry(entry: Vec<u8>) -> Item {
        Item {
            key: entry,
            child: None,
            rest: Vec::new(),
        }
    }

    pub(super) fn link(key: Vec<u8>, child: Pid) -> Item {
        Item {
            key,
            child: Some(child),
            rest: Vec::new(),
        }
    }

    fn cell_len(&self) -> usize {
        let rest = if self.rest.is_empty() {
            0
        } else {
            COUNT_LEN + self.rest.iter().map(|r| 1 + r.len()).sum::<usize>()
        };
        LEN + self.key.len() + self.child.map_or(0, |_| CHILD) + rest
    }

    pub(super) fn cost(&self) -> usize {
        SLOT + self.cell_len()
    }

    /// Returns the entries the item stands for, in order.
    pub(super) fn entries(&self) -> Vec<Vec<u8>> {
        if self.rest.is_empty() {
            return vec![self.key.clone()];
        }
        self.rest
            .iter()
            .map(|r| [&self.key[..], r].concat())
            .collect()
    }

    pub(super) fn last(&self) -> Vec<u8> {
        match self.rest.last() {
            Some(r) => [&self.key[..], r].concat(),
            None => self.key.clone(),
        }
    }

    pub(super) fn first(&self) -> Vec<u8> {
        match self.rest.first() {
            Some(r) => [&self.key[..], r].concat(),
            None => self.key.clone(),
        }
    }

    /// Returns the posting of `key` holding the remainders `rest`, or `None`
    /// unless `rest` is not empty, increasing and each remainder at most 255
    /// bytes.
    pub(super) fn posting(key: Vec<u8>, rest: Vec<Vec<u8>>) -> Option<Item> {
        let ordered = rest.windows(2).all(|w| w[0] < w[1]);
        let short = rest.iter().all(|r| r.len() <= usize::from(u8::MAX));
        (!rest.is_empty() && ordered && short).then_some(Item {
            key,
            child: None,
            rest,
        })
    }

    /// Returns the postings of `key` holding the remainders `rest` in their
    /// order, each costing at most `cap` unless it holds one remainder alone,
    /// or `None` unless `rest` is increasing and each remainder at most 255
    /// bytes.
    pub(super) fn postings(key: &[u8], rest: Vec<Vec<u8>>, cap: usize) -> Option<Vec<Item>> {
        if !rest.windows(2).all(|w| w[0] < w[1]) {
            return None;
        }
        let bare = Item::entry(key.to_vec()).cost() + COUNT_LEN;
        let mut out = Vec::new();
        let mut held = Vec::new();
        let mut cost = bare;
        for r in rest {
            if cost + 1 + r.len() > cap && !held.is_empty() {
                out.push(Item::posting(key.to_vec(), std::mem::take(&mut held))?);
                cost = bare;
            }
            cost += 1 + r.len();
            held.push(r);
        }
        if !held.is_empty() {
            out.push(Item::posting(key.to_vec(), held)?);
        }
        Some(out)
    }

    pub(super) fn key(&self) -> &[u8] {
        &self.key
    }

    pub(super) fn child(&self) -> Option<Pid> {
        self.child
    }

    pub(super) fn is_posting(&self) -> bool {
        !self.rest.is_empty()
    }

    /// Returns this posting holding `x` too, or `None` unless this is a
    /// posting and `x` is its key followed by a remainder it can hold and
    /// does not hold.
    pub(super) fn joined(&self, x: &[u8]) -> Option<Item> {
        if !self.is_posting() {
            return None;
        }
        let r = remainder(x, &self.key)?;
        let mut rest = self.rest.clone();
        let j = rest.partition_point(|s| s.as_slice() < r);
        rest.insert(j, r.to_vec());
        Item::posting(self.key.clone(), rest)
    }

    /// Keep the remainders of this posting below the first that, joined to
    /// the key, passes `x`, and return a posting of the others, `Malformed`
    /// when either part would be empty.
    pub(super) fn cut(&mut self, x: &[u8]) -> Result<Item, Malformed> {
        let j = self
            .rest
            .partition_point(|s| cmp_joined(x, &self.key, s) == Ordering::Greater);
        if j == 0 {
            return Err(Malformed);
        }
        let upper = Item::posting(self.key.clone(), self.rest[j..].to_vec()).ok_or(Malformed)?;
        self.rest.truncate(j);
        Ok(upper)
    }

    /// Returns this item with the entries `keep` refuses removed, `None` when
    /// it keeps none, and the number removed.
    pub(super) fn retained(&self, keep: &mut impl FnMut(&[u8]) -> bool) -> (Option<Item>, usize) {
        if !self.is_posting() {
            return if keep(&self.key) {
                (Some(self.clone()), 0)
            } else {
                (None, 1)
            };
        }
        let rest: Vec<Vec<u8>> = self
            .rest
            .iter()
            .filter(|r| keep(&[&self.key[..], r].concat()))
            .cloned()
            .collect();
        let gone = self.rest.len() - rest.len();
        (Item::posting(self.key.clone(), rest), gone)
    }
}

fn push_cell(page: &mut [u8], item: &Item) -> usize {
    let len = item.cell_len();
    let used = usize::from(u16_at(page, USED)) + len;
    let at = page.len() - used;
    let key = &item.key;
    let flag = if item.rest.is_empty() { 0 } else { POSTING };
    put_u16(page, at, key.len() | usize::from(flag));
    let mut p = at + LEN;
    page[p..p + key.len()].copy_from_slice(key);
    p += key.len();
    if let Some(c) = item.child {
        page[p..p + CHILD].copy_from_slice(&c.get().to_le_bytes());
        p += CHILD;
    }
    if !item.rest.is_empty() {
        put_u16(page, p, item.rest.len());
        p += COUNT_LEN;
        for r in &item.rest {
            page[p] = u8::try_from(r.len()).expect("a remainder fits in 255 bytes");
            page[p + 1..p + 1 + r.len()].copy_from_slice(r);
            p += 1 + r.len();
        }
    }
    put_u16(page, USED, used);
    at
}

fn fence_cell(page: &mut [u8], key: &[u8]) -> usize {
    push_cell(page, &Item::entry(key.to_vec()))
}

/// The fence keys of a node and its right sibling.
#[derive(Clone, Copy, Debug)]
pub(super) struct Bounds<'a> {
    pub low: Option<&'a [u8]>,
    pub high: Option<&'a [u8]>,
    pub right: Option<Pid>,
}

/// Write a node of `items` at `level` over `page`, keeping its owner and flags.
///
/// Panics:
/// - The items and fence keys do not fit.
/// - An item's child does not match the level.
pub(super) fn build(page: &mut [u8], level: u16, items: &[Item], bounds: Bounds) {
    build_flagged(page, level, items, bounds, flags(page));
}

/// Write a node over `page` as [`build`] does, marked as lacking its downlink in its parent.
///
/// Panics:
/// - The items and fence keys do not fit.
/// - An item's child does not match the level.
pub(super) fn build_incomplete(page: &mut [u8], level: u16, items: &[Item], bounds: Bounds) {
    build_flagged(page, level, items, bounds, flags(page) | INCOMPLETE_SPLIT);
}

#[expect(
    clippy::disallowed_methods,
    reason = "rewrites the header with the page's own owner; a header edit that keeps the owner would remove it"
)]
fn build_flagged(page: &mut [u8], level: u16, items: &[Item], bounds: Bounds, flags: u16) {
    let Bounds { low, high, right } = bounds;
    let header = header_edit(FORMAT, kind_of(level), owner(page), flags);
    page[FIRST_EDITABLE..HEADER_LEN].copy_from_slice(&header);
    page[HEADER_LEN..].fill(0);
    page[RIGHT..RIGHT + 8].copy_from_slice(&right.unwrap_or(Pid::NONE).get().to_le_bytes());
    put_u16(page, LEVEL, usize::from(level));
    if let Some(h) = high {
        let at = fence_cell(page, h);
        put_u16(page, HIGH, at);
    }
    if let Some(l) = low {
        let at = fence_cell(page, l);
        put_u16(page, LOW, at);
    }
    for (i, item) in items.iter().enumerate() {
        assert_eq!(
            item.child.is_some(),
            level > 0,
            "item does not suit level {level}"
        );
        assert!(
            item.rest.is_empty() || level == 0,
            "a posting lies only in a leaf"
        );
        let at = push_cell(page, item);
        put_u16(page, SLOTS + i * SLOT, at);
    }
    put_u16(page, COUNT, items.len());
    assert!(
        SLOTS + items.len() * SLOT <= page.len() - usize::from(u16_at(page, USED)),
        "items overflow the page"
    );
}

/// The fence keys and right sibling of a node, copied.
#[derive(Clone, Debug)]
pub(super) struct Fences {
    low: Option<Vec<u8>>,
    pub high: Option<Vec<u8>>,
    pub right: Option<Pid>,
}

impl Fences {
    pub(super) fn bounds(&self) -> Bounds<'_> {
        Bounds {
            low: self.low.as_deref(),
            high: self.high.as_deref(),
            right: self.right,
        }
    }
}

pub(super) fn fences(node: &Node) -> Result<Fences, Malformed> {
    Ok(Fences {
        low: node.low()?.map(<[u8]>::to_vec),
        high: node.high()?.map(<[u8]>::to_vec),
        right: node.right(),
    })
}

/// Returns how `page` is out of shape as a node of `owner`: of another kind, format or owner, or
/// with a header, slot, cell or fence its own bytes contradict. Returns `None` for a whole node.
pub(super) fn shape(page: &[u8], owner: u32) -> Option<Shape> {
    if page.len() < SLOTS {
        return Some(Shape::Frame);
    }
    let level = u16_at(page, LEVEL);
    if kind(page) != PageKind::IndexLeaf as u16 && kind(page) != PageKind::IndexInner as u16 {
        return Some(kind_fault(page));
    }
    if format(page) != FORMAT {
        return Some(Shape::Format);
    }
    if kind(page) != kind_of(level) as u16 {
        return Some(Shape::Kind);
    }
    let Ok(n) = Node::new(page) else {
        return Some(Shape::Frame);
    };
    if n.owner() != owner {
        return Some(Shape::Owner);
    }
    let whole = |n: &Node| -> Result<bool, Malformed> {
        n.items()?;
        n.room()?;
        let fenced = n.high()?.is_some() == n.right().is_some();
        Ok(fenced && (n.is_leaf() || n.count() > 0))
    };
    match whole(&n) {
        Ok(true) => None,
        _ => Some(Shape::Frame),
    }
}

/// Returns a copy of `page`, a node, as `f` changes it, and what `f` returns.
pub(super) fn edit<T>(
    page: &[u8],
    f: impl FnOnce(&mut NodeMut) -> Result<T, Malformed>,
) -> Result<(Vec<u8>, T), Malformed> {
    let mut copy = page.to_vec();
    let made = f(&mut NodeMut::new(&mut copy)?)?;
    Ok((copy, made))
}

/// A node over a page its caller may change, checked as [`Node::new`] checks one.
#[derive(Debug)]
pub(super) struct NodeMut<'a> {
    page: &'a mut [u8],
    count: usize,
    level: u16,
}

impl<'a> NodeMut<'a> {
    pub(super) fn new(page: &'a mut [u8]) -> Result<NodeMut<'a>, Malformed> {
        let Node { count, level, .. } = Node::new(page)?;
        Ok(NodeMut { page, count, level })
    }

    pub(super) fn view(&self) -> Node<'_> {
        Node {
            page: self.page,
            count: self.count,
            level: self.level,
        }
    }

    /// Rewrite the page to hold `items` with its own fence keys and right sibling. Returns
    /// [`Malformed`] when they do not fit beside its fence keys or do not suit its level.
    pub(super) fn rebuild(&mut self, items: &[Item]) -> Result<(), Malformed> {
        let f = fences(&self.view())?;
        let leaf = self.level == 0;
        let suit = |i: &Item| i.child.is_none() == leaf && (leaf || i.rest.is_empty());
        if !items.iter().all(suit) || !self.view().fits(items)? {
            return Err(Malformed);
        }
        build(self.page, self.level, items, f.bounds());
        self.count = items.len();
        Ok(())
    }

    /// Insert `item` at slot `i`, compacting the cell area first if its free gap is too small.
    ///
    /// Panics:
    /// - The item does not fit, does not suit the level, or `i` is past the slots.
    pub(super) fn insert(&mut self, i: usize, item: &Item) -> Result<(), Malformed> {
        if self.view().free() < item.cost() {
            let items = self.view().items()?;
            self.rebuild(&items)?;
        }
        let count = self.count;
        assert!(self.view().free() >= item.cost(), "item overflows the page");
        assert!(i <= count, "slot {i} is past {count}");
        assert_eq!(
            item.child.is_some(),
            self.level > 0,
            "item does not suit level {}",
            self.level
        );
        let at = push_cell(self.page, item);
        let slot = SLOTS + i * SLOT;
        self.page
            .copy_within(slot..SLOTS + count * SLOT, slot + SLOT);
        put_u16(self.page, slot, at);
        put_u16(self.page, COUNT, count + 1);
        self.count = count + 1;
        Ok(())
    }

    /// Replace the cell of slot `i` by `item`, compacting the cell area first if its free gap is
    /// too small. The old cell stays as garbage.
    ///
    /// Panics:
    /// - The item does not fit, or there is no slot `i`.
    pub(super) fn replace(&mut self, i: usize, item: &Item) -> Result<(), Malformed> {
        assert!(i < self.count, "slot {i} is past {}", self.count);
        if self.view().free() < item.cell_len() {
            let mut items = self.view().items()?;
            items[i] = item.clone();
            return self.rebuild(&items);
        }
        let at = push_cell(self.page, item);
        put_u16(self.page, SLOTS + i * SLOT, at);
        Ok(())
    }

    /// Remove slot `i`. Its cell stays as garbage until the page is compacted.
    ///
    /// Panics:
    /// - There is no slot `i`.
    pub(super) fn remove(&mut self, i: usize) {
        let count = self.count;
        assert!(i < count, "slot {i} is past {count}");
        let slot = SLOTS + i * SLOT;
        self.page
            .copy_within(slot + SLOT..SLOTS + count * SLOT, slot);
        put_u16(self.page, SLOTS + (count - 1) * SLOT, 0);
        put_u16(self.page, COUNT, count - 1);
        self.count = count - 1;
    }

    /// Mark the page as lacking its downlink in its parent, or clear the mark.
    pub(super) fn set_incomplete(&mut self, incomplete: bool) {
        self.set_flag(INCOMPLETE_SPLIT, incomplete);
    }

    /// Mark the page as unlinked from its tree.
    pub(super) fn set_deleted(&mut self) {
        self.set_flag(DELETED, true);
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "rewrites the header with the page's own owner; a header edit that keeps the owner would remove it"
    )]
    fn set_flag(&mut self, flag: u16, on: bool) {
        let rest = flags(self.page) & !flag;
        let mark = if on { flag } else { 0 };
        let header = header_edit(FORMAT, kind_of(self.level), owner(self.page), rest | mark);
        self.page[FIRST_EDITABLE..HEADER_LEN].copy_from_slice(&header);
    }
}

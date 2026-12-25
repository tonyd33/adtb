use crate::runtime::Runtime;
use crate::storage::{PageExclusive, Pager, Pid, Shape};

use super::node::{self, Bounds, Item, Malformed, Node};
use super::tree::{BTree, Error, Rot, latched, malformed, marked_deleted, node_fault, visit};

/// How many unlinks this process made of each kind: of a page above the leaves, onto the left
/// sibling under the same parent, of a first child whose left neighbour is under another parent,
/// and of a page two or more levels above the leaves.
#[cfg(test)]
pub(super) static UNLINKED: [std::sync::atomic::AtomicUsize; 4] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; 4];

/// The kinds [`UNLINKED`] counts, by index.
#[cfg(test)]
pub(super) const DISSOLVED: usize = 0;
#[cfg(test)]
pub(super) const ONTO_LEFT: usize = 1;
#[cfg(test)]
pub(super) const ACROSS_PARENTS: usize = 2;
#[cfg(test)]
pub(super) const ABOVE_ONE: usize = 3;

#[cfg(test)]
fn count(kind: usize) {
    UNLINKED[kind].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// The left sibling of a page to unlink: its items and fences, and whether it has room for the
/// page's range.
struct LeftSibling {
    items: Vec<Item>,
    fences: node::Fences,
    fits: bool,
}

/// What one attempt to unlink a page did.
struct Attempt {
    unlinked: bool,
    /// Whether the page's parent had one child.
    only: bool,
}

/// A page to unlink under its latched parent: its slot there, its latch and its left sibling's,
/// the sibling's items and fences and whether it has room for the page's range, the page's right
/// link and high key, what it hands over and its cost, and the downlink after it in the parent
/// when that is its right sibling.
struct Doomed<'p, R: Runtime> {
    j: usize,
    page: PageExclusive<'p, R>,
    left: Option<PageExclusive<'p, R>>,
    x_page: Option<LeftSibling>,
    rpid: Pid,
    lhigh: Vec<u8>,
    moved: Vec<Item>,
    cost: usize,
    next_link: Option<(Pid, Vec<u8>)>,
}

impl BTree {
    /// Unlink the page at `level` whose low key is `low`, `None` for the leftmost of its level,
    /// from its parent and its siblings, and free it, in one change: a leaf once it is empty, a
    /// page one level above the leaves once its one child is an empty leaf, and a page higher up
    /// once it has one child, whatever that child holds, when the unlink of the child as its
    /// parent's only child needs it. Returns whether it did.
    ///
    /// The page's range, and its one child, go to its left sibling under the same parent, whose
    /// high key becomes the page's and whose last child the child. If there is none, or it has no
    /// room, they go to the right sibling, whose low key and separator in the parent become the
    /// page's and whose first child the child; the left sibling, under this parent or the one
    /// before, then only takes the page's right link. It latches the parent, then the left
    /// sibling, then the page and its right sibling. A page that is its parent's only child is
    /// unlinked once its parent has been. Does nothing if the page is the root, the rightmost of
    /// its level or lacks its downlink, or if neither sibling can take its range. Fail with
    /// `Malformed` naming the parent when the page under the downlink is at another level.
    pub(super) fn unlink<R: Runtime>(
        &self,
        pager: &Pager<R>,
        low: Option<&[u8]>,
        level: u16,
    ) -> Result<bool, Error> {
        if self.height(pager)? <= level {
            return Ok(false);
        }
        let Attempt {
            unlinked: done,
            only,
        } = self.unlink_once(pager, low, level)?;
        if done || !only {
            return Ok(done);
        }
        let above = self.low_at(pager, low.unwrap_or_default(), level + 1)?;
        Ok(self.unlink(pager, above.as_deref(), level + 1)?
            && self.unlink_once(pager, low, level)?.unlinked)
    }

    /// Unlink the page at `level` whose low key is `low` as [`BTree::unlink`] does, unlinking no
    /// parent. Returns whether it did, and whether the page's parent had one child.
    fn unlink_once<R: Runtime>(
        &self,
        pager: &Pager<R>,
        low: Option<&[u8]>,
        level: u16,
    ) -> Result<Attempt, Error> {
        let key = low.unwrap_or_default();
        let before = low
            .map(|l| self.descend_before(pager, l, level))
            .transpose()?;
        let (mut parent, passed) = self.latch(pager, self.root(), key, level + 1)?;
        let ppid = parent.pid();
        let only = latched(&parent, ppid, self.owner())?.count() == 1;
        let done = match self.unlink_under(pager, &mut parent, before, low, level) {
            Err(Error::Rot(Rot::Malformed(p))) if p == ppid => {
                Err(Error::Page(parent.refuse(Shape::Frame)))
            }
            done => {
                drop(parent);
                done
            }
        };
        self.finish_all(pager, passed)?;
        #[cfg(test)]
        if matches!(done, Ok(true)) {
            if level > 0 {
                count(DISSOLVED);
            }
            if level > 1 {
                count(ABOVE_ONE);
            }
        }
        Ok(Attempt {
            unlinked: done?,
            only,
        })
    }

    /// Returns what the page `ln`, with id `lpid` and low key `key`, hands its sibling: nothing for
    /// an empty leaf, the downlink to its one child for a page one level above the leaves whose
    /// child is an empty leaf or for a page higher up with one child, unread; `None` for any other
    /// page or one lacking its downlink.
    fn moved<R: Runtime>(
        &self,
        pager: &Pager<R>,
        ln: &Node,
        lpid: Pid,
        key: &[u8],
    ) -> Result<Option<Vec<Item>>, Error> {
        let moved = match (ln.level(), ln.count()) {
            (0, 0) => Vec::new(),
            (l, 1) if l > 0 => vec![Item::link(
                key.to_vec(),
                ln.child(0).map_err(node_fault(lpid))?,
            )],
            _ => return Ok(None),
        };
        let empty = |n: &Node| Ok(n.is_leaf() && n.count() == 0);
        let child = moved.first().and_then(Item::child);
        let full = match child {
            Some(c) if ln.level() == 1 => !visit(pager, self.owner(), c, empty)?,
            _ => false,
        };
        Ok((!ln.incomplete() && !full).then_some(moved))
    }

    /// Returns the latched `x` as a left sibling that needs room for `needs` bytes more once its
    /// high key is gone.
    fn sibling<R: Runtime>(
        &self,
        x: &PageExclusive<'_, R>,
        needs: usize,
    ) -> Result<LeftSibling, Error> {
        let xpid = x.pid();
        let xm = node_fault(xpid);
        let xn = latched(x, xpid, self.owner())?;
        let xf = node::fences(&xn).map_err(xm)?;
        let shrinks = xf.high.as_ref().map_or(0, Vec::len);
        let fits = xn.room().map_err(xm)? + shrinks >= needs;
        Ok(LeftSibling {
            items: xn.items().map_err(xm)?,
            fences: xf,
            fits,
        })
    }

    /// Latch the page at `level` whose low key is `low` under the latched `parent`, and its left
    /// sibling. Returns them with what the page hands over, `None` when it is not to be unlinked.
    /// Returns [`Rot::Malformed`] naming `parent` for a fault judged under its latch.
    fn doomed<'p, R: Runtime>(
        &self,
        pager: &'p Pager<R>,
        parent: &PageExclusive<'p, R>,
        before: Option<Pid>,
        low: Option<&[u8]>,
        level: u16,
    ) -> Result<Option<Doomed<'p, R>>, Error> {
        let key = low.unwrap_or_default();
        let ppid = parent.pid();
        let pn = latched(parent, ppid, self.owner())?;
        let Some(link) = downlink(&pn, low).map_err(node_fault(ppid))? else {
            return Ok(None);
        };
        let left = match low {
            None => None,
            Some(low) => match self.left_of(pager, ppid, &pn, before, &link, level, low)? {
                Some(x) => Some(x),
                None => return Ok(None),
            },
        };
        let lpid = link.child;
        let page = pager.exclusive(lpid)?;
        let ln = latched(&page, lpid, self.owner())?;
        if ln.level() != level {
            return Err(malformed(ppid));
        }
        let lf = node::fences(&ln).map_err(node_fault(lpid))?;
        let (Some(rpid), Some(lhigh)) = (lf.right, lf.high) else {
            return Ok(None);
        };
        let Some(moved) = self.moved(pager, &ln, lpid, key)? else {
            return Ok(None);
        };
        let cost = moved.iter().map(Item::cost).sum::<usize>();
        let x_page = (left.as_ref())
            .map(|x| self.sibling(x, lhigh.len() + cost))
            .transpose()?;
        let next_link = link.next.filter(|(c, k)| *c == rpid && *k == lhigh);
        Ok(Some(Doomed {
            j: link.slot,
            page,
            left,
            x_page,
            rpid,
            lhigh,
            moved,
            cost,
            next_link,
        }))
    }

    /// Returns [`Rot::Malformed`] naming `parent` for a fault judged under its latch.
    fn unlink_under<'p, R: Runtime>(
        &self,
        pager: &'p Pager<R>,
        parent: &mut PageExclusive<'p, R>,
        before: Option<Pid>,
        low: Option<&[u8]>,
        level: u16,
    ) -> Result<bool, Error> {
        let Some(d) = self.doomed(pager, parent, before, low, level)? else {
            return Ok(false);
        };
        let Doomed {
            j,
            mut page,
            mut left,
            x_page,
            rpid,
            lhigh,
            moved,
            cost,
            next_link,
        } = d;
        let pm = node_fault(parent.pid());
        let mut freed = pager.reserve();
        freed.free(page.pid());
        let deleted = marked_deleted(&page)?;
        if let (
            true,
            Some(x),
            Some(LeftSibling {
                items: x_items,
                fences: xf,
                fits: true,
            }),
        ) = (j > 0, left.as_mut(), &x_page)
        {
            let x_items = [x_items.clone(), moved].concat();
            let (unlinked, ()) = node::edit(parent, |n| {
                n.remove(j);
                Ok(())
            })
            .map_err(pm)?;
            pager.update_all_with(freed, &mut [parent, x, &mut page], |p| {
                p[0].copy_from_slice(&unlinked);
                let bounds = Bounds {
                    high: Some(&lhigh),
                    right: Some(rpid),
                    ..xf.bounds()
                };
                node::build(p[1], level, &x_items, bounds);
                p[2].copy_from_slice(&deleted);
            })?;
            #[cfg(test)]
            count(ONTO_LEFT);
            return Ok(true);
        }
        let Some((next, sep)) = next_link else {
            return Ok(false);
        };
        let mut right = pager.exclusive(next)?;
        let rn = latched(&right, next, self.owner())?;
        let rm = node_fault(next);
        let grows = low.unwrap_or_default().len().saturating_sub(sep.len()) + cost;
        if rn.incomplete() || rn.room().map_err(rm)? < grows {
            return Ok(false);
        }
        let r_items = [moved, rn.items().map_err(rm)?].concat();
        let rf = node::fences(&rn).map_err(rm)?;
        let (relinked, ()) = node::edit(parent, |n| {
            n.remove(j + 1);
            let mut items = n.view().items()?;
            items[j] = Item::link(items[j].key().to_vec(), next);
            n.rebuild(&items)
        })
        .map_err(pm)?;
        let mut pages: Vec<&mut PageExclusive<'p, R>> = vec![parent, &mut page, &mut right];
        pages.extend(left.as_mut());
        pager.update_all_with(freed, &mut pages, |p| {
            p[0].copy_from_slice(&relinked);
            p[1].copy_from_slice(&deleted);
            let r_bounds = Bounds { low, ..rf.bounds() };
            node::build(p[2], level, &r_items, r_bounds);
            if let Some(LeftSibling {
                items: x_items,
                fences: xf,
                ..
            }) = &x_page
            {
                let x_bounds = Bounds {
                    right: Some(next),
                    ..xf.bounds()
                };
                node::build(p[3], level, x_items, x_bounds);
            }
        })?;
        #[cfg(test)]
        if j == 0 && left.is_some() {
            count(ACROSS_PARENTS);
        }
        Ok(true)
    }
}

/// The slot of a downlink, its child, and the downlink after it with its key.
pub(super) struct Downlink {
    pub(super) slot: usize,
    pub(super) child: Pid,
    next: Option<(Pid, Vec<u8>)>,
}

/// Returns the slot of the downlink in `pn` whose key is `low`, `None` for the first of the level,
/// its child and the downlink after it with its key; `None` when `pn` has no such downlink.
fn downlink(pn: &Node, low: Option<&[u8]>) -> Result<Option<Downlink>, Malformed> {
    let key = low.unwrap_or_default();
    let j = pn.search(key, true)?;
    if j >= pn.count() || pn.key(j)? != key || (low.is_none() && pn.low()?.is_some()) {
        return Ok(None);
    }
    let next = (j + 1 < pn.count())
        .then(|| Ok((pn.child(j + 1)?, pn.key(j + 1)?.to_vec())))
        .transpose()?;
    Ok(Some(Downlink {
        slot: j,
        child: pn.child(j)?,
        next,
    }))
}

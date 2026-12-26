//! Check a file's structures against each other and report each problem.

mod mend;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use crate::btree::{self, BTree, Index};
use crate::heap::{Flags, Headed, Heap, HeapNo, LargeStore, Link, successor};
use crate::key::{CtorId, Tid, listed};
use crate::mvcc::{CommitLog, Transactions};
use crate::runtime::Runtime;
use crate::storage::{self, Damage, PageError, PageKind, Pager, Pid};

pub use mend::{Mended, finish_splits, lower_overcounted, mend_store};

/// The heaps and indexes of one sum, as the caller knows them.
#[derive(Debug)]
pub struct Sum<'a> {
    /// Each constructor's heap.
    pub heaps: Vec<(CtorId, &'a Heap)>,
    /// Every index over constructors of the sum.
    pub indexes: Vec<&'a Index>,
}

/// Every structure of a database file, as the caller names them. A sum's large-value store is
/// the one its heaps name.
///
/// Precondition: every allocated page belongs to exactly one structure listed, or is in `pages`.
#[derive(Debug)]
pub struct Inventory<'a, R: Runtime> {
    pub transactions: Option<&'a Transactions<R>>,
    pub sums: Vec<Sum<'a>>,
    /// B-link trees outside any index.
    pub trees: Vec<BTree>,
    /// Pages the caller refers to outside every structure listed.
    pub pages: Vec<Pid>,
}

impl<R: Runtime> Inventory<'_, R> {
    /// Returns the root page of each heap, large-value store, index and tree listed, and `pages`.
    pub fn roots(&self) -> BTreeSet<Pid> {
        let Inventory {
            transactions: _,
            sums,
            trees,
            pages,
        } = self;
        let mut out: BTreeSet<Pid> = pages.iter().copied().collect();
        out.extend(trees.iter().map(BTree::root));
        for Sum { heaps, indexes } in sums {
            out.extend(heaps.iter().flat_map(|(_, h)| [h.root(), h.large().root()]));
            out.extend(indexes.iter().map(|i| i.tree().root()));
        }
        out
    }
}

impl<R: Runtime> Default for Inventory<'_, R> {
    fn default() -> Self {
        Inventory {
            transactions: None,
            sums: Vec::new(),
            trees: Vec::new(),
            pages: Vec::new(),
        }
    }
}

/// The structure a page belongs to, by the owner its pages carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Owner {
    CommitLog,
    Heap(HeapNo),
    LargeStore(u32),
    /// A B-link tree, an index's or one outside any index.
    Tree(u32),
    /// The pages the caller lists outside every structure.
    Caller,
}

impl std::fmt::Display for Owner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Owner::CommitLog => f.write_str("commit log"),
            Owner::Heap(id) => write!(f, "heap {id}"),
            Owner::LargeStore(id) => write!(f, "large-value store {id}"),
            Owner::Tree(id) => write!(f, "tree {id}"),
            Owner::Caller => f.write_str("the caller"),
        }
    }
}

/// What is wrong with one page.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Problem {
    /// The pager refuses the page.
    Damaged(Damage),
    /// Allocated, and no structure refers to it.
    Leaked,
    /// A structure refers to it, and it is free.
    Unallocated,
    /// Two structures refer to it.
    Shared(Owner, Owner),
    /// The check of the structure owning it refuses it.
    Structure(Owner, String),
    /// The head of an out-of-line value in `slot` counts `count` versions and only `versions`
    /// point at it.
    Overcounted {
        slot: u16,
        count: u32,
        versions: u32,
    },
    /// A directory page of a heap or a large-value store has an entry that promises less than
    /// its child holds, as a crash during a change below it may leave.
    Unsettled(Owner, String),
}

impl Problem {
    /// Returns whether [`mend_store`] mends the problem.
    #[cfg(any(test, feature = "testing"))]
    pub fn mended(&self) -> bool {
        matches!(self, Problem::Overcounted { .. } | Problem::Unsettled(..))
    }
}

/// How much [`verify_with`] checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Depth {
    /// Check every page and the whole retained log as the pager does, its findings kept as the
    /// pager gives them. Without it, only the pages the structures read are verified, as every
    /// read verifies them.
    log: bool,
    /// Check every index's own structure, and with `contents` its entries against the heaps.
    /// Without it, the indexes are read only for the pages they own.
    indexes: bool,
    /// Check every heap's rows and version chains, every large-value store's counts and writers,
    /// every directory's settled entries and every index entry. Without it, only the checks that
    /// decide which pages a structure owns run, and the pager checks each page a structure owns.
    contents: bool,
}

impl Depth {
    #[cfg(any(test, feature = "testing"))]
    pub const FULL: Depth = Depth {
        log: true,
        indexes: true,
        contents: true,
    };
    pub const STRUCTURE: Depth = Depth {
        log: false,
        indexes: true,
        contents: true,
    };
    /// What a live run of `verify` cannot check exactly: the heaps, large values and allocation.
    pub const FILE: Depth = Depth {
        log: false,
        indexes: false,
        contents: true,
    };
    /// The pages each structure owns, each checked by the pager, and so the pages leaked.
    pub const OWNERSHIP: Depth = Depth {
        log: false,
        indexes: true,
        contents: false,
    };
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Finding {
    pub pid: Pid,
    pub problem: Problem,
}

impl Finding {
    /// Returns the finding as a person reads it, each structure written as `name` writes it.
    pub fn text(&self, name: impl Fn(Owner) -> String) -> String {
        let page = self.pid.get();
        match &self.problem {
            Problem::Damaged(damage) => format!("page {page} {damage}"),
            Problem::Leaked => format!("page {page} is allocated and nothing refers to it"),
            Problem::Unallocated => format!("page {page} is free and a structure refers to it"),
            Problem::Shared(a, b) => {
                format!("page {page} is held by both {} and {}", name(*a), name(*b))
            }
            Problem::Structure(owner, what) => format!("page {page} of {}: {what}", name(*owner)),
            Problem::Overcounted {
                slot,
                count,
                versions,
            } => format!(
                "page {page} slot {slot} counts {count} versions and {versions} point at it"
            ),
            Problem::Unsettled(owner, what) => {
                format!("page {page} is unsettled: {}: {what}", name(*owner))
            }
        }
    }
}

impl std::fmt::Display for Finding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text(|o| o.to_string()))
    }
}

/// What [`verify`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// Each problem found, by page.
    pub findings: Vec<Finding>,
    /// What the pager's own check of every page and the retained log found.
    pub pager: Vec<storage::Finding>,
    /// The transaction of every commit record in the retained log, in log order.
    pub commits: Vec<u64>,
    /// Every structure was read whole. Pages are found leaked only then.
    pub complete: bool,
}

impl Report {
    /// Returns whether nothing is wrong.
    #[cfg(any(test, feature = "testing"))]
    pub fn is_clean(&self) -> bool {
        self.findings.is_empty() && self.pager.is_empty()
    }

    /// Returns the pages found leaked.
    pub fn leaked(&self) -> Vec<Pid> {
        self.findings
            .iter()
            .filter(|f| f.problem == Problem::Leaked)
            .map(|f| f.pid)
            .collect()
    }

    /// Returns the findings [`mend_store`] does not mend.
    #[cfg(any(test, feature = "testing"))]
    pub fn unmended(&self) -> Vec<&Finding> {
        self.findings
            .iter()
            .filter(|f| !f.problem.mended())
            .collect()
    }
}

struct Walk<'p, R: Runtime> {
    pager: &'p Pager<R>,
    findings: Vec<Finding>,
    owners: BTreeMap<Pid, Owner>,
    complete: bool,
    depth: Depth,
}

impl<'p, R: Runtime> Walk<'p, R> {
    fn new(pager: &'p Pager<R>, depth: Depth) -> Self {
        Walk {
            pager,
            findings: Vec::new(),
            owners: BTreeMap::new(),
            complete: true,
            depth,
        }
    }

    fn report(self, pager: Vec<storage::Finding>, commits: Vec<u64>) -> Report {
        let mut findings = self.findings;
        findings.sort();
        findings.dedup();
        Report {
            findings,
            pager,
            commits,
            complete: self.complete,
        }
    }

    fn found(&mut self, pid: Pid, problem: Problem) {
        self.findings.push(Finding { pid, problem });
    }

    fn structure(&mut self, pid: Pid, owner: Owner, what: impl Into<String>) {
        self.found(pid, Problem::Structure(owner, what.into()));
    }

    /// Report each chunk a pointer on heap page `pid` names on a store page holding no chunk
    /// there, on that page and naming the page holding the pointer: either may be wrong. Returns
    /// whether the pages read, reporting the damage that stopped them otherwise.
    fn named_unheld(&mut self, heap: &Heap, pid: Pid) -> bool {
        let owner = Owner::Heap(heap.id());
        let named = match heap.chunks_named_unheld(self.pager, pid) {
            Ok(named) => named,
            Err(e) => {
                self.damaged(e);
                return false;
            }
        };
        for (t, namer) in named {
            let what = format!(
                "slot {} holds no chunk that page {} names",
                t.slot(),
                namer.get()
            );
            self.structure(Pid::of(t), owner, what);
        }
        true
    }

    fn damaged(&mut self, e: PageError) {
        self.found(e.pid, Problem::Damaged(e.damage));
        self.complete = false;
    }

    /// Enter `pages` as `owner`'s. Returns whether nothing owned any of them before.
    fn own(&mut self, owner: Owner, pages: impl IntoIterator<Item = Pid>) -> bool {
        let mut alone = true;
        for pid in pages {
            if let Some(other) = self.owners.insert(pid, owner) {
                self.found(pid, Problem::Shared(other, owner));
                alone = false;
            }
            if !self.depth.contents
                && let Err(e) = self.pager.read(pid)
            {
                self.damaged(e);
            }
        }
        alone
    }

    /// Enter `pages` as [`Walk::own`] does. Returns false when they were not read.
    fn owned(&mut self, owner: Owner, pages: Result<Vec<Pid>, PageError>) -> bool {
        match pages {
            Ok(pages) => self.own(owner, pages),
            Err(e) => {
                self.damaged(e);
                false
            }
        }
    }

    fn listed(
        &mut self,
        found: Result<Vec<(Pid, String)>, PageError>,
        problem: impl Fn(String) -> Problem,
    ) {
        match found {
            Ok(found) => {
                for (pid, what) in found {
                    self.found(pid, problem(what));
                }
            }
            Err(e) => self.damaged(e),
        }
    }

    fn tree_error(&mut self, tree: BTree, e: btree::Error) {
        let owner = Owner::Tree(tree.owner());
        match e {
            btree::Error::Page(e) => self.damaged(e),
            btree::Error::Rot(btree::Rot::Malformed(pid)) => {
                self.complete = false;
                self.structure(pid, owner, "breaks the tree's structure");
            }
            e @ (btree::Error::Rot(btree::Rot::Entry(..) | btree::Rot::NotEmpty(_))
            | btree::Error::TooLong { .. }
            | btree::Error::Key(_)) => self.structure(tree.root(), owner, e.to_string()),
        }
    }

    fn commit_log(&mut self, clog: &CommitLog) {
        for n in clog.unpaged() {
            let from = n * clog.ids_per_page();
            self.structure(
                clog.root(),
                Owner::CommitLog,
                format!("no status page holds ids from {from}"),
            );
        }
        let pages = clog.pages();
        for &pid in &pages {
            let kind = self.pager.read(pid).map(|page| storage::kind(&page));
            match kind {
                Ok(k) if k == PageKind::CommitLog as u16 => {}
                Ok(_) => self.structure(pid, Owner::CommitLog, "is not a commit log page"),
                Err(e) => self.damaged(e),
            }
        }
        self.own(Owner::CommitLog, pages);
    }

    fn tree(&mut self, tree: BTree) {
        let owner = Owner::Tree(tree.owner());
        if self.depth.indexes {
            match tree.verify_pages(self.pager) {
                Ok(pages) => {
                    self.own(owner, pages);
                    return;
                }
                Err(e) => self.tree_error(tree, e),
            }
        }
        match tree.pages(self.pager) {
            Ok(pages) => {
                self.own(owner, pages);
            }
            Err(e) => self.tree_error(tree, e),
        }
    }

    fn heap(&mut self, heap: &Heap) {
        let owner = Owner::Heap(heap.id());
        let contents = self.depth.contents;
        if contents {
            self.listed(heap.check(self.pager), |what| {
                Problem::Structure(owner, what)
            });
            self.listed(heap.unsettled(self.pager), |what| {
                Problem::Unsettled(owner, what)
            });
        }
        let alone = self.owned(owner, heap.owned_pages(self.pager));
        // Reading the pages of the heap refuses one its directory names twice.
        if alone && !contents {
            return;
        }
        match heap.pages(self.pager) {
            Ok(pages) => {
                for pid in pages.into_iter().filter(|_| contents) {
                    if !self.named_unheld(heap, pid) {
                        continue;
                    }
                    if let Err(e) = heap.check_rows(self.pager, pid) {
                        self.damaged(e);
                    }
                }
            }
            Err(e) => self.damaged(e),
        }
    }

    /// Check every version's writers and its `next` that is not hot-updated: each writer is
    /// reserved by the commit log, a version with no deleter names no successor, and one whose
    /// deleter is running names a version that deleter wrote, in the heap of `sum` its chain
    /// places it in.
    fn chains(&mut self, heap: &Heap, sum: &[&Heap], txns: &Transactions<R>) {
        let owner = Owner::Heap(heap.id());
        let versions = match heap.headers(self.pager) {
            Ok(v) => v,
            Err(e) => return self.damaged(e),
        };
        for Headed {
            tid: t,
            header: h,
            flags,
        } in versions
        {
            let pid = Pid::of(t);
            let writers = [
                ("inserter", Some(h.writers.inserter())),
                ("deleter", h.writers.deleter()),
            ];
            let mut unreserved = false;
            for (role, x) in writers {
                let Some(x) = x.filter(|&x| !txns.commit_log().reserves(x)) else {
                    continue;
                };
                unreserved = true;
                self.structure(
                    pid,
                    owner,
                    format!("slot {} names unreserved {role} {}", t.slot(), x.get()),
                );
            }
            if unreserved || h.next.is_none() {
                continue;
            }
            if flags.contains(Flags::HOT_UPDATED) {
                continue;
            }
            if !h.writers.may_name_successor() {
                self.structure(
                    pid,
                    owner,
                    format!("slot {} names a successor and has no deleter", t.slot()),
                );
                continue;
            }
            let deleter = match txns.running_deleter(self.pager, &h.writers) {
                Ok(Some(x)) => x,
                Ok(None) => continue,
                Err(e) => return self.damaged(e),
            };
            let of = Link {
                tid: t,
                heap: heap.id(),
                header: h,
                flags,
            };
            let found = match successor(self.pager, sum, &of) {
                Ok(found) => found.is_some(),
                Err(e) => return self.damaged(e),
            };
            if !found {
                self.structure(
                    pid,
                    owner,
                    format!(
                        "slot {} is superseded by running {} and names no version of it",
                        t.slot(),
                        deleter.get()
                    ),
                );
            }
        }
    }

    /// Check the large-value store of `heap`.
    fn large(&mut self, heap: &Heap) {
        let large = heap.large();
        let owner = Owner::LargeStore(large.id());
        if self.depth.contents {
            self.counts(heap, owner);
        }
        self.listed(large.check(self.pager), |what| {
            Problem::Structure(owner, what)
        });
        if self.depth.contents {
            self.listed(large.unsettled(self.pager), |what| {
                Problem::Unsettled(owner, what)
            });
        }
        self.owned(owner, large.owned_pages(self.pager));
    }

    /// Check the count of each value of the store of `heap` against the versions of `heap`
    /// pointing at it.
    fn counts(&mut self, heap: &Heap, owner: Owner) {
        let versions = match heap.out_of_line(self.pager) {
            Ok(Some(pointers)) => {
                let mut v = BTreeMap::<Tid, u32>::new();
                for p in pointers {
                    *v.entry(p.first).or_default() += 1;
                }
                Some(v)
            }
            Ok(None) => None,
            Err(e) => {
                self.damaged(e);
                None
            }
        };
        let counted = match &versions {
            Some(v) => Some(heap.large().check_chunks(self.pager, v)),
            None => None,
        };
        match counted.transpose() {
            Ok(None) => {}
            Ok(Some(found)) => {
                for (pid, what) in found.problems {
                    self.structure(pid, owner, what);
                }
                for head in found.overcounted {
                    self.found(
                        Pid::of(head.tid),
                        Problem::Overcounted {
                            slot: head.tid.slot(),
                            count: head.count,
                            versions: head.refs,
                        },
                    );
                }
            }
            Err(e) => self.damaged(e),
        }
    }

    /// Check that every chunk of `large` names a writer the commit log reserves.
    fn chunk_writers(&mut self, large: LargeStore, txns: &Transactions<R>) {
        let chunks = match large.writers(self.pager) {
            Ok(chunks) => chunks,
            Err(e) => return self.damaged(e),
        };
        for (t, x) in chunks {
            if !txns.commit_log().reserves(x) {
                self.structure(
                    Pid::of(t),
                    Owner::LargeStore(large.id()),
                    format!("chunk {} names unreserved writer {}", t.slot(), x.get()),
                );
            }
        }
    }

    fn sum(&mut self, sum: &Sum) {
        let before = self.findings.len();
        for (_, heap) in &sum.heaps {
            self.heap(heap);
        }
        let broken: BTreeSet<Pid> = self.findings[before..].iter().map(|f| f.pid).collect();
        let heaps: BTreeMap<CtorId, &Heap> = sum.heaps.iter().map(|(c, h)| (*c, *h)).collect();
        for index in &sum.indexes {
            let tree = index.tree();
            self.tree(tree);
            if !self.depth.indexes || !self.depth.contents {
                continue;
            }
            match entries(self.pager, &heaps, index, &broken) {
                Ok(problems) => {
                    for (pid, what) in problems {
                        self.structure(pid, Owner::Tree(tree.owner()), what);
                    }
                }
                Err(e) => self.tree_error(tree, e),
            }
        }
    }

    fn allocation(&mut self) {
        let allocated = match self.pager.allocated() {
            Ok(pages) => pages,
            Err(e) => return self.damaged(e),
        };
        let referenced: Vec<Pid> = self.owners.keys().copied().collect();
        for &pid in &referenced {
            if allocated.binary_search(&pid).is_err() {
                self.found(pid, Problem::Unallocated);
            }
        }
        if !self.complete {
            return;
        }
        for pid in allocated {
            if !self.owners.contains_key(&pid) {
                self.found(pid, Problem::Leaked);
            }
        }
    }
}

/// Returns each entry of `index` whose constructor has no heap in `heaps`, or whose TID names no
/// version, dead slot or redirect of its constructor's heap, by the page the TID names. Entries
/// naming a page in `broken` are not read.
pub(crate) fn entries<R: Runtime>(
    pager: &Pager<R>,
    heaps: &BTreeMap<CtorId, &Heap>,
    index: &Index,
    broken: &BTreeSet<Pid>,
) -> Result<Vec<(Pid, String)>, btree::Error> {
    let mut problems = Vec::new();
    for e in index.range(pager, Bound::Unbounded, Bound::Unbounded)? {
        let pid = Pid::of(e.tid);
        if broken.contains(&pid) {
            continue;
        }
        match heaps.get(&e.ctor) {
            None => problems.push((
                pid,
                format!(
                    "entry {} names constructor {}, of no heap",
                    listed(&e.key),
                    e.ctor.get()
                ),
            )),
            Some(h) if !h.holds(pager, e.tid)? => problems.push((
                pid,
                format!(
                    "entry {} names slot {}, which holds nothing",
                    listed(&e.key),
                    e.tid.slot()
                ),
            )),
            Some(_) => {}
        }
    }
    Ok(problems)
}

/// Check `heap` and its large-value store alone: the heap's pages, rows and directory, and the
/// store's chunks, directory and counts against the versions of the heap. Reports no page
/// leaked.
pub fn verify_store<R: Runtime>(pager: &Pager<R>, heap: &Heap) -> Report {
    let mut walk = Walk::new(pager, Depth::FILE);
    walk.heap(heap);
    walk.large(heap);
    walk.report(Vec::new(), Vec::new())
}

/// Check the whole file against `inventory` as [`verify_with`] does to its full depth.
///
/// Precondition: no write is in progress.
#[cfg(any(test, feature = "testing"))]
pub fn verify<R: Runtime>(pager: &Pager<R>, inventory: &Inventory<'_, R>) -> Report {
    verify_with(pager, inventory, Depth::FULL)
}

/// Check the file against `inventory` to `depth`: with the log, every page and the retained log as
/// the pager checks them; every structure's own pages, every heap row's decoding, every index
/// entry against the heap it names, and the allocation bitmap against the pages the structures
/// refer to. A check without the log returns no pager finding and no commits.
///
/// Precondition: no write is in progress.
pub fn verify_with<R: Runtime>(
    pager: &Pager<R>,
    inventory: &Inventory<'_, R>,
    depth: Depth,
) -> Report {
    let mut walk = Walk::new(pager, depth);
    let (found, commits) = if depth.log {
        let v = pager.verify();
        (v.findings, v.commits)
    } else {
        (Vec::new(), Vec::new())
    };
    if let Some(txns) = inventory.transactions {
        walk.commit_log(&txns.commit_log());
    }
    let checked = inventory.transactions.filter(|_| depth.contents);
    for sum in &inventory.sums {
        walk.sum(sum);
        let heaps: Vec<&Heap> = sum.heaps.iter().map(|(_, h)| *h).collect();
        for (_, heap) in &sum.heaps {
            if let Some(txns) = checked {
                walk.chains(heap, &heaps, txns);
            }
        }
    }
    for (_, heap) in inventory.sums.iter().flat_map(|s| &s.heaps) {
        walk.large(heap);
        if let Some(txns) = checked {
            walk.chunk_writers(heap.large(), txns);
        }
    }
    for &tree in &inventory.trees {
        walk.tree(tree);
    }
    walk.own(Owner::Caller, inventory.pages.iter().copied());
    walk.allocation();
    walk.report(found, commits)
}

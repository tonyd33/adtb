//! Check a file's structures against each other and report each problem.

mod mend;
#[cfg(test)]
mod scrub_tests;

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use crate::btree::{self, BTree, Index};
use crate::heap::{Flags, Heap, LargeStore, Link, successor};
use crate::key::{CtorId, Tid, listed};
use crate::mvcc::{CommitLog, Transactions};
use crate::runtime::Runtime;
use crate::storage::{self, Damage, LogFinding, PageError, PageKind, Pager, Pid};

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

/// What is wrong with one page.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Problem {
    /// The pager refuses the page.
    Damaged(Damage),
    /// A valid page that no record of a log retained from its start wrote.
    Unlogged,
    /// Allocated, and no structure refers to it.
    Leaked,
    /// A structure refers to it, and it is free.
    Unallocated,
    /// Two structures refer to it, the two named.
    Shared(String, String),
    /// A structure's own check refuses it.
    Structure(String),
    /// The head of an out-of-line value in `slot` counts `count` versions and only `versions`
    /// point at it.
    Overcounted {
        slot: u16,
        count: u32,
        versions: u32,
    },
    /// A directory page of a heap or a large-value store has an entry that promises less than
    /// its child holds, as a crash during a change below it may leave.
    Unsettled(String),
}

impl Problem {
    /// Returns whether [`mend_store`] mends the problem.
    #[cfg(any(test, feature = "testing"))]
    pub fn mended(&self) -> bool {
        matches!(self, Problem::Overcounted { .. } | Problem::Unsettled(_))
    }
}

/// How much [`verify_with`] checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Depth {
    /// Check every page and the whole retained log as the pager does. Without it, only the pages
    /// the structures read are verified, as every read verifies them.
    pub log: bool,
    /// Check every index's own structure, and with `contents` its entries against the heaps.
    /// Without it, the indexes are read only for the pages they own.
    pub indexes: bool,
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

impl std::fmt::Display for Finding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let page = self.pid.0;
        match &self.problem {
            Problem::Damaged(damage) => write!(f, "page {page} {damage}"),
            Problem::Unlogged => write!(f, "page {page} was written by no retained log record"),
            Problem::Leaked => write!(f, "page {page} is allocated and nothing refers to it"),
            Problem::Unallocated => write!(f, "page {page} is free and a structure refers to it"),
            Problem::Shared(a, b) => write!(f, "page {page} is held by both {a} and {b}"),
            Problem::Structure(what) => write!(f, "page {page}: {what}"),
            Problem::Overcounted {
                slot,
                count,
                versions,
            } => write!(
                f,
                "page {page} slot {slot} counts {count} versions and {versions} point at it"
            ),
            Problem::Unsettled(what) => write!(f, "page {page} is unsettled: {what}"),
        }
    }
}

/// What [`verify`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// Each problem found, by page.
    pub findings: Vec<Finding>,
    pub log: Vec<LogFinding>,
    /// The transaction of every commit record in the retained log, in log order.
    pub commits: Vec<u64>,
    /// Every structure was read whole. Pages are found leaked only then.
    pub complete: bool,
}

impl Report {
    /// Returns whether nothing is wrong.
    #[cfg(any(test, feature = "testing"))]
    pub fn is_clean(&self) -> bool {
        self.findings.is_empty() && self.log.is_empty()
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
    owners: BTreeMap<Pid, String>,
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

    fn report(self, log: Vec<LogFinding>, commits: Vec<u64>) -> Report {
        let mut findings = self.findings;
        findings.sort();
        findings.dedup();
        Report {
            findings,
            log,
            commits,
            complete: self.complete,
        }
    }

    fn found(&mut self, pid: Pid, problem: Problem) {
        self.findings.push(Finding { pid, problem });
    }

    fn structure(&mut self, pid: Pid, what: impl Into<String>) {
        self.found(pid, Problem::Structure(what.into()));
    }

    fn damaged(&mut self, e: PageError) {
        self.found(e.pid, Problem::Damaged(e.damage));
        self.complete = false;
    }

    fn own(&mut self, name: &str, pages: impl IntoIterator<Item = Pid>) {
        for pid in pages {
            if let Some(other) = self.owners.insert(pid, name.to_owned()) {
                self.found(pid, Problem::Shared(other, name.to_owned()));
            }
            if !self.depth.contents
                && let Err(e) = self.pager.read(pid)
            {
                self.damaged(e);
            }
        }
    }

    fn owned(&mut self, name: &str, pages: Result<Vec<Pid>, PageError>) {
        match pages {
            Ok(pages) => self.own(name, pages),
            Err(e) => self.damaged(e),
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

    fn tree_error(&mut self, name: &str, root: Pid, e: btree::Error) {
        match e {
            btree::Error::Page(e) => self.damaged(e),
            btree::Error::Malformed(pid) => {
                self.complete = false;
                self.structure(pid, format!("{name}: breaks the tree's structure"));
            }
            e => self.structure(root, format!("{name}: {e}")),
        }
    }

    fn commit_log(&mut self, clog: &CommitLog) {
        for n in clog.unpaged() {
            let from = n * clog.ids_per_page();
            self.structure(
                clog.root(),
                format!("commit log: no status page holds ids from {from}"),
            );
        }
        let pages = clog.pages();
        for &pid in &pages {
            let kind = self.pager.read(pid).map(|page| storage::kind(&page));
            match kind {
                Ok(k) if k == PageKind::CommitLog as u16 => {}
                Ok(_) => self.structure(pid, "commit log: is not a commit log page"),
                Err(e) => self.damaged(e),
            }
        }
        self.own("commit log", pages);
    }

    fn tree(&mut self, name: &str, tree: BTree) {
        if self.depth.indexes
            && let Err(e) = tree.verify(self.pager)
        {
            self.tree_error(name, tree.root(), e);
        }
        match tree.pages(self.pager) {
            Ok(pages) => self.own(name, pages),
            Err(e) => self.tree_error(name, tree.root(), e),
        }
    }

    fn heap(&mut self, heap: &Heap) {
        let name = format!("heap {}", heap.id());
        let contents = self.depth.contents;
        let named = |what| format!("{name}: {what}");
        self.listed(heap.check(self.pager), |what| {
            Problem::Structure(named(what))
        });
        if contents {
            self.listed(heap.unsettled(self.pager), |what| {
                Problem::Unsettled(named(what))
            });
        }
        self.owned(&name, heap.owned_pages(self.pager));
        match heap.pages(self.pager) {
            Ok(pages) => {
                for pid in pages.into_iter().filter(|_| contents) {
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
        let name = format!("heap {}", heap.id());
        let versions = match heap.headers(self.pager) {
            Ok(v) => v,
            Err(e) => return self.damaged(e),
        };
        for (t, h, flags) in versions {
            let pid = Pid(t.page());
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
                    format!("{name}: slot {} names unreserved {role} {}", t.slot(), x.0),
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
                    format!(
                        "{name}: slot {} names a successor and has no deleter",
                        t.slot()
                    ),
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
                    format!(
                        "{name}: slot {} is superseded by running {} and names no version of it",
                        t.slot(),
                        deleter.0
                    ),
                );
            }
        }
    }

    fn large(&mut self, large: LargeStore, heaps: &[&Heap]) {
        let name = format!("large-value store {}", large.id());
        if self.depth.contents {
            self.counts(large, heaps, &name);
        }
        let named = |what| format!("{name}: {what}");
        self.listed(large.check(self.pager), |what| {
            Problem::Structure(named(what))
        });
        if self.depth.contents {
            self.listed(large.unsettled(self.pager), |what| {
                Problem::Unsettled(named(what))
            });
        }
        self.owned(&name, large.owned_pages(self.pager));
    }

    /// Check the count of each value of `large` against the versions of `heaps` pointing at it.
    fn counts(&mut self, large: LargeStore, heaps: &[&Heap], name: &str) {
        let mut versions = Some(BTreeMap::<Tid, u32>::new());
        for heap in heaps {
            match heap.out_of_line(self.pager) {
                Ok(Some(pointers)) => {
                    if let Some(v) = versions.as_mut() {
                        for p in pointers {
                            *v.entry(p.first).or_default() += 1;
                        }
                    }
                }
                Ok(None) => versions = None,
                Err(e) => {
                    self.damaged(e);
                    versions = None;
                }
            }
        }
        let counted = match &versions {
            Some(v) => Some(large.check_chunks(self.pager, v)),
            None => None,
        };
        match counted.transpose() {
            Ok(None) => {}
            Ok(Some(found)) => {
                for (pid, what) in found.problems {
                    self.structure(pid, format!("{name}: {what}"));
                }
                for (t, count, refs) in found.overcounted {
                    self.found(
                        Pid(t.page()),
                        Problem::Overcounted {
                            slot: t.slot(),
                            count,
                            versions: refs,
                        },
                    );
                }
            }
            Err(e) => self.damaged(e),
        }
    }

    /// Check that every chunk of `large` names a writer the commit log reserves.
    fn chunk_writers(&mut self, large: LargeStore, txns: &Transactions<R>) {
        let name = format!("large-value store {}", large.id());
        let chunks = match large.writers(self.pager) {
            Ok(chunks) => chunks,
            Err(e) => return self.damaged(e),
        };
        for (t, x) in chunks {
            if !txns.commit_log().reserves(x) {
                self.structure(
                    Pid(t.page()),
                    format!("{name}: chunk {} names unreserved writer {}", t.slot(), x.0),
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
            let name = format!("index {}", tree.owner());
            self.tree(&name, tree);
            if !self.depth.indexes || !self.depth.contents {
                continue;
            }
            match entries(self.pager, &heaps, index, &broken) {
                Ok(problems) => {
                    for (pid, what) in problems {
                        self.structure(pid, format!("{name}: {what}"));
                    }
                }
                Err(Error::Page(e)) => self.damaged(e),
                Err(Error::Index(e)) => self.tree_error(&name, tree.root(), e),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Page(PageError),
    Index(btree::Error),
}

impl From<PageError> for Error {
    fn from(e: PageError) -> Error {
        Error::Page(e)
    }
}

impl From<btree::Error> for Error {
    fn from(e: btree::Error) -> Error {
        Error::Index(e)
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
) -> Result<Vec<(Pid, String)>, Error> {
    let mut problems = Vec::new();
    for e in index.range(pager, Bound::Unbounded, Bound::Unbounded)? {
        let pid = Pid(e.tid.page());
        if broken.contains(&pid) {
            continue;
        }
        match heaps.get(&e.ctor) {
            None => problems.push((
                pid,
                format!(
                    "entry {} names constructor {}, of no heap",
                    listed(&e.key),
                    e.ctor.0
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

/// Returns each large-value store the heaps of `inventory` name, with those heaps.
pub fn stores<'a, R: Runtime>(inventory: &Inventory<'a, R>) -> Vec<(LargeStore, Vec<&'a Heap>)> {
    let mut stores: Vec<(LargeStore, Vec<&Heap>)> = Vec::new();
    for (_, heap) in inventory.sums.iter().flat_map(|s| &s.heaps) {
        match stores.iter_mut().find(|(s, _)| *s == heap.large()) {
            Some((_, hs)) => hs.push(heap),
            None => stores.push((heap.large(), vec![heap])),
        }
    }
    stores
}

/// Check `store` and `heaps` alone: each heap's pages, rows and directory, and the store's
/// chunks, directory and counts against the versions of `heaps`. Reports no page leaked.
pub fn verify_store<R: Runtime>(pager: &Pager<R>, store: LargeStore, heaps: &[&Heap]) -> Report {
    let mut walk = Walk::new(pager, Depth::FILE);
    for heap in heaps {
        walk.heap(heap);
    }
    walk.large(store, heaps);
    walk.report(Vec::new(), Vec::new())
}

/// Check the whole file against `inventory`: every page and the retained log as the pager checks
/// them, every structure's own pages, every heap row's decoding, every index entry against the
/// heap it names, and the allocation bitmap against the pages the structures refer to.
///
/// Precondition: no write is in progress.
#[cfg(any(test, feature = "testing"))]
pub fn verify<R: Runtime>(pager: &Pager<R>, inventory: &Inventory<'_, R>) -> Report {
    verify_with(pager, inventory, Depth::FULL)
}

/// Check the file against `inventory` as [`verify`] does, to `depth`. A check without the log
/// reports no `Unlogged` page and no log finding, and returns no commits.
///
/// Precondition: no write is in progress.
pub fn verify_with<R: Runtime>(
    pager: &Pager<R>,
    inventory: &Inventory<'_, R>,
    depth: Depth,
) -> Report {
    let mut walk = Walk::new(pager, depth);
    let mut log = Vec::new();
    let mut commits = Vec::new();
    if depth.log {
        let v = pager.verify();
        commits = v.commits;
        for f in v.findings {
            match f {
                storage::Finding::Page { pid, damage } => walk.found(pid, Problem::Damaged(damage)),
                storage::Finding::Orphan(pid) => walk.found(pid, Problem::Unlogged),
                storage::Finding::Log(l) => log.push(l),
                storage::Finding::Unlisted => walk.found(
                    pager.damage_list_page(),
                    Problem::Structure("the damage list is full".to_owned()),
                ),
            }
        }
    }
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
    for (store, heaps) in stores(inventory) {
        walk.large(store, &heaps);
        if let Some(txns) = checked {
            walk.chunk_writers(store, txns);
        }
    }
    for (i, &tree) in inventory.trees.iter().enumerate() {
        walk.tree(&format!("tree {i}"), tree);
    }
    walk.own("the caller", inventory.pages.iter().copied());
    walk.allocation();
    walk.report(log, commits)
}

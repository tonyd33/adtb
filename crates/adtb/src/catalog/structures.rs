//! Every structure of a database file, each with the holder of its pages.

use std::collections::BTreeSet;
use std::sync::Arc;

use adtb_lang::schema::Schema;
use adtb_lang::types::RelId;

use crate::btree::{BTree, Index};
use crate::heap::{Heap, LargeStore};
use crate::key::CtorId;
use crate::mvcc::{CommitLog, Transactions};
use crate::runtime::Runtime;
use crate::storage::policy::{Holder, Phase};
use crate::storage::{PageError, Pager, Pid, Quarantine, Stopped};
use crate::verify::{Inventory, Sum};

use super::ids::{ctor_id, stored};
use super::root::Root;
use super::{Catalog, roots};

/// Returns the holder of the pages of a heap or tree of relation `r`, named `object`.
pub(crate) fn relation_holder(schema: &Schema, r: RelId, object: Quarantine) -> Holder {
    Holder::Relation {
        object,
        engine_module: schema.module(schema.relation(r).module).engine,
    }
}

/// Returns the holder of the pages of the index tree with owner `owner` of relation `r`.
pub(crate) fn index_holder(schema: &Schema, r: RelId, owner: u32) -> Holder {
    relation_holder(schema, r, Quarantine::Index(owner))
}

/// The heaps and indexes of one sum, each with its holder.
#[derive(Clone, Debug, Default)]
pub(super) struct Listed {
    heaps: Vec<(CtorId, Holder, Arc<Heap>)>,
    indexes: Vec<(Holder, Index)>,
}

impl Listed {
    /// Add `heap`, the heap of constructor `ctor`, held by `holder`.
    pub(super) fn heap(&mut self, ctor: CtorId, holder: Holder, heap: Arc<Heap>) {
        self.heaps.push((ctor, holder, heap));
    }

    /// Add `index`, held by `holder`.
    pub(super) fn index(&mut self, holder: Holder, index: Index) {
        self.indexes.push((holder, index));
    }
}

/// Every structure of a database file: the catalog's root, rows and counters, every heap and
/// index, current or history, the large-value stores they name and the commit times tree. The
/// commit log and the retired pages are read from the pager and transactions when asked.
#[derive(Clone, Debug)]
pub(crate) struct Structures {
    root: Pid,
    counters: Option<Pid>,
    rows: Option<Arc<Heap>>,
    history_large: LargeStore,
    sums: Vec<Listed>,
    trees: Vec<(Holder, BTree)>,
}

impl Catalog {
    /// Returns every structure of the file this catalog describes. A catalog that could not be
    /// read lists its root and counters pages alone.
    pub(crate) fn structures(&self) -> Structures {
        let mut out = Structures {
            root: self.root,
            counters: self.sequences(),
            rows: None,
            history_large: self.kept.large(),
            sums: Vec::new(),
            trees: Vec::new(),
        };
        if self.is_unread() {
            return out;
        }
        out.rows = Some(self.roots.verified());
        let schema = &self.schema();
        for (r, _) in schema.ids().relation_ids() {
            let heaps = self
                .heaps
                .range((r, 0)..=(r, u32::MAX))
                .map(|(&(_, c), h)| {
                    let holder = relation_holder(schema, r, Quarantine::Heap(h.id().0));
                    (stored(ctor_id(schema, r, c)), holder, h.clone())
                })
                .collect();
            let indexes = self
                .indexes
                .of(r)
                .map(|(_, index, _)| {
                    let owner = index.tree().owner();
                    let holder = index_holder(schema, r, owner);
                    (holder, index.clone())
                })
                .collect();
            out.sums.push(Listed { heaps, indexes });
        }
        let (past, record) = self.kept.structures(schema);
        out.sums.extend(past);
        out.trees.push((Holder::CommitTimes, record));
        out
    }
}

/// Returns the commit log's pages: its root, status and directory pages.
impl Structures {
    /// Returns the catalog's root, its rows heap and the commit log, as far as the root page names
    /// them, for a catalog that does not open.
    pub(crate) fn unopened<R: Runtime>(pager: &Pager<R>) -> Unopened {
        let root = pager.catalog_root();
        let named = pager.read(root).map(|page| {
            let read = Root::read(&page);
            let large = LargeStore::open(read.large.0, read.large.1);
            let rows = Heap::open(pager, read.roots.0, read.roots.1, roots::row_type(), large).ok();
            (rows, read.commit_log)
        });
        Unopened { root, named }
    }

    /// Returns the heap or index each relation's heap and index holders name, current or
    /// history.
    pub(crate) fn objects(&self) -> BTreeSet<Quarantine> {
        let holders = self.sums.iter().flat_map(|s| {
            let heaps = s.heaps.iter().map(|(_, holder, _)| holder);
            heaps.chain(s.indexes.iter().map(|(holder, _)| holder))
        });
        holders
            .filter_map(|holder| match holder {
                Holder::Relation { object, .. } => Some(*object),
                _ => None,
            })
            .collect()
    }

    /// Returns the page of the database's generated counters.
    pub(crate) fn counters(&self) -> Option<Pid> {
        self.counters
    }

    /// Returns whether `owner` owns the tree recording when each transaction kept in history
    /// committed.
    pub(crate) fn is_commit_times(&self, owner: u32) -> bool {
        self.trees
            .iter()
            .any(|(h, t)| *h == Holder::CommitTimes && t.owner() == owner)
    }

    /// Returns whether `id` is the heap id of the large-value store of every history heap.
    pub(crate) fn is_history_large(&self, id: u32) -> bool {
        self.history_large.id() == id
    }

    /// Returns the heap of the catalog's rows, which also holds the kept rows.
    pub(crate) fn rows(&self) -> Option<Arc<Heap>> {
        self.rows.clone()
    }

    /// Returns what holds the damaged page `pid` during `phase`, `None` when the mapping is
    /// incomplete and found no holder, as [`Pager::holders_meeting`] does.
    pub(crate) fn holders<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        pid: Pid,
        phase: Phase,
    ) -> Option<BTreeSet<Holder>> {
        let large = self.large();
        pager.holders_meeting(pid, phase, |h| {
            let clog = txns.commit_log().pages();
            h.walk(Holder::CatalogRoot, || Ok(vec![self.root]));
            h.walk(Holder::CommitLog, || Ok(clog.clone()));
            h.walk(Holder::Counters, || Ok(self.counters.into_iter().collect()));
            if let Some(rows) = &self.rows {
                h.walk(Holder::CatalogRows, || rows.held_pages(pager));
            }
            for sum in &self.sums {
                for (_, holder, heap) in &sum.heaps {
                    h.walk(*holder, || heap.held_pages(pager));
                }
            }
            for store in &large {
                h.walk(Holder::LargeStore, || store.held_pages(pager));
            }
            for sum in &self.sums {
                for (holder, index) in &sum.indexes {
                    h.walk(*holder, || index.tree().walk(pager));
                }
            }
            for (holder, tree) in &self.trees {
                h.walk(*holder, || tree.walk(pager));
            }
        })
    }

    /// Returns the large-value store of every heap of a relation, current or history, once each.
    fn large(&self) -> Vec<LargeStore> {
        let mut out = Vec::new();
        for (_, _, heap) in self.sums.iter().flat_map(|s| &s.heaps) {
            if !out.contains(&heap.large()) {
                out.push(heap.large());
            }
        }
        out
    }

    /// Returns every structure for `verify`, with `transactions` when given.
    pub(crate) fn inventory<'a, R: Runtime>(
        &'a self,
        transactions: Option<&'a Transactions<R>>,
    ) -> Inventory<'a, R> {
        let rows = self.rows.iter().map(|heap| Sum {
            heaps: vec![(CtorId(0), heap.as_ref())],
            indexes: Vec::new(),
        });
        let sums = self.sums.iter().map(|s| Sum {
            heaps: s.heaps.iter().map(|(c, _, h)| (*c, h.as_ref())).collect(),
            indexes: s.indexes.iter().map(|(_, i)| i).collect(),
        });
        Inventory {
            transactions,
            sums: rows.chain(sums).collect(),
            trees: self.trees.iter().map(|(_, t)| *t).collect(),
            pages: std::iter::once(self.root).chain(self.counters).collect(),
        }
    }
}

/// The structures a catalog that does not open is read from, as far as its root page names them.
#[derive(Debug)]
pub(crate) struct Unopened {
    root: Pid,
    /// The rows heap, `None` when its row does not fit the file's page size, and the commit log's
    /// root, or the failure reading the root page.
    named: Result<(Option<Heap>, Pid), PageError>,
}

impl Unopened {
    /// Returns what holds the damaged page `pid` during an open, `None` when the mapping is
    /// incomplete and found no holder, as [`Pager::holders_walked`] does from the walks of the
    /// catalog's root, its rows heap and the commit log.
    pub(crate) fn holders<R: Runtime>(
        &self,
        pager: &Pager<R>,
        pid: Pid,
    ) -> Option<BTreeSet<Holder>> {
        let named = self.named.as_ref().map_err(|e| Stopped::from(*e));
        pager.holders_walked(pid, Phase::Opening, |h| {
            h.walk(Holder::CatalogRoot, || Ok(vec![self.root]));
            h.walk(Holder::CatalogRows, || {
                let rows = named?.0.as_ref().ok_or(Stopped::Shape)?;
                rows.held_pages(pager)
            });
            h.walk(Holder::CommitLog, || {
                let clog = CommitLog::load(pager, named?.1)?;
                Ok(clog.pages())
            });
        })
    }
}

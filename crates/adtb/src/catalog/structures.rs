//! Every structure of a database file, each with the holder of its pages.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use adtb_lang::schema::Schema;
use adtb_lang::types::RelId;

use crate::btree::{BTree, Index};
use crate::heap::{Heap, HeapNo, LargeStore};
use crate::key::CtorId;
use crate::mvcc::{CommitLog, Transactions};
use crate::runtime::Runtime;
use crate::storage::policy::{Holder, Phase};
use crate::storage::{PageError, Pager, Pid, Quarantine, Stopped};
use crate::verify::{Inventory, Owner, Sum};

use super::ids::{ctor_id, stored};
use super::root::Root;
use super::{Broken, Catalog, Error, roots};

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

/// Returns whether `holder` is a relation's holder whose pages mark `object`.
#[cfg(any(test, feature = "testing"))]
fn marks(holder: &Holder, object: Quarantine) -> bool {
    matches!(holder, Holder::Relation { object: o, .. } if *o == object)
}

/// The heaps and indexes of one sum, each with its holder and the name a client sees of it.
#[derive(Clone, Debug, Default)]
pub(super) struct Listed {
    heaps: Vec<(CtorId, Holder, Arc<Heap>, String)>,
    indexes: Vec<(Holder, Index, String)>,
}

impl Listed {
    /// Add `heap`, the heap of constructor `ctor`, held by `holder`, named `name`.
    pub(super) fn heap(&mut self, ctor: CtorId, holder: Holder, heap: Arc<Heap>, name: String) {
        self.heaps.push((ctor, holder, heap, name));
    }

    /// Add `index`, held by `holder`, named `name`.
    pub(super) fn index(&mut self, holder: Holder, index: Index, name: String) {
        self.indexes.push((holder, index, name));
    }
}

/// Every structure of a database file: the catalog's root, rows and counters, every heap and
/// index, current or history, the large-value store of each heap and the commit times tree. The
/// commit log and the retired pages are read from the pager and transactions when asked.
#[derive(Clone, Debug)]
pub(crate) struct Structures {
    root: Pid,
    counters: Option<Pid>,
    rows: Option<Arc<Heap>>,
    /// The versions written to the rows heap since open, counted by every handle on it.
    rows_written: Option<Arc<AtomicU64>>,
    sums: Vec<Listed>,
    /// The sums of `sums` that hold current versions, the first of them; history follows.
    current: usize,
    trees: Vec<(Holder, BTree, &'static str)>,
}

/// What a client reads a structure of the file as.
#[derive(Debug)]
enum Name {
    Database,
    Of(String),
    /// A structure no relation and no part of the catalog holds, which has no name.
    Outside(Owner),
}

/// Returns the name a client sees of relation `r`, qualified by its module.
pub(super) fn qualified(schema: &Schema, r: RelId) -> String {
    let relation = schema.relation(r);
    format!("{}::{}", schema.module(relation.module).name, relation.name)
}

/// Returns the name a client sees of constructor `c` of relation `r`.
pub(super) fn ctor_named(schema: &Schema, r: RelId, c: u32) -> String {
    let ctor = &schema.ty(schema.relation(r).elem_def).ctors()[c as usize].name;
    format!("{}.{ctor}", qualified(schema, r))
}

impl Catalog {
    /// Returns every structure of the file this catalog describes. A catalog that could not be
    /// read lists its root and counters pages alone.
    pub(crate) fn structures(&self) -> Structures {
        let mut out = Structures {
            root: self.root,
            counters: self.sequences(),
            rows: None,
            rows_written: None,
            sums: Vec::new(),
            current: 0,
            trees: Vec::new(),
        };
        if self.is_unread() {
            return out;
        }
        out.rows = Some(self.roots.verified());
        out.rows_written = Some(self.roots.written());
        let schema = &self.schema();
        for (r, _) in schema.ids().relation_ids() {
            let mut listed = Listed::default();
            for (&(_, c), h) in self.heaps.range((r, 0)..=(r, u32::MAX)) {
                let holder = relation_holder(schema, r, Quarantine::Heap(h.id().0));
                let name = ctor_named(schema, r, c);
                listed.heap(stored(ctor_id(schema, r, c)), holder, h.clone(), name);
            }
            for (spec, index, _) in self.indexes.of(r) {
                let holder = index_holder(schema, r, index.tree().owner());
                let name = format!("{} {}", qualified(schema, r), spec.clause);
                listed.index(holder, index.clone(), name);
            }
            out.sums.push(listed);
        }
        out.current = out.sums.len();
        let (past, record) = self.kept.structures(schema);
        out.sums.extend(past);
        out.trees
            .push((Holder::CommitTimes, record, "the commit times tree"));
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

    /// Returns the id of the catalog's rows heap and of each constructor heap of each relation
    /// the catalog records. History heaps are left out: they hold only versions whose inserter and
    /// deleter both committed.
    pub(crate) fn current_heaps(&self) -> impl Iterator<Item = u32> {
        let heaps = self.sums[..self.current].iter().flat_map(|s| &s.heaps);
        (self.rows.iter().map(|h| h.id().0)).chain(heaps.map(|(_, _, h, _)| h.id().0))
    }

    /// Returns the history heap kept for the heap whose mark is `Heap(of)`.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn history_heap(&self, of: u32) -> Option<Arc<Heap>> {
        let mut past = self.sums[self.current..].iter().flat_map(|s| &s.heaps);
        let found = past.find(|(_, holder, ..)| marks(holder, Quarantine::Heap(of)));
        found.map(|(_, _, h, _)| h.clone())
    }

    /// Returns the history key index kept for the key index whose mark is `Index(owner)`.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn history_index(&self, owner: u32) -> Option<Index> {
        let mut past = self.sums[self.current..].iter().flat_map(|s| &s.indexes);
        let found = past.find(|(holder, ..)| marks(holder, Quarantine::Index(owner)));
        found.map(|(_, i, _)| i.clone())
    }

    /// Returns the heap or index each relation's heap and index holders name, current or
    /// history.
    pub(crate) fn objects(&self) -> BTreeSet<Quarantine> {
        let holders = self.sums.iter().flat_map(|s| {
            let heaps = s.heaps.iter().map(|(_, holder, ..)| holder);
            heaps.chain(s.indexes.iter().map(|(holder, ..)| holder))
        });
        holders
            .filter_map(|holder| match holder {
                Holder::Relation { object, .. } => Some(*object),
                _ => None,
            })
            .collect()
    }

    /// Returns the holder of the index whose tree `owner` owns, `None` when no index of a
    /// relation has it.
    pub(crate) fn tree_holder(&self, owner: u32) -> Option<Holder> {
        let mut indexes = self.sums.iter().flat_map(|s| &s.indexes);
        let (holder, ..) = indexes.find(|(_, i, _)| i.tree().owner() == owner)?;
        Some(*holder)
    }

    /// Returns the page of the database's generated counters.
    pub(crate) fn counters(&self) -> Option<Pid> {
        self.counters
    }

    /// Returns what a client reads the structure `owner` as, from the entry naming it among the
    /// structures [`Structures::inventory`] and [`Structures::holders`] walk; `None` when no
    /// entry holds it.
    pub(crate) fn name(&self, owner: Owner) -> Option<String> {
        let heaps = || self.sums.iter().flat_map(|s| &s.heaps);
        let indexes = || self.sums.iter().flat_map(|s| &s.indexes);
        let rows = self.rows.as_ref();
        let of = |name: &str| Some(name.to_owned());
        match owner {
            Owner::CommitLog => of("the commit log"),
            Owner::Caller => of("the catalog's root or counters page"),
            Owner::Heap(id) if rows.is_some_and(|r| r.id() == id) => of("the catalog's rows"),
            Owner::Heap(id) => (heaps().find(|(_, _, h, _)| h.id() == id)).map(|(.., n)| n.clone()),
            Owner::Tree(id) => indexes()
                .find(|(_, i, _)| i.tree().owner() == id)
                .map(|(.., n)| n.clone())
                .or_else(|| {
                    self.trees
                        .iter()
                        .find(|(_, t, _)| t.owner() == id)
                        .and_then(|(.., n)| of(n))
                }),
            Owner::LargeStore(id) if rows.is_some_and(|r| r.large().id() == id) => {
                of("the catalog's rows")
            }
            Owner::LargeStore(id) => {
                (heaps().find(|(_, _, h, _)| h.large().id() == id)).map(|(.., n)| n.clone())
            }
        }
    }

    /// Returns what a client reads the object `mark` marks as.
    fn mark_name(&self, mark: Quarantine) -> Name {
        let owner = match mark {
            Quarantine::Database => return Name::Database,
            Quarantine::Heap(id) => Owner::Heap(HeapNo(id)),
            Quarantine::Index(owner) => Owner::Tree(owner),
        };
        self.name(owner).map_or(Name::Outside(owner), Name::Of)
    }

    /// Returns the name a client sees of the object `mark` marks.
    pub(crate) fn client_name(&self, mark: Quarantine) -> String {
        match self.mark_name(mark) {
            Name::Database => "the database".to_owned(),
            Name::Of(name) => name,
            Name::Outside(owner) => format!("{owner}, of no relation"),
        }
    }

    /// Returns the refusal of a read or change of the catalog meeting `mark`.
    pub(super) fn refusal(&self, mark: Quarantine) -> Error {
        match self.mark_name(mark) {
            Name::Of(name) => Error::Quarantined(mark, name),
            Name::Database | Name::Outside(_) => Broken::UnheldMark(mark).into(),
        }
    }

    /// Returns the versions inserted or deleted in the rows heap since open, a write that failed
    /// included; 0 for a catalog that could not be read.
    pub(crate) fn rows_written(&self) -> u64 {
        (self.rows_written.as_ref()).map_or(0, |n| n.load(Ordering::Relaxed))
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
        pager.holders_meeting(pid, phase, |h| {
            let clog = txns.commit_log().pages();
            h.walk(Holder::CatalogRoot, || Ok(vec![self.root]));
            h.walk(Holder::CommitLog, || Ok(clog.clone()));
            h.walk(Holder::Counters, || Ok(self.counters.into_iter().collect()));
            if let Some(rows) = &self.rows {
                h.walk(Holder::CatalogRows, || rows.held_pages(pager));
                h.walk(Holder::CatalogRows, || rows.large().held_pages(pager));
            }
            for sum in &self.sums {
                for (_, holder, heap, _) in &sum.heaps {
                    h.walk(*holder, || heap.held_pages(pager));
                    h.walk(*holder, || heap.large().held_pages(pager));
                }
            }
            for sum in &self.sums {
                for (holder, index, _) in &sum.indexes {
                    h.walk(*holder, || index.tree().walk(pager));
                }
            }
            for (holder, tree, _) in &self.trees {
                h.walk(*holder, || tree.walk(pager));
            }
        })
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
            heaps: s
                .heaps
                .iter()
                .map(|(c, _, h, _)| (*c, h.as_ref()))
                .collect(),
            indexes: s.indexes.iter().map(|(_, i, _)| i).collect(),
        });
        Inventory {
            transactions,
            sums: rows.chain(sums).collect(),
            trees: self.trees.iter().map(|(_, t, _)| *t).collect(),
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
    /// catalog's root, its rows heap and that heap's large-value store, and the commit log.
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
            h.walk(Holder::CatalogRows, || {
                let rows = named?.0.as_ref().ok_or(Stopped::Shape)?;
                rows.large().held_pages(pager)
            });
            h.walk(Holder::CommitLog, || {
                let clog = CommitLog::load(pager, named?.1)?;
                Ok(clog.pages())
            });
        })
    }
}

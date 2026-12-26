//! Every structure of a database file, each with the holder of its pages.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use adtb_lang::schema::{Committed, Schema};
use adtb_lang::types::RelId;

use crate::btree::{BTree, Index};
use crate::heap::{Heap, HeapNo, LargeStore};
use crate::key::CtorId;
use crate::mvcc::{CommitLog, Transactions};
use crate::runtime::Runtime;
use crate::verify::{Inventory, Owner, Sum};
use adtb_store::storage::{HeldBy, PageError, Pager, Pid, Quarantine, Stopped};
use adtb_store::storage::{Holder, Phase};

use super::ids::{ctor_id, stored};
use super::indexed::HeldIndex;
use super::root::Root;
use super::{Broken, Catalog, Error, Ledger, relation_name, roots};

/// Returns the holder of the pages of a heap or tree of relation `r`, named `object`.
pub(crate) fn relation_holder(schema: &Schema, r: RelId, object: Quarantine) -> Holder {
    Holder::Relation {
        object,
        engine_module: schema.is_engine(r),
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

/// A heap of the rows or the history of a constructor of a relation, with its holder.
#[derive(Clone, Debug)]
struct ListedHeap {
    ctor: CtorId,
    holder: Holder,
    heap: Arc<Heap>,
    of: (RelId, u32),
}

/// An index of a relation, with its holder.
#[derive(Clone, Debug)]
struct ListedIndex {
    holder: Holder,
    index: Index,
    of: RelId,
    /// The clause that declares it, `None` for the key index of the relation's history.
    clause: Option<String>,
}

/// The heaps and indexes of one sum, each with its holder.
#[derive(Clone, Debug, Default)]
pub(super) struct Listed {
    heaps: Vec<ListedHeap>,
    indexes: Vec<ListedIndex>,
}

impl Listed {
    /// Add `heap`, the heap of constructor `ctor`, held by `holder`.
    pub(super) fn heap(&mut self, ctor: CtorId, holder: Holder, heap: Arc<Heap>, r: RelId, c: u32) {
        self.heaps.push(ListedHeap {
            ctor,
            holder,
            heap,
            of: (r, c),
        });
    }

    /// Add `index`, held by `holder`.
    pub(super) fn index(
        &mut self,
        holder: Holder,
        index: Index,
        of: RelId,
        clause: Option<String>,
    ) {
        self.indexes.push(ListedIndex {
            holder,
            index,
            of,
            clause,
        });
    }
}

/// A tree of the catalog, with its holder and name.
#[derive(Clone, Debug)]
struct ListedTree {
    holder: Holder,
    tree: BTree,
    name: &'static str,
}

/// A heap of the ledger, with its holder and name.
#[derive(Clone, Debug)]
struct LedgerPart {
    holder: Holder,
    heap: Arc<Heap>,
    name: String,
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
    /// The schema whose relations the sums are of.
    schema: Arc<Committed>,
    sums: Vec<Listed>,
    /// The sums of `sums` that hold current versions, the first of them; history follows.
    current: usize,
    trees: Vec<ListedTree>,
    /// The heaps of the ledger, each with its holder and name.
    ledger: Vec<LedgerPart>,
    book: Option<Ledger>,
}

/// What a client reads a structure of the file as.
#[derive(Debug)]
enum Name {
    Database,
    Of(String),
    /// A structure no relation and no part of the catalog holds, which has no name.
    Outside(Owner),
}

/// Returns the name a client sees of constructor `c` of relation `r`.
pub(super) fn ctor_named(schema: &Schema, r: RelId, c: u32) -> String {
    let ctor = &schema.ty(schema.relation(r).elem_def).ctors()[c as usize].name;
    format!("{}.{ctor}", relation_name(schema, r))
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
            schema: self.compiled.shared_schema().clone(),
            sums: Vec::new(),
            current: 0,
            trees: Vec::new(),
            ledger: Vec::new(),
            book: self.ledger.clone(),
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
                let holder = relation_holder(schema, r, Quarantine::Heap(h.id().get()));
                listed.heap(stored(ctor_id(schema, r, c)), holder, h.clone(), r, c);
            }
            for HeldIndex { spec, index, .. } in self.indexes.of(r) {
                let holder = index_holder(schema, r, index.tree().owner());
                listed.index(holder, index.clone(), r, Some(spec.clause.clone()));
            }
            out.sums.push(listed);
        }
        out.current = out.sums.len();
        let (past, record) = self.kept.structures(schema);
        out.sums.extend(past);
        out.trees.push(ListedTree {
            holder: Holder::CommitTimes,
            tree: record,
            name: "the commit times tree",
        });
        if let Some(ledger) = &self.ledger {
            let audit = super::AUDIT.relation();
            let [descriptors, seals] = ledger.heaps();
            for (heap, name) in [(descriptors, "descriptors"), (seals, "seals")] {
                let holder = relation_holder(schema, audit, Quarantine::Heap(heap.id().get()));
                let name = format!("the ledger's {name} of {}", relation_name(schema, audit));
                out.ledger.push(LedgerPart {
                    holder,
                    heap: heap.clone(),
                    name,
                });
            }
        }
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
        let heaps = heaps.map(|l| l.heap.id().get());
        let ledger = self.ledger.iter().map(|l| l.heap.id().get());
        (self.rows.iter().map(|h| h.id().get()))
            .chain(heaps)
            .chain(ledger)
    }

    /// Returns the history heap kept for the heap whose mark is `Heap(of)`.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn history_heap(&self, of: u32) -> Option<Arc<Heap>> {
        let mut past = self.sums[self.current..].iter().flat_map(|s| &s.heaps);
        let found = past.find(|ListedHeap { holder, .. }| marks(holder, Quarantine::Heap(of)));
        found.map(|l| l.heap.clone())
    }

    /// Returns the history key index kept for the key index whose mark is `Index(owner)`.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn history_index(&self, owner: u32) -> Option<Index> {
        let mut past = self.sums[self.current..].iter().flat_map(|s| &s.indexes);
        let found = past.find(|ListedIndex { holder, .. }| marks(holder, Quarantine::Index(owner)));
        found.map(|l| l.index.clone())
    }

    /// Returns the heap or index each relation's heap and index holders name, current or
    /// history.
    pub(crate) fn objects(&self) -> BTreeSet<Quarantine> {
        let holders = self.sums.iter().flat_map(|s| {
            let heaps = s.heaps.iter().map(|ListedHeap { holder, .. }| holder);
            heaps.chain(s.indexes.iter().map(|ListedIndex { holder, .. }| holder))
        });
        holders
            .chain(self.ledger.iter().map(|LedgerPart { holder, .. }| holder))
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
        let ListedIndex { holder, .. } = indexes.find(|l| l.index.tree().owner() == owner)?;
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
        let schema = &self.schema;
        let heap = |of: &dyn Fn(&Heap) -> bool| {
            let held = |s: &Listed| s.heaps.iter().find(|l| of(&l.heap)).map(|l| l.of);
            let at = self.sums.iter().position(|s| held(s).is_some());
            let ledger = || Some(self.ledger.iter().find(|l| of(&l.heap))?.name.clone());
            let Some(at) = at else { return ledger() };
            let (r, c) = held(&self.sums[at])?;
            let name = ctor_named(schema, r, c);
            Some(if at < self.current {
                name
            } else {
                format!("the history of {name}")
            })
        };
        let indexes = || self.sums.iter().flat_map(|s| &s.indexes);
        let rows = self.rows.as_ref();
        let of = |name: &str| Some(name.to_owned());
        match owner {
            Owner::CommitLog => of("the commit log"),
            Owner::Caller => of("the catalog's root or counters page"),
            Owner::Heap(id) if rows.is_some_and(|r| r.id() == id) => of("the catalog's rows"),
            Owner::Heap(id) => heap(&|h| h.id() == id),
            Owner::Tree(id) => indexes()
                .find(|l| l.index.tree().owner() == id)
                .map(|l| {
                    let relation = relation_name(schema, l.of);
                    match &l.clause {
                        Some(clause) => format!("{relation} {clause}"),
                        None => format!("the history key index of {relation}"),
                    }
                })
                .or_else(|| {
                    self.trees
                        .iter()
                        .find(|l| l.tree.owner() == id)
                        .and_then(|ListedTree { name: n, .. }| of(n))
                }),
            Owner::LargeStore(id) if rows.is_some_and(|r| r.large().id() == id) => {
                of("the catalog's rows")
            }
            Owner::LargeStore(id) => heap(&|h| h.large().id() == id),
        }
    }

    /// Returns what a client reads the object `mark` marks as.
    fn mark_name(&self, mark: Quarantine) -> Name {
        let owner = match mark {
            Quarantine::Database => return Name::Database,
            Quarantine::Heap(id) => Owner::Heap(HeapNo::from_raw(id)),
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

    /// Returns the ledger, `None` for a catalog that could not be read.
    pub(crate) fn book(&self) -> Option<&Ledger> {
        self.book.as_ref()
    }

    /// Returns the heaps of the ledger, each with its holder, which a vacuum of the catalog's
    /// rows sweeps with them.
    pub(crate) fn ledger(&self) -> impl Iterator<Item = (&Holder, &Arc<Heap>)> {
        self.ledger
            .iter()
            .map(|LedgerPart { holder, heap, .. }| (holder, heap))
    }

    /// Returns the heap of the catalog's rows, which also holds the kept rows.
    pub(crate) fn rows(&self) -> Option<Arc<Heap>> {
        self.rows.clone()
    }

    /// Returns what holds each damaged page of `pids` during `phase`, as
    /// [`Pager::holders_meeting`] does from one walk of every structure.
    pub(crate) fn holders<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        pids: &BTreeSet<Pid>,
        phase: Phase,
    ) -> HeldBy {
        pager.holders_meeting(pids, phase, |h| {
            let clog = txns.commit_log().pages();
            h.walk(Holder::CatalogRoot, || Ok(vec![self.root]));
            h.walk(Holder::CommitLog, || Ok(clog.clone()));
            h.walk(Holder::Counters, || Ok(self.counters.into_iter().collect()));
            if let Some(rows) = &self.rows {
                h.walk(Holder::CatalogRows, || rows.held_pages(pager));
                h.walk(Holder::CatalogRows, || rows.large().held_pages(pager));
            }
            for sum in &self.sums {
                for ListedHeap { holder, heap, .. } in &sum.heaps {
                    h.walk(*holder, || heap.held_pages(pager));
                    h.walk(*holder, || heap.large().held_pages(pager));
                }
            }
            for sum in &self.sums {
                for ListedIndex { holder, index, .. } in &sum.indexes {
                    h.walk(*holder, || index.tree().walk(pager));
                }
            }
            for ListedTree { holder, tree, .. } in &self.trees {
                h.walk(*holder, || tree.walk(pager));
            }
            for LedgerPart { holder, heap, .. } in &self.ledger {
                h.walk(*holder, || heap.held_pages(pager));
                h.walk(*holder, || heap.large().held_pages(pager));
            }
        })
    }

    /// Returns every structure for `verify`, with `transactions` when given.
    pub(crate) fn inventory<'a, R: Runtime>(
        &'a self,
        transactions: Option<&'a Transactions<R>>,
    ) -> Inventory<'a, R> {
        let ledger = self.ledger.iter().map(|LedgerPart { heap, .. }| heap);
        let rows = self.rows.iter().chain(ledger).map(|heap| Sum {
            heaps: vec![(CtorId::from_raw(0), heap.as_ref())],
            indexes: Vec::new(),
        });
        let sums = self.sums.iter().map(|s| Sum {
            heaps: s
                .heaps
                .iter()
                .map(
                    |ListedHeap {
                         ctor: c, heap: h, ..
                     }| (*c, h.as_ref()),
                )
                .collect(),
            indexes: s
                .indexes
                .iter()
                .map(|ListedIndex { index: i, .. }| i)
                .collect(),
        });
        Inventory {
            transactions,
            sums: rows.chain(sums).collect(),
            trees: self.trees.iter().map(|l| l.tree).collect(),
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
    /// Returns what holds each damaged page of `pids` during an open, as
    /// [`Pager::holders_walked`] does from the walks of the catalog's root, its rows heap and
    /// that heap's large-value store, and the commit log.
    pub(crate) fn holders<R: Runtime>(&self, pager: &Pager<R>, pids: &BTreeSet<Pid>) -> HeldBy {
        let named = self.named.as_ref().map_err(|e| Stopped::from(*e));
        pager.holders_walked(pids, Phase::Opening, |h| {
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

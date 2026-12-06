//! Hold the catalog: relations, deployments, grants and their rows, and open and migrate them.

mod admit;
pub(crate) mod arrows;
mod broken;
mod change;
pub(crate) mod codec;
mod deploy;
mod deployment;
pub(crate) mod described;
mod grants;
mod history;
mod hosts;
mod ids;
mod indexed;
mod insert;
mod kept;
mod keyed;
mod keying;
mod limits;
pub(crate) use crate::exec::layout;
mod memo;
mod migration;
mod moved;
pub(crate) mod operators;
mod oplog;
mod pending;
#[cfg(any(test, feature = "testing"))]
mod probed;
mod read;
mod readers;
#[cfg(any(test, feature = "testing"))]
mod restamp_testing;
mod root;
mod roots;
mod roots_heap;
mod rot;
mod rows;
mod steps;
mod structures;
mod transaction;
mod validate;
pub(crate) mod values;

pub(crate) use structures::Structures;
pub(crate) use structures::index_holder;
#[cfg(any(test, feature = "testing"))]
pub(crate) use structures::relation_holder;

#[cfg(test)]
mod admit_tests;
#[cfg(test)]
mod catalog_tests;
#[cfg(test)]
mod commit_point_tests;
#[cfg(test)]
mod fn_dependents_tests;
#[cfg(test)]
mod grant_rows_tests;
#[cfg(test)]
mod hash_corpus_tests;
#[cfg(test)]
mod index_text_tests;
#[cfg(test)]
mod keyed_tests;
#[cfg(test)]
mod memo_tests;
#[cfg(test)]
mod oplog_tests;
#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock, OnceLock};

use adtb_lang::check::Compiled;
use adtb_lang::evolve::{Privilege, Source};
use adtb_lang::ids::CatIndexId;
use adtb_lang::limit::Spend;
use adtb_lang::norm::NormalProgram;
use adtb_lang::parse::{Options, parse_migration};
use adtb_lang::schema::{self, Committed, Schema};
use adtb_lang::types::{KeyForm, RelId, Ty};

use crate::btree::{self, BTree, Index};
use crate::exec::{self, IndexedRows, StoredHeap, StoredIndex};
use crate::faults;
use crate::heap::{self, FieldType, Heap, LargeStore};
use crate::key::{CtorId, Dir, KeySchema, OrderKey, Tid, Value};
use crate::mvcc::{self, Hold, Scope, Transactions, Xid};
use crate::plan::{self, HeapId, IndexDesc, IndexId, RelationDesc};
use crate::runtime::{IoError, Runtime};
use crate::storage::{self, Lsn, PageError, PageKind, Pager, Pid, Quarantine};
use crate::verify::{self, Depth, Problem, Report};

use broken::refusal;
pub(crate) use broken::{Broken, model_fault, refused_by, unresolved};
pub(crate) use deploy::Rewrite;
pub(crate) use deployment::{Deployed, Deployment, Fact, Mark, Origin};
pub use grants::Dormant;
pub(crate) use hosts::ExecFailure;
use hosts::classify;
pub(crate) use ids::engine_relation;
use indexed::Indexes;
pub(crate) use kept::{KeptField, KeptRow};
pub(crate) use keyed::Writer;
pub(crate) use keying::{IndexKeys, element_types};
use keying::{index_keys, row_key};
pub(crate) use layout::OrderKeys;
use limits::{index_program, unaccepted, unchecked};
pub(crate) use limits::{not_normal, past_limits};
use memo::Memo;
#[cfg(any(test, feature = "testing"))]
pub use oplog::chained;
pub use oplog::version_hash;
pub(crate) use oplog::{Hash, VersionHash, chained_last, unchained};
use read::{Snapshot, delete_keyed, delete_rows};
pub(crate) use readers::{Read, Reader, source_at, stale};
pub(crate) use root::Changing;
#[cfg(any(test, feature = "testing"))]
pub(crate) use root::Unbegun;
pub(crate) use rot::{Rot, detail};
#[cfg(test)]
pub(crate) use rows::declared;
pub(crate) use rows::{ElementTexts, IndexSpec, Rows, indexed_fields, indexes};
pub(crate) use validate::Denial;

use admit::{Admitted, Indexing};
use change::Data;
use history::{Kept, key_indexes};
use ids::{CatCtorId, CatRelId, ctor_id, ctor_index, held_id, rel_id, relation, stored};
use readers::{Judged, Pending, Readers};
use root::Root;
use roots::RootsRow;
use roots_heap::Roots;
use transaction::Change;

/// The name of the schema owner's role, the grantor of every log grant.
pub(crate) use adtb_lang::evolve::OWNER_ROLE;

/// The heap id of the large-value store every heap shares. Heap ids and the owners of the trees
/// the catalog makes count up from here, above every index id and below every held key index's.
const LARGE: u32 = 1 << 30;
/// The heap id of the heap that names every other heap's and index's root.
const ROOTS: u32 = LARGE + 1;
const FIRST_HEAP: u32 = LARGE + 2;
/// No heap or tree the catalog makes has this id or a higher one.
const HEAP_IDS_END: u32 = 1 << 31;

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub enum Error {
    Page(PageError),
    Heap(heap::Error),
    Index(btree::Error),
    Txn(mvcc::Error),
    /// The stored catalog has no root for a structure the engine declares; the one named.
    Missing(String),
    /// The migration does not apply; each reason.
    Refused(Vec<String>),
    /// The migration does not apply; the text of the first operator the data refuses, or of the
    /// operator whose step fails, and each reason.
    RefusedBy {
        operator: String,
        why: Vec<String>,
    },
    /// A stored page or row does not read as the catalog writes it; what is wrong.
    Corrupt(Rot),
    /// A stored migration does not parse or apply under this engine; its version and each
    /// reason.
    Unaccepted(u64, Vec<String>),
    /// A guarantee of the checker, planner, executor or catalog does not hold; the one named.
    Internal(Box<Broken>),
    /// The migration reached a host function, by its name, with no body bound.
    MissingFunction(String),
    /// The migration reached a host function whose body is bound at another version than its
    /// declaration names; the name the body is registered under.
    OtherVersion(String),
    /// A stored body expands past this build's limits; the qualified name of its declaration.
    PastLimits(String),
    /// The catalog root page is of this older format, which this engine does not open.
    FormatTooOld(u16),
    /// Another transaction wrote a key of keyed storage the transaction writes.
    Conflict(mvcc::Conflict),
    /// The spill file of a query the catalog ran could not be made, written or read.
    Spill(IoError),
    /// A heap the transaction reads is quarantined: its mark, and the name a client sees of its
    /// constructor relation.
    Quarantined(Quarantine, String),
    /// A query the catalog runs fails as a statement's would.
    Exec(ExecFailure),
}

impl From<PageError> for Error {
    fn from(e: PageError) -> Error {
        Error::Page(e)
    }
}

impl From<heap::Error> for Error {
    fn from(e: heap::Error) -> Error {
        Error::Heap(e)
    }
}

impl From<btree::Error> for Error {
    fn from(e: btree::Error) -> Error {
        match e {
            btree::Error::Key(e) => e.into(),
            e => Error::Index(e),
        }
    }
}

impl From<crate::write::CounterError> for Error {
    fn from(e: crate::write::CounterError) -> Error {
        use crate::write::CounterError as C;
        match e {
            C::Page(e) => Error::Page(e),
            C::Index(e) => e.into(),
            C::Exhausted => Error::Refused(vec![
                "a generated counter exhausted its integer range".to_owned(),
            ]),
            C::Full(room) => Error::Refused(vec![crate::write::past_room(room)]),
        }
    }
}

impl From<crate::key::EncodeError> for Error {
    fn from(e: crate::key::EncodeError) -> Error {
        Broken::IndexKey(exec::Broken::Unencodable(e)).into()
    }
}

impl From<mvcc::Error> for Error {
    fn from(e: mvcc::Error) -> Error {
        Error::Txn(e)
    }
}

/// The relations of one database file, the system and catalog relations and those its
/// migrations declare, stored as heaps with their key, unique and plain indexes.
pub(crate) struct Catalog {
    source: Source,
    /// The hash of the version `source` is at.
    hash: VersionHash,
    compiled: Compiled,
    texts: ElementTexts,
    root: Pid,
    large: LargeStore,
    roots: Roots,
    heaps: BTreeMap<(RelId, u32), Arc<Heap>>,
    indexes: Indexes,
    keys: OrderKeys,
    next_heap: u32,
    sequences: Pid,
    /// The memory a migration's validation of its constraints may hold.
    query_memory: usize,
    readers: Readers,
    hosts: Arc<exec::Hosts>,
    kept: Kept,
    /// The grantee, privilege and target of each grant [`Catalog::replay_holding`] keeps dormant.
    held: BTreeSet<(String, Privilege, String)>,
    /// The catalog rows of the objects of `source`, once read.
    objects: Arc<OnceLock<Rows>>,
}

/// The memory a migration's validation may hold until [`Catalog::set_query_memory`] sets it.
const DEFAULT_QUERY_MEMORY: usize = 256 << 20;

impl std::fmt::Debug for Catalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Catalog")
            .field("version", &self.source.version())
            .field("root", &self.root)
            .field("heaps", &self.heaps.len())
            .field("indexes", &self.indexes.len())
            .finish_non_exhaustive()
    }
}

/// Returns the schema of the engine's own declarations: the prelude, `catalog` and `sys`.
pub(crate) fn engine_schema() -> Committed {
    engine_declarations().clone()
}

/// Returns the schema of the engine's own declarations, built once per process.
///
/// Preconditions:
/// - No `adtb_lang::limit::Limit` a `testing` build holds changes while the process lives.
fn engine_declarations() -> &'static Committed {
    static SCHEMA: LazyLock<Committed> =
        LazyLock::new(|| schema::build(&[]).expect("the engine's declarations build"));
    &SCHEMA
}

/// Returns `compiled` with its schema committed, the schema of a settled source.
fn committed(compiled: Compiled<Schema>) -> Result<Compiled, Error> {
    compiled
        .commit()
        .ok_or_else(|| Error::from(Broken::Unsettled))
}

fn int(n: u64) -> Value {
    Value::I64(i64::try_from(n).expect("an id fits 63 bits"))
}

fn row_type(schema: &Schema, r: RelId, ctor: u32) -> Vec<FieldType> {
    layout::row(schema, r, ctor)
        .iter()
        .map(|(_, t)| layout::field_type(schema, t))
        .collect()
}

/// Errors:
/// - [`Error::Internal`] if an element is derived and `normal` is `None`, or a path
///   names no field or constructor.
fn key_schema(
    schema: &Schema,
    normal: Option<&NormalProgram>,
    keys: &OrderKeys,
    spec: &IndexSpec,
) -> Result<KeySchema, Error> {
    let types = element_types(schema, normal, spec.relation, spec.ctors[0], &spec.elements)
        .map_err(|e| classify(&format!("index `{}`", spec.clause), e, Broken::IndexKey))?;
    Ok(KeySchema::new(
        types
            .iter()
            .map(|t| (layout::key_type(schema, keys, t), Dir::Asc))
            .collect(),
    ))
}

fn index_ctors(schema: &Schema, spec: &IndexSpec) -> BTreeSet<CtorId> {
    spec.ctors
        .iter()
        .map(|&c| stored(ctor_id(schema, spec.relation, c)))
        .collect()
}

/// Returns the owner of the pages of index `index`: its id, when the id lies below the heap ids
/// or at or above [`HEAP_IDS_END`], among the held key indexes, and fits 32 bits.
fn owner(index: CatIndexId) -> Option<u32> {
    u32::try_from(index.raw())
        .ok()
        .filter(|o| !(LARGE..HEAP_IDS_END).contains(o))
}

fn ctor_count(schema: &Schema, r: RelId) -> u32 {
    schema.ty(schema.relation(r).elem_def).ctors().len() as u32
}

/// Returns the constructor relations of `schema` that have catalog ids, by relation and
/// constructor index.
fn ctor_relations(schema: &Schema) -> Vec<(RelId, u32)> {
    schema
        .ids()
        .relation_ids()
        .flat_map(|(r, _)| (0..ctor_count(schema, r)).map(move |c| (r, c)))
        .collect()
}

/// Returns the planner's description of every relation of `schema` over the heaps `heaps`, by
/// relation and constructor, and the indexes `specs`.
fn planned<'s>(
    schema: &Schema,
    specs: impl Iterator<Item = &'s IndexSpec> + Clone,
    heaps: &BTreeMap<(RelId, u32), HeapId>,
) -> plan::Catalog {
    let mut out = BTreeMap::new();
    for (r, _) in schema.ids().relation_ids() {
        let indexes = specs
            .clone()
            .filter(|s| s.relation == r)
            .map(|s| IndexDesc {
                id: IndexId(s.id.raw()),
                ctors: s.ctors.clone(),
                elements: s.elements.clone(),
                unique: s.unique,
                ordered: true,
            })
            .collect();
        let desc = RelationDesc {
            heaps: heaps
                .range((r, 0)..=(r, u32::MAX))
                .map(|((_, c), h)| (*c, *h))
                .collect(),
            key_index: IndexId(held_id(schema.ids().key_id(r)).raw()),
            indexes,
        };
        out.insert(r, desc);
    }
    plan::Catalog::new(out)
}

/// Update the root page `pid` with `f`.
fn update_root<R: Runtime>(
    pager: &Pager<R>,
    pid: Pid,
    f: impl FnOnce(&mut Root),
) -> Result<Lsn, PageError> {
    pager.update(&[pid], |p| {
        let mut root = Root::read(p[0]);
        f(&mut root);
        root.write(p[0]);
    })
}

/// What the rows of the roots heap visible at a snapshot name.
#[derive(Default)]
struct Named {
    /// The heap id and root of each constructor relation, by relation id and constructor id.
    heaps: BTreeMap<(CatRelId, CatCtorId), (u32, Pid)>,
    indexes: BTreeMap<CatIndexId, Pid>,
    keys: OrderKeys,
    /// The text of each migration, by version.
    migrations: BTreeMap<u64, String>,
    history: history::Names,
    /// The pending drops and the bundles holding each.
    pending: Vec<Pending>,
    /// The roles whose log grants became dormant at each version.
    dormant: BTreeMap<u64, BTreeSet<String>>,
}

impl Named {
    /// Add what roots row `row` names.
    fn add(&mut self, row: RootsRow) -> Result<(), Error> {
        match row {
            RootsRow::HeapRoot {
                rel,
                ctor,
                heap,
                at,
            } => {
                self.heaps.insert((rel, ctor), (heap, at));
            }
            RootsRow::IndexRoot { index, at } => {
                self.indexes.insert(index, at);
            }
            RootsRow::OrderKey { ctor, key } => {
                self.keys.insert(ctor, key);
            }
            RootsRow::Migration { version, text } => {
                self.migrations.insert(version, text);
            }
            RootsRow::Dormant { version, role } => {
                self.dormant.entry(version).or_default().insert(role);
            }
            RootsRow::HistoryHeap {
                rel,
                ctor,
                heap,
                at,
            } => self.history.heap((rel, ctor), (heap, at)),
            RootsRow::HistoryIndex { rel, owner, at } => self.history.index(rel, (owner, at)),
            RootsRow::Held {
                dropped,
                module,
                name,
                holder,
                kind,
            } => pending::add(&mut self.pending, dropped, module, name, holder, kind)?,
            RootsRow::Deployment(_) | RootsRow::Kept { .. } => {}
        }
        Ok(())
    }
}

/// Returns what the rows of `roots` that every committed transaction wrote name.
fn named<R: Runtime>(
    pager: &Pager<R>,
    txns: &Transactions<R>,
    roots: &Roots,
) -> Result<Named, Error> {
    let rows = if let Some(damage) = pager.whole_cause() {
        roots.latest(pager, txns, damage)?
    } else {
        let hold = txns.take(Scope::Heaps(BTreeSet::from([ROOTS])))?;
        let rows = roots.rows(pager, txns, (&hold, None));
        drop(hold);
        rows?.into_iter().map(|(_, _, row)| row).collect()
    };
    let mut out = Named::default();
    for row in rows {
        out.add(row)?;
    }
    Ok(out)
}

/// The texts of a stored log's migrations and the roles each makes dormant, by version.
type Log = (BTreeMap<u64, String>, BTreeMap<u64, BTreeSet<String>>);

/// The source a log folds to and its checked program.
type Folded = (Source, Compiled);

/// The most logs [`FOLDED`] holds: the distinct logs a process reopens while it works. A server
/// on one database reopens 1 or 2; a test sweep reopens one for each schema it sweeps.
const FOLDED_LOGS: usize = 8;

/// The logs this process folded most recently, and what each folded to. A fold depends on nothing
/// but its log.
static FOLDED: Memo<Log, Folded> = Memo::new(FOLDED_LOGS);

/// Returns the source the migrations `texts` fold to, in version order from the empty schema,
/// and its schema and checked program. Each grant of a role `dormant` names at a version is
/// dormant once the migration of that version applies.
fn fold(
    texts: &BTreeMap<u64, String>,
    dormant: &BTreeMap<u64, BTreeSet<String>>,
) -> Result<Folded, Error> {
    let folded = FOLDED.get_or_try_insert((texts.clone(), dormant.clone()), || {
        let held = FOLDED.best(|log| folded_prefix(log, texts, dormant));
        let (n, source) = held.map_or((0, Source::default()), |(n, f)| (n, f.0.clone()));
        fold_onto(source, texts.iter().skip(n), dormant)
    })?;
    Ok((*folded).clone())
}

/// Returns how many migrations `log` holds when it folds as the first of `texts` do under
/// `dormant`: its texts are those first texts and its dormant roles at their versions are
/// `dormant`'s.
fn folded_prefix(
    (held, roles): &Log,
    texts: &BTreeMap<u64, String>,
    dormant: &BTreeMap<u64, BTreeSet<String>>,
) -> Option<usize> {
    let last = held.keys().next_back().map_or(0, |&v| v);
    let prefix = held.iter().eq(texts.iter().take(held.len()));
    (prefix && roles.range(..=last).eq(dormant.range(..=last))).then_some(held.len())
}

/// Returns `source` with the migrations `texts` applied in order, each grant of a role `dormant`
/// names at a migration's version dormant once it applies, and its schema and checked program.
fn fold_onto<'t>(
    mut source: Source,
    texts: impl Iterator<Item = (&'t u64, &'t String)>,
    dormant: &BTreeMap<u64, BTreeSet<String>>,
) -> Result<Folded, Error> {
    let _stored = Spend::unbounded();
    for (&version, text) in texts {
        let refused = |why: Vec<String>| Error::Unaccepted(version, why);
        let file = parse_migration(text, Options::default())
            .ok()
            .map_err(|ds| refused(ds.into_iter().map(|d| d.message).collect()))?;
        source = source
            .migrate(&file, text)
            .map_err(|r| unaccepted(version, r))?;
        if let Some(roles) = dormant.get(&version) {
            for g in &mut source.grants {
                g.dormant |= roles.contains(&g.role);
            }
        }
    }
    let compiled = source
        .check()
        .map_err(|ds| unchecked(source.version(), ds))?;
    Ok((source, committed(compiled)?))
}

/// Returns whether `keys` holds an order key for each constructor of every declared sum of
/// `schema`, rising in declaration order.
fn check_order_keys(schema: &Schema, keys: &OrderKeys) -> Result<(), Error> {
    for cs in layout::declared_sums(schema) {
        let mut last: Option<&OrderKey> = None;
        for id in cs {
            let Some(key) = keys.get(&id) else {
                return Err(Rot::NoOrderKey(id).into());
            };
            if last.is_some_and(|l| l >= key) {
                return Err(Rot::OrderKeyOrder(id).into());
            }
            last = Some(key);
        }
    }
    Ok(())
}

/// Returns the failure that stops `report` finding every leaked page: the first damaged page,
/// or else each structure it could not read whole.
fn unfinished(report: &Report) -> Error {
    let damaged = report.findings.iter().find_map(|f| match f.problem {
        Problem::Damaged(damage) => Some(PageError { pid: f.pid, damage }),
        _ => None,
    });
    match damaged {
        Some(e) => Error::Page(e),
        None => Rot::Unfinished(report.findings.clone()).into(),
    }
}

impl Catalog {
    /// Create the system and catalog relations of a new database in `pager`, fill them with the
    /// rows [`declared`] gives for the engine's own declarations, commit, and point the file
    /// header at the catalog.
    ///
    /// Precondition: `pager` holds a file no catalog was created in, with no page allocated.
    ///
    /// Postcondition: once it returns, [`Catalog::open`] after a crash finds the catalog. A
    /// crash before that leaves a file whose header names no catalog, or names a root page
    /// that names no roots heap.
    pub(crate) fn create<R: Runtime>(
        rt: R,
        pager: &Pager<R>,
    ) -> Result<(Catalog, Transactions<R>), Error> {
        let _stored = Spend::unbounded();
        assert_eq!(
            Pid(0),
            pager.catalog_root(),
            "a catalog exists in this file"
        );
        let txns = Transactions::create(rt, pager)?;
        let pid = pager.allocate(root::FORMAT, PageKind::Catalog, 0)?;
        let root = Root::created(txns.commit_log().root(), FIRST_HEAP);
        pager.update(&[pid], |p| root.write(p[0]))?;
        pager.set_catalog_root(pid);
        let catalog = Catalog::fill(pager, &txns, pid)?;
        Ok((catalog, txns))
    }

    /// Create the engine's structures and rows in a file whose root page `pid` names the commit
    /// log of `txns` and nothing else, and name them in the root page.
    ///
    /// Commit the transaction that writes the rows and name the roots heap in the root page in
    /// the log batch of its commit record, the create's commit point. A failure fails the call; an
    /// open that finds no roots heap named frees what this made and fills the file again.
    fn fill<R: Runtime>(
        pager: &Pager<R>,
        txns: &Transactions<R>,
        pid: Pid,
    ) -> Result<Catalog, Error> {
        let large = LargeStore::create(pager, LARGE)?;
        let roots = Roots::create(pager, large)?;
        let kept = Kept::create(pager, FIRST_HEAP, FIRST_HEAP + 1)?;
        let named = roots.named();
        let next = Checked::engine()?;
        let empty = Catalog {
            source: Source::default(),
            hash: VersionHash::empty(),
            compiled: next.compiled.clone(),
            texts: next.texts.clone(),
            root: pid,
            large,
            roots,
            heaps: BTreeMap::new(),
            indexes: Indexes::default(),
            keys: OrderKeys::new(),
            next_heap: FIRST_HEAP + 2,
            sequences: Pid(0),
            query_memory: DEFAULT_QUERY_MEMORY,
            readers: Readers::default(),
            hosts: Arc::default(),
            kept,
            held: BTreeSet::new(),
            objects: Arc::default(),
        };
        let every = empty
            .schema()
            .ids()
            .relation_ids()
            .map(|(_, id)| id)
            .collect();
        let change = Change::begin(pager, txns, Scope::Every)?;
        let none = Readers::default();
        let built = admit::expansion(next.schema())
            .and_then(|()| Indexing::new(&empty, &next, &none))
            .and_then(|indexing| {
                let data = admit::admit(pager, next.schema(), &every, &indexing, Data::new())?;
                empty.build(
                    change.writes(),
                    &Built {
                        next: &next,
                        indexing: &indexing,
                        data: &data,
                        rewritten: &every,
                        old: &Rows::new(),
                        operators: &[],
                    },
                )
            });
        let catalog = match built {
            Ok(catalog) => catalog,
            Err(e) => return Err(change.abandon(e)),
        };
        change
            .commit_changing(pid, |p| {
                let mut root = Root::read(p);
                root.large = (large.id(), large.root());
                root.roots = named;
                root.next_heap = catalog.next_heap;
                catalog.kept.name(&mut root);
                root.write(p);
            })?
            .done();
        Ok(catalog)
    }

    /// Open the catalog the file header of a recovered `pager` names, and the commit log it
    /// names, with every committed migration applied.
    ///
    /// A file whose create did not commit has every page but its commit log's and its root
    /// page freed, and its catalog created again; a file whose header names no catalog has
    /// every page freed first. A schema change left on the root has every page no structure
    /// reaches freed, and every large-value head lowered to the versions that point at it.
    ///
    /// Errors:
    /// - [`Error::Corrupt`] if a stored page or row does not read as the catalog writes it.
    /// - [`Error::Unaccepted`] if a stored migration does not parse or apply under this engine.
    ///
    /// A schema change that did not commit and whose pages damage hides stays on the root for the
    /// next open to free.
    ///
    /// When the open writes nothing past recovery, the database refused whole or its read-in gate
    /// unarmed, it frees and lowers nothing and tags no grant: a schema change stays on the root,
    /// and a file whose header names no catalog or whose create did not commit fails with
    /// [`Error::Corrupt`].
    pub(crate) fn open<R: Runtime>(
        rt: R,
        pager: &Pager<R>,
    ) -> Result<(Catalog, Transactions<R>), Error> {
        let _stored = Spend::unbounded();
        let (mut catalog, txns) = Catalog::load(rt, pager)?;
        if pager.opens_unwritten() {
            return Ok((catalog, txns));
        }
        let changing = Root::read(&pager.read(catalog.root)?).changing();
        if changing != Changing::None {
            let freed = catalog.free_unreached(pager, &txns);
            let lowered = freed.and_then(|f| {
                let stores = [catalog.large, catalog.kept.large()];
                verify::lower_overcounted(pager, &stores, &f.report)?;
                Ok(f.released)
            });
            match lowered {
                Ok(true) => {
                    root::end_found(pager, catalog.root)?;
                }
                Ok(false) => {}
                Err(Error::Page(e)) if e.damage != storage::Damage::Unreadable => {}
                Err(e) => return Err(e),
            }
        }
        catalog.tag_grants(pager, &txns)?;
        Ok((catalog, txns))
    }

    /// Returns the catalog the file header names and its commit log, reading no row of a heap but
    /// the roots heap's. Leaves what a crashed schema change allocated, and every grant untagged.
    #[expect(clippy::too_many_lines, reason = "split it below the threshold")]
    pub(crate) fn load<R: Runtime>(
        rt: R,
        pager: &Pager<R>,
    ) -> Result<(Catalog, Transactions<R>), Error> {
        let pid = pager.catalog_root();
        let refused = || Error::from(Rot::MarkedNoCatalog);
        if pid == Pid(0) {
            if pager.opens_unwritten() {
                return Err(refused());
            }
            for p in pager.allocated()? {
                pager.free(p)?;
            }
            return Catalog::create(rt, pager);
        }
        let root = {
            let page = pager.read(pid)?;
            let found = (storage::kind(&page), storage::format(&page));
            if found.0 != PageKind::Catalog as u16 {
                return Err(Rot::RootPage { pid, found }.into());
            }
            if found.1 != root::FORMAT {
                return Err(Error::FormatTooOld(found.1));
            }
            Root::read(&page)
        };
        let txns = Transactions::open(rt, pager, root.commit_log)?;
        let marked = pager.opens_unwritten();
        if root.roots.1 == Pid(0) {
            if marked {
                return Err(refused());
            }
            let mut kept = BTreeSet::from([pid]);
            kept.extend(txns.commit_log().pages());
            for p in pager.allocated()? {
                if !kept.contains(&p) {
                    pager.free(p)?;
                }
            }
            let catalog = Catalog::fill(pager, &txns, pid)?;
            return Ok((catalog, txns));
        }
        let large = LargeStore::open(root.large.0, root.large.1);
        let roots = Roots::open(pager, root.roots, large)?;
        let named = named(pager, &txns, &roots)?;
        let (source, compiled) = fold(&named.migrations, &named.dormant)?;
        let schema = compiled.committed();
        check_order_keys(schema, &named.keys)?;
        let readers = Readers::reopened(&source, named.pending)?;
        let mut heaps = BTreeMap::new();
        for (r, c) in ctor_relations(schema) {
            let rid = rel_id(schema, r);
            let cid = ctor_id(schema, r, c);
            let Some(&(id, at)) = named.heaps.get(&(rid, cid)) else {
                let name = &schema.relation(r).name;
                return Err(Error::Missing(format!("heap of {name} constructor {cid}")));
            };
            let heap = Heap::open(pager, id, at, row_type(schema, r, c), large)?;
            heaps.insert((r, c), Arc::new(heap));
        }
        let texts = ElementTexts::of(&source, schema)?;
        let (held_compiled, held_texts) = readers.checking((&compiled, &texts));
        let held = held_compiled.committed();
        let specs =
            pending::kept_indexes(held, held_texts, &readers.pending).map_err(Error::Internal)?;
        let normal = index_program(held_compiled, specs.values())?;
        let mut stored = Vec::new();
        for (id, spec) in specs {
            let Some(&at) = named.indexes.get(&id) else {
                return Err(Error::Missing(format!("index {id}")));
            };
            let index = Index::open(
                BTree::open(at, owner(id).ok_or(Rot::IndexOwner(id.raw()))?),
                key_schema(held, normal.as_ref(), &named.keys, &spec)?,
                index_ctors(held, &spec),
            );
            let keys = index_keys(held, normal.as_ref(), &spec, &Arc::default())?;
            stored.push((id, (spec, index, keys)));
        }
        let stored: Indexes = stored.into_iter().collect();
        let kept = Kept::open(
            pager,
            schema,
            &root,
            &named.history,
            &heaps,
            &key_indexes(schema, &stored),
        )?;
        let hash = read::stored_hashes(
            pager,
            &txns,
            compiled.shared_schema(),
            &heaps,
            source.version(),
        );
        let catalog = Catalog {
            source,
            hash,
            compiled,
            texts,
            root: pid,
            large,
            roots,
            heaps,
            indexes: stored,
            keys: named.keys,
            next_heap: root.next_heap,
            sequences: root.sequences,
            query_memory: DEFAULT_QUERY_MEMORY,
            readers,
            hosts: Arc::default(),
            kept,
            held: BTreeSet::new(),
            objects: Arc::default(),
        };
        Ok((catalog, txns))
    }

    /// Returns the catalog of a file whose own cannot be read: the engine's declarations with no
    /// heap, index or page behind them.
    pub(crate) fn unread<R: Runtime>(pager: &Pager<R>) -> Result<Catalog, Error> {
        let _stored = Spend::unbounded();
        let compiled = Source::default()
            .check()
            .map_err(|ds| Error::from(Broken::Declarations(ds)))?;
        let large = LargeStore::open(0, Pid(0));
        Ok(Catalog {
            texts: ElementTexts::of(&Source::default(), compiled.schema())?,
            source: Source::default(),
            hash: VersionHash::empty(),
            compiled: committed(compiled)?,
            root: pager.catalog_root(),
            large,
            roots: Roots::open(pager, (ROOTS, Pid(0)), large)?,
            heaps: BTreeMap::new(),
            indexes: Indexes::default(),
            keys: OrderKeys::default(),
            next_heap: FIRST_HEAP,
            sequences: Pid(0),
            query_memory: DEFAULT_QUERY_MEMORY,
            readers: Readers::default(),
            hosts: Arc::default(),
            kept: Kept::unread(),
            held: BTreeSet::new(),
            objects: Arc::default(),
        })
    }

    /// Returns whether this is a catalog [`Catalog::unread`] made.
    pub(crate) fn is_unread(&self) -> bool {
        self.heaps.is_empty()
    }

    /// Free every page the catalog's structures do not reach, as a walk of the pages each
    /// structure owns finds them, first counting each version on a page of a heap of `gone` off
    /// the large values it points at. A page whose versions it could not count off is freed with its heads left overcounted,
    /// and so is a page it cannot read while `gone` is not empty: [`Freed::counted`] is then
    /// false. Then remove the mark on each heap and index no structure holds; [`Freed::released`]
    /// is false when that fails.
    ///
    /// Errors:
    /// - The damage found, freeing nothing, if a damaged page keeps it from finding
    ///   every structure's pages.
    ///
    /// Precondition: no structure reaches a heap of `gone`, no transaction reads one, and no
    /// call counted its versions off before.
    fn free_leaked<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        gone: &[Arc<Heap>],
    ) -> Result<Freed, Error> {
        self.free_walked(pager, txns, gone, Walked::Owned)
    }

    /// Free every page the catalog's structures do not reach as [`Catalog::free_leaked`] does,
    /// with no heap gone, by a walk that also finds each large-value head counting more versions
    /// than point at it.
    fn free_unreached<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
    ) -> Result<Freed, Error> {
        self.free_walked(pager, txns, &[], Walked::Counted)
    }

    fn free_walked<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        gone: &[Arc<Heap>],
        walked: Walked,
    ) -> Result<Freed, Error> {
        let depth = match walked {
            Walked::Owned => Depth::OWNERSHIP,
            Walked::Counted => Depth::STRUCTURE,
        };
        let structures = self.structures();
        let report = verify::verify_with(pager, &structures.inventory(Some(txns)), depth);
        if !report.complete {
            return Err(unfinished(&report));
        }
        let gone: BTreeMap<u32, &Heap> = gone.iter().map(|h| (h.id().0, h.as_ref())).collect();
        let mut counted = true;
        for p in report.leaked() {
            let read =
                faults::injected(faults::Step::ReadLeaked).map_or_else(|| pager.read(p), Err);
            match read.map(|page| page.owner()) {
                Ok(owner) => {
                    if let Some(heap) = gone.get(&owner) {
                        counted &= heap.release_page(pager, p);
                    }
                }
                Err(e) => {
                    counted &= gone.is_empty();
                    if e.damage != storage::Damage::Unreadable {
                        pager.scrap(p)?;
                        continue;
                    }
                }
            }
            pager.free(p)?;
        }
        let objects = structures.objects();
        let released = pager.release_gone(|o| !objects.contains(&o)).is_ok();
        Ok(Freed {
            report,
            counted,
            released,
        })
    }

    /// Returns every heap of this catalog, current and history.
    fn every_heap(&self) -> impl Iterator<Item = &Arc<Heap>> {
        self.heaps.values().chain(self.kept.heaps())
    }

    /// Returns the name a client sees of the heap or index of this catalog that `mark` marks, and
    /// "the database" for any other.
    fn mark_named(&self, mark: Quarantine) -> String {
        let schema = self.schema();
        let relation = |r: RelId| {
            let relation = schema.relation(r);
            format!("{}::{}", schema.module(relation.module).name, relation.name)
        };
        for (&(r, c), heap) in &self.heaps {
            if mark == Quarantine::Heap(heap.id().0) {
                let ctor = &schema.ty(schema.relation(r).elem_def).ctors()[c as usize].name;
                return format!("{}.{ctor}", relation(r));
            }
        }
        for (spec, index, _) in self.indexes.values() {
            if mark == Quarantine::Index(index.tree().owner()) {
                return format!("{} {}", relation(spec.relation), spec.clause);
            }
        }
        "the database".to_owned()
    }

    /// Returns the mark of each heap and index of this catalog that `next` does not hold, and of
    /// each index whose tree `next` holds in place of this catalog's.
    fn marks_gone_in(&self, next: &Catalog) -> BTreeSet<Quarantine> {
        let held = next.structures().objects();
        let dropped = self.structures().objects().into_iter();
        let rebuilt = next
            .indexes
            .iter()
            .filter(|(id, (_, index, _))| {
                self.indexes
                    .get(id)
                    .is_some_and(|(_, was, _)| was.tree().root() != index.tree().root())
            })
            .map(|(_, (_, index, _))| Quarantine::Index(index.tree().owner()));
        dropped
            .filter(|o| !held.contains(o))
            .chain(rebuilt)
            .collect()
    }

    /// Returns each heap of this catalog, current or history, that `next` does not hold.
    fn heaps_gone_in(&self, next: &Catalog) -> Vec<Arc<Heap>> {
        let held: BTreeSet<u32> = next.every_heap().map(|h| h.id().0).collect();
        self.every_heap()
            .filter(|h| !held.contains(&h.id().0))
            .cloned()
            .collect()
    }

    /// Returns the schema and program constraint checks and validation run against: the
    /// version's, with every pending-dropped object kept.
    pub(crate) fn checking(&self) -> &Compiled {
        self.readers.checking(self.version()).0
    }

    /// Returns the schema, checked program and index element texts of the catalog's version.
    fn version(&self) -> Judged<'_> {
        (&self.compiled, &self.texts)
    }

    /// Returns the catalog rows of the objects of the catalog's version.
    fn objects(&self) -> &Rows {
        self.objects
            .get_or_init(|| rows::objects(&self.compiled, &self.source, &self.texts))
    }

    /// Returns the index element texts of the schema [`Catalog::checking`] returns.
    fn checking_texts(&self) -> &ElementTexts {
        self.readers.checking(self.version()).1
    }

    /// Returns every index of the schema [`Catalog::checking`] returns, by index id.
    pub(crate) fn declared_indexes(&self) -> BTreeMap<CatIndexId, IndexSpec> {
        indexes(self.checking().committed(), self.checking_texts())
    }

    /// Set the memory a migration's validation of its constraints may hold: the query memory
    /// budget of the open database.
    pub(crate) fn set_query_memory(&mut self, bytes: usize) {
        self.query_memory = bytes;
    }

    pub(crate) fn schema(&self) -> &Committed {
        self.compiled.committed()
    }

    /// Returns the schema of the catalog's source with its checked program.
    pub(crate) fn compiled(&self) -> &Compiled {
        &self.compiled
    }

    /// Returns the source the catalog's migrations fold to.
    pub(crate) fn source(&self) -> &Source {
        &self.source
    }

    /// Returns the hash of each version up to the one the catalog is at, as its row of
    /// `catalog::migrations` holds it, the rows read at most once for every holder.
    pub(crate) fn version_hash(&self) -> VersionHash {
        self.hash.clone()
    }

    /// Returns the page the file header names as the catalog's root.
    #[cfg(test)]
    pub(crate) fn root(&self) -> Pid {
        self.root
    }

    pub(crate) fn heap(&self, r: RelId, ctor: u32) -> &Heap {
        self.heaps
            .get(&(r, ctor))
            .unwrap_or_else(|| panic!("relation {r:?} has a heap for constructor {ctor}"))
    }

    #[cfg(test)]
    pub(crate) fn index_of(&self, id: CatIndexId) -> &Index {
        &self
            .indexes
            .get(&id)
            .unwrap_or_else(|| panic!("the catalog holds index {id}"))
            .1
    }

    /// Returns the pages the schema and the visibility of every row are read from: the catalog's
    /// root, its roots heap, each heap of a relation of an engine module, the counters page and
    /// every page of the commit log of `txns`.
    pub(crate) fn read_from<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
    ) -> Result<BTreeSet<Pid>, PageError> {
        let mut pages = BTreeSet::from([self.root]);
        pages.extend(txns.commit_log().pages());
        pages.extend(self.sequences());
        pages.extend(self.roots.owned_pages(pager)?);
        for (&(r, _), heap) in &self.heaps {
            if self
                .schema()
                .module(self.schema().relation(r).module)
                .engine
            {
                pages.extend(heap.owned_pages(pager)?);
            }
        }
        Ok(pages)
    }

    /// Returns the write path's page of generated counters, once one is named.
    pub(crate) fn sequences(&self) -> Option<Pid> {
        (self.sequences != Pid(0)).then_some(self.sequences)
    }

    /// Returns the heap of every constructor relation and every index, as the executor and the
    /// write path bind them.
    pub(crate) fn bindings(&self) -> exec::Bindings {
        let schema = self.schema();
        let heaps = self
            .heaps
            .iter()
            .map(|(&(r, c), heap)| {
                let stored = StoredHeap {
                    row: row_type(schema, r, c),
                    heap: heap.clone(),
                    sum: sum_of(&self.heaps, r),
                };
                (HeapId(u64::from(stored.heap.id().0)), stored)
            })
            .collect();
        let indexes = self
            .indexes
            .values()
            .map(|(spec, index, keys)| {
                let ctors = spec
                    .ctors
                    .iter()
                    .map(|&c| (stored(ctor_id(schema, spec.relation, c)), c))
                    .collect();
                let heaps = spec
                    .ctors
                    .iter()
                    .map(|&c| {
                        let heap = &self.heaps[&(spec.relation, c)];
                        (c, HeapId(u64::from(heap.id().0)))
                    })
                    .collect();
                (
                    IndexId(spec.id.raw()),
                    StoredIndex {
                        index: index.clone(),
                        ctors,
                        rows: Some(IndexedRows {
                            keys: keys.clone(),
                            heaps,
                        }),
                    },
                )
            })
            .collect();
        exec::Bindings::new(Arc::new(heaps), Arc::new(indexes))
    }

    /// Returns the planner's description of every relation.
    pub(crate) fn plan(&self) -> plan::Catalog {
        if self.is_unread() {
            return plan::Catalog::default();
        }
        let heaps: BTreeMap<(RelId, u32), HeapId> = self
            .heaps
            .iter()
            .map(|(rc, h)| (*rc, HeapId(u64::from(h.id().0))))
            .collect();
        planned(
            self.schema(),
            self.indexes.values().map(|(s, _, _)| s),
            &heaps,
        )
    }
}

/// What [`Catalog::build`] makes a catalog of.
struct Built<'a> {
    next: &'a Checked,
    indexing: &'a Indexing<'a>,
    data: &'a Admitted,
    /// The ids of the relations whose heaps and indexes are made again.
    rewritten: &'a BTreeSet<CatRelId>,
    /// The catalog rows of the catalog before the migration, by its relations.
    old: &'a Rows,
    operators: &'a [oplog::OperatorRow],
}

/// A source, the schema it builds and its checked program.
#[derive(Clone, Debug)]
struct Checked {
    source: Source,
    compiled: Compiled,
    texts: ElementTexts,
    objects: Arc<OnceLock<Rows>>,
}

impl Checked {
    /// Returns its schema, checked program and index element texts.
    fn judged(&self) -> Judged<'_> {
        (&self.compiled, &self.texts)
    }

    fn schema(&self) -> &Committed {
        self.compiled.committed()
    }

    /// Returns `source` with its schema and program. Fail with [`Broken::Unsettled`] when the
    /// schema takes a relation as added later, and with [`Error::Refused`] when an index element
    /// is a set.
    fn new(source: Source, compiled: Compiled<Schema>) -> Result<Checked, Error> {
        let (schema, program) = (compiled.schema(), compiled.program());
        let texts = ElementTexts::of(&source, schema)?;
        let sets: Vec<String> = program
            .index_fields()
            .iter()
            .filter(|(_, f)| {
                matches!(program.terms().ty(f.value), Ty::Fn(_, t) if t.key_form() == Some(KeyForm::Entries))
            })
            .map(|(&(r, i, j), _)| {
                format!(
                    "index element `{}` of `{}` is a set: an index with an entry for each element of a set does not run in this engine yet",
                    texts.get(r, i, j),
                    schema.relation(r).name
                )
            })
            .collect();
        if !sets.is_empty() {
            return Err(Error::Refused(sets));
        }
        Ok(Checked {
            source,
            compiled: committed(compiled)?,
            texts,
            objects: Arc::default(),
        })
    }

    /// Returns the engine's own declarations, checked once per process.
    ///
    /// Preconditions:
    /// - No `adtb_lang::limit::Limit` a `testing` build holds changes while the process lives.
    fn engine() -> Result<Checked, Error> {
        static ENGINE: OnceLock<Checked> = OnceLock::new();
        if let Some(checked) = ENGINE.get() {
            return Ok(checked.clone());
        }
        let _stored = Spend::unbounded();
        let compiled = Source::default()
            .check()
            .map_err(|ds| Error::from(Broken::Declarations(ds)))?;
        let checked = Checked::new(Source::default(), compiled)?;
        Ok(ENGINE.get_or_init(|| checked).clone())
    }

    /// Returns the catalog rows of the objects of the version.
    fn objects(&self) -> &Rows {
        self.objects
            .get_or_init(|| rows::objects(&self.compiled, &self.source, &self.texts))
    }
}

/// The transaction `x` of one migration, and what it reads the catalog before it at.
struct Migrating<'a, R: Runtime> {
    pager: &'a Pager<R>,
    txns: &'a Transactions<R>,
    x: Xid,
    hold: Hold,
    /// Every heap the transaction created.
    made: RefCell<Vec<Arc<Heap>>>,
    /// The next structure id the transaction gives: one past the highest it took.
    top: Cell<u32>,
}

/// How a free of leaked pages walks the structures. Each walk checks every tree's shape.
#[derive(Clone, Copy)]
enum Walked {
    /// Only what decides which pages each structure owns.
    Owned,
    /// Also each large-value head counting more versions than point at it.
    Counted,
}

/// What [`Catalog::free_leaked`] did.
struct Freed {
    /// The report the leaked pages were found by.
    report: Report,
    /// Whether every version on a page of a heap it was given was counted off.
    counted: bool,
    /// Whether every mark it was to remove was removed.
    released: bool,
}

impl<R: Runtime> Migrating<'_, R> {
    /// Insert the rows of `rows` into `heap` as `self.x`, in order, as
    /// [`Heap::insert_all_pruning`] does, calling `placed` with each row and its TID.
    fn insert_all<V: AsRef<[Value]>>(
        &self,
        heap: &Heap,
        rows: impl IntoIterator<Item = Result<V, Error>>,
        placed: impl FnMut(V, Tid) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut judge = self.txns.judge_now(self.pager, heap.id().0);
        heap.insert_all_pruning(
            self.pager,
            self.x,
            rows,
            &mut judge,
            placed,
            &Abandoning(()),
        )
    }

    /// Create an empty heap with id `id` whose rows have fields `row`, out-of-line values in
    /// `large`, and add it to `made`.
    /// Give no structure id below `from`.
    fn ids_from(&self, from: u32) {
        self.top.set(self.top.get().max(from));
    }

    /// Create an empty heap of a structure id no structure has had.
    fn create_heap(&self, row: Vec<FieldType>, large: LargeStore) -> Result<Arc<Heap>, Error> {
        let id = self.took()?;
        let heap = Arc::new(Heap::create(self.pager, id, row, large)?);
        self.made.borrow_mut().push(heap.clone());
        Ok(heap)
    }

    /// Create an empty tree owned by a structure id no structure has had.
    fn create_tree(&self) -> Result<BTree, Error> {
        let id = self.took()?;
        let tree = BTree::create(self.pager, id)?;
        Ok(tree)
    }

    /// Returns the next structure id, taken.
    fn took(&self) -> Result<u32, Error> {
        let id = self.top.get();
        if id >= HEAP_IDS_END {
            return Err(Error::Refused(vec![
                "the database has made every structure id it has".to_owned(),
            ]));
        }
        self.top.set(id + 1);
        Ok(id)
    }
}

/// The writer of a catalog transaction, which abandons it whole on failure.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Abandoning(());

impl heap::Abandons for Abandoning {}

impl heap::UncheckedWriter for Abandoning {}

/// Returns the heap of every constructor of relation `r` among `heaps`.
fn sum_of(heaps: &BTreeMap<(RelId, u32), Arc<Heap>>, r: RelId) -> Vec<Arc<Heap>> {
    heaps
        .range((r, 0)..=(r, u32::MAX))
        .map(|(_, h)| h.clone())
        .collect()
}

/// Returns the roots row naming `heap`, constructor `cid` of relation `rid`.
fn heap_root(rid: CatRelId, cid: CatCtorId, heap: &Heap) -> RootsRow {
    RootsRow::HeapRoot {
        rel: rid,
        ctor: cid,
        heap: heap.id().0,
        at: heap.root(),
    }
}

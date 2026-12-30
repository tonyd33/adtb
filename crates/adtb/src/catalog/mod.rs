//! Hold the catalog: relations, deployments, grants and their rows, and open and migrate them.

mod admit;
mod audit;
mod broken;
mod change;
mod codec;
mod deploy;
mod deployment;
mod described;
mod grants;
mod history;
mod holds;
mod hosts;
mod ids;
mod indexed;
mod insert;
mod kept;
mod keyed;
mod keying;
mod ledger;
mod limits;
mod memo;
mod migration;
mod mismatch;
mod moved;
mod operators;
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
mod values;
mod wire_type;

pub(crate) use structures::Structures;
pub(crate) use structures::index_holder;
#[cfg(any(test, feature = "testing"))]
pub(crate) use structures::relation_holder;

#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use adtb_lang::check::Compiled;
use adtb_lang::evolve::{Privilege, Source};
use adtb_lang::ids::CatIndexId;
use adtb_lang::norm::NormalProgram;
use adtb_lang::parse::{Options, parse_migration};
use adtb_lang::schema::{self, Committed, Schema};
use adtb_lang::types::{KeyForm, RelId, Ty};

use crate::btree::{self, BTree, Index};
use crate::exec::{self, IndexedRows, StoredHeap, StoredIndex};
use crate::faults;
use crate::heap::{self, EncodedRow, FieldType, Heap, LargeStore};
use crate::key::{CtorId, Dir, KeySchema, OrderKey, Tid, Value};
use crate::mvcc::{self, Hold, Scope, Transactions, Xid};
use crate::plan::{self, HeapId, IndexDesc, IndexId, RelationDesc};
use crate::runtime::{IoError, Runtime};
use crate::verify::{self, Depth, Problem, Report};
use adtb_lang::kernel::IndexFieldAt;
use adtb_store::storage::{self, Lsn, PageError, PageKind, Pager, Pid, Quarantine};

pub(crate) use crate::exec::OrderKeys;
#[cfg(test)]
pub(crate) use audit::AuditRow;
pub(crate) use audit::{
    AUDIT, Author, CALL_ARGS, CALL_HEAD, CALL_ORIGIN, CALL_OUTCOME, COMMIT_CHANGES, COMMIT_HEAD,
    COMMIT_ORIGIN, COMMIT_POSITION, DENIED_HEAD, DENIED_ORIGIN, EXPORT_DIGEST, EXPORT_HEAD,
    GRANT_HEAD, GRANT_STATEMENT, Head, LOGIN_HEAD, LOGIN_LISTENER, LOGIN_OUTCOME, LOGIN_SOURCE,
    Numbered, REGISTER_BUNDLE, REGISTER_HEAD, REGISTER_VERSION, RETIRE_BUNDLE, RETIRE_HEAD,
    Rewritten, TRUNCATE_DIGEST, TRUNCATE_HEAD, TRUNCATE_REACHED, TRUNCATE_THROUGH,
};
use broken::refusal;
pub(crate) use broken::{Broken, model_fault, refused_by, unresolved};
pub(crate) use codec::{
    Codec, Ctor, Decode, Field, Fields, GrantKind, IdField, Kind, Listed, MigrationRow,
    NonNegative, Relation, RoleGrant, RoleRow, Row, SettingRow, Sum, ctor_fields, field, listed,
    nullary, payload, relation, sum,
};
#[cfg(test)]
pub(crate) use codec::{Coded, coded, testing};
pub(crate) use deploy::Rewrite;
pub(crate) use deployment::{Deployed, Deployment, Fact, Mark, Origin};
#[cfg(test)]
pub(crate) use described::{
    ComputedRow, ConstraintRow, ConstructorRow, CtorStateRow, DefaultRow, FieldRow, FunctionRow,
    IndexCtorRow, IndexRow, NamedSetRow, RelationRow, SetMemberRow, TypeRow, ValueStateRow,
};
pub use grants::Dormant;
pub(crate) use hosts::ExecFailure;
use hosts::classify;
pub(crate) use ids::engine_relation;
use indexed::{HeldIndex, Indexes};
pub(crate) use kept::{KeptField, KeptRow};
pub(crate) use keyed::Writer;
pub(crate) use keying::{IndexKeys, element_types};
use keying::{index_keys, row_key};
pub(crate) use ledger::{At, Descriptor, Ledger, Read as LedgerRead, Seal, SealedEntry};
use limits::{index_program, unaccepted, unchecked};
pub(crate) use limits::{not_normal, past_limits};
use memo::Memo;
pub(crate) use migration::UNJUDGED;
pub(crate) use mismatch::Mismatch;
pub(crate) use moved::row_convs;
#[cfg(test)]
pub(crate) use operators::{MigrationOpRow, OpClauseRow};
#[cfg(any(test, feature = "testing"))]
pub use oplog::chained;
pub use oplog::version_hash;
pub(crate) use oplog::{Hash, VersionHash, chained_last};
use read::{Snapshot, delete_keyed, delete_rows};
pub(crate) use readers::{Held, PendingDrop, Read, Reader, Stale, source_at, stale};
pub(crate) use root::Changing;
#[cfg(any(test, feature = "testing"))]
pub(crate) use root::Unbegun;
pub(crate) use rot::{Rot, detail};
#[cfg(test)]
pub(crate) use rows::declared;
pub(crate) use rows::{ElementTexts, IndexSpec, Rows, indexes};
pub(crate) use validate::{Denial, Denier, Verdict, Within};
pub(crate) use wire_type::{
    Build, BuiltCtor, Depths, TypeHead, base, relation_name, result_type, too_deep, type_name,
    walk, wire_tag,
};

use admit::{Admitted, Indexing};
use change::Data;
pub(crate) use history::Retained;
use history::{HeapName, Kept, key_indexes};
use ids::{CatCtorId, CatRelId, ctor_id, ctor_index, held_id, rel_id, relation, stored};
use readers::{Judged, Pending, Readers};
use root::Root;
use roots::RootsRow;
pub(crate) use roots_heap::Reading;
use roots_heap::{Roots, SeenRow};
use transaction::Change;

/// The name of the schema owner's role, the grantor of every log grant.
pub(crate) use adtb_lang::evolve::OWNER_ROLE;

/// The heap id of the large-value store of the roots heap. Heap ids and the owners of the trees
/// the catalog makes count up from here, above every index id and below every held key index's.
const LARGE: u32 = 1 << 30;
/// The heap id of the heap that names every other heap's and index's root.
const ROOTS: u32 = LARGE + 1;
const FIRST_HEAP: u32 = LARGE + 2;
/// No heap or tree the catalog makes has this id or a higher one.
const HEAP_IDS_END: u32 = 1 << 31;

/// Returns `n` as an `i64`, `i64::MAX` when it does not fit.
pub(crate) fn saturated(n: impl TryInto<i64>) -> i64 {
    n.try_into().unwrap_or(i64::MAX)
}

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

impl From<crate::sequence::CounterError> for Error {
    fn from(e: crate::sequence::CounterError) -> Error {
        use crate::sequence::CounterError as C;
        match e {
            C::Page(e) => Error::Page(e),
            C::Index(e) => e.into(),
            C::Exhausted => Error::Refused(vec![
                "a generated counter exhausted its integer range".to_owned(),
            ]),
            C::Full(room) => Error::Refused(vec![crate::sequence::past_room(room)]),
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

/// A grant by its grantee, its privilege and its target.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct GrantOf {
    pub(crate) grantee: String,
    pub(crate) privilege: Privilege,
    pub(crate) target: String,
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
    /// `None` for a catalog that could not be read.
    ledger: Option<Ledger>,
    /// The grantee, privilege and target of each grant [`Catalog::replay_holding`] keeps dormant.
    held: BTreeSet<GrantOf>,
    /// The catalog rows of the objects of `source` but those every version holds alike, once read.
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
pub(crate) fn engine_declarations() -> &'static Committed {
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
    exec::row(schema, r, ctor)
        .iter()
        .map(|(_, t)| exec::field_type(schema, t))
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
            .map(|t| (exec::key_type(schema, keys, t), Dir::Asc))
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

pub(crate) fn ctor_count(schema: &Schema, r: RelId) -> u32 {
    schema.ty(schema.relation(r).elem_def).ctors().len() as u32
}

/// Returns `t` in microseconds since 1970-01-01T00:00:00Z.
pub(crate) fn micros(t: SystemTime) -> i64 {
    let micros = |d: Duration| saturated(d.as_micros());
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => micros(d),
        Err(e) => -micros(e.duration()),
    }
}

/// Returns the constructor relations of `schema` that have catalog ids, by relation and
/// constructor index.
pub(crate) fn ctor_relations(schema: &Schema) -> Vec<(RelId, u32)> {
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
                id: IndexId::of(s.id),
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
            key_index: IndexId::of(held_id(schema.ids().key_id(r))),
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
    /// The heap of each constructor relation, by relation id and constructor id.
    heaps: BTreeMap<(CatRelId, CatCtorId), HeapName>,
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
                large,
            } => {
                let large = LargeStore::open(large.0, large.1);
                self.heaps.insert(
                    (rel, ctor),
                    HeapName {
                        id: heap,
                        root: at,
                        large,
                    },
                );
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
                large,
            } => {
                let heap = HeapName {
                    id: heap,
                    root: at,
                    large: LargeStore::open(large.0, large.1),
                };
                self.history.heap(rel, ctor, heap);
            }
            RootsRow::HistoryIndex { rel, owner, at } => self.history.index(rel, owner, at),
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

/// Returns what the rows of `roots` that every committed transaction wrote name, and the reading
/// that holds them, which holds none when the commit log is damaged.
fn named<R: Runtime>(
    pager: &Pager<R>,
    txns: &Transactions<R>,
    roots: &Roots,
) -> Result<(Named, Reading), Error> {
    let mut out = Named::default();
    let mut reading = Reading::default();
    if let Some(damage) = pager.whole_cause() {
        for row in roots.latest(pager, txns, damage)? {
            out.add(row)?;
        }
    } else {
        for SeenRow { row, .. } in reading.rows(roots, pager, txns)? {
            out.add(row.clone())?;
        }
    }
    Ok((out, reading))
}

/// A stored log, by version.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Log {
    /// The texts of its migrations.
    texts: BTreeMap<u64, String>,
    /// The roles each migration makes dormant.
    dormant: BTreeMap<u64, BTreeSet<String>>,
}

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
    let folded = FOLDED.get_or_try_insert(
        Log {
            texts: texts.clone(),
            dormant: dormant.clone(),
        },
        || {
            let held = FOLDED.best(|log| folded_prefix(log, texts, dormant));
            let (n, source) = held.map_or((0, Source::default()), |(n, f)| (n, f.0.clone()));
            fold_onto(source, texts.iter().skip(n), dormant)
        },
    )?;
    Ok((*folded).clone())
}

/// Returns how many migrations `log` holds when it folds as the first of `texts` do under
/// `dormant`: its texts are those first texts and its dormant roles at their versions are
/// `dormant`'s.
fn folded_prefix(
    log: &Log,
    texts: &BTreeMap<u64, String>,
    dormant: &BTreeMap<u64, BTreeSet<String>>,
) -> Option<usize> {
    let Log {
        texts: held,
        dormant: roles,
    } = log;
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
    for cs in exec::declared_sums(schema) {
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

/// A catalog read from its file, its commit log, and the reading of its roots heap.
type Loaded<R> = (Catalog, Transactions<R>, Reading);

impl Catalog {
    /// Create the system and catalog relations of a new database in `pager`, fill them with the
    /// rows [`declared`] gives for the engine's own declarations and each setting at its default,
    /// commit, and point the file header at the catalog.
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
        assert_eq!(
            Pid::NONE,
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
        let roots = Roots::create(pager)?;
        let kept = Kept::create(pager, FIRST_HEAP)?;
        let ledger = Ledger::create(pager, FIRST_HEAP + 1, roots.written())?;
        let named = roots.named();
        let next = Checked::engine()?;
        let empty = Catalog {
            source: Source::default(),
            hash: VersionHash::empty(),
            compiled: next.compiled.clone(),
            texts: next.texts.clone(),
            root: pid,
            roots,
            heaps: BTreeMap::new(),
            indexes: Indexes::default(),
            keys: OrderKeys::new(),
            next_heap: FIRST_HEAP + 5,
            sequences: Pid::NONE,
            query_memory: DEFAULT_QUERY_MEMORY,
            readers: Readers::default(),
            hosts: Arc::default(),
            kept,
            ledger: Some(ledger),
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
        let rows = Checked::engine_rows();
        let built = admit::bounded(next.schema())
            .and_then(|()| Indexing::new(&empty, next.judged(), &none))
            .and_then(|indexing| {
                let data = admit::admit(
                    pager,
                    next.schema(),
                    &every,
                    &indexing,
                    deploy::default_settings(next.schema()),
                )?;
                empty.build(
                    change.writes(),
                    &Built {
                        next: &next,
                        indexing: &indexing,
                        data: &data,
                        rewritten: &every,
                        old: &Rows::new(),
                        new: rows?,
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
                root.large = catalog.roots.large();
                root.roots = named;
                root.next_heap = catalog.next_heap;
                catalog.kept.name(&mut root);
                if let Some(ledger) = &catalog.ledger {
                    ledger.name(&mut root);
                }
                root.write(p);
            })?
            .done();
        Ok(catalog)
    }

    /// Open the catalog the file header of a recovered `pager` names, and the commit log it
    /// names, with every committed migration applied. Returns with them the reading of the roots
    /// heap, for the open to go on from.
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
    pub(crate) fn open<R: Runtime>(rt: R, pager: &Pager<R>) -> Result<Loaded<R>, Error> {
        let (mut catalog, txns, reading) = Catalog::load(rt, pager)?;
        if pager.opens_unwritten() {
            return Ok((catalog, txns, reading));
        }
        let changing = Root::read(&pager.read(catalog.root)?).changing();
        if changing != Changing::None {
            let freed = catalog.free_unreached(pager, &txns);
            let lowered = freed.and_then(|f| {
                let heaps = catalog.every_heap().map(|h| h.large());
                let stores: Vec<_> = heaps.chain([catalog.roots.store()]).collect();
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
        Ok((catalog, txns, reading))
    }

    /// Returns the catalog the file header names and its commit log, reading no row of a heap but
    /// the roots heap's, and the reading of that. Leaves what a crashed schema change allocated,
    /// and every grant untagged.
    pub(crate) fn load<R: Runtime>(rt: R, pager: &Pager<R>) -> Result<Loaded<R>, Error> {
        let pid = pager.catalog_root();
        let refused = || Error::from(Rot::MarkedNoCatalog);
        let created = Reading {
            seen: None,
            created: true,
        };
        if pid == Pid::NONE {
            if pager.opens_unwritten() {
                return Err(refused());
            }
            for p in pager.allocated()? {
                pager.free(p)?;
            }
            let (catalog, txns) = Catalog::create(rt, pager)?;
            return Ok((catalog, txns, created));
        }
        let (format, root) = pager.read_decoded(pid, |page| {
            if storage::kind(page) == PageKind::Catalog as u16 {
                Ok((storage::format(page), Root::read(page)))
            } else {
                Err(storage::kind_fault(page))
            }
        })?;
        if format != root::FORMAT {
            return Err(Error::FormatTooOld(format));
        }
        let txns = Transactions::open(rt, pager, root.commit_log)?;
        let marked = pager.opens_unwritten();
        if root.roots.1 == Pid::NONE {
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
            return Ok((catalog, txns, created));
        }
        let large = LargeStore::open(root.large.0, root.large.1);
        let (id, at) = root.roots;
        let roots = Roots::open(pager, id, at, large)?;
        let (named, reading) = named(pager, &txns, &roots)?;
        let (source, compiled) = fold(&named.migrations, &named.dormant)?;
        let schema = compiled.committed();
        check_order_keys(schema, &named.keys)?;
        let mut readers = Readers::reopened(&source, named.pending)?;
        let mut heaps = BTreeMap::new();
        for (r, c) in ctor_relations(schema) {
            let rid = rel_id(schema, r);
            let cid = ctor_id(schema, r, c);
            let Some(&HeapName {
                id,
                root: at,
                large,
            }) = named.heaps.get(&(rid, cid))
            else {
                let name = &schema.relation(r).name;
                return Err(Error::Missing(format!("heap of {name} constructor {cid}")));
            };
            let heap = Heap::open(pager, id, at, row_type(schema, r, c), large)?;
            heaps.insert((r, c), Arc::new(heap));
        }
        let texts = ElementTexts::of(&source, schema)?;
        let version = Judged {
            compiled: &compiled,
            texts: &texts,
        };
        let kept = |readers: &Readers| {
            let Judged { compiled, texts } = readers.checking(version);
            pending::kept_indexes(compiled.committed(), texts, &readers.pending)
                .map_err(Error::Internal)
        };
        let mut specs = kept(&readers)?;
        if !specs.keys().all(|id| named.indexes.contains_key(id)) {
            readers = readers.rooted(&source, &named.indexes)?;
            specs = kept(&readers)?;
        }
        let held_compiled = readers.checking(version).compiled;
        let held = held_compiled.committed();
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
            stored.push((id, HeldIndex { spec, index, keys }));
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
        let ledger = Ledger::open(pager, &root, roots.written())?;
        let every = || heaps.values().chain(kept.heaps()).chain(ledger.heaps());
        let mut ids: BTreeSet<u32> = every().map(|h| h.id().get()).chain([ROOTS]).collect();
        for store in every().map(|h| h.large().id()).chain([roots.store().id()]) {
            if !ids.insert(store) {
                return Err(Rot::SharedStore(store).into());
            }
        }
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
            ledger: Some(ledger),
            held: BTreeSet::new(),
            objects: Arc::default(),
        };
        Ok((catalog, txns, reading))
    }

    /// Returns the catalog of a file whose own cannot be read: the engine's declarations with no
    /// heap, index or page behind them.
    pub(crate) fn unread<R: Runtime>(pager: &Pager<R>) -> Result<Catalog, Error> {
        let compiled = Source::default()
            .check()
            .map_err(|ds| Error::from(Broken::Declarations(ds)))?;
        let large = LargeStore::open(0, Pid::NONE);
        Ok(Catalog {
            texts: ElementTexts::of(&Source::default(), compiled.schema())?,
            source: Source::default(),
            hash: VersionHash::empty(),
            compiled: committed(compiled)?,
            root: pager.catalog_root(),
            roots: Roots::open(pager, ROOTS, Pid::NONE, large)?,
            heaps: BTreeMap::new(),
            indexes: Indexes::default(),
            keys: OrderKeys::default(),
            next_heap: FIRST_HEAP,
            sequences: Pid::NONE,
            query_memory: DEFAULT_QUERY_MEMORY,
            readers: Readers::default(),
            hosts: Arc::default(),
            kept: Kept::unread(),
            ledger: None,
            held: BTreeSet::new(),
            objects: Arc::default(),
        })
    }

    /// Returns whether this is a catalog [`Catalog::unread`] made.
    pub(crate) fn is_unread(&self) -> bool {
        self.heaps.is_empty()
    }

    /// Free every page the catalog's structures do not reach, as a walk of the pages each
    /// structure owns finds them. Then remove the mark on each heap and index no structure holds;
    /// [`Freed::released`] is false when that fails.
    ///
    /// Errors:
    /// - The damage found, freeing nothing, if a damaged page keeps it from finding
    ///   every structure's pages.
    ///
    /// Precondition: no transaction reads a heap or store no structure reaches.
    fn free_leaked<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
    ) -> Result<Freed, Error> {
        self.free_walked(pager, txns, Walked::Owned)
    }

    /// Free every page the catalog's structures do not reach as [`Catalog::free_leaked`] does, by
    /// a walk that also finds each large-value head counting more versions than point at it.
    fn free_unreached<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
    ) -> Result<Freed, Error> {
        self.free_walked(pager, txns, Walked::Counted)
    }

    fn free_walked<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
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
        for p in report.leaked() {
            let read = faults::injected(faults::Step::ReadLeaked)
                .map_or_else(|| pager.read(p).map(drop), Err);
            if let Err(e) = read
                && e.damage != storage::Damage::Unreadable
            {
                pager.scrap(p)?;
                continue;
            }
            pager.free(p)?;
        }
        let objects = structures.objects();
        let released = pager.release_gone(|o| !objects.contains(&o)).is_ok();
        Ok(Freed { report, released })
    }

    /// Returns every heap of this catalog, current and history.
    fn every_heap(&self) -> impl Iterator<Item = &Arc<Heap>> {
        let ledger = self.ledger.iter().flat_map(Ledger::heaps);
        self.heaps.values().chain(self.kept.heaps()).chain(ledger)
    }

    /// Returns whether this catalog holds every structure of `before`, each by its root page.
    fn holds_every(&self, before: &Catalog) -> bool {
        let mut held = self.root_pages();
        held.sort_unstable();
        (before.root_pages().iter()).all(|pid| held.binary_search(pid).is_ok())
    }

    /// Returns the root page of each structure [`Catalog::structures`] lists, in no order.
    pub(super) fn root_pages(&self) -> Vec<Pid> {
        let mut out = vec![self.root];
        out.extend(self.sequences());
        let rows = self.roots.verified();
        for heap in self.every_heap().chain([&rows]) {
            out.extend([heap.root(), heap.large().root()]);
        }
        out.extend(self.indexes.values().map(|i| i.index.tree().root()));
        out.extend(self.kept.trees().map(|t| t.root()));
        out
    }

    /// Returns the mark of each heap and index of this catalog that `next` does not hold, and of
    /// each index whose tree `next` holds in place of this catalog's.
    fn marks_gone_in(&self, next: &Catalog) -> BTreeSet<Quarantine> {
        let held = next.structures().objects();
        let dropped = self.structures().objects().into_iter();
        let rebuilt = next
            .indexes
            .iter()
            .filter(|(id, HeldIndex { index, .. })| {
                self.indexes
                    .get(id)
                    .is_some_and(|h| h.index.tree().root() != index.tree().root())
            })
            .map(|(_, HeldIndex { index, .. })| Quarantine::Index(index.tree().owner()));
        dropped
            .filter(|o| !held.contains(o))
            .chain(rebuilt)
            .collect()
    }

    /// Returns the schema and program constraint checks and validation run against: the
    /// version's, with every pending-dropped object kept.
    pub(crate) fn checking(&self) -> &Compiled {
        self.readers.checking(self.version()).compiled
    }

    /// Returns the schema, checked program and index element texts of the catalog's version.
    fn version(&self) -> Judged<'_> {
        Judged {
            compiled: &self.compiled,
            texts: &self.texts,
        }
    }

    /// Returns the catalog rows of the objects of the catalog's version but those every version holds
    /// alike.
    fn objects(&self) -> &Rows {
        self.objects
            .get_or_init(|| rows::objects(&self.compiled, &self.source, &self.texts))
    }

    /// Returns the index element texts of the schema [`Catalog::checking`] returns.
    fn checking_texts(&self) -> &ElementTexts {
        self.readers.checking(self.version()).texts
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
            .index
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
            if self.schema().is_engine(r) {
                pages.extend(heap.owned_pages(pager)?);
            }
        }
        Ok(pages)
    }

    /// Returns the write path's page of generated counters, once one is named.
    pub(crate) fn sequences(&self) -> Option<Pid> {
        (self.sequences != Pid::NONE).then_some(self.sequences)
    }

    /// Returns the heap of every constructor relation and every index, as the executor and the
    /// write path bind them.
    pub(crate) fn bindings(&self) -> exec::Bindings {
        let schema = self.schema();
        let heaps = self
            .heaps
            .iter()
            .map(|(&(r, _), heap)| {
                let stored = StoredHeap {
                    heap: heap.clone(),
                    sum: sum_of(&self.heaps, r),
                };
                (HeapId::of(stored.heap.id()), stored)
            })
            .collect();
        let indexes = self
            .indexes
            .values()
            .map(|HeldIndex { spec, index, keys }| {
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
                        (c, HeapId::of(heap.id()))
                    })
                    .collect();
                (
                    IndexId::of(spec.id),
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
            .map(|(rc, h)| (*rc, HeapId::of(h.id())))
            .collect();
        planned(
            self.schema(),
            self.indexes.values().map(|HeldIndex { spec: s, .. }| s),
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
    /// The catalog rows of the objects before the migration, by the catalog's relations, but
    /// those every version holds alike.
    old: &'a Rows,
    /// The catalog rows of the objects of `next`, but those `old` leaves out for that reason.
    new: &'a Rows,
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
        Judged {
            compiled: &self.compiled,
            texts: &self.texts,
        }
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
            .map(|(&IndexFieldAt { of: r, index: i, field: j }, _)| {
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
        let compiled = Source::default()
            .check()
            .map_err(|ds| Error::from(Broken::Declarations(ds)))?;
        let checked = Checked::new(Source::default(), compiled)?;
        Ok(ENGINE.get_or_init(|| checked).clone())
    }

    /// Returns the catalog rows of the engine's own declarations, which every version holds alike,
    /// built once per process.
    ///
    /// Preconditions: as for [`Checked::engine`].
    fn engine_rows() -> Result<&'static Rows, Error> {
        static ROWS: OnceLock<Rows> = OnceLock::new();
        if let Some(rows) = ROWS.get() {
            return Ok(rows);
        }
        let own = Checked::engine()?;
        let ids = own.schema().ids();
        let rows = || rows::objects_of(ids, &own.compiled, &own.source, &own.texts);
        Ok(ROWS.get_or_init(rows))
    }

    /// Returns the catalog rows of the objects of the version but those every version holds
    /// alike.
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
    /// Whether every mark it was to remove was removed.
    released: bool,
}

impl<R: Runtime> Migrating<'_, R> {
    /// Insert the rows of `rows` into `heap` as `self.x`, in order, as
    /// [`Heap::insert_all_pruning`] does, calling `placed` with what `rows` gives beside each row
    /// and its TID.
    fn insert_all<V>(
        &self,
        heap: &Heap,
        rows: impl IntoIterator<Item = Result<(EncodedRow, V), Error>>,
        placed: impl FnMut(V, Tid) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut judge = self.txns.judge_now(self.pager, heap.id().get());
        heap.insert_all_pruning(
            self.pager,
            self.x,
            rows,
            &mut judge,
            placed,
            &Abandoning(()),
        )
    }

    /// Give no structure id below `from`.
    fn ids_from(&self, from: u32) {
        self.top.set(self.top.get().max(from));
    }

    /// Create an empty heap whose rows have fields `row`, and its large-value store, each of a
    /// structure id no structure has had.
    fn create_heap(&self, row: Vec<FieldType>) -> Result<Arc<Heap>, Error> {
        let id = self.took()?;
        let store = self.took()?;
        Ok(Arc::new(Heap::create(self.pager, id, store, row)?))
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
        heap: heap.id().get(),
        at: heap.root(),
        large: (heap.large().id(), heap.large().root()),
    }
}

//! Run the write path: change sets, constraint checks, schema changes and reindexing.

mod activity;
mod admit;
mod apply;
mod bounds;
mod broken;
mod change;
mod check;
mod class;
mod compacting;
mod conflicts;
mod engine_row;
mod error;
mod eval;
mod explain;
mod finish;
mod fresh;
mod grant;
mod held;
mod holders;
mod input;
mod insert;
mod items;
mod keyed;
mod ledger;
mod mend;
mod past;
mod quarantine;
mod query_stats;
mod query_windows;
mod reindex;
mod request_marks;
mod restore;
mod rot;
mod schema;
mod session;
mod stamping;
mod stats;
mod stream;
mod underway;
mod unique;
mod vacuums;
mod verify;
mod violation;

#[cfg(test)]
pub(crate) mod tests;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use adtb_file::Disk;
use adtb_lang::evolve::Source;
use adtb_lang::ids::{CatIndexId, held_id};
use adtb_lang::kernel::{Terms, Tm, ValidTerms, Var};
use adtb_lang::norm::NormalProgram;
use adtb_lang::schema::Committed;
use adtb_lang::types::RelId;
use adtb_sys::lock::Lock;
use adtb_sys::worker::{HeldWait, OwnThread};

use crate::btree::{IndexLatch, IndexTrees};
use crate::catalog::{IndexSpec, Mismatch, Retained, Structures};
use crate::exec::{self, Budget, Scheduler, Val};
use crate::key::CtorId;
use crate::mvcc::{
    Begun, Hold, Limits, Safety, SerialId, Serializer, Snapshot, Taken, Transactions, Xid,
};
use crate::plan::Node;
use crate::plan::{Catalog, HeapId, IndexId};
use crate::ranks;
use crate::runtime::{Instant, Runtime, ThreadId};
use crate::sequence::{self, Sequences};
use crate::vacuum;
#[cfg(any(test, feature = "testing"))]
use adtb_store::storage::Pid;
use adtb_store::storage::{self, Pager, Position};

pub(crate) use adtb_lang::schema::Stage;

pub(crate) use crate::mvcc::Underway;
pub(crate) use activity::Activity;
pub(crate) use bounds::{Bounds, OnWait, Stop};
pub(crate) use broken::{Broken, TermKind, detail};
pub(crate) use class::Met;
#[cfg(test)]
pub(crate) use compacting::KEPT_LIMIT;
pub(crate) use compacting::{Busy, ChangeRows, ChangedRows, NetRows, position_value};
pub(crate) use engine_row::{EngineRow, engine_value};
pub(crate) use error::{Awaited, Error, Rejection};
pub(crate) use eval::Kept;
pub(crate) use finish::{Recorded, either};
pub(crate) use grant::{Ask, Charge, Share};
pub(crate) use held::{
    HeldSlots, HeldTerms, Holding, Origin, Replan, Runs, Told, unheld, unserved,
};
use holders::Tag;
pub(crate) use holders::{RunningCall, RunsCall, StayingOpen};
pub(crate) use input::Local;
pub(crate) use items::Items;
pub(crate) use past::position;
pub(crate) use quarantine::{By, Mapped, Mapping, marked_by, named};
pub(crate) use query_stats::QueryTally;
pub(crate) use query_windows::{WindowLayout, WindowRow, WindowSource};
pub(crate) use reindex::{
    Failure, HoldWait, OwnRows, OwnRowsHold, Rebuild, RebuildTurn, VacuumHold,
};
pub(crate) use rot::Rot;
pub use stats::{CtorMetrics, Metrics};
pub(crate) use stream::{Produced, Production};
pub(crate) use underway::{STAYS, Waited};
pub(crate) use vacuums::{Due, Target};
pub(crate) use verify::{FindingSource, Found, VerifyScope};
pub(crate) use violation::{Violated, Violator};

use schema::Rels;

/// The rows of each constructor relation, by relation and constructor.
pub(crate) type Rows = BTreeMap<(RelId, u32), BTreeSet<Val>>;

/// How many rows of each constructor relation, by relation and constructor.
pub(crate) type Counts = BTreeMap<(RelId, u32), usize>;

/// What a statement that succeeds returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub result: Val,
    /// The rows of the normalised change set.
    pub inserted: Counts,
    pub deleted: Counts,
}

/// What a statement that succeeds returns while its call runs, its result held in the call's
/// grant.
struct Done {
    result: exec::Held<Val>,
    inserted: Counts,
    deleted: Counts,
    /// The rows it wrote.
    rows: compacting::Taken,
}

/// What a statement wrote, for its transaction to record once its call ends.
struct Wrote {
    inserted: Counts,
    deleted: Counts,
    rows: compacting::Taken,
}

/// Returns `done`, the outcome of an item of type `ty`, failing when a set-typed item's result is
/// no set.
fn shaped(ty: &adtb_lang::types::Ty, done: Done) -> Result<Done, Error> {
    use adtb_lang::types::Ty;
    let set_typed = matches!(ty, Ty::Set(_) | Ty::NonEmpty(_));
    if set_typed && !matches!(*done.result, Val::Set(_) | Val::List(_)) {
        return Err(Broken::ResultNotSet(done.result.into_inner()).into());
    }
    Ok(done)
}

/// Returns the elements of `v`, the result of a set-typed item, failing when it is no set.
pub(crate) fn elements(v: Val) -> Result<Vec<Val>, Broken> {
    let elements = match &v {
        Val::Set(s) => Some(s.iter().cloned().collect()),
        Val::List(l) => Some(l.to_vec()),
        _ => None,
    };
    elements.ok_or(Broken::ResultNotSet(v))
}

impl Done {
    fn outcome(self) -> Outcome {
        self.parted().0
    }

    /// Returns the outcome, and what the statement wrote.
    fn parted(self) -> (Outcome, Wrote) {
        let wrote = Wrote {
            inserted: self.inserted.clone(),
            deleted: self.deleted.clone(),
            rows: self.rows,
        };
        let outcome = Outcome {
            result: self.result.into_inner(),
            inserted: self.inserted,
            deleted: self.deleted,
        };
        (outcome, wrote)
    }
}

/// The item of a [`Database::statements`] call that failed, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Failed {
    pub item: usize,
    pub error: Error,
    ends: bool,
}

impl Failed {
    fn new(item: usize, error: Error) -> Failed {
        let ends = error.class().ends();
        Failed { item, error, ends }
    }

    /// Returns the failure, ending the transaction, of taking back the statements of a call:
    /// `item` is the item that failed, or the number of items when every one succeeded and a
    /// trial takes them back.
    fn undone(item: usize, error: Error) -> Failed {
        Failed {
            item,
            error,
            ends: true,
        }
    }

    /// Returns whether the failure ends the transaction: the caller must abort it.
    pub(crate) fn ends(&self) -> bool {
        self.ends
    }
}

/// What a deferrable read-only transaction waits for before it reads.
#[derive(Debug)]
pub(crate) enum Deferral {
    /// Its snapshot is safe.
    Safe(Txn),
    /// Its snapshot is safe or unsafe once transaction `on` ends.
    Wait { tx: Txn, on: Xid },
}

/// A transaction, read-write or read-only. It ends once: by [`Database::commit`], by
/// [`Database::abort`] or [`Database::abandon`], or when dropped, which aborts it on every path.
/// The abort of a drop is recorded best effort, and not at all while the thread panics or once
/// the engine is closed.
///
/// Dropping it takes the serializer's lock and, inside it, the lock of the transactions, the
/// commit log and the status page of its id as its `Begun` aborts, then the waits' lock, waking
/// the waiters of its id outside it, then the readers' lock, then the lock of the transactions
/// again as its hold is released. Once the serializer's lock is released it takes the lock of
/// the dead counts.
pub(crate) struct Txn {
    /// `None` for a read-only transaction.
    xid: Option<Xid>,
    /// `None` for an untracked read.
    sid: Option<SerialId>,
    /// The instant of the runtime's clock at which it began.
    began: Instant,
    taken: Taken,
    /// What its statements that succeeded wrote into the file.
    written: RefCell<quarantine::Touched>,
    /// What its statements that succeeded changed, for a compaction's catch-up.
    copied: RefCell<compacting::TxnChanges>,
    stamping: RefCell<stamping::Stamping>,
    /// The row of an engine relation whose position its commit stamps besides its `Commit` row.
    also: RefCell<Option<stamping::Placed>>,
    /// How `sys::conflicts` names it, once its caller names it.
    tag: Cell<Option<Tag>>,
    /// The tally of the call its statements run for, which counts the rows they read.
    tally: RefCell<Option<Arc<QueryTally>>>,
    held: Held,
}

/// What a transaction holds: its running id, its entry in the serializer, its reader's snapshot
/// in the readers, its hold, its registration with the waits and the versions it made dead.
/// Dropping it releases what is left of each, once, on every path.
struct Held {
    /// `None` for a read-only transaction, or once its commit or abort takes it.
    begun: Option<Begun>,
    /// `None` once its commit or its release ends it in the serializer.
    serial: Option<SerialId>,
    /// `None` for a read-write transaction.
    reader: Option<SerialId>,
    hold: Option<Hold>,
    changed: RefCell<vacuums::Changed>,
    /// Set once one of its operations has failed other than by suspending on a wait; dropping it
    /// then counts no end by drop.
    failed: Cell<bool>,
    /// Set once a commit, abort or abandon takes it; dropping it then counts no end by drop.
    ending: bool,
    session: Arc<dyn session::Release>,
}

/// The transaction resources of one database: the transactions, the serializer, the snapshots
/// of the read-only transactions, the waits on running ones and the versions they made dead.
/// The database and every transaction it begins share it.
///
/// `Transactions` locks itself and takes no lock of the session.
struct Session<R: Runtime> {
    rt: R,
    pager: Pager<R>,
    txns: Arc<Transactions<R>>,
    ser: Arc<Lock<Serializer>>,
    /// The snapshot of each running read-only transaction, for its safe snapshot marker.
    readers: Lock<BTreeMap<SerialId, (Taken, Snapshot)>>,
    dead: Lock<vacuums::Dead>,
    heaps: vacuums::RelHeaps,
    steps: Arc<crate::steps::Steps>,
    /// How many transactions ended by being dropped, but for those a panic dropped.
    #[cfg(any(test, feature = "testing"))]
    dropped: std::sync::atomic::AtomicUsize,
    /// How many transactions a panic dropped as it unwound.
    #[cfg(any(test, feature = "testing"))]
    unwound: std::sync::atomic::AtomicUsize,
}

impl std::fmt::Debug for Txn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Txn")
            .field("xid", &self.xid)
            .field("sid", &self.sid)
            .finish_non_exhaustive()
    }
}

impl Txn {
    /// Count the rows its statements read from now on in `tally`, in none when it is `None`.
    pub(crate) fn count_in(&self, tally: Option<Arc<QueryTally>>) {
        *self.tally.borrow_mut() = tally;
    }

    /// Returns the tally that counts the rows its statements read.
    fn tally(&self) -> Option<Arc<QueryTally>> {
        self.tally.borrow().clone()
    }

    /// Returns whether its statements that succeeded changed a relation of the file.
    pub(crate) fn wrote(&self) -> bool {
        self.written.borrow().wrote()
    }

    /// Returns the transaction's id, `None` for a read-only one.
    pub(crate) fn xid(&self) -> Option<Xid> {
        self.xid
    }

    pub(crate) fn began(&self) -> Instant {
        self.began
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn snapshot(&self) -> &Snapshot {
        self.hold().snapshot()
    }

    fn writer(&self) -> Result<Xid, Error> {
        self.xid.ok_or_else(|| Broken::ReadOnly.into())
    }
}

/// The statements of one call: terms of `terms` over `schema`, each variable of `params` bound
/// to its value.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Text<'a> {
    /// The database's schema, or one that extends it with the transaction's temp relations.
    pub schema: &'a Committed,
    pub terms: &'a Arc<Terms>,
    pub items: Items<'a>,
    pub params: &'a [(Var, Val)],
    /// The instant, in microseconds, every `generate clock` of the statements takes.
    pub clock: i64,
    /// The principal `caller` denotes, `None` where nothing may read it.
    pub caller: Option<&'a Val>,
}

/// Leave to run statements: that of a call judged under its grant, or the engine's own, for no
/// caller.
#[derive(Debug)]
pub(crate) struct Leave {
    rows: RowsIn,
    /// Whether an effect was asked for with it.
    used: AtomicBool,
}

/// Where a call's statements hold the rows they touch.
#[derive(Clone, Copy, Debug)]
enum RowsIn {
    Grant,
    /// Hold them as `Unbounded` does, the staged rows of a bulk load.
    Load,
    /// Hold the rows in a grant of no limit: a change set cannot spill the rows of a bulk load or a
    /// file scan's insert, and the engine's own statements answer to no caller's grant.
    Unbounded,
    /// Hold them as `Unbounded` does: rows other databases committed.
    Copied,
}

impl Leave {
    const fn new(rows: RowsIn) -> Leave {
        Leave {
            rows,
            used: AtomicBool::new(false),
        }
    }

    /// Mark an effect of the call as asked for: from here on the call runs to its end, whatever
    /// right is taken away.
    pub(crate) fn spend(&self) {
        self.used.store(true, Ordering::Relaxed);
    }

    /// Returns whether an effect was asked for with it. A call whose leave is not spent is judged
    /// again after a wait.
    pub(crate) fn spent(&self) -> bool {
        self.used.load(Ordering::Relaxed)
    }

    /// Returns the leave of the call holding `_grant`, and what `judge`, asked now, says of its
    /// right to run. The rows of one that `loads` are held outside its grant.
    ///
    /// Precondition: a call that suspends before it spends the leave gives it up.
    pub(crate) fn admitted<T, E>(
        _grant: &Arc<exec::Grant>,
        loads: bool,
        judge: impl FnOnce() -> Result<T, E>,
    ) -> Result<(Leave, T), E> {
        let rows = if loads { RowsIn::Load } else { RowsIn::Grant };
        judge().map(|said| (Leave::new(rows), said))
    }

    /// Returns whether this is the leave of a bulk load.
    fn loads(&self) -> bool {
        matches!(self.rows, RowsIn::Load)
    }

    /// Returns the leave of statements the engine runs itself, for no caller, their rows held
    /// outside their grant.
    pub(crate) fn system() -> &'static Leave {
        static ENGINE: Leave = Leave::new(RowsIn::Unbounded);
        &ENGINE
    }

    /// Returns the leave of a statement that writes what statements of another database committed,
    /// held as [`Leave::system`]'s rows are and checked against no constraint or check.
    ///
    /// Precondition: the rows after it are those of one committed state, or the whole database is
    /// judged before a reader opens it.
    pub(crate) fn copying() -> &'static Leave {
        static COPY: Leave = Leave::new(RowsIn::Copied);
        &COPY
    }

    /// Returns whether the schema's constraints and checks judge the statements.
    fn judged(&self) -> bool {
        !matches!(self.rows, RowsIn::Copied)
    }

    /// Returns the grant the rows of a call under `grant` are held in.
    fn rows(&self, grant: &Arc<exec::Grant>) -> Arc<exec::Grant> {
        match self.rows {
            RowsIn::Grant => grant.clone(),
            RowsIn::Load | RowsIn::Unbounded | RowsIn::Copied => grant::unbounded(),
        }
    }
}

/// What runs between the statements of a call: given the number of statements run so far,
/// before the first and after each.
pub(crate) type Between<'h, E> = dyn FnMut(usize, &mut Local) -> Result<(), Halt<E>> + 'h;

/// What forms the value of a call from the outcomes of its statements while they can still be
/// taken back.
pub(crate) type Finish<'h, T, E> = dyn FnMut(Vec<Outcome>) -> Result<T, Halt<E>> + 'h;

/// Why what runs between the statements of a call stops it.
#[derive(Debug)]
pub(crate) enum Halt<E> {
    /// It failed as a statement fails.
    Failed(Error),
    /// It refused, for a reason of its caller's.
    Refused(E),
}

impl<E> From<Error> for Halt<E> {
    fn from(e: Error) -> Halt<E> {
        Halt::Failed(e)
    }
}

/// Why the statements of a call stopped.
#[derive(Debug)]
pub(crate) enum Stopped<E> {
    Failed(Failed),
    /// What runs between them refused, every statement before it taken back.
    Refused(E),
}

/// The place of an item of a text, or of a command that runs before it, in the order they run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Place {
    item: usize,
    /// The command's position among the text's, past every one for the item itself.
    nth: usize,
}

impl Place {
    pub(crate) const fn item(item: usize) -> Place {
        Place {
            item,
            nth: usize::MAX,
        }
    }

    /// Returns the place of the text's command `nth`, which runs before this item.
    pub(crate) fn command(self, nth: usize) -> Place {
        Place { nth, ..self }
    }
}

/// Where the statement limit of a rerun of suspended items and commands starts.
///
/// A rerun runs the items before the latest place an earlier run reached without the limit, and
/// limits that latest one from its first start, later by the time the rerun took to reach it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub struct Rerun {
    through: Place,
    since: Instant,
}

#[cfg(test)]
impl Rerun {
    pub(crate) fn at_start() -> Rerun {
        Rerun {
            through: Place::item(0),
            since: Instant::from_nanos(0),
        }
    }
}

impl Rerun {
    /// Returns when a statement limit of `limit` runs out for the statement that suspended, if
    /// no rerun time is added to it.
    #[cfg_attr(
        not(any(test, feature = "testing")),
        expect(
            unreachable_pub,
            reason = "goes if the testing feature stops exposing it"
        )
    )]
    pub fn limit_at(&self, limit: Duration) -> Instant {
        self.since + limit
    }
}

/// What one vacuum of a relation did.
#[derive(Debug)]
pub(crate) struct Vacuumed {
    /// What it did to the heap of each constructor, by constructor id.
    pub ctors: Vec<(CtorId, vacuum::Freed)>,
    pub report: vacuum::Report,
}

/// The relation variables of a schema over their heaps and indexes, and the transactions that
/// write them.
///
/// The session, the pager and the heaps lock themselves and take no lock of the database.
pub(crate) struct Database<R: Runtime> {
    rt: R,
    schema: Arc<Committed>,
    normal: Arc<NormalProgram>,
    /// The normal program's arena with every `Fresh` replaced by its placeholder.
    program: ValidTerms,
    program_fresh: fresh::Occurrences,
    /// Each `on delete retag` new value over the referrer's row, in `program`.
    retags: BTreeMap<RelId, (Var, Tm)>,
    catalog: Arc<Catalog>,
    source: Source,
    pager: Pager<R>,
    session: Arc<Session<R>>,
    bindings: exec::Bindings,
    latches: BTreeMap<IndexId, IndexLatch>,
    rels: Rels,
    line: underway::Line,
    /// Every structure of the file, each with the holder of its pages.
    structures: Structures,
    denials: Vec<check::Denial>,
    /// Each constraint this build does not admit, with why: with one, every write is refused.
    unadmitted: Vec<(String, String)>,
    sequences: Lock<Sequences>,
    uuids: AtomicU64,
    budget: Arc<Budget>,
    pool: Option<Arc<Scheduler<R>>>,
    options: exec::Options,
    grant: usize,
    files: Disk,
    vacuums: vacuums::Vacuums,
    pacer: Arc<vacuum::Pacer>,
    /// How many pauses calls have made at a rebuild's gate or for the vacuum lock.
    rebuild_waits: AtomicU64,
    charged: grant::Charged,
    /// How many times a call asked a background vacuum to give up the vacuum lock.
    vacuum_yields: AtomicU64,
    /// How many times a holder that does not yield took the vacuum lock.
    vacuum_takes: AtomicU64,
    offline: Lock<reindex::OfflineWrites>,
    calls: Lock<holders::RunningCalls>,
    /// The holder's thread each thread waiting for the vacuum lock or a rebuild's gate waits on.
    waiting: Lock<BTreeMap<ThreadId, ThreadId>>,
    /// Set once the engine closes: rebuilds stop and their gates refuse.
    rebuilds_stopped: AtomicBool,
    /// The structures history is kept in, once [`Database::with_history`] gives them.
    retained: Option<Arc<Retained>>,
    hosts: Arc<exec::Hosts>,
    /// The rows the engine holds for each volatile relation.
    volatile: Lock<BTreeMap<RelId, BTreeSet<Val>>>,
    /// The log archive `sys::archive` shows, once the engine gives it.
    archive: OnceLock<Arc<storage::Archiver<R>>>,
    activity: OnceLock<Arc<dyn Activity>>,
    windows: OnceLock<Arc<dyn WindowSource>>,
    findings: OnceLock<Arc<dyn FindingSource>>,
    conflicts: conflicts::Conflicts,
    requests: request_marks::Window,
    stats: stats::Stats,
    /// What commits changed since a running compaction last took it.
    kept: compacting::Kept,
}

impl<R: Runtime> std::fmt::Debug for Database<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database")
            .field("heaps", &self.bindings.heaps().keys().collect::<Vec<_>>())
            .field(
                "indexes",
                &self.bindings.indexes().keys().collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

/// What a database runs its statements with.
#[derive(Debug)]
pub(crate) struct Setup<R: Runtime> {
    pub schema: Arc<Committed>,
    pub normal: Arc<NormalProgram>,
    pub catalog: Arc<Catalog>,
    pub pager: Pager<R>,
    pub txns: Arc<Transactions<R>>,
    pub bindings: exec::Bindings,
    pub budget: Arc<Budget>,
    /// The memory each statement's queries are granted.
    pub grant: usize,
    pub pool: Option<Arc<Scheduler<R>>>,
    pub options: exec::Options,
    pub limits: Limits,
    /// Every structure of the file, the page of the database's generated counters among them.
    pub structures: Structures,
    /// Whether the database opens over a constraint this build does not admit, writing no row.
    pub reads_unadmitted: bool,
}

impl<R: Runtime> Database<R> {
    /// Returns the database of `setup`, whose catalog's schema declares the indexes `declared`, by
    /// index id, and is the last version of the log `source`.
    ///
    /// Preconditions: `setup.bindings` holds a heap for every constructor and every index the
    /// catalog names, and the catalog's key index of each relation is unique.
    pub(crate) fn new(
        rt: R,
        setup: Setup<R>,
        declared: &BTreeMap<CatIndexId, IndexSpec>,
        source: Source,
    ) -> Result<Database<R>, Error> {
        let mut program = setup.normal.terms().clone();
        let mut program_fresh = fresh::Occurrences::new();
        let retags: BTreeMap<RelId, (Var, Tm)> = setup
            .normal
            .retags()
            .iter()
            .map(|(r, (var, body))| {
                let body = fresh::rewrite(
                    &setup.schema,
                    &mut program,
                    *body,
                    &[*var],
                    false,
                    &mut program_fresh,
                );
                (*r, (*var, body))
            })
            .collect();
        let denials = check::denials(&setup.schema, &setup.normal, &setup.catalog, &mut program);
        let (denials, unadmitted) = match denials {
            Err(Error::Refused(why)) if setup.reads_unadmitted => (Vec::new(), why),
            denials => (denials?, Vec::new()),
        };
        let roots = setup
            .normal
            .roots()
            .into_iter()
            .chain(retags.values().map(|(var, body)| (*body, vec![*var])));
        let program = ValidTerms::new(&setup.schema, program, &roots.collect::<Vec<_>>())
            .map_err(Broken::IllTyped)?;
        let rels = schema::rels(&setup.schema, &setup.normal, &setup.catalog, declared)?;
        let sequences = match setup.structures.counters() {
            None => Sequences::none(),
            Some(page) => Sequences::open(&setup.pager, page)?,
        };
        let latches = latches(&setup.bindings, None);
        let seed = rt.next_u64();
        let heaps = (rels.values())
            .map(|r| {
                let heaps = (r.ctors.iter())
                    .map(|c| (c.heap, setup.bindings.heaps()[&c.heap].heap.id().get()))
                    .collect();
                (r.id, heaps)
            })
            .collect();
        let session = Session::new(
            rt.clone(),
            setup.pager.clone(),
            setup.txns,
            setup.limits,
            heaps,
        );
        Ok(Database {
            schema: setup.schema,
            normal: setup.normal,
            program,
            program_fresh,
            retags,
            catalog: setup.catalog,
            source,
            pager: setup.pager,
            session,
            bindings: setup.bindings,
            latches,
            rels,
            line: underway::Line::new(),
            structures: setup.structures,
            denials,
            unadmitted,
            sequences: Lock::ranked(ranks::SEQUENCES, sequences),
            uuids: AtomicU64::new(seed >> 2),
            budget: setup.budget,
            pool: setup.pool,
            options: setup.options,
            grant: setup.grant,
            files: Disk::default(),
            vacuums: vacuums::Vacuums::default(),
            pacer: Arc::new(vacuum::Pacer::new(0.1)),
            rebuild_waits: AtomicU64::new(0),
            charged: grant::Charged::default(),
            vacuum_yields: AtomicU64::new(0),
            vacuum_takes: AtomicU64::new(0),
            offline: Lock::default(),
            kept: compacting::Kept::default(),
            waiting: Lock::default(),
            rebuilds_stopped: AtomicBool::new(false),
            calls: Lock::default(),
            retained: None,
            hosts: Arc::default(),
            volatile: Lock::default(),
            archive: OnceLock::new(),
            activity: OnceLock::new(),
            windows: OnceLock::new(),
            findings: OnceLock::new(),
            conflicts: conflicts::Conflicts::default(),
            requests: request_marks::Window::default(),
            stats: stats::Stats::default(),
            rt,
        })
    }

    /// Returns the database calling the host functions of `hosts`.
    ///
    /// Panic if a statement has run.
    pub(crate) fn with_hosts(mut self, hosts: Arc<exec::Hosts>) -> Self {
        for d in &mut self.denials {
            for (_, p) in &mut d.deltas {
                Arc::get_mut(p)
                    .expect("no statement holds a check's program before the first runs")
                    .shared
                    .hosts = hosts.clone();
            }
        }
        for rel in self.rels.values_mut() {
            for (_, indexed) in &mut rel.indexes {
                indexed.keys.set_hosts(&hosts);
            }
        }
        self.hosts = hosts;
        self
    }

    /// Returns the database keeping history in `retained`, for a retention window of `window`:
    /// keeping it from now on when `window` is not zero.
    ///
    /// Fail if the record of the window is damaged.
    pub(crate) fn with_history(
        mut self,
        retained: Retained,
        window: Duration,
    ) -> Result<Self, Error> {
        self.latches = latches(&self.bindings, Some(&retained));
        self.retained = Some(Arc::new(retained));
        self.hold_vacuum(HoldWait::unbounded(OwnThread::held_by(
            HeldWait::PrivateDatabase,
        )))?
        .set_retention(window)?;
        Ok(self)
    }

    /// Returns the database reading `rows` for each volatile relation of `rows`.
    pub(crate) fn with_volatile(mut self, rows: BTreeMap<RelId, BTreeSet<Val>>) -> Self {
        self.volatile = Lock::new(rows);
        self
    }

    /// Show `archive` in `sys::archive`.
    pub(crate) fn set_archive(&self, archive: Arc<storage::Archiver<R>>) {
        self.archive.get_or_init(|| archive);
    }

    /// Hold `rows` as the rows of volatile relation `rel` from now on.
    pub(crate) fn set_volatile(&self, rel: RelId, rows: BTreeSet<Val>) {
        self.volatile.lock(&self.rt).insert(rel, rows);
    }

    /// Returns the transactions layer.
    pub(crate) fn txns(&self) -> &Transactions<R> {
        &self.session.txns
    }

    pub(crate) fn schema(&self) -> &Committed {
        &self.schema
    }

    /// Returns each constraint this build does not admit, with why.
    pub(crate) fn unadmitted(&self) -> &[(String, String)] {
        &self.unadmitted
    }

    pub(crate) fn structures(&self) -> &Structures {
        &self.structures
    }

    /// Returns the planner's description of the relations the database runs.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn planned(&self) -> &Catalog {
        &self.catalog
    }

    /// Returns the files file scans read and exports write.
    pub(crate) fn files(&self) -> &Disk {
        &self.files
    }

    /// Returns the database reading the files of file scans through `files`.
    pub(crate) fn with_files(mut self, files: Disk) -> Self {
        self.files = files;
        self
    }

    #[cfg(test)]
    pub(crate) fn pager(&self) -> &Pager<R> {
        &self.pager
    }

    /// Begin a read-write transaction. Fail if the database is quarantined.
    pub(crate) fn begin(&self) -> Result<Txn, Error> {
        self.admit_database()?;
        self.session.begin()
    }

    /// Begin a read of the engine's own at a snapshot, unknown to the serializer: it takes no
    /// transaction id, records no SIREAD lock and logs nothing. End it with
    /// [`Database::end_untracked`].
    pub(crate) fn begin_untracked(&self) -> Result<Txn, Error> {
        self.session.begin_untracked()
    }

    /// End the untracked read `tx`, releasing its snapshot.
    pub(crate) fn end_untracked(&self, tx: Txn) {
        drop(tx.end());
    }

    /// Begin a read-only transaction.
    pub(crate) fn begin_read(&self) -> Result<Txn, Error> {
        self.session.begin_reader(false)
    }

    /// Begin a read-only transaction once its snapshot is safe, taking a new snapshot each time
    /// one is found unsafe. It never fails with a serialization failure.
    ///
    /// Park the calling thread until then, or fail with what stops the call, and with `Cancelled`
    /// once the engine closes.
    pub(crate) fn begin_safe(&self, stop: &Stop) -> Result<Txn, Error> {
        self.outside_writer()?;
        let mut tx = self.begin_deferrable()?;
        let mut io = None;
        stop.wait.parks()?;
        loop {
            match self.defer(tx)? {
                Deferral::Safe(t) => return Ok(t),
                Deferral::Wait { tx: t, on } => {
                    let pause = || self.safe_or_nap(stop, &mut io);
                    if let Err(e) = self.session.waits().wait_as_reader(on, pause) {
                        self.end_read(t);
                        return Err(e);
                    }
                    tx = t;
                }
            }
        }
    }

    /// End the read-only transaction `tx`, whose reads are over: a failure of its end changes
    /// nothing they returned.
    pub(crate) fn end_read(&self, tx: Txn) {
        self.abort(tx).ok();
    }

    /// Begin a deferrable read-only transaction, its snapshot not yet known to be safe.
    pub(crate) fn begin_deferrable(&self) -> Result<Txn, Error> {
        self.session.begin_reader(true)
    }

    /// Decide the snapshot of deferrable transaction `tx`. Returns it once its snapshot is
    /// safe, or with the writer its snapshot waits for. Aborts it when its snapshot is unsafe
    /// and decides a new one in its place.
    pub(crate) fn defer(&self, mut tx: Txn) -> Result<Deferral, Error> {
        loop {
            let safety = self.session.ser.lock(&self.rt).safety(tx.serial()?);
            match safety {
                Safety::Safe => return Ok(Deferral::Safe(tx)),
                Safety::Pending(on) => return Ok(Deferral::Wait { tx, on }),
                Safety::Unsafe => {
                    self.abort(tx)?;
                    tx = self.session.begin_reader(true)?;
                }
            }
        }
    }

    /// Returns the relation and constructor position whose heap, or whose history heap, is
    /// numbered `heap`, `None` when no relation of the database has it.
    pub(crate) fn relation_of(&self, heap: u32) -> Option<(RelId, u32)> {
        let history = self.retained.as_ref().and_then(|r| {
            r.heaps
                .iter()
                .find(|(_, h)| h.heap.id().get() == heap)
                .map(|(current, _)| *current)
        });
        let id = history.unwrap_or(HeapId::from_raw(u64::from(heap)));
        self.rels.iter().find_map(|(r, rel)| {
            let c = rel.ctors.iter().position(|c| c.heap == id)?;
            Some((*r, u32::try_from(c).ok()?))
        })
    }

    /// Run term `t` of `terms`, a `Transact`, a write or a query, as one statement of `tx`, each
    /// variable of `params` bound to its value. `clock` is the instant, in microseconds, every
    /// `generate clock` of the statement takes.
    ///
    /// On an `Err` that [ends the transaction](Failed::ends), abort `tx`. On any other
    /// `Err` the statement has no effect and `tx` goes on.
    #[cfg(test)]
    pub(crate) fn statement(
        &self,
        tx: &Txn,
        terms: &Terms,
        t: Tm,
        params: &[(Var, Val)],
        clock: i64,
    ) -> Result<Outcome, Error> {
        let text = Text {
            schema: &self.schema,
            terms: &Arc::new(terms.clone()),
            items: Items::new(
                std::slice::from_ref(&t),
                adtb_lang::capability::RootKind::Adhoc,
            ),
            params,
            clock,
            caller: None,
        };
        let local = &mut Local::default();
        match self.statements(
            Leave::system(),
            tx,
            text,
            local,
            Bounds::parking(OwnThread::current()),
        ) {
            Ok(mut done) => Ok(done.remove(0)),
            Err(f) => Err(f.error),
        }
    }

    /// Run the items of `text` in order as statements of `tx`, each reading the change sets of
    /// the ones before it and bounded by `bounds`, as [`statement`](Database::statement) runs
    /// one, over `local`, what `tx` holds outside the file. Returns each one's outcome.
    ///
    /// On an `Err` that [ends the transaction](Failed::ends), abort `tx`. On any other
    /// `Err` none of the items has an effect on the file or on the temp relations of `local`, and
    /// `tx` goes on. Every file an item read stays pinned in `local` either way.
    pub(crate) fn statements(
        &self,
        leave: &Leave,
        tx: &Txn,
        text: Text<'_>,
        local: &mut Local,
        bounds: Bounds,
    ) -> Result<Vec<Outcome>, Failed> {
        let none = &mut |_: usize, _: &mut Local| -> Result<(), Halt<Infallible>> { Ok(()) };
        self.statements_with(leave, tx, text, local, bounds, none, &mut Ok)
            .map_err(|s| match s {
                Stopped::Failed(f) => f,
                Stopped::Refused(never) => match never {},
            })
    }

    /// Run the items of `text` as [`statements`](Database::statements) does, running `between`
    /// before the first and after each. A failure of `between` fails the call as a failure of
    /// the next item does; a refusal of it stops the call with every item before it taken back,
    /// or fails it as a taken back item does when taking them back fails. Returns what `finish`
    /// makes of the outcomes once every item has run, and stops as after a last item when it
    /// fails or refuses.
    pub(crate) fn statements_with<E, T>(
        &self,
        leave: &Leave,
        tx: &Txn,
        text: Text<'_>,
        local: &mut Local,
        bounds: Bounds,
        between: &mut Between<'_, E>,
        finish: &mut Finish<'_, T, E>,
    ) -> Result<T, Stopped<E>> {
        match self.run_items(leave, tx, text, local, bounds, between, finish) {
            Err(
                f @ Stopped::Failed(Failed {
                    error: Error::Blocked { .. },
                    ..
                }),
            ) => Err(f),
            ran => tx.noted(ran),
        }
    }

    fn run_items<E, T>(
        &self,
        leave: &Leave,
        tx: &Txn,
        text: Text<'_>,
        local: &mut Local,
        bounds: Bounds,
        between: &mut Between<'_, E>,
        finish: &mut Finish<'_, T, E>,
    ) -> Result<T, Stopped<E>> {
        let failed = |item, error| Stopped::Failed(Failed::new(item, error));
        self.admit(&text).map_err(|error| failed(0, error))?;
        let (bounds, _peak) = self.granted(tx, bounds).map_err(|error| failed(0, error))?;
        let rows = (self.grant_of(tx, &bounds)).map_err(|error| failed(0, error))?;
        let rows = leave.rows(&rows);
        let text = Text {
            items: text.items.under(leave),
            ..text
        };
        let mut ran = Vec::with_capacity(text.items.len());
        let mut out = Vec::with_capacity(text.items.len());
        let mut wrote = Vec::new();
        let before = local.clone();
        let started = self.rt.now();
        let mut item = 0;
        loop {
            let done = between(item, local).and_then(|()| match text.items.get(item) {
                Some(t) => {
                    let mut s = self.stmt(tx, text, *t, item, &bounds, Some(&rows), started)?;
                    s.leave = Some(leave);
                    let o = s
                        .run(text.params, local)
                        .and_then(|o| shaped(text.terms.ty(*t), o));
                    ran.push(s);
                    Ok(o.map(|o| {
                        out.push(o);
                        None
                    })?)
                }
                None => {
                    let (outcomes, writes) = out.drain(..).map(Done::parted).unzip();
                    wrote = writes;
                    finish(outcomes).map(Some)
                }
            });
            match done {
                Ok(None) => item += 1,
                Ok(Some(value)) => {
                    self.record(tx, wrote);
                    return Ok(value);
                }
                Err(Halt::Failed(error)) => {
                    local.restore_temps(before);
                    let error = self.conflicted(tx.named(), error);
                    let f = self.taken_back(tx, &ran, Failed::new(item, error));
                    return Err(Stopped::Failed(f));
                }
                Err(Halt::Refused(refusal)) => {
                    local.restore_temps(before);
                    return Err(match self.take_back(tx, &ran, false) {
                        Ok(()) => Stopped::Refused(refusal),
                        Err(error) => Stopped::Failed(Failed::undone(item, error)),
                    });
                }
            }
        }
    }

    /// Record in `tx` what each statement of a call that ended `wrote`.
    fn record(&self, tx: &Txn, wrote: Vec<Wrote>) {
        for w in wrote {
            self.record_written(&mut tx.written.borrow_mut(), &w);
            self.record_changed(&mut tx.held.changed.borrow_mut(), &w);
            let any = !w.inserted.is_empty() || !w.deleted.is_empty();
            tx.copied.borrow_mut().add(w.rows, any);
        }
    }

    /// Run the one item of `text` as [`statements`](Database::statements) does, metering each of
    /// its operators, then undo it, leaving `tx` and the temp relations of `local` as they were
    /// and every file it read pinned. Returns its outcome and its operators, each with what it
    /// did. A failure to undo it ends the transaction.
    pub(crate) fn analyze(
        &self,
        tx: &Txn,
        text: Text<'_>,
        local: &mut Local,
        bounds: Bounds,
    ) -> Result<(Outcome, Node), Failed> {
        let tried = self.try_items(tx, text, local, bounds);
        let (mut out, node) = tx.noted(tried)?;
        let item = text.items.len();
        match (out.pop(), node, out.is_empty()) {
            (Some(o), Some(n), true) => Ok((o, n)),
            _ => Err(Failed::undone(item, Broken::NoTrialOutcome.into())),
        }
    }

    /// Run the items of `text`, metered, and undo them, as [`analyze`](Database::analyze) does.
    /// Returns each one's outcome and the operators of the first with what each did.
    fn try_items(
        &self,
        tx: &Txn,
        text: Text<'_>,
        local: &mut Local,
        bounds: Bounds,
    ) -> Result<(Vec<Outcome>, Option<Node>), Failed> {
        self.admit(&text).map_err(|error| Failed::new(0, error))?;
        let (bounds, _peak) = self
            .granted(tx, bounds)
            .map_err(|error| Failed::new(0, error))?;
        let rows = (self.grant_of(tx, &bounds)).map_err(|error| Failed::new(0, error))?;
        let before = local.clone();
        let mut ran = Vec::with_capacity(text.items.len());
        let mut out = Vec::with_capacity(text.items.len());
        let started = self.rt.now();
        for (item, t) in text.items.iter().enumerate() {
            let o = self
                .stmt(tx, text, *t, item, &bounds, Some(&rows), started)
                .and_then(|s| {
                    let s = s.metering();
                    let o = s.run(text.params, local);
                    ran.push(s);
                    o
                });
            match o {
                Ok(o) => out.push(o),
                Err(error) => {
                    local.restore_temps(before);
                    let error = self.conflicted(tx.named(), error);
                    return Err(self.taken_back(tx, &ran, Failed::new(item, error)));
                }
            }
        }
        local.restore_temps(before);
        let item = text.items.len();
        let explained = ran.first().map(|s| s.explain(s.grant()));
        self.take_back(tx, &ran, false)
            .map_err(|error| Failed::undone(item, error))?;
        let node = explained
            .transpose()
            .map_err(|error| Failed::undone(item, error))?;
        Ok((out.into_iter().map(Done::outcome).collect(), node))
    }

    /// Returns the operators of term `t` of `text` as a statement of `tx` would run it, taken
    /// from the grant of `bounds` as they are made.
    pub(crate) fn explain(
        &self,
        tx: &Txn,
        text: Text<'_>,
        t: Tm,
        bounds: &Bounds,
    ) -> Result<Node, Error> {
        let s = self.stmt(tx, text, t, 0, bounds, None, self.rt.now())?;
        tx.noted(s.explain(s.grant()))
    }

    /// Vacuum the constructor relations of `rel` together, within the budget of
    /// [`Database::pacer`]. Returns the id of each constructor with what the vacuum did to its
    /// heap, and what it did in all.
    ///
    /// Stop as [`Database::hold_vacuum_until`] says while another holds off vacuum, and as the same
    /// `stop` says while the vacuum runs.
    pub(crate) fn vacuum(&self, rel: RelId, stop: &Stop) -> Result<Vacuumed, Error> {
        let one = self.hold_vacuum_until(stop)?;
        one.vacuum(rel, stop)
    }

    /// Vacuum `target` as the background worker, if no one holds the vacuum lock, stopping with
    /// `Cancelled` once another caller waits for the lock. Returns whether it did: not while another
    /// holds the lock.
    pub(crate) fn vacuum_background(&self, target: Target) -> Result<bool, Error> {
        let _running = self.running("background vacuum");
        let stop = Stop::parking(OwnThread::current());
        let Some(one) = self.try_hold_yielding(stop.cancel.clone()) else {
            return Ok(false);
        };
        match target {
            Target::Rel(rel) => one.vacuum(rel, &stop).map(drop)?,
            Target::Rows => one.vacuum_rows(&stop).map(drop)?,
            Target::Gather(rel) => one.gather_stale(rel, &stop, &mut None, true)?,
        }
        Ok(true)
    }

    /// Returns term `t`, item `item` of `text`, as a statement of `tx` bounded by `bounds`,
    /// holding the rows it touches in `rows`, else in its grant, in a run of the statements that
    /// started at `started`.
    fn stmt<'a>(
        &'a self,
        tx: &'a Txn,
        text: Text<'a>,
        t: Tm,
        item: usize,
        bounds: &Bounds,
        rows: Option<&Arc<exec::Grant>>,
        started: Instant,
    ) -> Result<eval::Stmt<'a, R>, Error> {
        let options = exec::Options {
            fix_rounds: bounds.fix_rounds.unwrap_or(self.options.fix_rounds),
            ..self.options
        };
        let now = self.rt.now();
        let place = bounds.command.unwrap_or(Place::item(item));
        let stop = bounds.stop_at(place, now, now.saturating_since(started));
        let grant = self.grant_of(tx, bounds)?;
        let rows = rows.cloned().unwrap_or_else(|| grant.clone());
        let s = eval::Stmt::new(self, tx, text, t, options, stop, grant, rows)?;
        Ok(match (&bounds.kept, bounds.command) {
            (Some(kept), None) => s.keeping(kept.clone(), item),
            _ => s,
        })
    }

    /// Take back the statements of `ran` when the class of `failed` takes them back. Returns
    /// `failed`, or the failure of taking them back.
    fn taken_back(&self, tx: &Txn, ran: &[eval::Stmt<'_, R>], failed: Failed) -> Failed {
        match self.take_back(tx, ran, !failed.error.class().takes_back()) {
            Ok(()) => failed,
            Err(error) => Failed::undone(failed.item, error),
        }
    }

    /// Count each version `ran` inserted as dead in `tx`, and undo the effects of `ran` on the
    /// file, the last first, each once what it learned is recorded, unless the transaction `ends`.
    fn take_back(&self, tx: &Txn, ran: &[eval::Stmt<'_, R>], ends: bool) -> Result<(), Error> {
        use crate::heap::Undo as Change;
        let mut changed = tx.held.changed.borrow_mut();
        for s in ran {
            for u in s.undo.borrow().iter() {
                if let (heap, Change::Kill(..) | Change::KillHeapOnly(..)) = u {
                    changed.entry(*heap).or_default().undone += 1;
                }
            }
        }
        if ends {
            return Ok(());
        }
        drop(changed);
        (ran.iter().rev().try_for_each(eval::Stmt::undo))
            .map_err(|error| self.conflicted(tx.named(), error))
    }

    /// Returns every row of every relation variable the catalog describes, as `tx` reads them.
    #[cfg(test)]
    pub(crate) fn rows(&self, tx: &Txn) -> Result<Rows, Error> {
        let grant = self.admit_grant(
            exec::Priority::AdHoc,
            tx.began(),
            None,
            &Stop::parking(OwnThread::current()),
        )?;
        let s = eval::Stmt::reader(self, tx, grant);
        let mut out = Rows::new();
        for rel in self.rels.keys() {
            for (c, v) in s.rows(*rel, None)? {
                out.entry((*rel, c)).or_default().insert(v);
            }
        }
        Ok(out)
    }

    /// Returns the rows of `rel` visible to `tx`, read under `grant`, else under a grant of no
    /// budget.
    pub(crate) fn relation_rows(
        &self,
        tx: &Txn,
        rel: RelId,
        grant: Option<&Arc<exec::Grant>>,
    ) -> Result<Vec<Val>, Error> {
        let grant = match grant {
            Some(g) => g.clone(),
            None => Budget::new(usize::MAX)
                .admit(usize::MAX)
                .expect("a budget admits its whole limit"),
        };
        let rows = eval::Stmt::reader(self, tx, grant).rows(rel, None);
        tx.noted(rows.map(|rows| rows.into_iter().map(|(_, row)| row).collect()))
    }

    /// Returns the deployment facts of `d` that `tx` reads.
    pub(crate) fn deployed(
        &self,
        tx: &Txn,
        d: &crate::catalog::Deployment,
    ) -> Result<crate::catalog::Deployed, crate::catalog::Error> {
        tx.noted(d.at(&self.pager, &self.session.txns, tx.hold()))
    }

    /// Returns what [`crate::catalog::Catalog::mismatches`] finds in the rows `tx` reads.
    pub(crate) fn mismatches(
        &self,
        tx: &Txn,
        catalog: &crate::catalog::Catalog,
    ) -> Result<Vec<Mismatch>, crate::catalog::Error> {
        tx.noted(catalog.mismatches(&self.pager, &self.session.txns, tx.hold()))
    }

    /// Returns the position every commit `tx` reads lies at or before, and every other commit
    /// after.
    pub(crate) fn reached(&self, tx: &Txn) -> Position {
        self.pager.position(tx.taken.reached())
    }

    /// Returns the name of a constraint or check that reads `rel`.
    pub(crate) fn read_by(&self, rel: RelId) -> Option<&str> {
        let reads = |d: &&check::Denial| d.reads.contains(&rel);
        self.denials.iter().find(reads).map(|d| &*d.name)
    }

    /// Returns the value `rel`'s sequence draws next.
    pub(crate) fn sequence_next(&self, rel: RelId) -> i64 {
        self.sequences.lock(&self.rt).peek(rel.0)
    }

    /// Make `rel`'s sequence draw no value below `next`, durably.
    pub(crate) fn resume_sequence(&self, rel: RelId, next: i64) -> Result<(), Error> {
        self.advance_sequence(rel, next.saturating_sub(1))
    }

    /// Returns the next deployment row id of `rel`, at least `floor`.
    pub(crate) fn deployment_id(&self, rel: RelId, floor: i64) -> Result<i64, Error> {
        self.sequences
            .lock(&self.rt)
            .draw(&self.pager, rel.0, floor)
            .map_err(Error::from)
    }

    /// Returns how many transactions the serializer tracks.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn tracked(&self) -> usize {
        self.session.ser.lock(&self.rt).tracked()
    }

    /// Returns the SIREAD locks `tx` holds.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn locks(&self, tx: &Txn) -> Vec<crate::mvcc::Lock> {
        tx.sid
            .map(|sid| self.session.ser.lock(&self.rt).held_by(sid))
            .unwrap_or_default()
    }

    /// Returns how many read-only transactions keep a snapshot for their safe snapshot marker.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn readers_held(&self) -> usize {
        self.session.readers.lock(&self.rt).len()
    }

    /// Returns the transactions a waiter may wait on, started and not yet ended.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn waits_running(&self) -> BTreeSet<Xid> {
        self.session.waits().running()
    }

    /// Returns the transactions some waiter waits on to end.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn waited_on(&self) -> BTreeSet<Xid> {
        self.session.waits().watched()
    }

    /// Returns how many transactions have ended by being dropped, none of their operations
    /// having failed, since the count was last taken, and starts the count again.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn take_ends_by_drop(&self) -> usize {
        let (calm, unwound) = self.take_drops();
        calm + unwound
    }

    /// Returns how many transactions have ended by being dropped, none of their operations
    /// having failed, other than by a panic as it unwound, and how many a panic dropped as it
    /// unwound, since the counts were last taken, and starts both counts again.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn take_drops(&self) -> (usize, usize) {
        use std::sync::atomic::Ordering;
        let unwound = self.session.unwound.swap(0, Ordering::Relaxed);
        (self.session.dropped.swap(0, Ordering::Relaxed), unwound)
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn set_step_hook(&self, hook: crate::steps::StepHook) {
        self.session.steps.set(hook);
    }

    /// Returns the page of the database's generated counters, for [`Setup::sequences`] when
    /// it is opened again.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn sequences_root(&self) -> Pid {
        self.sequences.lock(&self.rt).root()
    }

    /// Returns the next value of `rel`'s sequence.
    fn next_sequence(&self, rel: RelId) -> Result<i64, Error> {
        self.sequences
            .lock(&self.rt)
            .draw(&self.pager, rel.0, 1)
            .map_err(Error::from)
    }

    /// Advance `rel`'s sequence past `held`, a key a row of it holds.
    fn advance_sequence(&self, rel: RelId, held: i64) -> Result<(), Error> {
        self.sequences
            .lock(&self.rt)
            .advance(&self.pager, rel.0, held)
            .map_err(Error::from)
    }

    /// Returns a `load` value never issued before and greater than `held`.
    fn next_load(&self, held: i64) -> Result<i64, Error> {
        self.sequences
            .lock(&self.rt)
            .draw(&self.pager, sequence::LOADS, held.saturating_add(1))
            .map_err(Error::from)
    }

    /// Returns the store the statements of `tx` read.
    pub(crate) fn store(&self, tx: &Txn) -> Arc<exec::Store<R>> {
        let reader = self.session.txns.reader(&self.pager, tx.hold(), tx.xid);
        let Some(sid) = tx.sid else {
            return Arc::new(exec::Store::untracked(reader, self.bindings.clone()));
        };
        Arc::new(exec::Store::serializable(
            reader,
            self.session.ser.clone(),
            sid,
            self.session.steps.clone(),
            self.bindings.clone(),
            self.pasts(self.reached(tx)),
        ))
    }

    fn call(
        &self,
        store: &Arc<exec::Store<R>>,
        options: exec::Options,
        stop: &Stop,
        grant: &Arc<exec::Grant>,
    ) -> Result<exec::Call<R>, Error> {
        let halt = stop.halt();
        let call = exec::Call::new(
            store.clone(),
            grant.clone(),
            options,
            halt.cancel,
            halt.deadline,
        );
        Ok(call.on(self.pool.clone()))
    }
}

impl<R: Runtime> VacuumHold<'_, R> {
    /// Vacuum the constructor relations of `rel` together under this lock, stopping as `stop`
    /// says. Returns what [`Database::vacuum`] returns.
    fn vacuum(&self, rel: RelId, stop: &Stop) -> Result<Vacuumed, Error> {
        let db = self.db();
        let r = (db.rels.get(&rel))
            .unwrap_or_else(|| panic!("a relation a vacuum names has heaps: {rel:?} has none"));
        db.admit_vacuum(r)?;
        let horizon = db.horizon(r);
        let started = db.rt.now();
        let ids: BTreeMap<u32, CtorId> = db.bindings.indexes()[&r.key_index]
            .ctors
            .iter()
            .map(|(id, c)| (*c, *id))
            .collect();
        let sum = vacuum::Sum {
            heaps: (r.ctors.iter().enumerate())
                .map(|(c, ctor)| (ids[&(c as u32)], &*db.bindings.heaps()[&ctor.heap].heap))
                .collect(),
            indexes: (r.indexes.iter())
                .map(|(i, _)| &db.bindings.indexes()[i].index)
                .collect(),
        };
        let shown: Vec<(CtorId, u32)> = sum
            .heaps
            .iter()
            .map(|(id, h)| (*id, h.id().get()))
            .collect();
        let _shown = self.show_vacuum(held_id(db.schema.ids().relation_id(rel)).raw(), &shown);
        let mut began = db.rt.now();
        let mut io = None;
        let halted = Cell::new(None);
        let ran = self.vacuum_sum(r, &sum, &mut || {
            let paced = db.pace(stop, &mut began, &mut io, &|| false);
            paced.map_err(|e| halted.set(Some(e))).is_ok()
        });
        db.pacer.charge(&db.rt, began);
        let (report, kept) = ran.map_err(|e| match e {
            vacuum::Error::Stopped => halted.take().unwrap_or(Error::Exec(exec::Error::Cancelled)),
            e => e.into(),
        })?;
        let freed: BTreeMap<HeapId, u64> = (r.ctors.iter())
            .map(|c| {
                let heap = db.bindings.heaps()[&c.heap].heap.id().get();
                let freed = report.heaps.get(&heap).map_or(0, |f| f.freed);
                (c.heap, freed as u64)
            })
            .collect();
        let pages = (report.scanned - report.removed) as u64;
        db.vacuumed(rel, started, horizon, &freed, pages, kept);
        db.swept(shown.iter().map(|(_, h)| *h), report.clean_below);
        self.gather_stale(rel, stop, &mut io, false)?;
        let ctors = (shown.iter())
            .map(|(id, heap)| (*id, report.heaps.get(heap).copied().unwrap_or_default()))
            .collect();
        Ok(Vacuumed { ctors, report })
    }
}

/// Returns the latch of each index of `bindings`, over its tree and its history tree in
/// `retained`.
fn latches(
    bindings: &exec::Bindings,
    retained: Option<&Retained>,
) -> BTreeMap<IndexId, IndexLatch> {
    (bindings.indexes().iter())
        .map(|(id, b)| {
            let history = retained.and_then(|r| Some(r.indexes.get(id)?.tree()));
            (
                *id,
                IndexLatch::new(IndexTrees::new(b.index.tree(), history)),
            )
        })
        .collect()
}

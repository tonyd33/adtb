//! The public interface: open a `Database`, run texts and calls, and read their results.

mod admitted;
mod arrow;
mod backup;
mod bundle;
mod cause;
#[cfg(test)]
mod closed_file_tests;
#[cfg(test)]
mod coded_tests;
mod command;
mod compact;
mod dump;
mod entered;
mod error;
mod error_value;
mod failed_open;
#[cfg(test)]
mod failure_tests;
#[cfg(target_os = "linux")]
mod file;
mod host;
#[cfg(all(target_os = "linux", debug_assertions, not(test)))]
mod instances;
mod load;
mod maintenance;
mod metrics;
mod migrate;
#[cfg(test)]
mod open_tests;
mod pinned;
#[cfg(test)]
mod prove_tests;
mod reads;
mod registered;
mod reindex;
mod server;
mod settings;
mod stated;
mod statements;
mod stop;
#[cfg(any(test, feature = "testing"))]
mod testing;
mod text;
mod ticker;
mod txn;
pub mod typed;
mod value;
mod verify;

use admitted::{Authority, CALL_BYTES, Queued};
use adtb_sys::gated::Gated;
use adtb_sys::panics::Inside;
use cause::{Broken, corrupt};
use entered::{Enters, Handle};
use failed_open::{failed_create, finish_create, open_damage};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::task::Waker;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use adtb_file::Disk;
use adtb_lang::check::{Bundles, Compiled};
use adtb_lang::evolve::{Logged, Privilege, Source};
use adtb_lang::ids::engine_rel;
use adtb_lang::norm;
use adtb_lang::parse::{Options as ParseOptions, parse_migration};
use adtb_lang::schema::Committed as CommittedSchema;
use adtb_lang::types::Ty;
use adtb_sys::lock::{Lock, RwLock};

use crate::catalog::{self, Catalog, Structures};
use crate::exec::{self, Budget, Priority, Scheduler, Val, saturated};
use crate::mvcc::Limits;
use crate::mvcc::Transactions;
use crate::runtime::{Runtime, ThreadId};
use crate::storage::policy::Phase;
use crate::storage::{self, LATCHES_PER_THREAD, MapPoint, MarkFailure, Opening, Pager, Quarantine};
use crate::write::{self, Setup};

use entered::Entered;

pub use crate::write::{CtorMetrics, Metrics};
pub use arrow::{ArrowSchema, ArrowStream, Field, RecordBatch};
pub use backup::{
    ArchiveTarget, Proof, RestorePoint, Restored, proof_in, prove_in, restore_in, restore_report_in,
};
#[cfg(target_os = "linux")]
pub use backup::{prove, restore, restore_decrypted};
pub use compact::*;
pub use error::{
    ConflictOn, Error, FatalReason, Fault, Limit, OpenError, RejectReason, RetryReason,
};
pub use host::{Determinism, HostFns};
pub use load::{Appender, Load, LoadOptions, LoadReport};
pub use metrics::MetricsCallback;
pub use registered::{Called, InTxn, Registered, Registration};
pub use server::{
    Binding, CallDescriptor, CallKind, Capability, Completion, Format, Layout, Observation, Pins,
    ResultBatch, RoleAuthority, RoleBinding, RoleSession, Task, TaskOptions,
};
pub use stop::CancelToken;
pub use text::DynRows;
pub use txn::{AdHocTransaction, Committed, TxnCallOptions, TxnOptions};
pub use typed::{BundleDef, Callable, CtorRelation, Key, Pending, Rows};

use settings::Settings;
use statements::Halted;
use stop::Stops;
use text::Prepared;

use crate::catalog::OWNER_ROLE;

/// The id of the schema owner's row of `catalog::roles`.
const OWNER_ID: i64 = 1;

const PAGE_SIZE: u32 = 8192;
const DEFAULT_POOL_FRAMES: usize = 1024;
const DEFAULT_WORKERS: usize = 8;
const DEFAULT_QUERY_MEMORY: usize = 256 << 20;
const STATEMENT_GRANT: usize = 64 << 20;
/// The most bytes of one new text, a 1024th of the default query memory, refused before it is
/// parsed.
pub(crate) const TEXT_BYTES: usize = DEFAULT_QUERY_MEMORY >> 10;
/// The submission entries of the io_uring an open tries first.
#[cfg(target_os = "linux")]
const URING_ENTRIES: u32 = 256;

/// The program's operator log: the text of each migration, in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Log {
    migrations: Vec<String>,
}

impl Log {
    pub fn new<S: Into<String>>(migrations: impl IntoIterator<Item = S>) -> Log {
        Log {
            migrations: migrations.into_iter().map(Into::into).collect(),
        }
    }
}

/// What open creates a file with when none exists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CreateOptions {
    pub(crate) after: Option<storage::Position>,
    /// Whether open replays as a restore, and the grantee, privilege and target of each grant
    /// it keeps dormant though its role exists. A grant to a role that does not exist is dormant.
    pub(crate) replay: Option<BTreeSet<(String, Privilege, String)>>,
    page_size: Option<u32>,
}

impl CreateOptions {
    /// Returns these options stating pages of `bytes` bytes. An open given a size this build
    /// does not write is refused.
    pub fn with_page_size(self, bytes: u32) -> CreateOptions {
        CreateOptions {
            page_size: Some(bytes),
            ..self
        }
    }
}

/// The settings fixed while a handle is open.
#[derive(Clone, Debug, Default)]
pub struct OpenOptions {
    /// Create the file when it does not exist; `None` fails open with `NotFound` instead.
    pub create: Option<CreateOptions>,
    pub pool_bytes: Option<u64>,
    pub query_memory_bytes: Option<u64>,
    pub workers: Option<usize>,
    /// The rounds a fixpoint may take before its statement is rejected for its limit.
    pub fix_rounds: Option<usize>,
    /// The directory a file scan resolves a relative path against; the working directory when
    /// `None`.
    pub file_root: Option<PathBuf>,
    /// The directories a server reads files from, none when empty. A relative one resolves as a
    /// file scan's path does. The in-process API is not confined to them.
    pub file_roots: Vec<PathBuf>,
    /// The directories a server exports into, none when empty. A relative one resolves as a file
    /// scan's path does. The in-process API is not confined to them.
    pub export_roots: Vec<PathBuf>,
    /// The directory the log's complete segments are archived into, none when `None`. It must
    /// exist: a pass that finds it absent fails and writes nothing.
    pub log_archive: Option<PathBuf>,
    /// What open registers once its migrations apply, all or none.
    pub registrations: Vec<Registration>,
    /// The bodies of the schema's host functions, bound before migrations run.
    pub host_fns: HostFns,
    pub on_metrics: Option<MetricsCallback>,
    #[cfg(any(test, feature = "testing"))]
    pub testing: crate::testing::Knobs,
}

impl OpenOptions {
    fn segment_size(&self) -> Option<u64> {
        #[cfg(any(test, feature = "testing"))]
        return self.testing.segment_size();
        #[cfg(not(any(test, feature = "testing")))]
        None
    }

    fn limits(&self) -> Limits {
        #[cfg(any(test, feature = "testing"))]
        return self.testing.limits();
        #[cfg(not(any(test, feature = "testing")))]
        Limits::default()
    }

    fn exec(&self) -> exec::Options {
        let options = exec::Options::default().with_fix_rounds(self.fix_rounds);
        #[cfg(any(test, feature = "testing"))]
        let options = self.testing.exec(options);
        options
    }

    fn background_vacuum(&self) -> bool {
        #[cfg(any(test, feature = "testing"))]
        return self.testing.background_vacuum();
        #[cfg(not(any(test, feature = "testing")))]
        true
    }

    fn archive_dir(&self) -> Option<String> {
        self.log_archive.as_ref().map(|p| p.display().to_string())
    }

    fn workers(&self) -> usize {
        self.workers.unwrap_or(DEFAULT_WORKERS).max(1)
    }

    fn pool_frames(&self) -> usize {
        let frames = self.pool_bytes.map_or(DEFAULT_POOL_FRAMES, |b| {
            usize::try_from(b / u64::from(PAGE_SIZE)).unwrap_or(usize::MAX)
        });
        frames.max(self.workers() * LATCHES_PER_THREAD)
    }

    /// Returns the storage options of the file `name`, or `PastLimits` naming the page size the
    /// create options state when this build does not write it.
    fn storage(&self, name: &str) -> Result<storage::Options, OpenError> {
        if let Some(bytes) = self.create.as_ref().and_then(|c| c.page_size)
            && bytes != PAGE_SIZE
        {
            let object = format!("page size {bytes}");
            return Err(OpenError::PastLimits { object });
        }
        let defaults = storage::Options::new(name);
        Ok(storage::Options {
            page_size: PAGE_SIZE,
            pool_frames: self.pool_frames(),
            threads: self.workers(),
            after: self.create.as_ref().and_then(|c| c.after),
            segment_size: self.segment_size().unwrap_or(defaults.segment_size),
            ..defaults
        })
    }

    /// Returns [`storage`](Self::storage) for a restore, its refusal as `Invalid` with the text
    /// of the open's.
    fn restore_storage(&self, name: &str) -> Result<storage::Options, Error> {
        self.storage(name)
            .map_err(|e| Error::invalid(e.to_string()))
    }

    /// Returns each setting as `sys::process_options` shows it.
    fn shown(&self) -> Vec<settings::Shown> {
        let shown = |name, value: String, given: bool| settings::Shown {
            name,
            value,
            derived: !given,
        };
        let pool = self.pool_frames() as u64 * u64::from(PAGE_SIZE);
        let memory = self
            .query_memory_bytes
            .unwrap_or(DEFAULT_QUERY_MEMORY as u64);
        let rounds = self.exec().fix_rounds;
        let root = self
            .file_root
            .as_ref()
            .map_or_else(|| ".".to_owned(), |p| p.display().to_string());
        let roots: Vec<String> = self
            .file_roots
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        let roots = roots.join(", ");
        vec![
            shown("pool_bytes", pool.to_string(), self.pool_bytes.is_some()),
            shown(
                "query_memory_bytes",
                memory.to_string(),
                self.query_memory_bytes.is_some(),
            ),
            shown(
                "workers",
                self.workers().to_string(),
                self.workers.is_some(),
            ),
            shown("fix_rounds", rounds.to_string(), self.fix_rounds.is_some()),
            shown("file_root", root, self.file_root.is_some()),
            shown("file_roots", roots, !self.file_roots.is_empty()),
            shown("host_fns", self.host_fns.names().join(", "), true),
            shown(
                "log_archive",
                self.archive_dir().unwrap_or_default(),
                self.log_archive.is_some(),
            ),
        ]
    }
}

/// The place of a commit in the database's log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Position {
    pub epoch: u64,
    pub lsn: u64,
}

impl From<storage::Position> for Position {
    fn from(p: storage::Position) -> Position {
        Position {
            epoch: p.epoch,
            lsn: p.lsn.0,
        }
    }
}

/// The id of a transaction: a random positive 63-bit integer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TxnId(pub i64);

/// The durability a commit acknowledgement promises.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Durability {
    #[default]
    Local,
    Quorum,
}

/// The options of a call outside an interactive transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallOptions {
    pub deadline: Option<SystemTime>,
    pub limit: Option<Duration>,
    pub priority: Option<u8>,
    pub durability: Durability,
    /// Read no snapshot older than this commit position.
    pub after: Option<Position>,
    /// The most reruns of text that writes on a serialization failure, in place of its
    /// `retry n` or the retry limit.
    pub retry: Option<u32>,
    /// An end-user or anonymous principal the call runs for, a value of the schema's
    /// `Principal`.
    pub assert: Option<Val>,
    /// The rounds a fixpoint of the call may take, else the limit the database was opened with.
    pub fix_rounds: Option<usize>,
    pub cancel: Option<CancelToken>,
}

impl CallOptions {
    fn stops(&self) -> Stops<'_> {
        Stops {
            cancel: self.cancel.as_ref(),
            deadline: self.deadline,
            limit: self.limit,
        }
    }
}

/// A handle on an open database file. Clones share one engine, which closes when the last
/// handle is dropped or when any handle is closed.
#[derive(Debug)]
pub struct Database<R: Runtime = adtb_sys::os::OsRuntime> {
    engine: Handle<R>,
    handles: Arc<LastHandle<R>>,
    schema: Arc<CommittedSchema>,
}

/// Shut the engine when the last handle goes, whatever else holds the engine, such as a rebuild
/// job whose thread must be stopped and joined to release the file.
#[derive(Debug)]
struct LastHandle<R: Runtime>(Handle<R>);

impl<R: Runtime> Drop for LastHandle<R> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.0.enter().shut();
        }
    }
}

impl<R: Runtime> Clone for Database<R> {
    fn clone(&self) -> Self {
        Database {
            engine: self.engine.clone(),
            handles: self.handles.clone(),
            schema: self.schema.clone(),
        }
    }
}

struct Engine<R: Runtime> {
    rt: R,
    compiled: Compiled,
    sums: error_value::Sums,
    audit: catalog::codec::Codec<server::AuditRow>,
    /// The source of the version the database is at.
    source: Source,
    /// The hash of each version up to the one the database is at.
    hash: stated::Hashes,
    /// The registered queries of the live bundles, which `explain B::q(args)` names.
    bundles: Lock<Arc<Bundles>>,
    registered: Lock<Vec<Arc<registered::Checked>>>,
    /// The rows of `catalog::bundles` and `catalog::registered`, the family owners and the
    /// successful registrations, as the latest commit holds them.
    deployed: bundle::StoredLock,
    deployment: catalog::Deployment,
    /// The role sessions and their calls.
    activity: Arc<server::Activity<R>>,
    /// The session of the program's own calls, ended at shut.
    process: Arc<server::Live>,
    /// The thread sampling the waits of role sessions' calls, started by the first.
    sampler: std::sync::OnceLock<Arc<ticker::Ticker<R>>>,
    /// The file settings, as the latest commit holds them.
    settings: Lock<Settings>,
    role_mentions: BTreeSet<String>,
    /// The path of the database file as the open was given it.
    file: String,
    pager: Pager<R>,
    db: Arc<write::Database<R>>,
    catalog: Arc<Catalog>,
    verifier: Arc<verify::Verifier<R>>,
    /// The engine's background worker.
    background: Arc<maintenance::Background<R>>,
    /// The thread calling the program's metrics callback, when open gave one.
    reporter: Option<Arc<ticker::Ticker<R>>>,
    archiver: Option<Arc<storage::Archiver<R>>>,
    /// Whether the engine is open. A call holds it shared while it runs; close holds it
    /// exclusively.
    open: RwLock<bool>,
    /// Held across a whole close, the files' release included.
    closing: Lock<()>,
    /// The close in progress, shared with every submitted call.
    close: Closes,
    /// The workers that run submitted tasks, started on the first submit.
    sched: Lock<Option<Arc<Scheduler<R>>>>,
    workers: usize,
    /// What the running rebuild jobs need of the engine.
    reindexing: reindex::Jobs<R>,
    /// The directory a relative path of `backup` or `restore` resolves against, else the
    /// runtime's.
    targets: Lock<Option<PathBuf>>,
    #[cfg(target_os = "linux")]
    held: Lock<Option<file::Held>>,
}

/// A close in progress: the thread running it, and the wakers of the calls it stopped.
pub(super) struct Close {
    by: ThreadId,
    pub(super) kept: Vec<Waker>,
}

pub(super) type Closes = Arc<Lock<Option<Close>>>;

impl<R: Runtime> std::fmt::Debug for Engine<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("db", &self.db)
            .finish_non_exhaustive()
    }
}

impl<R: Runtime> Drop for Engine<R> {
    fn drop(&mut self) {
        if self.pager.stop().stopped().is_some() {
            self.halt();
        } else if !std::thread::panicking() {
            self.shut();
        }
    }
}

impl<R: Runtime> Engine<R> {
    fn schema(&self) -> &Arc<CommittedSchema> {
        self.compiled.shared_schema()
    }

    /// Close the engine once every running call has returned: stop every submitted task, write
    /// every changed page, take a checkpoint, close the files and release the lock on the
    /// database file. Every later call is refused.
    ///
    /// A close on a scheduler thread, or on the thread already closing the engine, returns at
    /// once while another close runs. The observers of the calls the close stops are woken once
    /// it has ended.
    ///
    /// Stop and join the threads of a database a fatal I/O failure stopped instead, writing
    /// nothing, and raise the failure as [`Engine::enter`] does.
    fn shut(&self) {
        if self.pager.stop().stopped().is_some() {
            self.halt();
            if !std::thread::panicking() {
                self.pager.stop().check();
            }
            return;
        }
        let me = self.rt.current();
        if self
            .close
            .lock(&self.rt)
            .as_ref()
            .is_some_and(|c| c.by == me)
        {
            return;
        }
        let on_worker = self
            .sched
            .lock(&self.rt)
            .as_ref()
            .is_some_and(|s| s.runs_on(me));
        let closing = if on_worker {
            let Some(closing) = self.closing.try_lock() else {
                return;
            };
            closing
        } else {
            self.closing.lock(&self.rt)
        };
        *self.close.lock(&self.rt) = Some(Close {
            by: me,
            kept: Vec::new(),
        });
        self.db.stop_rebuilds();
        self.background.stop();
        self.stop_reporter();
        if let Some(a) = &self.archiver {
            a.stop();
        }
        #[cfg(any(test, feature = "testing"))]
        self.assert_none_dropped();
        let was_open = std::mem::replace(&mut *self.open.write(&self.rt), false);
        let sched = self.sched.lock(&self.rt).clone();
        if let Some(s) = sched {
            s.shutdown();
        }
        self.stop_reindexing();
        if was_open {
            self.pager.close_owing(self.background.owes_mend());
            if let Some(a) = &self.archiver {
                a.archive();
            }
            #[cfg(target_os = "linux")]
            drop(self.held.lock(&self.rt).take());
        }
        let kept = self.close.lock(&self.rt).take().map(|c| c.kept);
        drop(closing);
        for w in kept.into_iter().flatten() {
            w.wake();
        }
    }

    /// Stop and join every thread of a database a fatal I/O failure stopped, writing nothing more.
    fn halt(&self) {
        self.db.stop_rebuilds();
        self.background.stop();
        self.stop_reporter();
        if let Some(a) = &self.archiver {
            a.stop();
        }
        let sched = self.sched.lock(&self.rt).clone();
        if let Some(s) = sched {
            s.shutdown();
        }
        self.stop_reindexing();
        self.pager.stop_checkpointer();
    }

    /// Returns the scheduler that runs submitted tasks, starting it on the first call.
    fn scheduler(&self) -> Arc<Scheduler<R>> {
        self.sched
            .lock(&self.rt)
            .get_or_insert_with(|| Scheduler::start(self.rt.clone(), self.workers))
            .clone()
    }
}

impl<R: Runtime> Database<R> {
    fn of(engine: Engine<R>) -> Database<R> {
        let schema = engine.schema().clone();
        let handle = Gated::new(engine);
        {
            let engine = handle.enter();
            *engine.reindexing.me.lock(&engine.rt) = handle.downgrade();
            engine.background.start(handle.downgrade());
            if let Some(a) = &engine.archiver {
                a.start();
            }
        }
        let handles = Arc::new(LastHandle(handle.clone()));
        Database {
            engine: handle,
            handles,
            schema,
        }
    }

    /// Open the database file `name` of runtime `rt`, recover it, and apply the migrations of
    /// `log` beyond the file's own.
    pub fn open_in(
        rt: R,
        name: &str,
        log: &Log,
        options: &OpenOptions,
    ) -> Result<Database<R>, OpenError> {
        entry(move |marked| {
            let engine = Engine::open(rt, name, log, options, &mut |_| Ok(()), marked)?;
            Ok(Database::of(engine))
        })
    }

    /// Returns the schema ad hoc text is checked against.
    pub fn schema(&self) -> &CommittedSchema {
        &self.schema
    }

    /// Run ad hoc text as one transaction, each free name of it bound by `params` to a value of
    /// the given type. Returns the rows of each item that yields a result, in item order.
    ///
    /// Text that only reads runs as a read-only transaction, waiting for a safe snapshot when a
    /// block of it is `read_only deferrable`. Text that writes is rerun on a serialization
    /// failure up to `opts.retry`, else its `retry n`, else the retry limit.
    ///
    /// The call waits for its grant in the admission queue, failing with `Overloaded` when the
    /// queue is full and with the statement limit of the queue's byte bound when it alone holds
    /// more.
    ///
    /// A database without replicas commits at `local` whatever level the options name.
    pub fn query_text(
        &self,
        text: &str,
        params: &[(&str, Ty, Val)],
        opts: &CallOptions,
    ) -> Result<Vec<DynRows>, Error> {
        let e = &self.engine.call()?;
        let caller = e.principal(opts.assert.as_ref())?;
        let p = e.admit_text(Prepared::new(
            &e.compiled,
            &e.hash,
            &e.explained(),
            text,
            params,
            caller,
        ))?;
        let queued = Queued::new(
            Priority::AdHoc,
            opts.priority,
            opts.deadline,
            CALL_BYTES + text.len() + p.bytes(),
        );
        let admitted = e.admit_program(p, &queued, Authority::Owner)?;
        e.call(&admitted, opts, || {}).map(|done| done.value)
    }

    /// Run `verify` over relation variable `relation`, or the whole database, while the database
    /// serves calls. Returns the rows of `sys::verify_findings` it wrote.
    pub fn verify(&self, relation: Option<&str>) -> Result<DynRows, Error> {
        let text = relation.map_or_else(|| "verify".to_owned(), |r| format!("verify {r}"));
        self.query_text(&text, &[], &CallOptions::default())?
            .pop()
            .ok_or_else(|| Error::internal(Broken::NoRows))
    }

    /// Run `finalize upgrade`, which changes nothing in a build of one file format: open refuses
    /// a file of any other.
    pub fn finalize_upgrade(&self) -> Result<(), Error> {
        self.query_text("finalize upgrade", &[], &CallOptions::default())
            .map(drop)
    }

    /// Run `verify` over the whole database with the checks of the allocation bitmap, the heaps
    /// and the large values that hold only with no writer, holding off vacuum, the background
    /// worker's included, for the whole run. Returns the rows it wrote.
    ///
    /// Precondition: no other call runs on this database while it runs.
    pub(crate) fn verify_holding(&self) -> Result<DynRows, Error> {
        let e = &self.engine.call()?;
        e.verified_holding(e.schema())
            .map_err(|w| e.write_error(TxnId(0), w))
    }

    /// Returns each incremental check the constraint or check `name`, by qualified name, is
    /// admitted with, or an invalid error when the schema has no constraint or check `name`.
    pub fn explain_checks(&self, name: &str) -> Result<Vec<crate::CheckPlan>, Error> {
        let e = &self.engine.call()?;
        let plans = e.db.checks(name).ok_or_else(|| {
            Error::invalid(format!("the schema has no constraint or check `{name}`"))
        })?;
        plans.map_err(|w| e.write_error(TxnId(0), w))
    }

    /// Close the database once every running call has returned: write every changed page, take
    /// a checkpoint, close the files and release the lock on the database file. Interactive
    /// transactions still open end uncommitted, and every later call through any handle on the
    /// database, a clone or a registration, is refused as the database is closed.
    ///
    /// A close on a thread that runs submitted tasks, or on the thread already closing the
    /// database, returns at once while another close runs, before the file is released.
    pub fn close(self) -> Result<(), Error> {
        self.engine.enter().shut();
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl Database<adtb_sys::os::OsRuntime> {
    /// Open or create the database file at `path` under the host's runtime, locking it against
    /// every other open, and apply the migrations of `log` beyond the file's own.
    ///
    /// The runtime runs on io_uring where the host allows it, else on a pool of threads. An open
    /// that fails removes the empty file it locked only if it created it and no create published
    /// a database at its name, and answers its refusal whether or not that removal succeeds.
    pub fn open(
        path: impl AsRef<std::path::Path>,
        log: &Log,
        options: &OpenOptions,
    ) -> Result<Database, OpenError> {
        entry(|marked| {
            let path = path.as_ref();
            let (mut held, dir, name) = file::Held::take(path, options.create.is_some())?;
            let rt = os_runtime(&dir, options.workers());
            let opened = Engine::open(
                rt,
                &name,
                log,
                options,
                &mut |file| held.hold(&dir.join(file)),
                marked,
            );
            held.published();
            match opened {
                Ok(engine) => {
                    *engine.held.lock(&engine.rt) = Some(held);
                    *engine.targets.lock(&engine.rt) = backup::resolved_root(options);
                    Ok(Database::of(engine))
                }
                Err(error) => {
                    held.remove_created();
                    Err(error)
                }
            }
        })
    }
}

/// Returns the host's runtime over directory `dir`: on io_uring where the host allows it, else
/// on a pool of `workers` threads.
#[cfg(target_os = "linux")]
fn os_runtime(dir: &std::path::Path, workers: usize) -> adtb_sys::os::OsRuntime {
    adtb_sys::os::OsRuntime::on_host(dir, URING_ENTRIES, workers)
}

/// Open the database file at `path` as the one process that holds it and run `verify` over it,
/// with the checks that hold only with no writer. Returns the rows it wrote.
#[cfg(target_os = "linux")]
pub fn verify_file(
    path: impl AsRef<std::path::Path>,
    log: &Log,
    options: &OpenOptions,
) -> Result<DynRows, VerifyFileError> {
    let db = Database::open(path, log, options).map_err(VerifyFileError::Open)?;
    let rows = db.verify_holding().map_err(VerifyFileError::Run)?;
    db.close().map_err(VerifyFileError::Run)?;
    Ok(rows)
}

/// Why [`verify_file`] did not finish.
#[derive(Debug)]
pub enum VerifyFileError {
    Open(OpenError),
    Run(Error),
}

impl std::fmt::Display for VerifyFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VerifyFileError::Open(e) => e.fmt(f),
            VerifyFileError::Run(e) => e.fmt(f),
        }
    }
}

/// Open or create the database file at `path`, as [`Database::open`] does.
#[cfg(target_os = "linux")]
pub fn open(
    path: impl AsRef<std::path::Path>,
    log: &Log,
    options: &OpenOptions,
) -> Result<Database, OpenError> {
    Database::open(path, log, options)
}

/// Run `body` as engine code, the calling thread marked until it returns.
fn entry<T>(body: impl FnOnce(&Inside) -> T) -> T {
    let marked = adtb_sys::panics::inside();
    body(&marked)
}

fn unsupported(what: &str) -> Error {
    Error::invalid(format!("{what} does not run in this engine yet"))
}

/// Map the damage recorded and not yet mapped during `opening` through the catalog's structures
/// and mark what holds it, then mark what the commit log's damage refusing the database whole
/// marks. A page of the catalog or commit log marks the database. A page nothing maps marks
/// nothing. A failure to write a mark is left to the next open, which maps the same records.
/// Returns each object whose mark holds only in memory, with why.
fn mark_open_damage<R: Runtime>(
    pager: &Pager<R>,
    opening: &Opening,
    catalog: &Catalog,
    txns: &Transactions<R>,
) -> BTreeMap<Quarantine, MarkFailure> {
    let structures = catalog.structures();
    let failed = pager.map_at(
        &MapPoint::open(opening),
        |pid| structures.holders(pager, txns, pid, Phase::Opening),
        opening,
    );
    pager.map_open_cause(opening);
    failed
}

/// Map the damage recorded after `opening` failed: by the catalog's structures, else by what
/// [`Structures::unopened`] reads from the root page. Load the catalog before the mapping
/// begins, and only while a record of a page is unmapped. The commit log's damage the failed
/// attempt kept, and the reload's, refuse neither the reload nor what opens after.
fn mark_failed_open_damage<R: Runtime>(rt: R, pager: &Pager<R>, opening: &Opening) {
    pager.end_open_attempt(opening);
    let loaded = if pager.any_record_unmapped() {
        let loaded = Catalog::load(rt, pager).ok();
        loaded.map(|(catalog, txns)| (catalog.structures(), txns))
    } else {
        None
    };
    let mut unopened = None;
    pager.map_at(
        &MapPoint::open(opening),
        |pid| match &loaded {
            Some((structures, txns)) => structures.holders(pager, txns, pid, Phase::Opening),
            None => {
                let unopened = unopened.get_or_insert_with(|| Structures::unopened(pager));
                unopened.holders(pager, pid)
            }
        },
        opening,
    );
    pager.end_open_attempt(opening);
}

/// An engine's parts, opened and not yet put together.
struct Opened<R: Runtime> {
    rt: R,
    parts: Parts,
    pager: Pager<R>,
    db: write::Database<R>,
    catalog: Catalog,
}

/// What an engine holds besides its file and write path.
struct Parts {
    compiled: Compiled,
    registered: Vec<registered::Checked>,
    bundles: Bundles,
    deployed: bundle::Stored,
    settings: Settings,
    findings: verify::Findings,
}

fn query_memory(options: &OpenOptions) -> usize {
    options
        .query_memory_bytes
        .map_or(DEFAULT_QUERY_MEMORY, |b| {
            usize::try_from(b).unwrap_or(usize::MAX)
        })
}

/// Returns the setup of the write path over `catalog`.
fn setup_of<R: Runtime>(
    catalog: &Catalog,
    schema: Arc<CommittedSchema>,
    normal: norm::NormalProgram,
    pager: &Pager<R>,
    txns: Transactions<R>,
    options: &OpenOptions,
) -> Setup<R> {
    let memory = query_memory(options);
    let bindings = catalog.bindings();
    Setup {
        schema,
        normal: Arc::new(normal),
        catalog: Arc::new(catalog.plan()),
        pager: pager.clone(),
        txns: Arc::new(txns),
        bindings,
        budget: Budget::new(memory),
        grant: STATEMENT_GRANT.min(memory),
        pool: None,
        options: options.exec(),
        limits: options.limits(),
        structures: catalog.structures(),
    }
}

impl<R: Runtime> Engine<R> {
    /// Open the database `name`, or create it in a reserved directory and publish it once open,
    /// calling `hold` with each reserved file before create removes or renames it.
    fn open(
        rt: R,
        name: &str,
        log: &Log,
        options: &OpenOptions,
        hold: storage::Hold<'_>,
        _marked: &Inside,
    ) -> Result<Engine<R>, OpenError> {
        adtb_sys::panics::install();
        let storage = options.storage(name)?;
        let (pager, new, opening) = match Pager::open(rt.clone(), &storage) {
            Ok((p, opening)) => (p, None, opening),
            Err(storage::OpenError::NotFound | storage::OpenError::NoHeader)
                if options.create.is_some() =>
            {
                match storage::create(rt.clone(), &storage, hold).map_err(failed_create)? {
                    storage::Created::Finished(p, opening) => (p, None, opening),
                    storage::Created::Built(p, new, opening) => (p, Some(new), opening),
                }
            }
            Err(storage::OpenError::NotFound) => return Err(OpenError::NotFound),
            Err(storage::OpenError::NoHeader) => {
                storage::refuse_foreign_log(rt, &storage).map_err(failed_create)?;
                return Err(corrupt(storage::OpenError::NoHeader));
            }
            Err(e @ (storage::OpenError::Io(_) | storage::OpenError::SegmentSize(_))) => {
                return Err(failed_create(e));
            }
            Err(e) => return Err(corrupt(e)),
        };
        let mut unapplied = None;
        let opened = Engine::on(
            rt.clone(),
            pager.clone(),
            &opening,
            log,
            options,
            &mut unapplied,
        );
        let opened = opened.or_else(|e| {
            mark_failed_open_damage(rt.clone(), &pager, &opening);
            if e.refuses_the_program() {
                return Err(e);
            }
            open_damage(&pager).map_or(Err(e), |damage| {
                Engine::unread(rt.clone(), pager.clone(), options, damage)
            })
        });
        let opened = opened
            .and_then(|o| o.refusing_unapplied(unapplied))
            .and_then(|opened| Engine::of(opened, opening, options, name));
        if opened.is_err() {
            pager.close();
        }
        let opened = opened.and_then(|engine| {
            if !engine.pager.opens_unwritten() {
                engine.plan_served()?;
            }
            Ok(engine)
        });
        match new {
            Some(new) => finish_create(rt, &pager, &new, opened, hold),
            None => {
                if let Ok(engine) = &opened {
                    storage::remove_leftover(&pager, &storage, hold);
                    storage::recycle_at_open(&pager, engine.archiver.as_deref());
                }
                opened
            }
        }
    }

    /// Returns the engine of a file quarantined whole whose catalog cannot be trusted: the
    /// engine's own declarations, the mark, and `verify` of the pages and the log.
    fn unread(
        rt: R,
        pager: Pager<R>,
        options: &OpenOptions,
        damage: storage::PageError,
    ) -> Result<Opened<R>, OpenError> {
        let catalog = Catalog::unread(&pager).map_err(corrupt)?;
        let txns = Transactions::refusing(rt.clone(), &pager, damage);
        let compiled = catalog.checking().clone();
        let schema = compiled.shared_schema().clone();
        let normal = migrate::normal(&compiled)?;
        let (findings, volatile) =
            verify::held_rows(&catalog, &pager, &txns, &schema, options, true)?;
        let setup = setup_of(&catalog, schema, normal, &pager, txns, options);
        let db = write::Database::new(rt.clone(), setup, &catalog.declared_indexes())
            .map_err(corrupt)?
            .with_volatile(volatile);
        Ok(Opened {
            rt,
            parts: Parts {
                compiled,
                registered: Vec::new(),
                bundles: Bundles::default(),
                deployed: bundle::Stored::default(),
                settings: Settings::default(),
                findings,
            },
            pager,
            db,
            catalog,
        })
    }

    /// Returns the engine over `opened`, ending the open.
    ///
    /// Fail with `Corrupt` when a row of `catalog::migrations` is damaged.
    fn of(
        opened: Opened<R>,
        opening: Opening,
        options: &OpenOptions,
        file: &str,
    ) -> Result<Engine<R>, OpenError> {
        let owed = opening.unclean();
        drop(opening);
        let Opened {
            rt,
            parts,
            pager,
            db,
            catalog,
        } = opened;
        let role_mentions = server::mentioned(catalog.source());
        let schema = parts.compiled.committed();
        let format = settings::format_row(schema, &pager, file).map_err(corrupt)?;
        db.set_volatile(
            catalog::engine_relation(schema, engine_rel::FORMAT),
            BTreeSet::from([format]),
        );
        let db = Arc::new(db);
        let started = micros(pager.wall());
        let activity = Arc::new(server::Activity::new(
            rt.clone(),
            started,
            pager.steps().clone(),
        ));
        db.watch_activity(activity.clone());
        let process = activity.issue_process(started);
        let (every, keep) = parts.settings.sampling();
        activity.waits().configure(every, keep);

        db.keep_conflicts(parts.settings.conflict_log());
        let catalog = Arc::new(catalog);
        let verifier = Arc::new(verify::Verifier {
            rt: rt.clone(),
            pager: pager.clone(),
            db: db.clone(),
            catalog: catalog.clone(),
            findings: Lock::new(parts.findings),
            fail_kept: Lock::new(None),
        });
        let background = maintenance::Background::new(
            verifier.clone(),
            parts.compiled.shared_schema().clone(),
            &parts.settings,
        )?
        .vacuuming(options.background_vacuum())
        .owing(owed, !pager.opens_unwritten());
        let archiver = storage::Archiver::bounding(&pager, options.archive_dir());
        if let Some(a) = &archiver {
            db.set_archive(a.clone());
        }
        let reporter = options.on_metrics.clone().map(|cb| {
            metrics::report(
                rt.clone(),
                db.clone(),
                parts.compiled.shared_schema().clone(),
                cb,
            )
        });
        let hash = entered::call_hashes(
            catalog.version_hash(),
            db.clone(),
            parts.compiled.shared_schema().clone(),
        );
        Ok(Engine {
            rt,
            sums: error_value::Sums::new(parts.compiled.committed()),
            audit: catalog::codec::Codec::new(parts.compiled.committed()),
            compiled: parts.compiled,
            source: catalog.source().clone(),
            hash,
            bundles: Lock::new(Arc::new(parts.bundles)),
            registered: Lock::new(parts.registered.into_iter().map(Arc::new).collect()),
            deployed: bundle::StoredLock::new(parts.deployed),
            deployment: catalog.deployment(),
            activity,
            process,
            sampler: std::sync::OnceLock::new(),
            settings: Lock::new(parts.settings),
            role_mentions,
            file: file.to_owned(),
            pager,
            db,
            catalog,
            verifier,
            background,
            reporter,
            archiver,
            open: RwLock::new(true),
            closing: Lock::new(()),
            close: Arc::default(),
            sched: Lock::new(None),
            workers: options.workers(),
            reindexing: reindex::Jobs::default(),
            targets: Lock::new(options.file_root.clone()),
            #[cfg(target_os = "linux")]
            held: Lock::new(None),
        })
    }

    /// Returns whether `p` is one run of `dump` alone.
    fn lone_dump(p: &Prepared) -> bool {
        use adtb_lang::check::Command::Dump;
        matches!((p.items(), p.commands()), ([], [c]) if matches!(c.command, Dump { .. }))
    }

    /// Returns whether `p` is one run of `verify` this file can answer: over a relation only when
    /// its catalog was read.
    fn lone_verify(&self, p: &Prepared) -> bool {
        use adtb_lang::check::Command::Verify;
        matches!(
            (p.items(), p.commands()),
            ([], [c]) if matches!(c.command, Verify(None))
                || (matches!(c.command, Verify(Some(_))) && !self.catalog.is_unread())
        )
    }

    /// Open the catalog of the recovered `pager`, apply the migrations of `log` past the file's,
    /// and bind the write path. Once the catalog is read, leave the first unapplied in `unapplied`.
    #[expect(clippy::too_many_lines, reason = "split it below the threshold")]
    fn on(
        rt: R,
        pager: Pager<R>,
        opening: &Opening,
        log: &Log,
        options: &OpenOptions,
        unapplied: &mut Option<u64>,
    ) -> Result<Opened<R>, OpenError> {
        let (mut catalog, txns) = Catalog::open(rt.clone(), &pager).map_err(corrupt)?;
        *unapplied = migrate::unapplied(&catalog, log);
        if let (Some(why), Some(_)) = (pager.unarmed(), *unapplied) {
            return Err(cause::unarmed(why));
        }
        drop(mark_open_damage(&pager, opening, &catalog, &txns));
        let clog_damaged = pager.whole_cause().is_some();
        let writable = !pager.opens_unwritten();
        catalog.set_query_memory(query_memory(options));
        diverged(&catalog, log)?;
        let (mut stored, settings) = settings::deployed_state(&catalog, &pager, &txns)?;
        let opened = micros(pager.wall());
        let regs = &commanded(&options.registrations, &stored, opened, &settings)?;
        let hashes = opened_hashes(&catalog, regs)?;
        registered::downgrade(&catalog, &hashes, regs)?;
        let live = stored.readers(opened, &settings);
        let headers: Vec<&bundle::Header> = regs.iter().filter_map(Registration::header).collect();
        if writable {
            bundle::record(&catalog, &pager, &txns, &mut stored, &headers, opened)?;
        }
        let live = if writable {
            let roles = catalog.committed_roles(&pager, &txns).map_err(corrupt)?;
            let live = registered::readers(&mut catalog, &hashes, regs, &live, &stored, &roles)?;
            catalog.settle(&pager, &txns).map_err(corrupt)?;
            let applied = catalog.source().log().len();
            options
                .host_fns
                .check(catalog.schema(), &host::pending(log, applied))?;
            live
        } else {
            Vec::new()
        };
        let hosts = Arc::new(options.host_fns.hosts());
        catalog.set_hosts(hosts.clone());
        let migrated = if writable {
            catalog.counters(&pager).map_err(corrupt)?;
            catalog.record_grants(&pager, &txns).map_err(corrupt)?;
            let replay = options.create.as_ref().and_then(|c| c.replay.as_ref());
            #[cfg(any(test, feature = "testing"))]
            options.testing.damage_migration(&pager);
            let migrated =
                migrate::migrate(&mut catalog, (&pager, &txns, opening), log, &live, replay);
            *unapplied = migrate::unapplied(&catalog, log);
            let migrated = migrated?;
            drop(mark_open_damage(&pager, opening, &catalog, &txns));
            migrated
        } else {
            migrate::Migrated::unwritten(&pager)
        };
        let compiled = catalog.checking().clone();
        let normal = migrated.then(|| migrate::normal(&compiled))?;
        let pending = host::pending(log, catalog.source().log().len());
        migrated.then(|| {
            options
                .host_fns
                .bound(compiled.committed(), &normal, &pending)
        })?;
        let schema = compiled.shared_schema().clone();
        let now = micros(pager.wall());
        let hashes = opened_hashes(&catalog, regs)?;
        let over = registered::Over::new(catalog.source(), &compiled, &hashes);
        let registered = match unapplied {
            None => migrated.then(|| registered::register(&over, regs, &stored, now, &settings))?,
            Some(_) => Vec::new(),
        };
        let given = &options.registrations;
        let bundled: Vec<_> = registered
            .iter()
            .filter(|c| given.iter().any(|g| g.name() == c.name()))
            .filter_map(registered::Checked::passed)
            .collect();
        let deployed = if writable {
            let roles =
                migrated.then(|| catalog.committed_roles(&pager, &txns).map_err(corrupt))?;
            let deployed =
                migrated.then(|| catalog.committed_deployed(&pager, &txns).map_err(corrupt))?;
            migrated.then(|| {
                registered::definers(&registered, &stored, catalog.source(), &deployed, &roles)
            })?;
            let deployed = migrated.then(|| {
                bundle::register(&catalog, &pager, &txns, stored, &bundled, now, &settings)
            })?;
            migrated.then(|| server::initialize(&catalog, &pager, &txns))?;
            deployed
        } else {
            stored
        };
        let mut bundles = Bundles::default();
        for c in &registered {
            c.explained(&mut bundles);
        }
        let (findings, volatile) = migrated
            .then(|| verify::held_rows(&catalog, &pager, &txns, &schema, options, clog_damaged))?;
        let retained = if writable {
            Some(migrated.then(|| catalog.retained(&pager, &txns).map_err(corrupt))?)
        } else {
            None
        };
        let setup = setup_of(&catalog, schema, normal, &pager, txns, options);
        let db = migrated
            .then(|| {
                write::Database::new(rt.clone(), setup, &catalog.declared_indexes())
                    .map_err(corrupt)
            })?
            .with_files(
                options
                    .file_root
                    .clone()
                    .map(Disk::new)
                    .unwrap_or_default()
                    .within(options.file_roots.clone())
                    .exporting(options.export_roots.clone()),
            )
            .with_hosts(hosts)
            .with_volatile(volatile);
        let db = match retained {
            Some(retained) => {
                migrated.then(|| db.with_history(retained, settings.window).map_err(corrupt))?
            }
            None => db,
        };
        Ok(Opened {
            rt,
            parts: Parts {
                compiled,
                registered,
                bundles,
                deployed,
                settings,
                findings,
            },
            pager,
            db,
            catalog,
        })
    }

    /// Returns the registered queries `explain B::q(args)` names.
    fn explained(&self) -> Arc<Bundles> {
        self.bundles.lock(&self.rt).clone()
    }

    /// Returns a new transaction id.
    fn txn_id(&self) -> TxnId {
        TxnId(i64::try_from((self.rt.next_u64() >> 1).max(1)).expect("63 bits fit an i64"))
    }

    /// Refuse a commit position past every commit of the database's history.
    fn reads_after(&self, after: Option<Position>) -> Result<(), Error> {
        let end = Position::from(self.pager.position(self.pager.durable()));
        match after {
            Some(position)
                if position > end
                    || !self.pager.on_history(storage::Position {
                        epoch: position.epoch,
                        lsn: storage::Lsn(position.lsn),
                    }) =>
            {
                Err(Error::rejected(RejectReason::PositionNotOnHistory {
                    position,
                }))
            }
            _ => Ok(()),
        }
    }

    /// Start the thread sampling the waits of role sessions' calls, unless it runs.
    fn sample_waits(&self) {
        let start = || server::sample(self.rt.clone(), self.activity.clone());
        self.sampler.get_or_init(start);
    }

    fn stop_reporter(&self) {
        self.activity.end(self.process.id());
        if let Some(s) = self.sampler.get() {
            s.stop();
        }
        if let Some(r) = &self.reporter {
            r.stop();
        }
    }

    /// Returns the instant every `generate clock` of a statement starting now takes.
    fn clock(&self) -> i64 {
        micros(self.pager.wall())
    }

    /// Returns how often a call of `p` reruns on a serialization failure: `retry`, else `p`'s
    /// `retry n`, else the file setting `RetryLimit`.
    fn reruns(&self, p: &Prepared, retry: Option<u32>) -> u64 {
        retry.map_or_else(
            || p.retry.unwrap_or(self.settings.lock(&self.rt).retries),
            u64::from,
        )
    }

    /// Returns whether a call of `p` makes another attempt after `attempts`, the last failing
    /// with `err`: a serialization failure, no command having run, within its reruns.
    fn reruns_after(
        &self,
        p: &Prepared,
        retry: Option<u32>,
        attempts: u32,
        err: &Error,
        commanded: bool,
    ) -> bool {
        let reruns =
            err.is_serialization() && !commanded && u64::from(attempts) <= self.reruns(p, retry);
        if let Some(t) = p.tally()
            && err.is_serialization()
        {
            t.conflicted(reruns);
        }
        reruns
    }

    /// Returns the principal a call runs for: `assert`, an end user or the anonymous
    /// principal, else the schema owner's service principal. Refuses a service principal with
    /// `Denied` and a value of another type as invalid.
    fn principal(&self, assert: Option<&Val>) -> Result<Val, Error> {
        let def = &self.schema().types[self.schema().principal.0 as usize];
        let service = self.schema().engine_ctors().service().index();
        let Some(v) = assert else {
            return Ok(Val::ctor(service, vec![Val::text(OWNER_ROLE)]));
        };
        let arity = match v {
            Val::Ctor(c, fields) => def
                .ctors()
                .get(*c as usize)
                .filter(|ctor| ctor.fields.len() == fields.len())
                .map(|_| *c),
            _ => None,
        };
        let principal = Ty::Data {
            def: self.schema().principal,
            args: Vec::new(),
            ctors: None,
        };
        match arity {
            Some(c) if c == service => Err(Error::rejected(RejectReason::Denied {
                detail: "a service principal is the role the handle acts as; it is never asserted"
                    .into(),
            })),
            Some(_) if value::valid(self.schema(), &principal, v) => Ok(v.clone()),
            Some(_) | None => Err(Error::invalid(
                "an asserted principal is a value of the schema's `Principal`",
            )),
        }
    }
}

/// Returns `t` in microseconds since 1970-01-01T00:00:00Z.
fn micros(t: SystemTime) -> i64 {
    let micros = |d: Duration| saturated(d.as_micros());
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => micros(d),
        Err(e) => -micros(e.duration()),
    }
}

/// Returns `given` with the registration of each live bundle at `now`, under the file settings
/// `s`, that a role registered by the command and `given` does not name.
fn commanded(
    given: &[Registration],
    stored: &bundle::Stored,
    now: i64,
    s: &Settings,
) -> Result<Vec<Registration>, OpenError> {
    let mut out = given.to_vec();
    for (name, text) in stored.commanded(now, s) {
        if given.iter().all(|r| r.name() != name) {
            out.push(Registration::bundle(text).map_err(corrupt)?);
        }
    }
    Ok(out)
}

/// Returns the hashes of `catalog`'s log that the registrations `regs` check against, every
/// version's read when there is one, failing as any catalog read of an open fails. A later read
/// fails as a registration's other catalog reads fail.
fn opened_hashes(catalog: &Catalog, regs: &[Registration]) -> Result<stated::Hashes, OpenError> {
    let hash = catalog.version_hash();
    if !regs.is_empty() {
        hash.read().map_err(corrupt)?;
    }
    let schema = catalog.compiled().shared_schema().clone();
    Ok(stated::Hashes::new(hash, move |e| {
        registered::catalog_error(&schema, e)
    }))
}

/// Refuse a log whose migrations at or below the file's version differ from the file's by
/// hash, naming the first that does.
fn diverged(catalog: &Catalog, log: &Log) -> Result<(), OpenError> {
    let hash = catalog.version_hash();
    for (m, shipped) in catalog.source().log().iter().zip(&log.migrations) {
        if m.text() != shipped && !same_hash(&hash, m, shipped)? {
            return Err(OpenError::Diverged {
                version: m.number(),
            });
        }
    }
    Ok(())
}

/// Returns whether `text`, applied where migration `m` of the log was, gives the hash `hash`
/// holds for `m`'s version; not when `text` does not parse, apply, build or resolve.
///
/// Fail as any catalog read of an open fails when `hash` cannot read a version's hash, and when
/// the migration model fails on `text`.
fn same_hash(hash: &catalog::VersionHash, m: &Logged, text: &str) -> Result<bool, OpenError> {
    let refused = |reason| OpenError::MigrationRefused {
        version: m.number(),
        reason,
    };
    let Ok(file) = parse_migration(text, ParseOptions::default()).ok() else {
        return Ok(false);
    };
    let source = match m.before().migrate(&file, text) {
        Ok(source) => source,
        Err(f) => {
            return catalog::model_fault(&f).map_or(Ok(false), |b| {
                Err(refused(Error::internal(Broken::Catalog(b))))
            });
        }
    };
    if source.schema().is_err() {
        return Ok(false);
    }
    let stored = |v: u64| -> Result<catalog::Hash, OpenError> {
        let h = hash.at(v).map_err(corrupt)?;
        Ok(h.expect("each version of the file's log has a hash"))
    };
    let Ok(shipped) = catalog::chained_last(stored(m.number() - 1)?, &source) else {
        return Ok(false);
    };
    Ok(shipped == stored(m.number())?)
}

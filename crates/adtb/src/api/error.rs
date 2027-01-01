use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use adtb_lang::schema::{Schema, Stage};
use adtb_lang::span::{Diag, DiagKind};
use adtb_lang::textual::{Form, PrintError, print};
use adtb_lang::types::{Base, KeyCtors, RelId, RelRef, Ty};

use crate::catalog::{relation_name, saturated};
use crate::exec::{self, Exceeded, Val};
use crate::mvcc::{Conflict, On};
use crate::runtime::Runtime;
use crate::write::{self, Reads, Rejection, Withheld};
use adtb_store::storage::{FILE_FORMAT, MarkFailure, Quarantine};

pub use crate::exec::Fault;

use super::cause::{Broken, Failure, internal};
use super::{Position, TxnId};

/// A failure the engine reports to a caller, as the prelude sum `Error` gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Retry { reason: RetryReason },
    Rejected { reason: RejectReason },
    Fatal { reason: FatalReason },
}

/// What a serialization failure is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConflictOn {
    /// The constructor relation `module::relation.Ctor` of a version or entry.
    Relation(String),
    /// The file's deployment facts, named `catalog`.
    Catalog,
}

impl ConflictOn {
    /// Returns the name `on` gives it.
    pub fn name(&self) -> &str {
        match self {
            ConflictOn::Relation(name) => name,
            ConflictOn::Catalog => "catalog",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RetryReason {
    /// `txn` names the caller's aborted transaction; `on` what the caller's own read or write
    /// on the conflicting edge is of.
    Serialization {
        txn: TxnId,
        on: ConflictOn,
    },
    SafePointTimeout {
        waited: Duration,
    },
    Overloaded {
        retry_after: Duration,
    },
    StreamIdle {
        limit: Duration,
    },
    FileChanged {
        path: String,
    },
    Fenced,
    ReplayConflict {
        waited: Duration,
    },
    /// The server refused or stopped the call as it shut down. Nothing of it was applied.
    Shutdown,
}

/// The report of a `Violated` error: the rows the violated constraint's query returns, of type
/// `row`, and its bytes, the ResultType of their type then the rows as a Rows body. Two reports
/// of one constraint are equal, and debug alike, when their rows are: the bytes follow from the
/// rows and the constraint.
#[derive(Clone)]
pub struct Report {
    rows: Vec<Val>,
    wire: Arc<Wire>,
}

/// The type of a report's rows and its bytes, the first `descriptor` of them its ResultType.
struct Wire {
    row: Ty,
    descriptor: usize,
    bytes: Vec<u8>,
}

impl Report {
    /// Returns the report of `rows`, of type `row`, whose bytes are `descriptor` and then `body`.
    pub(super) fn new(row: Ty, rows: Vec<Val>, descriptor: Vec<u8>, body: Vec<u8>) -> Report {
        Report {
            rows,
            wire: Arc::new(Wire {
                row,
                descriptor: descriptor.len(),
                bytes: [descriptor, body].concat(),
            }),
        }
    }

    pub fn rows(&self) -> &[Val] {
        &self.rows
    }

    /// Returns the type of the rows.
    pub(super) fn row(&self) -> &Ty {
        &self.wire.row
    }

    pub fn bytes(&self) -> &[u8] {
        &self.wire.bytes
    }

    /// Returns the report with every row withheld.
    pub(super) fn withheld(&self) -> Report {
        let w = &self.wire;
        let descriptor = w.bytes[..w.descriptor].to_vec();
        Report::new(w.row.clone(), Vec::new(), descriptor, vec![0])
    }

    /// Returns a report of `rows` with no bytes, equal to every report of those rows.
    #[cfg(any(test, feature = "testing"))]
    pub fn of_rows(rows: Vec<Val>) -> Report {
        Report::new(Ty::Unit, rows, Vec::new(), Vec::new())
    }
}

impl PartialEq for Report {
    fn eq(&self, other: &Report) -> bool {
        self.rows == other.rows
    }
}

impl Eq for Report {}

impl fmt::Debug for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(&self.rows).finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RejectReason {
    Violated {
        constraint: String,
        report: Report,
        redacted: i64,
    },
    /// `key` is the key in the textual syntax.
    KeyViolation {
        relation: String,
        key: String,
    },
    KeyChanged {
        relation: String,
    },
    NotOpen {
        ctor: String,
        stage: String,
    },
    UserError {
        message: String,
    },
    Faulted {
        fault: Fault,
    },
    Denied {
        detail: String,
    },
    Invalid {
        detail: String,
    },
    SchemaRefused {
        operator: String,
        detail: String,
    },
    Untranslatable {
        query: String,
        detail: String,
    },
    BadInput {
        source: String,
        line: i64,
        detail: String,
    },
    SchemaMismatch {
        detail: String,
    },
    Cancelled,
    Terminated,
    DeadlineExceeded,
    StatementLimit {
        limit: Limit,
    },
    TransactionExpired {
        limit: Duration,
        idle: bool,
    },
    TransactionBusy,
    MixedVersions,
    UnknownQuery,
    UnknownTransaction,
    UnknownBundle {
        bundle: String,
    },
    VersionMismatch {
        bundle: String,
        version: i64,
    },
    CatalogMismatch {
        bundle: String,
        catalog: i64,
    },
    Retired {
        bundle: String,
    },
    BundleExpired {
        bundle: String,
        query: String,
    },
    BundleStale {
        bundle: String,
        ctor: String,
    },
    BundleSuperseded {
        bundle: String,
    },
    DowngradeRefused {
        cause: String,
    },
    TooOld {
        oldest: Position,
    },
    HistoryUnavailable {
        oldest: Position,
    },
    PositionNotOnHistory {
        position: Position,
    },
    /// The database no longer lists the history of `position`.
    HistoryForgotten {
        position: Position,
    },
    WrongVersion {
        version: i64,
    },
    ReadOnlyReplica {
        primary: String,
    },
    RequestExpired,
    RequestReused,
    /// A request sent again committed at `position` and does not run again, and its reply is not
    /// returned, for `unreturned`.
    RequestCommitted {
        position: Position,
        unreturned: Unreturned,
    },
    AuthFailed,
    UnsupportedProtocol {
        min: String,
        max: String,
    },
    UnknownDatabase {
        database: String,
    },
    EditionLocked,
    UnknownEdition {
        edition: String,
    },
    MigrationInProgress,
    DumpDamaged {
        part: String,
    },
    BackupDamaged {
        part: String,
    },
    RestorePointUnavailable {
        oldest: Position,
        newest: Position,
    },
    Internal {
        what: String,
    },
    RowTooLarge {
        relation: String,
        ctor: String,
        size: i64,
        limit: i64,
    },
    Closed,
    KeyTooLarge {
        relation: String,
        ctor: String,
        index: String,
        size: i64,
        limit: i64,
    },
}

/// Why the reply of a request that committed is not returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unreturned {
    /// The role may not read it now: it lacks a right the call needs, or the text no longer checks,
    /// so nothing shows what it reads.
    NotPermitted,
    /// The type of a result is no longer the one the call takes, a registered call or one taking
    /// Arrow, or a text taking Arrow no longer checks, so nothing tells its type.
    Retyped,
    /// It holds a zoned date-time whose offset the zone rules now adopted do not give.
    ZoneRulesChanged,
    /// It is damaged: it does not decode by the types it holds.
    Damaged,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Limit {
    Time { after: Duration },
    Memory { bytes: i64 },
    Rounds { rounds: i64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FatalReason {
    Malformed { detail: String },
    Quarantined { what: String },
    MissingFunction { function: String },
    Storage { detail: String },
}

#[derive(Debug)]
pub enum OpenError {
    Locked { pid: Option<u32> },
    AlreadyOpen,
    NotFound,
    KeyRequired,
    WrongKey,
    FormatTooNew { written_by: String },
    FormatTooOld { format: u16 },
    Corrupt { detail: String },
    Diverged { version: u64 },
    MigrationRefused { version: u64, reason: Error },
    RegistrationRefused { bundle: String, reason: Error },
    HostFnMissing { name: String },
    HostFnMismatch { name: String },
    DowngradeRefused { cause: String },
    PastLimits { object: String },
    NotAdmitted { detail: String },
    Io(std::io::Error),
}

impl OpenError {
    /// Returns whether this refuses the program's log, host functions, bundles or a migration's
    /// schema, whatever damage the file holds.
    pub(super) fn refuses_the_program(&self) -> bool {
        matches!(
            self,
            OpenError::Diverged { .. }
                | OpenError::HostFnMissing { .. }
                | OpenError::HostFnMismatch { .. }
                | OpenError::DowngradeRefused { .. }
                | OpenError::RegistrationRefused { .. }
                | OpenError::MigrationRefused {
                    reason: Error::Rejected { .. },
                    ..
                }
        )
    }
}

impl Error {
    /// Returns the error, a violation whose report has more than `most` bytes with its rows
    /// withheld and counted in `redacted`.
    pub(super) fn within(mut self, most: usize) -> Error {
        if let Error::Rejected {
            reason: RejectReason::Violated {
                report, redacted, ..
            },
        } = &mut self
            && report.bytes().len() > most
        {
            *redacted = redacted.saturating_add(saturated(report.rows().len()));
            *report = report.withheld();
        }
        self
    }

    pub(super) fn rejected(reason: RejectReason) -> Error {
        Error::Rejected { reason }
    }

    pub(super) fn invalid(detail: impl fmt::Display) -> Error {
        Error::rejected(RejectReason::Invalid {
            detail: detail.to_string(),
        })
    }

    pub(super) fn malformed(detail: impl Into<String>) -> Error {
        Error::Fatal {
            reason: FatalReason::Malformed {
                detail: detail.into(),
            },
        }
    }

    /// Returns the refusal of a schema change blaming `operator`, or no operator when it is
    /// empty, with a line for each of `why`: what failed, then its cause.
    ///
    /// Returns an internal error when `why` holds no line or a blank cause.
    pub(super) fn schema_refused<W: fmt::Display>(
        operator: String,
        why: Vec<(W, String)>,
    ) -> Error {
        if why.is_empty() || why.iter().any(|(_, cause)| cause.trim().is_empty()) {
            return Error::internal(Broken::Unexplained(operator));
        }
        let lines: Vec<String> = why.iter().map(|(w, c)| format!("{w}{c}")).collect();
        Error::rejected(RejectReason::SchemaRefused {
            operator,
            detail: lines.join("\n"),
        })
    }

    /// Returns the refusal of `diag`, its detail the line and column in `src` where it is and
    /// its message.
    ///
    /// Preconditions: `diag`'s span is in `src`.
    pub(super) fn diagnostic(diag: Diag, src: &str) -> Error {
        Self::diagnosed(&diag.kind, diag.render(src))
    }

    /// Returns the refusal of `diags` by their messages alone, with no position.
    pub(super) fn diagnostics(diags: Vec<Diag>) -> Error {
        let kind = if diags.iter().any(|diag| diag.kind == DiagKind::Internal) {
            DiagKind::Internal
        } else if diags.iter().any(|diag| diag.kind == DiagKind::Denied) {
            DiagKind::Denied
        } else {
            DiagKind::Invalid
        };
        let detail: Vec<String> = diags.into_iter().map(|diag| diag.message).collect();
        Self::diagnosed(&kind, detail.join("\n"))
    }

    fn diagnosed(kind: &DiagKind, detail: String) -> Error {
        match kind {
            DiagKind::Invalid | DiagKind::PastLimits { .. } | DiagKind::Spent => {
                Self::invalid(detail)
            }
            DiagKind::Denied => Self::rejected(RejectReason::Denied { detail }),
            DiagKind::Internal => Self::internal(Broken::Diagnosed(detail)),
            DiagKind::Poisoned => Self::internal(Broken::Diagnosed(
                "a name a refused operator poisoned reached a report".to_string(),
            )),
        }
    }

    pub(super) fn closed() -> Error {
        Error::rejected(RejectReason::Closed)
    }

    pub fn is_serialization(&self) -> bool {
        matches!(
            self,
            Error::Retry {
                reason: RetryReason::Serialization { .. }
            }
        )
    }

    /// Returns the `KeyViolation` of two rows of `relation` with `key`, of a database of `schema`.
    pub(super) fn key_violation(schema: &Schema, relation: RelId, key: &Val) -> Error {
        let key = Withheld::key(relation, key.clone());
        Error::refused(schema, Rejection::KeyViolation { relation, key }, |_| {
            Ok(true)
        })
    }

    /// Returns the client error of write-path failure `e` of database `db`, met by transaction
    /// `txn` of a database of `schema`, showing no value of a row.
    pub(super) fn of_write<R: Runtime>(
        db: &write::Database<R>,
        schema: &Schema,
        txn: TxnId,
        e: write::Mapped,
    ) -> Error {
        let names = |objects: &BTreeMap<_, _>| db.quarantined_names(objects);
        Error::of_mapped(schema, txn, e, names, |heap| db.relation_of(heap))
    }

    /// Returns the client error of `r`, a statement's refusal by a database of `schema`, showing
    /// the values of rows that `may` shows by what reads them.
    pub(super) fn refused(
        schema: &Schema,
        r: Rejection,
        may: impl FnMut(&Reads) -> Result<bool, Error>,
    ) -> Error {
        rejection(schema, r, may).map_or_else(|e| e, Error::rejected)
    }

    /// Returns the client error of write-path failure `e`, met by transaction `txn` of a
    /// database of `schema`, each quarantined object named by `names` and each heap's relation
    /// and constructor position given by `relation`.
    fn of_mapped(
        schema: &Schema,
        txn: TxnId,
        e: write::Mapped,
        names: impl FnOnce(&BTreeMap<Quarantine, Option<MarkFailure>>) -> String,
        relation: impl FnOnce(u32) -> Option<(RelId, u32)>,
    ) -> Error {
        Error::of_unmapped(schema, txn, e.into_error(), names, relation)
    }

    /// Returns the client error of write-path failure `e` as [`Error::of_mapped`] does, for a
    /// caller that holds no database whose damage it could map.
    pub(super) fn of_unmapped(
        schema: &Schema,
        txn: TxnId,
        e: write::Error,
        names: impl FnOnce(&BTreeMap<Quarantine, Option<MarkFailure>>) -> String,
        relation: impl FnOnce(u32) -> Option<(RelId, u32)>,
    ) -> Error {
        match e {
            write::Error::Rejected(r) => Error::refused(schema, r, |_| Ok(false)),
            write::Error::Denied(detail) => Error::rejected(RejectReason::Denied { detail }),
            write::Error::Spent(spent) => Error::invalid(spent),
            write::Error::Quarantined { objects, .. } => Error::Fatal {
                reason: FatalReason::Quarantined {
                    what: names(&objects),
                },
            },
            write::Error::Closed | write::Error::Transactions(crate::mvcc::Error::Closed) => {
                Error::closed()
            }
            write::Error::Transactions(e) => Error::storage(Failure::Transactions(e)),
            write::Error::Unarmed(why) => Error::storage(Failure::Unarmed(why)),
            write::Error::Unread(adtb_store::storage::Unread::Page(e)) => {
                Error::storage(Failure::Page(e))
            }
            write::Error::Unread(adtb_store::storage::Unread::Log(unread)) => {
                Error::storage(Failure::Log(unread))
            }
            write::Error::Corrupt(r) => Error::storage(Failure::Write(r)),
            write::Error::SequenceExhausted => {
                Error::invalid("the generated counter exhausted its integer range")
            }
            write::Error::Internal(b) => Error::internal(Broken::Write(*b)),
            write::Error::Exec(e) => Error::of_exec(txn, e, |on| named(schema, relation, on)),
            write::Error::Serialization { txn, conflict } => {
                Error::serialization(TxnId::from_raw(txn), &conflict, |on| {
                    named(schema, relation, on)
                })
            }
            write::Error::Blocked { .. } => Error::of_exec(txn, exec::Error::Overloaded, |on| {
                named(schema, relation, on)
            }),
            write::Error::Unscanned {
                source,
                line,
                detail,
            } => Error::rejected(RejectReason::BadInput {
                source,
                line,
                detail,
            }),
            write::Error::FileChanged(path) => Error::Retry {
                reason: RetryReason::FileChanged { path },
            },
            write::Error::Refused(why) => Error::schema_refused(
                String::new(),
                why.into_iter()
                    .map(|(c, d)| (format!("constraint {c} is not admitted: "), d))
                    .collect(),
            ),
        }
    }

    /// Returns the serialization failure `f` of transaction `txn` of a database whose heaps'
    /// constructor relations and kept rows' relations `relation` names.
    fn serialization(
        txn: TxnId,
        f: &Conflict,
        relation: impl FnOnce(On) -> Option<String>,
    ) -> Error {
        let on = match f.on() {
            On::Deployment => Ok(ConflictOn::Catalog),
            on @ (On::Heap(_) | On::Kept(_)) => relation(on).map(ConflictOn::Relation).ok_or(on),
        };
        match on {
            Ok(on) => Error::Retry {
                reason: RetryReason::Serialization { txn, on },
            },
            Err(missed) => Error::internal(Broken::Unnamed(missed)),
        }
    }

    /// Returns the client error of executor failure `e`, met by transaction `txn` of a database
    /// whose heaps' constructor relations and kept rows' relations `relation` names.
    pub(super) fn of_exec(
        txn: TxnId,
        e: exec::Error,
        relation: impl FnOnce(On) -> Option<String>,
    ) -> Error {
        match e {
            exec::Error::Fault(fault) => Error::rejected(RejectReason::Faulted { fault }),
            exec::Error::StatementLimit(x) => Error::rejected(RejectReason::StatementLimit {
                limit: match x {
                    Exceeded::Memory { limit } | Exceeded::Spill { grant: limit, .. } => {
                        Limit::Memory {
                            bytes: saturated(limit),
                        }
                    }
                    Exceeded::Rounds { limit } => Limit::Rounds {
                        rounds: saturated(limit),
                    },
                    Exceeded::Time { after } => Limit::Time { after },
                },
            }),
            exec::Error::Serialization(f) => Error::serialization(txn, &f, relation),
            exec::Error::Page(p) => Error::storage(Failure::Page(p)),
            exec::Error::OrphanEntry(index) => Error::storage(Failure::OrphanEntry(index)),
            exec::Error::Spill(io) => Error::storage(Failure::Spill(io)),
            exec::Error::Corrupt(r) => Error::storage(Failure::Exec(r)),
            exec::Error::Unsupported(what) => Error::unsupported(&what),
            exec::Error::Spent(spent) => Error::invalid(spent),
            exec::Error::NoCaller => Error::unsupported("`caller` in a statement"),
            exec::Error::Rejected {
                source,
                line,
                detail,
            } => Error::rejected(RejectReason::BadInput {
                source,
                line,
                detail,
            }),
            exec::Error::Cancelled => Error::rejected(RejectReason::Cancelled),
            exec::Error::Overloaded => Error::Retry {
                reason: RetryReason::Overloaded {
                    retry_after: Duration::ZERO,
                },
            },
            exec::Error::DeadlineExceeded => Error::rejected(RejectReason::DeadlineExceeded),
            exec::Error::TransactionExpired(limit) => {
                Error::rejected(RejectReason::TransactionExpired { limit, idle: false })
            }
            exec::Error::MissingFunction(function) => Error::Fatal {
                reason: FatalReason::MissingFunction { function },
            },
            exec::Error::OtherVersion(name) => {
                Error::internal(Broken::Exec(exec::Broken::OtherVersion(name)))
            }
            exec::Error::Internal(b) => Error::internal(Broken::Exec(*b)),
            exec::Error::HistoryUnavailable { oldest } => {
                Error::rejected(RejectReason::HistoryUnavailable {
                    oldest: oldest.into(),
                })
            }
            exec::Error::OffHistory { at, forgotten } => Error::off_history(at, forgotten),
            exec::Error::WrongVersion { version } => Error::rejected(RejectReason::WrongVersion {
                version: saturated(version),
            }),
        }
    }

    /// Returns the refusal of `at`, a position on no history of the database, or, when
    /// `forgotten`, on one it no longer lists.
    pub(super) fn off_history(at: adtb_store::storage::Position, forgotten: bool) -> Error {
        let position = at.into();
        Error::rejected(if forgotten {
            RejectReason::HistoryForgotten { position }
        } else {
            RejectReason::PositionNotOnHistory { position }
        })
    }

    fn unsupported(what: &str) -> Error {
        Error::invalid(format!("{what} does not run in this engine yet"))
    }
}

struct Dur(Duration);

impl fmt::Display for Dur {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let micros = saturated(self.0.as_micros());
        let text = print(&Val::Duration(micros), &Form::Base(Base::Duration));
        f.write_str(&text.map_err(|_| fmt::Error)?)
    }
}

impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.stored().fmt(f)
    }
}

/// Write the error as messages for a person, one per line, without the sum's syntax.
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Retry { reason } => write!(f, "{reason}; retry"),
            Error::Rejected { reason } => write!(f, "{reason}"),
            Error::Fatal { reason } => write!(f, "fatal: {reason}"),
        }
    }
}

impl std::error::Error for Error {}

impl fmt::Display for RetryReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RetryReason::Serialization { txn, on } => write!(
                f,
                "transaction {} conflicts with a concurrent transaction on `{}`",
                txn.get(),
                on.name()
            ),
            RetryReason::SafePointTimeout { waited } => {
                write!(f, "no safe point was reached in {}", Dur(*waited))
            }
            RetryReason::Overloaded { retry_after } => {
                write!(f, "the engine is overloaded for {}", Dur(*retry_after))
            }
            RetryReason::StreamIdle { limit } => {
                write!(f, "the result stream was idle for over {}", Dur(*limit))
            }
            RetryReason::FileChanged { path } => write!(f, "file {path} changed while it was read"),
            RetryReason::Fenced => f.write_str("this node is fenced"),
            RetryReason::ReplayConflict { waited } => {
                write!(f, "replay conflicted with the call after {}", Dur(*waited))
            }
            RetryReason::Shutdown => f.write_str("the server is shutting down"),
        }
    }
}

impl fmt::Display for RejectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use RejectReason as R;
        match self {
            R::Violated {
                constraint,
                report,
                redacted,
            } => {
                let rows = report.rows().len() + usize::try_from(*redacted).unwrap_or(0);
                let s = if rows == 1 { "" } else { "s" };
                write!(f, "constraint `{constraint}` is violated by {rows} row{s}")
            }
            R::KeyViolation { relation, key } => {
                write!(f, "`{relation}` would hold two rows with key `{key}`")
            }
            R::KeyChanged { relation } => {
                write!(f, "a write changes the key of a row of `{relation}`")
            }
            R::NotOpen { ctor, stage } => {
                write!(f, "constructor `{ctor}` is {stage}, not open for writes")
            }
            R::UserError { message } => f.write_str(message),
            R::Faulted { fault } => write!(f, "fault `{}`", fault.name()),
            R::Denied { detail } => write!(f, "denied: {detail}"),
            R::Invalid { detail } => f.write_str(detail),
            R::SchemaRefused { operator, detail } if operator.is_empty() => f.write_str(detail),
            R::SchemaRefused { operator, detail } => {
                let lines = detail.lines().map(|l| format!("`{operator}`: {l}"));
                f.write_str(&lines.collect::<Vec<_>>().join("\n"))
            }
            R::Untranslatable { query, detail } => {
                write!(f, "query `{query}` cannot be translated: {detail}")
            }
            R::BadInput {
                source,
                line,
                detail,
            } => write!(f, "{source}:{line}: {detail}"),
            R::SchemaMismatch { detail } => write!(f, "schema mismatch: {detail}"),
            R::Cancelled => f.write_str("the call was cancelled"),
            R::Terminated => f.write_str("the session was terminated"),
            R::DeadlineExceeded => f.write_str("the call's deadline passed"),
            R::StatementLimit { limit } => write!(f, "the statement exceeded its {limit}"),
            R::TransactionExpired { limit, idle: true } => {
                write!(f, "the transaction was idle for over {}", Dur(*limit))
            }
            R::TransactionExpired { limit, idle: false } => {
                write!(f, "the transaction ran for over {}", Dur(*limit))
            }
            R::TransactionBusy => f.write_str("the transaction is running another call"),
            R::MixedVersions => f.write_str("the transaction mixes schema versions"),
            R::UnknownQuery => f.write_str("no such query"),
            R::UnknownTransaction => f.write_str("no such transaction"),
            R::UnknownBundle { bundle } => write!(f, "no bundle `{bundle}`"),
            R::VersionMismatch { bundle, version } => {
                write!(f, "bundle `{bundle}` does not match version {version}")
            }
            R::CatalogMismatch { bundle, catalog } => {
                write!(f, "bundle `{bundle}` does not match catalog {catalog}")
            }
            R::Retired { bundle } => write!(f, "bundle `{bundle}` is retired"),
            R::BundleExpired { bundle, query } if query.is_empty() => {
                write!(f, "the lease of bundle `{bundle}` expired")
            }
            R::BundleExpired { bundle, query } => {
                write!(f, "the lease of bundle `{bundle}` expired before `{query}`")
            }
            R::BundleStale { bundle, ctor } => {
                write!(f, "bundle `{bundle}` is pinned before a change to `{ctor}`")
            }
            R::BundleSuperseded { bundle } => write!(f, "bundle `{bundle}` is superseded"),
            R::DowngradeRefused { cause } => write!(f, "downgrade refused: {cause}"),
            R::TooOld { oldest } => write!(f, "the position is older than {oldest}"),
            R::HistoryUnavailable { oldest } => write!(f, "no history is kept before {oldest}"),
            R::PositionNotOnHistory { position } => {
                write!(f, "position {position} is not on this database's history")
            }
            R::HistoryForgotten { position } => write!(
                f,
                "this database no longer lists the history of position {position}: read it again"
            ),
            R::WrongVersion { version } => write!(f, "the database is at version {version}"),
            R::ReadOnlyReplica { primary } => {
                write!(f, "this replica is read-only; write to {primary}")
            }
            R::RequestExpired => f.write_str("the request expired"),
            R::RequestReused => f.write_str("the request number was reused"),
            R::RequestCommitted {
                position,
                unreturned,
            } => write!(
                f,
                "the request committed at {position} and does not run again, and its reply is not returned: {unreturned}"
            ),
            R::AuthFailed => f.write_str("authentication failed"),
            R::UnsupportedProtocol { min, max } => {
                write!(f, "the protocol must be from {min} to {max}")
            }
            R::UnknownDatabase { database } => write!(f, "no database `{database}`"),
            R::EditionLocked => f.write_str("the edition is locked"),
            R::UnknownEdition { edition } => write!(f, "no edition `{edition}`"),
            R::MigrationInProgress => f.write_str("a migration is in progress"),
            R::DumpDamaged { part } => write!(f, "the dump's part `{part}` is damaged"),
            R::BackupDamaged { part } => write!(f, "the backup's part `{part}` is damaged"),
            R::RestorePointUnavailable { oldest, newest } => {
                write!(
                    f,
                    "the source reaches only points from {oldest} to {newest}"
                )
            }
            R::Internal { what } => write!(f, "internal error: {what}"),
            R::RowTooLarge {
                relation,
                ctor,
                size,
                limit,
            } => write!(
                f,
                "a row of `{relation}.{ctor}` takes {size} bytes, over the limit of {limit}"
            ),
            R::Closed => f.write_str("the database is closed"),
            R::KeyTooLarge {
                relation,
                ctor,
                index,
                size,
                limit,
            } => write!(
                f,
                "index `{relation}.{index}` for `{ctor}` needs a key payload of {size} bytes, over the limit of {limit}"
            ),
        }
    }
}

impl fmt::Display for Unreturned {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Unreturned::NotPermitted => "its role may not read it now",
            Unreturned::Retyped => "the type of its result has changed",
            Unreturned::ZoneRulesChanged => {
                "it holds a zoned date-time whose offset the adopted zone rules have changed"
            }
            Unreturned::Damaged => "its record is damaged",
        })
    }
}

impl fmt::Display for Limit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Limit::Time { after } => write!(f, "time limit of {}", Dur(*after)),
            Limit::Memory { bytes } => write!(f, "memory limit of {bytes} bytes"),
            Limit::Rounds { rounds } => write!(f, "limit of {rounds} fixpoint rounds"),
        }
    }
}

impl fmt::Display for FatalReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FatalReason::Malformed { detail } => write!(f, "malformed: {detail}"),
            FatalReason::Quarantined { what } => write!(f, "{what} is quarantined"),
            FatalReason::MissingFunction { function } => {
                write!(f, "host function `{function}` is missing")
            }
            FatalReason::Storage { detail } => write!(f, "storage failure: {detail}"),
        }
    }
}

/// Write `head`, then `body` after a colon when it is one line, or indented below when it is
/// several.
fn headed(f: &mut fmt::Formatter<'_>, head: &str, body: &dyn fmt::Display) -> fmt::Result {
    let body = body.to_string();
    if !body.contains('\n') {
        return write!(f, "{head}: {body}");
    }
    write!(f, "{head}:")?;
    body.lines().try_for_each(|l| write!(f, "\n  {l}"))
}

/// Display of a variant that carries an error includes that error's text, so `source` returns
/// what lies below the carried error and never the carried error itself.
impl std::error::Error for OpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            OpenError::MigrationRefused { reason, .. }
            | OpenError::RegistrationRefused { reason, .. } => std::error::Error::source(reason),
            OpenError::Io(e) => e.source(),
            OpenError::Locked { .. }
            | OpenError::AlreadyOpen
            | OpenError::NotFound
            | OpenError::KeyRequired
            | OpenError::WrongKey
            | OpenError::FormatTooNew { .. }
            | OpenError::FormatTooOld { .. }
            | OpenError::Corrupt { .. }
            | OpenError::Diverged { .. }
            | OpenError::HostFnMissing { .. }
            | OpenError::HostFnMismatch { .. }
            | OpenError::DowngradeRefused { .. }
            | OpenError::PastLimits { .. }
            | OpenError::NotAdmitted { .. } => None,
        }
    }
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpenError::Locked { pid: Some(pid) } => {
                write!(f, "the file is locked by process {pid}")
            }
            OpenError::Locked { pid: None } => f.write_str("the file is locked by another process"),
            OpenError::AlreadyOpen => f.write_str("the file is already open in this process"),
            OpenError::NotFound => f.write_str("the file does not exist"),
            OpenError::KeyRequired => f.write_str("the file is encrypted and needs a key"),
            OpenError::WrongKey => f.write_str("the key does not decrypt the file"),
            OpenError::FormatTooNew { written_by } => {
                write!(f, "the file was written by the newer {written_by}")
            }
            OpenError::FormatTooOld { format } => write!(
                f,
                "the file is of format {format} and this release opens format {FILE_FORMAT}: the build \
                 that wrote it opens it"
            ),
            OpenError::Corrupt { detail } => write!(f, "the file is corrupt: {detail}"),
            OpenError::Diverged { version } => {
                write!(f, "the file's migration {version} differs from the log's")
            }
            OpenError::MigrationRefused { version, reason } => {
                headed(f, &format!("migration {version} is refused"), reason)
            }
            OpenError::RegistrationRefused { bundle, reason } => {
                headed(f, &format!("bundle {bundle} is refused"), reason)
            }
            OpenError::HostFnMissing { name } => write!(f, "host function {name} is not bound"),
            OpenError::HostFnMismatch { name } => {
                write!(f, "host function {name} is bound at another type")
            }
            OpenError::DowngradeRefused { cause } => write!(f, "downgrade refused: {cause}"),
            OpenError::PastLimits { object } => {
                write!(f, "{object} expands past this build's limits")
            }
            OpenError::NotAdmitted { detail } => {
                write!(f, "{detail}\n{}", crate::catalog::UNJUDGED)
            }
            OpenError::Io(e) => write!(f, "{e}"),
        }
    }
}

/// Returns the qualified name of what `on` is of in a database of `schema`, each heap's relation
/// and constructor position given by `relation`.
fn named(
    schema: &Schema,
    relation: impl FnOnce(u32) -> Option<(RelId, u32)>,
    on: On,
) -> Option<String> {
    match on {
        On::Heap(heap) => relation(heap).map(|(rel, ctor)| {
            let r = schema.relation(rel);
            let name = &schema.ty(r.elem_def).ctors()[ctor as usize].name;
            format!("{}.{name}", relation_name(schema, rel))
        }),
        On::Kept(id) => schema
            .ids()
            .relation_ids()
            .find(|(_, c)| i64::try_from(c.raw()) == Ok(id))
            .map(|(rel, _)| relation_name(schema, rel)),
        On::Deployment => None,
    }
}

fn rejection(
    schema: &Schema,
    r: Rejection,
    may: impl FnMut(&Reads) -> Result<bool, Error>,
) -> Result<RejectReason, Error> {
    Ok(match r {
        Rejection::Violated {
            constraint,
            row,
            report,
        } => {
            let (rows, redacted) = report.shown(may)?;
            let rows = rows.into_iter().collect();
            super::error_value::violated(schema, constraint, &row, rows, saturated(redacted))
        }
        Rejection::KeyViolation { relation, key } => {
            let (shown, _) = key.shown(may)?;
            let least = shown.first();
            match least.map_or(Ok(String::new()), |key| print_key(schema, relation, key)) {
                Ok(key) => RejectReason::KeyViolation {
                    relation: relation_name(schema, relation),
                    key,
                },
                Err(e) => internal(Broken::UnprintableKey(e)),
            }
        }
        Rejection::KeyChanged { relation } => RejectReason::KeyChanged {
            relation: relation_name(schema, relation),
        },
        Rejection::NotOpen { ctor, stage } => RejectReason::NotOpen {
            ctor,
            stage: match stage {
                Stage::Declared => "Declared",
                Stage::Enabled => "Enabled",
                Stage::Deprecated => "Deprecated",
            }
            .to_owned(),
        },
        Rejection::UserError { message } => RejectReason::UserError { message },
        Rejection::Invalid { detail } => RejectReason::Invalid { detail },
        Rejection::KeyTooLarge {
            relation,
            ctor,
            index,
            size,
            limit,
        } => RejectReason::KeyTooLarge {
            relation: relation_name(schema, relation),
            ctor: schema.ty(schema.relation(relation).elem_def).ctors()[ctor as usize]
                .name
                .clone(),
            index,
            size: saturated(size),
            limit: saturated(limit),
        },
        Rejection::RowTooLarge {
            relation,
            ctor,
            size,
            limit,
        } => RejectReason::RowTooLarge {
            relation: relation_name(schema, relation),
            ctor: schema.ty(schema.relation(relation).elem_def).ctors()[ctor as usize]
                .name
                .clone(),
            size: saturated(size),
            limit: saturated(limit),
        },
    })
}

/// Returns the form of a key of `rel`, one of `schema`.
pub(super) fn key_form(schema: &Schema, rel: RelId) -> Form {
    let rel = RelRef::Declared(rel);
    let ctors = KeyCtors::All;
    Form::of(schema, &Ty::Key { rel, ctors })
}

/// Returns `key`, a key of `rel`, one of `schema`, in the textual syntax.
pub(super) fn print_key(schema: &Schema, rel: RelId, key: &Val) -> Result<String, PrintError> {
    print(key, &key_form(schema, rel))
}

#[cfg(test)]
#[path = "tests/error_class.rs"]
mod class_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{catalog, heap};

    fn storage(detail: &str) -> Error {
        Error::Fatal {
            reason: FatalReason::Storage {
                detail: detail.into(),
            },
        }
    }

    #[test]
    fn a_damaged_page_met_writing_catalog_rows_is_a_storage_failure() {
        let schema = catalog::engine_schema();
        let damaged = adtb_store::storage::PageError {
            pid: adtb_store::storage::Pid::from_raw(3),
            damage: adtb_store::storage::Damage::Unreadable,
        };
        let client = |e: catalog::Error| {
            let mapped = write::Mapped::unmapped_for_test(e.into());
            Error::of_mapped(
                &schema,
                TxnId::from_raw(7),
                mapped,
                |_: &BTreeMap<_, _>| String::new(),
                |_| None,
            )
        };
        for e in [
            catalog::Error::Page(damaged),
            catalog::Error::Heap(heap::Error::Page(damaged)),
            catalog::Error::Index(crate::btree::Error::Page(damaged)),
        ] {
            assert_eq!(storage("page 3 is unreadable"), client(e.clone()), "{e:?}");
        }
        let too_large = heap::Error::TooLarge {
            len: 9000,
            limit: 8000,
        };
        assert_eq!(
            Error::rejected(RejectReason::Internal {
                what: "a heap writes every row its admission passed, found 9000 bytes against the limit of 8000".into()
            }),
            client(catalog::Error::Heap(too_large))
        );
    }

    #[test]
    fn damage_decoded_in_a_catalog_error_is_a_storage_failure_and_a_long_entry_is_internal() {
        use crate::btree;
        let schema = catalog::engine_schema();
        let client = |e: catalog::Error| {
            let mapped = write::Mapped::unmapped_for_test(e.into());
            Error::of_mapped(
                &schema,
                TxnId::from_raw(7),
                mapped,
                |_: &BTreeMap<_, _>| String::new(),
                |_| None,
            )
        };
        let malformed =
            btree::Error::Rot(btree::Rot::Malformed(adtb_store::storage::Pid::from_raw(3)));
        assert_eq!(
            storage("page 3 is not a node of its tree"),
            client(catalog::Error::Index(malformed))
        );
        assert_eq!(
            storage("registration origin 7"),
            client(catalog::Error::Corrupt(catalog::Rot::Origin(7)))
        );
        assert_eq!(
            storage("the stored catalog has no root for index 7"),
            client(catalog::Error::Missing("index 7".into()))
        );
        assert_eq!(
            Error::rejected(RejectReason::Internal {
                what: "an entry of 9000 bytes is longer than the 4000 a page holds".into()
            }),
            client(catalog::Error::Index(btree::Error::TooLong {
                len: 9000,
                max: 4000
            }))
        );
    }

    #[test]
    fn an_error_displays_one_message_per_line_without_the_sums_syntax() {
        let refused = |operator: &str| {
            Error::rejected(RejectReason::SchemaRefused {
                operator: operator.into(),
                detail: "no type `Int`\nno type `P`".into(),
            })
        };
        assert_eq!("no type `Int`\nno type `P`", refused("").to_string());
        assert_eq!(
            "`add type P`: no type `Int`\n`add type P`: no type `P`",
            refused("add type P").to_string()
        );
        let violated = Error::rejected(RejectReason::Violated {
            constraint: "app::users.unique(email)".into(),
            report: Report::of_rows(vec![Val::Int(1)]),
            redacted: 0,
        });
        assert_eq!(
            "constraint `app::users.unique(email)` is violated by 1 row",
            violated.to_string()
        );
        let limit = Error::rejected(RejectReason::StatementLimit {
            limit: Limit::Time {
                after: Duration::from_millis(1500),
            },
        });
        assert_eq!(
            "the statement exceeded its time limit of 1500ms",
            limit.to_string()
        );
        let retry = Error::Retry {
            reason: RetryReason::Serialization {
                txn: TxnId::from_raw(7),
                on: ConflictOn::Catalog,
            },
        };
        assert_eq!(
            "transaction 7 conflicts with a concurrent transaction on `catalog`; retry",
            retry.to_string()
        );
    }

    #[test]
    fn a_refused_migration_names_its_version_then_each_message() {
        let open = |detail: &str| OpenError::MigrationRefused {
            version: 1,
            reason: Error::rejected(RejectReason::SchemaRefused {
                operator: String::new(),
                detail: detail.into(),
            }),
        };
        assert_eq!(
            "migration 1 is refused: no type `Int`",
            open("no type `Int`").to_string()
        );
        assert_eq!(
            "migration 1 is refused:\n  no type `Int`\n  no type `P`",
            open("no type `Int`\nno type `P`").to_string()
        );
    }

    #[test]
    fn open_error_display_carries_the_error_it_wraps_and_source_what_lies_below() {
        #[derive(Debug)]
        struct Outer(std::io::Error);
        impl fmt::Display for Outer {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("outer")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let io = || {
            let below = std::io::Error::other("below");
            OpenError::Io(std::io::Error::other(Outer(below)))
        };
        let refused = OpenError::MigrationRefused {
            version: 1,
            reason: storage("disk"),
        };
        assert_eq!(
            "migration 1 is refused: fatal: storage failure: disk",
            refused.to_string()
        );
        assert!(std::error::Error::source(&refused).is_none());
        let compacting = crate::api::CompactError::Open(io());
        let verifying = crate::api::VerifyFileError::Open(io());
        let wrapping: [&dyn std::error::Error; 3] = [&io(), &compacting, &verifying];
        for e in wrapping {
            assert_eq!("outer", e.to_string());
            let source = e.source().map(ToString::to_string);
            assert_eq!(Some("below".to_string()), source, "{e:?}");
        }
        let boxed: Box<dyn std::error::Error> = Box::new(storage("disk"));
        assert_eq!("fatal: storage failure: disk", boxed.to_string());
    }
}

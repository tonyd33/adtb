use std::fmt;

use adtb_lang::kernel::Invalid;
use adtb_lang::norm;
use adtb_lang::permission;
use adtb_lang::span::FileDiag;
use adtb_lang::textual::PrintError;
use adtb_lang::types::Ty;

use crate::catalog::{self, KeptField, KeptRow};
use crate::exec;
use crate::runtime::{FatalIo, IoError};
use crate::{mvcc, write};
use adtb_store::storage;

use super::bundle::BadRow;
use super::error::{Error, FatalReason, OpenError, RejectReason};
use super::wire::{Unencoded, Unwired};

/// A guarantee of the engine that did not hold, made into the text of `RejectReason::Internal`.
#[derive(Debug)]
pub(super) enum Broken {
    Write(write::Broken),
    Exec(exec::Broken),
    Catalog(catalog::Broken),
    UnprintableKey(PrintError),
    NoRows,
    AdhocNoRequirements(permission::Error),
    NoRequirements(permission::Error),
    CallNotNormal(norm::Error),
    /// A registered call's translation to a later version breaks the kernel's invariants.
    TranslationNotNormal(norm::Error),
    CallNotOneItem,
    /// A term of a checked registered call breaks the kernel's invariants.
    CallIllTyped(Invalid),
    /// The checker refuses a text for a guarantee of its own or of the normaliser that does
    /// not hold.
    Diagnosed(String),
    UnresolvedGrant {
        privilege: String,
    },
    NoRole {
        id: i64,
        owned: String,
    },
    HostCode(Vec<FileDiag>),
    /// A result of this type with a column of no batch type or no wire type, or whose batch
    /// columns are not its Arrow columns, in order.
    NoColumns(Ty),
    /// Values with no wire encoding, and why.
    NoWire(Unwired, Unencoded),
    /// A serialization failure on a heap or kept rows that no relation of the schema holds.
    Unnamed(mvcc::On),
    /// A conflict met by a registration's catalog reads.
    RegistrationConflict(mvcc::Conflict),
    /// A schema change refused with no reason, blaming the operator of this text, if any.
    Unexplained(String),
}

impl fmt::Display for Broken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Broken::Write(b) => write!(f, "{b}"),
            Broken::Exec(e) => write!(f, "{e}"),
            Broken::Catalog(e) => write!(f, "{e}"),
            Broken::UnprintableKey(e) => f.write_str(&e.message),
            Broken::NoRows => f.write_str("a command returns its rows"),
            Broken::AdhocNoRequirements(e) => {
                write!(f, "checked ad hoc text has no requirements: {e:?}")
            }
            Broken::NoRequirements(e) => {
                write!(f, "a checked registered call has no requirements: {e:?}")
            }
            Broken::CallNotNormal(e) => {
                write!(f, "a checked registered call has no normal form: {e:?}")
            }
            Broken::TranslationNotNormal(e) => {
                write!(
                    f,
                    "a registered call's translation has no normal form: {e:?}"
                )
            }
            Broken::CallNotOneItem => {
                f.write_str("a checked registered call has no normal form: a call is one item")
            }
            Broken::CallIllTyped(e) => write!(
                f,
                "a checked registered call's kernel term {:?} keeps the kernel's invariants: {}",
                e.at(),
                e.reason()
            ),
            Broken::Diagnosed(m) => write!(f, "the checker keeps its own guarantees: {m}"),
            Broken::UnresolvedGrant { privilege } => {
                write!(f, "a resolved `{privilege}` names an object of the schema")
            }
            Broken::NoRole { id, owned } => write!(f, "no role has id {id}, which owns {owned}"),
            Broken::HostCode(ds) => write!(f, "{ds:?}"),
            Broken::NoColumns(ty) => {
                write!(
                    f,
                    "a result of type {ty:?} has no batch columns that are its Arrow columns"
                )
            }
            Broken::NoWire(Unwired::Argument(what), why) => {
                write!(f, "{what} has no wire encoding: {why}")
            }
            Broken::NoWire(Unwired::Report(c), why) => {
                write!(f, "the report of `{c}` has no wire encoding: {why}")
            }
            Broken::NoWire(Unwired::Result(ty), why) => {
                write!(f, "a result of type {ty:?} has no wire encoding: {why}")
            }
            Broken::NoWire(Unwired::Recorded(ty), why) => {
                write!(f, "a recorded result is not read as type {ty:?}: {why}")
            }
            Broken::Unnamed(on) => {
                write!(
                    f,
                    "a serialization failure on {on:?}, which no relation holds"
                )
            }
            Broken::RegistrationConflict(c) => {
                write!(f, "a registration's catalog read met the conflict {c:?}")
            }
            Broken::Unexplained(op) => write!(f, "a schema refusal blaming {op:?} gives a reason"),
        }
    }
}

/// A failure of the file or the transactions layer, made into the text of `FatalReason::Storage`.
#[derive(Debug)]
pub(super) enum Failure {
    /// A page that cannot be handed out, its damage mapped to no mark.
    Page(storage::PageError),
    /// A read of the log the device failed.
    Log(storage::LogUnread),
    Transactions(mvcc::Error),
    /// The open could not arm the read-in gate.
    Unarmed(storage::Unarmed),
    /// A stored structure a statement reads does not decode.
    Write(write::Rot),
    /// A stored structure or spill file a plan reads does not decode.
    Exec(exec::Rot),
    /// An entry of this index names no version.
    OrphanEntry(u32),
    /// The call's spill file could not be made, written or read.
    Spill(IoError),
    /// A file of a backup, dump or restore, by its path, failed with this error.
    File {
        path: String,
        error: IoError,
    },
    /// The open of a file a backup proves or a restore builds, by its path, failed with this
    /// error.
    Open {
        path: String,
        error: std::io::Error,
    },
    /// The file a restore built, by its path, refused its open.
    Aside {
        path: String,
        refused: OpenError,
    },
    /// The fatal I/O failure that stopped the database.
    Stopped(FatalIo),
    /// The database's file did not open after a compaction's switch, as stated.
    Lost(String),
    /// The database's file, read or opened again by `apply migrations`, failed with this error.
    Reopen(OpenError),
    /// The working directory the export roots resolve against could not be read.
    Unresolved(adtb_file::Unresolved),
    /// The write of the windows of `sys::query_windows` owed to the file failed, as stated.
    Windows(String),
    /// The seal of the ledger's open block at close failed, as stated.
    Seal(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Page(e) => write!(f, "{e}"),
            Failure::Log(unread) => write!(f, "{unread}"),
            Failure::Transactions(e) => write!(f, "{e}"),
            Failure::Unarmed(why) => write!(f, "{why}"),
            Failure::Write(r) => write!(f, "{r}"),
            Failure::Exec(r) => write!(f, "{r}"),
            Failure::OrphanEntry(index) => write!(f, "an entry of index {index} names no version"),
            Failure::Spill(e) => write!(f, "the spill file failed: {}", storage::io_text(*e)),
            Failure::File { path, error } => write!(f, "`{path}`: {}", storage::io_text(*error)),
            Failure::Open { path, error } => write!(f, "`{path}`: {error}"),
            Failure::Aside { path, refused } => write!(f, "`{path}`: {refused}"),
            Failure::Stopped(failure) => write!(f, "{failure}"),
            Failure::Lost(why) => write!(f, "{why}"),
            Failure::Reopen(refused) => write!(f, "the database file: {refused}"),
            Failure::Unresolved(e) => write!(f, "the export roots: {e}"),
            Failure::Seal(why) => write!(f, "the ledger's open block was not sealed: {why}"),
            Failure::Windows(why) => {
                write!(
                    f,
                    "the windows of sys::query_windows were not written: {why}"
                )
            }
        }
    }
}

impl Error {
    /// Returns the failure of the file or the transactions layer that `cause` states.
    pub(super) fn storage(cause: Failure) -> Error {
        Error::Fatal {
            reason: FatalReason::Storage {
                detail: cause.to_string(),
            },
        }
    }

    /// Returns the failure a call of a database that the fatal I/O failure `failure` stopped
    /// fails with.
    pub fn stopped(failure: &FatalIo) -> Error {
        Error::storage(Failure::Stopped(failure.clone()))
    }
}

/// What makes a file one the engine refuses to open, made into the text of `OpenError::Corrupt`.
#[derive(Debug)]
pub(super) enum Corruption {
    Storage(storage::OpenError),
    Catalog(catalog::Error),
    Normal(norm::Error),
    Write(write::Error),
    Engine(Error),
    BundleRow(BadRow),
    Finding(KeptRow, catalog::Rot),
    NoSchemaOwner,
    /// `catalog::settings` holds no row of this setting.
    NoSetting(String),
    /// The pending drop of `object` is held by `bundle`, which has no row of `catalog::bundles`.
    UnstoredHolder {
        object: String,
        bundle: String,
    },
}

impl fmt::Display for Corruption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Corruption::Storage(storage::OpenError::Exists) => {
                f.write_str("neither copy of the file header verifies")
            }
            Corruption::Storage(storage::OpenError::LogPresent) => {
                f.write_str("the log directory holds a log that no file here wrote")
            }
            Corruption::Storage(storage::OpenError::Reserved) => {
                f.write_str("the reserved directory of a create holds what no create left")
            }
            Corruption::Storage(storage::OpenError::OtherLayout(layout)) => write!(
                f,
                "the file header has layout {layout}, not one this engine reads"
            ),
            Corruption::Storage(e) => write!(f, "{e}"),
            Corruption::Catalog(e) => f.write_str(&catalog::detail(e)),
            Corruption::Normal(e) => write!(f, "{e}"),
            Corruption::Write(e) => f.write_str(&write::detail(e)),
            Corruption::Engine(e) => write!(f, "{e}"),
            Corruption::BundleRow(row) => write!(f, "{row}"),
            Corruption::Finding(row, rot) => {
                write!(f, "a kept row of group `{}`", row.group)?;
                match row.ctor {
                    Some(id) => write!(f, " and constructor {id} holds (")?,
                    None => f.write_str(" and no constructor holds (")?,
                }
                for (at, field) in row.fields.iter().enumerate() {
                    let sep = if at == 0 { "" } else { ", " };
                    match field {
                        KeptField::Int(n) => write!(f, "{sep}{n}")?,
                        KeptField::Instant(t) => write!(f, "{sep}instant {t}")?,
                        KeptField::Text(t) => write!(f, "{sep}`{t}`")?,
                    }
                }
                write!(f, "): {rot}")
            }
            Corruption::NoSchemaOwner => {
                f.write_str("a nonempty roles relation has no schema owner")
            }
            Corruption::NoSetting(setting) => {
                write!(f, "catalog::settings holds no row of setting {setting}")
            }
            Corruption::UnstoredHolder { object, bundle } => write!(
                f,
                "the pending drop of {object} is held by bundle {bundle}, which catalog::bundles \
                 lacks"
            ),
        }
    }
}

macro_rules! corruption_of {
    ($($variant:ident($t:ty)),*) => {$(
        impl From<$t> for Corruption {
            fn from(e: $t) -> Corruption {
                Corruption::$variant(e)
            }
        }
    )*};
}

impl From<exec::Error> for Corruption {
    fn from(e: exec::Error) -> Corruption {
        Corruption::Write(write::Error::Exec(e))
    }
}

corruption_of!(
    Storage(storage::OpenError),
    Catalog(catalog::Error),
    Normal(norm::Error),
    Write(write::Error),
    Engine(Error),
    BundleRow(BadRow)
);

/// Returns the refusal of `Internal` that `cause` makes.
pub(super) fn internal(cause: Broken) -> RejectReason {
    RejectReason::Internal {
        what: cause.to_string(),
    }
}

impl Error {
    pub(super) fn internal(cause: Broken) -> Error {
        Error::rejected(internal(cause))
    }

    /// Returns what a body that has no normal form for `e` answers: the refusal past this build's
    /// limits, or the internal error `broken` makes of `e`.
    pub(super) fn not_normal(e: norm::Error, broken: impl FnOnce(norm::Error) -> Broken) -> Error {
        match e.cause {
            norm::Cause::TooLarge(_) => Error::invalid(e.to_string()),
            norm::Cause::Stuck(_) | norm::Cause::Invalid(..) => Error::internal(broken(e)),
        }
    }
}

/// Returns the failure of an open given migrations while it could not arm the read-in gate.
pub(super) fn unarmed(why: storage::Unarmed) -> OpenError {
    OpenError::Io(std::io::Error::other(Io(Failure::Unarmed(why))))
}

/// Returns the failure of an open whose settling of an interrupted compaction failed with `e`.
pub(super) fn unsettled(e: storage::BackupError) -> OpenError {
    let file = |path, error| {
        let kind = super::failed_open::host_error(error).kind();
        OpenError::Io(std::io::Error::new(kind, Io(Failure::File { path, error })))
    };
    match e {
        storage::BackupError::Io { what, error } => file(what, error),
        storage::BackupError::Exists(path) => file(path, IoError::Exists),
        other => corrupt(storage::OpenError::Settle(Box::new(other))),
    }
}

/// Returns the refusal of a file that `cause` makes: [`OpenError::PastLimits`] for a stored body
/// past this build's limits, [`OpenError::NotAdmitted`] for a stored constraint this build does not
/// admit, and [`OpenError::Io`] for a page or a block of the log the device
/// refused to read and for a spill file that failed.
pub(super) fn corrupt(cause: impl Into<Corruption>) -> OpenError {
    match cause.into() {
        Corruption::Catalog(catalog::Error::PastLimits(object)) => OpenError::PastLimits { object },
        cause @ Corruption::Write(write::Error::Refused(_)) => OpenError::NotAdmitted {
            detail: cause.to_string(),
        },
        Corruption::Catalog(catalog::Error::FormatTooOld(format))
        | Corruption::Storage(storage::OpenError::FormatTooOld(format)) => {
            OpenError::FormatTooOld { format }
        }
        Corruption::Storage(storage::OpenError::FormatTooNew(format)) => OpenError::FormatTooNew {
            written_by: format!("format {format}"),
        },
        Corruption::Catalog(catalog::Error::Spill(io)) => {
            OpenError::Io(std::io::Error::other(Io(Failure::Spill(io))))
        }
        cause => match cause.unread() {
            Some(failure) => OpenError::Io(std::io::Error::other(Io(failure))),
            None => OpenError::Corrupt {
                detail: cause.to_string(),
            },
        },
    }
}

/// A storage failure as the I/O failure of an open.
#[derive(Debug)]
struct Io(Failure);

impl fmt::Display for Io {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for Io {}

impl Corruption {
    /// Returns the failed read of the device this refusal is, `None` when it is damage.
    fn unread(&self) -> Option<Failure> {
        match self {
            Corruption::Storage(storage::OpenError::Log(finding)) => (finding.problem
                == storage::LogProblem::Unreadable)
                .then_some(Failure::Log(storage::LogUnread::Block(finding.lsn))),
            Corruption::Storage(storage::OpenError::LogUnread(unread)) => {
                Some(Failure::Log(unread.clone()))
            }
            _ => self
                .page()
                .filter(|e| e.damage == storage::Damage::Unreadable)
                .map(Failure::Page),
        }
    }

    /// Returns the page whose refusal this is, `None` when it is no page's.
    fn page(&self) -> Option<storage::PageError> {
        use storage::OpenError as O;
        let lifted;
        let e = match self {
            Corruption::Storage(O::Page(e) | O::Unformatted(e)) => return Some(*e),
            Corruption::Catalog(e) => {
                lifted = write::Error::from(e.clone());
                &lifted
            }
            Corruption::Write(e) => e,
            Corruption::Storage(
                O::NotFound
                | O::Exists
                | O::LogPresent
                | O::Reserved
                | O::Locked
                | O::SegmentSize(_)
                | O::NoHeader
                | O::Io(_)
                | O::OtherLayout(_)
                | O::FormatTooNew(_)
                | O::FormatTooOld(_)
                | O::Log(_)
                | O::LogUnread(_)
                | O::Unrecovered
                | O::Settle(_),
            )
            | Corruption::Normal(_)
            | Corruption::Engine(_)
            | Corruption::BundleRow(_)
            | Corruption::Finding(..)
            | Corruption::NoSchemaOwner
            | Corruption::NoSetting(_)
            | Corruption::UnstoredHolder { .. } => return None,
        };
        match e.met()? {
            write::Met::Page(p) | write::Met::Transactions(p) => Some(p),
            write::Met::Orphan(_) | write::Met::Absent(_) => None,
        }
    }
}

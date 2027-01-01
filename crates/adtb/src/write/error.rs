use std::collections::{BTreeMap, BTreeSet};

use adtb_lang::types::{RelId, Ty};

use crate::exec::{self, Val};
use crate::mvcc::{Conflict, Gate, Xid};
use crate::sequence;
use crate::vacuum;
use adtb_store::storage::{MarkFailure, PageError, Quarantine};

use super::{Broken, By, Rerun, Rot, Stage, Violator};

/// Why a statement was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub enum Rejection {
    /// `constraint` is the violated constraint's name; `report` the rows its query returns, of
    /// type `row`.
    Violated {
        violator: Violator,
        constraint: String,
        row: Box<Ty>,
        report: BTreeSet<Val>,
    },
    /// Two rows of `relation` hold `key`, the least such key.
    KeyViolation {
        relation: RelId,
        key: Val,
    },
    KeyChanged {
        relation: RelId,
    },
    /// `ctor` is qualified by its relation (`identities.Apple`) or by its sum (`Provider.Okta`).
    NotOpen {
        ctor: String,
        stage: Stage,
    },
    UserError {
        message: String,
    },
    /// An argument of a command is outside its parameter's domain, as `detail` states.
    Invalid {
        detail: String,
    },
    /// A new row of constructor `ctor` of `relation` stores in `size` bytes, over the heap's
    /// `limit`.
    RowTooLarge {
        relation: RelId,
        ctor: u32,
        size: usize,
        limit: usize,
    },
    KeyTooLarge {
        relation: RelId,
        ctor: u32,
        index: String,
        size: usize,
        limit: usize,
    },
}

/// Why a statement or a commit failed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub enum Error {
    Rejected(Rejection),
    /// The call reads, or writes under, `objects`, which are quarantined, each with why its mark
    /// holds only in memory if it does. `by` states what made the call fail.
    Quarantined {
        objects: BTreeMap<Quarantine, Option<MarkFailure>>,
        by: By,
    },
    /// The transactions layer refuses the call.
    Transactions(crate::mvcc::Error),
    /// The open could not arm the read-in gate, so it refuses the call.
    Unarmed(adtb_store::storage::Unarmed),
    /// The device failed a read the call needs.
    Unread(adtb_store::storage::Unread),
    Corrupt(Rot),
    /// The role the statement runs for lacks a privilege, as this text states.
    Denied(String),
    SequenceExhausted,
    Internal(Box<Broken>),
    Exec(exec::Error),
    /// Planning the text spent past its allowance.
    Spent(adtb_lang::limit::Spent),
    /// A serialization failure of the transaction its caller knows by `txn`.
    Serialization {
        txn: i64,
        conflict: Conflict,
    },
    /// The schema has a constraint without an index-bounded incremental check; each constraint
    /// refused, with why.
    Refused(Vec<(String, String)>),
    /// A file scan fails at record `line` of `source`, 0 for the file itself. Apart from the
    /// `reject` of a term that reads the scan, which a load takes for a fault of its own record.
    Unscanned {
        source: String,
        line: i64,
        detail: String,
    },
    /// The files a path names differ from those an earlier scan of it in the transaction read.
    FileChanged(String),
    /// The engine closed while the statement waited for a transaction.
    Closed,
    /// A statement run with [`Bounds::suspend`](super::Bounds::suspend) must wait for `on` to
    /// end. A rerun of the statements passes `rerun` as [`Bounds::rerun`](super::Bounds::rerun).
    Blocked {
        on: Awaited,
        rerun: Rerun,
    },
}

/// What a suspended statement waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub enum Awaited {
    /// The end of transaction `xid`, to write a version of heap `heap`.
    Writer {
        xid: Xid,
        heap: u32,
    },
    Gate(Gate),
    /// A snapshot no read-write transaction can make unsafe, for a `verify` to read.
    SafeSnapshot,
    /// The end of the vacuum the call asked for.
    Vacuum,
    /// The end of another write of the deployed bundles, or of an offline rebuild.
    BundleWriter,
}

impl From<PageError> for Error {
    fn from(e: PageError) -> Error {
        Error::Exec(exec::Error::Page(e))
    }
}

impl From<crate::heap::OrphanEntry> for Error {
    fn from(e: crate::heap::OrphanEntry) -> Error {
        Error::Exec(e.into())
    }
}

impl From<Conflict> for Error {
    fn from(f: Conflict) -> Error {
        Error::Exec(exec::Error::Serialization(f))
    }
}

impl From<crate::heap::Error> for Error {
    fn from(e: crate::heap::Error) -> Error {
        match e {
            crate::heap::Error::Page(p) => p.into(),
            crate::heap::Error::Changed(c) => c.into(),
            crate::heap::Error::TooLarge { len, limit } => {
                Error::Internal(Box::new(Broken::Unadmitted { len, limit }))
            }
            crate::heap::Error::NoDirectory => Broken::NoDirectory.into(),
            crate::heap::Error::Unencodable(e) => Broken::Unencodable(e).into(),
            crate::heap::Error::OtherSum { from, to } => Broken::RetagOtherSum { from, to }.into(),
        }
    }
}

impl From<vacuum::Error> for Error {
    fn from(e: vacuum::Error) -> Error {
        match e {
            vacuum::Error::Page(p) => p.into(),
            vacuum::Error::Index(i) => i.into(),
            vacuum::Error::Heap(crate::heap::Error::TooLarge { len, limit }) => {
                Broken::KeptTooLarge { len, limit }.into()
            }
            vacuum::Error::Heap(e) => e.into(),
            vacuum::Error::Stopped => Error::Exec(exec::Error::Cancelled),
            vacuum::Error::Unkeyed(c) => Error::Exec(exec::Broken::UnkeyedRow(c.get()).into()),
        }
    }
}

impl From<crate::btree::Error> for Error {
    fn from(e: crate::btree::Error) -> Error {
        Error::Exec(e.into())
    }
}

impl From<crate::key::EncodeError> for Error {
    fn from(e: crate::key::EncodeError) -> Error {
        Error::Exec(e.into())
    }
}

impl From<crate::mvcc::Error> for Error {
    fn from(e: crate::mvcc::Error) -> Error {
        Error::Transactions(e)
    }
}

impl From<crate::catalog::Error> for Error {
    fn from(e: crate::catalog::Error) -> Error {
        use crate::catalog::Error as C;
        let refused = |e: &C| {
            Error::Rejected(Rejection::Invalid {
                detail: crate::catalog::detail(e),
            })
        };
        match e {
            C::Page(p) => p.into(),
            C::Heap(e) => e.into(),
            C::Index(e) => e.into(),
            C::Corrupt(r) => Rot::Catalog(r).into(),
            C::Missing(what) => Rot::NoRoot(what).into(),
            C::Txn(e) => Error::Transactions(e),
            C::Spill(io) => Error::Exec(exec::Error::Spill(io)),
            C::Conflict(c) => c.into(),
            C::Internal(b) => Broken::Catalog(b).into(),
            C::Exec(e) => Error::Exec(e.into_error()),
            C::MissingFunction(name) => Error::Exec(exec::Error::MissingFunction(name)),
            C::OtherVersion(name) => Error::Exec(exec::Error::OtherVersion(name)),
            C::Quarantined(object, _) => Error::admitted(object),
            e @ (C::Refused(_)
            | C::RefusedBy { .. }
            | C::Unaccepted(..)
            | C::PastLimits(_)
            | C::FormatTooOld(_)) => refused(&e),
        }
    }
}

impl From<sequence::CounterError> for Error {
    fn from(e: sequence::CounterError) -> Error {
        use sequence::CounterError as C;
        match e {
            C::Page(p) => p.into(),
            C::Index(e) => e.into(),
            C::Exhausted => Error::SequenceExhausted,
            C::Full(room) => Error::Exec(exec::Error::Unsupported(sequence::past_room(room))),
        }
    }
}

impl From<exec::Error> for Error {
    fn from(e: exec::Error) -> Error {
        match e {
            exec::Error::Spent(spent) => Error::Spent(spent),
            e => Error::Exec(e),
        }
    }
}

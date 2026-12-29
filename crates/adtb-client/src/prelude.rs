//! The prelude sums a server sends: `Error` and `Notice`, of the one edition this client reads.

use std::sync::LazyLock;

use adtb_wire::wire::{self, Ctor, Field, Limits, Reader, Type, Value};

/// The constructors of a sum: each one's id, name and fields.
type Ctors = &'static [(u64, &'static str, &'static [(&'static str, Of)])];

/// The type of a field.
#[derive(Clone, Copy)]
enum Of {
    Base(&'static Type),
    /// A newtype of a base type, by its name.
    Newtype(&'static str, &'static Type),
    /// A record of fields of one base type.
    Record(&'static str, &'static [&'static str], &'static Type),
    Sum(&'static str, Ctors),
}

const TEXT: Of = Of::Base(&Type::Text);
const I64: Of = Of::Base(&Type::I64);
const DURATION: Of = Of::Base(&Type::Duration);
const INSTANT: Of = Of::Base(&Type::Instant);
const TXN_ID: Of = Of::Newtype("prelude::TxnId", &Type::I64);
const REPORT: Of = Of::Newtype("prelude::Report", &Type::Bytes);
const POSITION: Of = Of::Record(
    "prelude::Position",
    &["epoch", "lsn", "history"],
    &Type::I64,
);
const BOOL: Of = Of::Sum("prelude::Bool", &[(1, "False", &[]), (2, "True", &[])]);
const FAULT: Of = Of::Sum("prelude::Fault", FAULTS);
const LIMIT: Of = Of::Sum("prelude::Limit", LIMITS);
const UNRETURNED: Of = Of::Sum("prelude::Unreturned", UNRETURNEDS);

const RETRY: Ctors = &[
    (59, "Serialization", &[("txn", TXN_ID), ("on", TEXT)]),
    (60, "SafePointTimeout", &[("waited", DURATION)]),
    (61, "Overloaded", &[("retry_after", DURATION)]),
    (62, "StreamIdle", &[("limit", DURATION)]),
    (63, "FileChanged", &[("path", TEXT)]),
    (64, "Fenced", &[]),
    (341, "ReplayConflict", &[("waited", DURATION)]),
    (481, "Shutdown", &[]),
];

const REJECTED: Ctors = &[
    (
        66,
        "Violated",
        &[("constraint", TEXT), ("report", REPORT), ("redacted", I64)],
    ),
    (67, "KeyViolation", &[("relation", TEXT), ("key", TEXT)]),
    (68, "KeyChanged", &[("relation", TEXT)]),
    (69, "NotOpen", &[("ctor", TEXT), ("stage", TEXT)]),
    (70, "UserError", &[("message", TEXT)]),
    (71, "Faulted", &[("fault", FAULT)]),
    (72, "Denied", &[("detail", TEXT)]),
    (73, "Invalid", &[("detail", TEXT)]),
    (74, "SchemaRefused", &[("operator", TEXT), ("detail", TEXT)]),
    (75, "Untranslatable", &[("query", TEXT), ("detail", TEXT)]),
    (
        76,
        "BadInput",
        &[("source", TEXT), ("line", I64), ("detail", TEXT)],
    ),
    (77, "SchemaMismatch", &[("detail", TEXT)]),
    (78, "Cancelled", &[]),
    (79, "Terminated", &[]),
    (80, "DeadlineExceeded", &[]),
    (81, "StatementLimit", &[("limit", LIMIT)]),
    (
        82,
        "TransactionExpired",
        &[("limit", DURATION), ("idle", BOOL)],
    ),
    (83, "TransactionBusy", &[]),
    (345, "MixedVersions", &[]),
    (84, "UnknownQuery", &[]),
    (85, "UnknownTransaction", &[]),
    (86, "UnknownBundle", &[("bundle", TEXT)]),
    (87, "VersionMismatch", &[("bundle", TEXT), ("version", I64)]),
    (
        342,
        "CatalogMismatch",
        &[("bundle", TEXT), ("catalog", I64)],
    ),
    (88, "Retired", &[("bundle", TEXT)]),
    (89, "BundleExpired", &[("bundle", TEXT), ("query", TEXT)]),
    (90, "BundleStale", &[("bundle", TEXT), ("ctor", TEXT)]),
    (91, "BundleSuperseded", &[("bundle", TEXT)]),
    (92, "DowngradeRefused", &[("cause", TEXT)]),
    (93, "TooOld", &[("oldest", POSITION)]),
    (94, "HistoryUnavailable", &[("oldest", POSITION)]),
    (95, "PositionNotOnHistory", &[("position", POSITION)]),
    (96, "WrongVersion", &[("version", I64)]),
    (97, "ReadOnlyReplica", &[("primary", TEXT)]),
    (98, "RequestExpired", &[]),
    (99, "RequestReused", &[]),
    (100, "AuthFailed", &[]),
    (101, "UnsupportedProtocol", &[("min", TEXT), ("max", TEXT)]),
    (102, "UnknownDatabase", &[("database", TEXT)]),
    (343, "EditionLocked", &[]),
    (344, "UnknownEdition", &[("edition", TEXT)]),
    (372, "MigrationInProgress", &[]),
    (460, "DumpDamaged", &[("part", TEXT)]),
    (474, "BackupDamaged", &[("part", TEXT)]),
    (
        475,
        "RestorePointUnavailable",
        &[("oldest", POSITION), ("newest", POSITION)],
    ),
    (465, "Internal", &[("what", TEXT)]),
    (
        467,
        "RowTooLarge",
        &[
            ("relation", TEXT),
            ("ctor", TEXT),
            ("size", I64),
            ("limit", I64),
        ],
    ),
    (
        471,
        "KeyTooLarge",
        &[
            ("relation", TEXT),
            ("ctor", TEXT),
            ("index", TEXT),
            ("size", I64),
            ("limit", I64),
        ],
    ),
    (469, "Closed", &[]),
    (
        491,
        "RequestCommitted",
        &[("position", POSITION), ("unreturned", UNRETURNED)],
    ),
    (497, "HistoryForgotten", &[("position", POSITION)]),
];

const FATAL: Ctors = &[
    (104, "Malformed", &[("detail", TEXT)]),
    (105, "Quarantined", &[("what", TEXT)]),
    (106, "MissingFunction", &[("function", TEXT)]),
    (107, "Storage", &[("detail", TEXT)]),
];

const NOTICE: Ctors = &[
    (109, "LeaseExpiring", &[("bundle", TEXT), ("at", INSTANT)]),
    (110, "ShuttingDown", &[("at", INSTANT)]),
    (
        111,
        "ConstructorEnabled",
        &[("relation", TEXT), ("ctor", TEXT)],
    ),
    (112, "BundleRetired", &[("bundle", TEXT)]),
    (
        113,
        "BlockingMigration",
        &[("bundle", TEXT), ("version", I64)],
    ),
    (114, "UpgradeRequired", &[("bundle", TEXT)]),
];

const FAULTS: Ctors = &[
    (22, "DivisionByZero", &[]),
    (23, "ArithmeticOverflow", &[]),
    (24, "OutOfRange", &[]),
    (25, "NotFinite", &[]),
    (26, "NoSuchDate", &[]),
    (27, "UnknownZone", &[]),
    (28, "InvalidText", &[]),
    (29, "InvalidSpan", &[]),
    (30, "NegativeCount", &[]),
    (31, "NoSuchRow", &[]),
    (32, "FunctionFailed", &[]),
];

const UNRETURNEDS: Ctors = &[
    (493, "NotPermitted", &[]),
    (494, "Retyped", &[]),
    (495, "ZoneRulesChanged", &[]),
    (496, "Damaged", &[]),
];

const LIMITS: Ctors = &[
    (462, "Time", &[("after", DURATION)]),
    (463, "Memory", &[("bytes", I64)]),
    (464, "Rounds", &[("rounds", I64)]),
];

/// The constructor ids of `Error`.
pub(crate) const RETRY_ID: u64 = 49;
pub(crate) const REJECTED_ID: u64 = 50;
pub(crate) const FATAL_ID: u64 = 51;

const ERROR: Ctors = &[
    (
        RETRY_ID,
        "Retry",
        &[("reason", Of::Sum("prelude::RetryReason", RETRY))],
    ),
    (
        REJECTED_ID,
        "Rejected",
        &[("reason", Of::Sum("prelude::RejectReason", REJECTED))],
    ),
    (
        FATAL_ID,
        "Fatal",
        &[("reason", Of::Sum("prelude::FatalReason", FATAL))],
    ),
];

impl Of {
    fn ty(self) -> Type {
        match self {
            Of::Base(ty) => ty.clone(),
            Of::Newtype(name, inner) => Type::Newtype {
                name: name.to_owned(),
                inner: Box::new(inner.clone()),
            },
            Of::Record(name, fields, ty) => Type::Record {
                name: name.to_owned(),
                fields: (fields.iter()).map(|f| field(f, ty.clone())).collect(),
            },
            Of::Sum(name, ctors) => Type::Sum {
                name: name.to_owned(),
                ctors: (ctors.iter())
                    .map(|(tag, name, fields)| Ctor {
                        tag: *tag,
                        name: (*name).to_owned(),
                        fields: (fields.iter()).map(|(f, of)| field(f, of.ty())).collect(),
                    })
                    .collect(),
            },
        }
    }
}

fn field(name: &str, ty: Type) -> Field {
    Field {
        name: name.to_owned(),
        ty,
    }
}

static ERROR_TYPE: LazyLock<Type> = LazyLock::new(|| Of::Sum("prelude::Error", ERROR).ty());
static NOTICE_TYPE: LazyLock<Type> = LazyLock::new(|| Of::Sum("prelude::Notice", NOTICE).ty());

/// Returns the prelude sum `Error`, the type of an Error after Ready.
pub fn error() -> &'static Type {
    &ERROR_TYPE
}

/// Returns the prelude sum `Notice`, the type of a Push.
pub fn notice() -> &'static Type {
    &NOTICE_TYPE
}

/// Returns the value of `ty` whose encoding `body` holds as bytes, and that encoding.
///
/// Errors: those of the primitives, `TrailingBytes` and those of decoding a value.
pub(crate) fn read<'b>(ty: &Type, body: &'b [u8]) -> Result<(Value, &'b [u8]), wire::Error> {
    let limits = Limits {
        bytes: body.len(),
        items: body.len().saturating_add(1),
    };
    let mut r = Reader::new(body, limits);
    let encoded = r.bytes()?;
    r.finish()?;
    let mut v = Reader::new(encoded, limits);
    let value = wire::decode(ty, &mut v)?;
    v.finish()?;
    Ok((value, encoded))
}

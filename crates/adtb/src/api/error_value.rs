use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use adtb_lang::ids::{CatCtorId, engine_ctor as k};
use adtb_lang::schema::{self, Prelude, Schema, TypeDefKind};
use adtb_lang::textual::{Form, print};
use adtb_lang::types::{Base, Ty, TypeId};
use adtb_wire::wire;

use crate::catalog::{Field, Fields, Listed, ctor_fields, field, listed, saturated};
use crate::exec::Val;

use super::cause::{Broken, internal};
use super::server::CallOrigin;

use super::error::{
    Error, FatalReason, Fault, Limit, RejectReason, Report, RetryReason, Unreturned,
};
use super::wire::{Unencoded, Unwired, WireReport};
use super::{Position, TxnId};

/// The fields of each constructor of the prelude sums of errors, call origins and call outcomes,
/// in the order its encoder gives them.
const SHAPES: &[Fields] = &[
    ctor_fields(k::ERROR_RETRY, &["reason"]),
    ctor_fields(k::ERROR_REJECTED, &["reason"]),
    ctor_fields(k::ERROR_FATAL, &["reason"]),
    ctor_fields(k::RETRY_SERIALIZATION, &["txn", "on"]),
    ctor_fields(k::RETRY_SAFE_POINT_TIMEOUT, &["waited"]),
    ctor_fields(k::RETRY_OVERLOADED, &["retry_after"]),
    ctor_fields(k::RETRY_STREAM_IDLE, &["limit"]),
    ctor_fields(k::RETRY_FILE_CHANGED, &["path"]),
    ctor_fields(k::RETRY_REPLAY_CONFLICT, &["waited"]),
    ctor_fields(k::REJECT_VIOLATED, &["constraint", "report", "redacted"]),
    ctor_fields(k::REJECT_KEY_VIOLATION, &["relation", "key"]),
    ctor_fields(k::REJECT_KEY_CHANGED, &["relation"]),
    ctor_fields(k::REJECT_NOT_OPEN, &["ctor", "stage"]),
    ctor_fields(k::REJECT_USER_ERROR, &["message"]),
    ctor_fields(k::REJECT_FAULTED, &["fault"]),
    ctor_fields(k::REJECT_DENIED, &["detail"]),
    ctor_fields(k::REJECT_INVALID, &["detail"]),
    ctor_fields(k::REJECT_SCHEMA_REFUSED, &["operator", "detail"]),
    ctor_fields(k::REJECT_UNTRANSLATABLE, &["query", "detail"]),
    ctor_fields(k::REJECT_BAD_INPUT, &["source", "line", "detail"]),
    ctor_fields(k::REJECT_SCHEMA_MISMATCH, &["detail"]),
    ctor_fields(k::REJECT_STATEMENT_LIMIT, &["limit"]),
    ctor_fields(k::REJECT_TRANSACTION_EXPIRED, &["limit", "idle"]),
    ctor_fields(k::REJECT_TOO_OLD, &["oldest"]),
    ctor_fields(k::REJECT_HISTORY_UNAVAILABLE, &["oldest"]),
    ctor_fields(k::REJECT_POSITION_NOT_ON_HISTORY, &["position"]),
    ctor_fields(k::REJECT_HISTORY_FORGOTTEN, &["position"]),
    ctor_fields(k::REJECT_RESTORE_POINT_UNAVAILABLE, &["oldest", "newest"]),
    ctor_fields(
        k::REJECT_ROW_TOO_LARGE,
        &["relation", "ctor", "size", "limit"],
    ),
    ctor_fields(
        k::REJECT_KEY_TOO_LARGE,
        &["relation", "ctor", "index", "size", "limit"],
    ),
    ctor_fields(k::REJECT_UNKNOWN_BUNDLE, &["bundle"]),
    ctor_fields(k::REJECT_VERSION_MISMATCH, &["bundle", "version"]),
    ctor_fields(k::REJECT_CATALOG_MISMATCH, &["bundle", "catalog"]),
    ctor_fields(k::REJECT_RETIRED, &["bundle"]),
    ctor_fields(k::REJECT_BUNDLE_EXPIRED, &["bundle", "query"]),
    ctor_fields(k::REJECT_BUNDLE_STALE, &["bundle", "ctor"]),
    ctor_fields(k::REJECT_BUNDLE_SUPERSEDED, &["bundle"]),
    ctor_fields(k::REJECT_DOWNGRADE_REFUSED, &["cause"]),
    ctor_fields(k::REJECT_WRONG_VERSION, &["version"]),
    ctor_fields(k::REJECT_READ_ONLY_REPLICA, &["primary"]),
    ctor_fields(k::REJECT_UNSUPPORTED_PROTOCOL, &["min", "max"]),
    ctor_fields(k::REJECT_UNKNOWN_DATABASE, &["database"]),
    ctor_fields(k::REJECT_UNKNOWN_EDITION, &["edition"]),
    ctor_fields(k::REJECT_DUMP_DAMAGED, &["part"]),
    ctor_fields(k::REJECT_BACKUP_DAMAGED, &["part"]),
    ctor_fields(k::REJECT_INTERNAL, &["what"]),
    ctor_fields(k::REJECT_REQUEST_COMMITTED, &["position", "unreturned"]),
    ctor_fields(k::LIMIT_TIME, &["after"]),
    ctor_fields(k::LIMIT_MEMORY, &["bytes"]),
    ctor_fields(k::LIMIT_ROUNDS, &["rounds"]),
    ctor_fields(k::FATAL_MALFORMED, &["detail"]),
    ctor_fields(k::FATAL_QUARANTINED, &["what"]),
    ctor_fields(k::FATAL_MISSING_FUNCTION, &["function"]),
    ctor_fields(k::FATAL_STORAGE, &["detail"]),
    ctor_fields(k::POSITION, &["epoch", "lsn", "history"]),
    ctor_fields(k::ORIGIN_REGISTERED, &["bundle", "query"]),
    ctor_fields(k::ORIGIN_FUNCTION, &["name"]),
    ctor_fields(k::ORIGIN_AD_HOC, &["text"]),
    ctor_fields(k::ORIGIN_INTERACTIVE, &[]),
    ctor_fields(k::ORIGIN_MIGRATION, &["version"]),
    ctor_fields(k::OUTCOME_FAILED, &["error"]),
    ctor_fields(k::RETRY_FENCED, &[]),
    ctor_fields(k::RETRY_SHUTDOWN, &[]),
    ctor_fields(k::REJECT_CANCELLED, &[]),
    ctor_fields(k::REJECT_TERMINATED, &[]),
    ctor_fields(k::REJECT_DEADLINE_EXCEEDED, &[]),
    ctor_fields(k::REJECT_TRANSACTION_BUSY, &[]),
    ctor_fields(k::REJECT_MIXED_VERSIONS, &[]),
    ctor_fields(k::REJECT_UNKNOWN_QUERY, &[]),
    ctor_fields(k::REJECT_UNKNOWN_TRANSACTION, &[]),
    ctor_fields(k::REJECT_REQUEST_EXPIRED, &[]),
    ctor_fields(k::REJECT_REQUEST_REUSED, &[]),
    ctor_fields(k::UNRETURNED_NOT_PERMITTED, &[]),
    ctor_fields(k::UNRETURNED_RETYPED, &[]),
    ctor_fields(k::UNRETURNED_ZONE_RULES_CHANGED, &[]),
    ctor_fields(k::UNRETURNED_DAMAGED, &[]),
    ctor_fields(k::REJECT_AUTH_FAILED, &[]),
    ctor_fields(k::REJECT_EDITION_LOCKED, &[]),
    ctor_fields(k::REJECT_MIGRATION_IN_PROGRESS, &[]),
    ctor_fields(k::REJECT_CLOSED, &[]),
    ctor_fields(k::OUTCOME_SUCCEEDED, &[]),
];

/// Returns the fields [`SHAPES`] lists for constructor `id`. Fails to compile in a constant when
/// it lists none.
const fn shape(id: CatCtorId) -> Fields {
    let mut at = 0;
    while at < SHAPES.len() {
        if SHAPES[at].ctor().raw() == id.raw() {
            return SHAPES[at];
        }
        at += 1;
    }
    panic!("an encoder gives a constructor `SHAPES` lists")
}

/// Returns the part of constructor `id` holding each named field. Fails to compile when `SHAPES`
/// lists no such field of `id`.
macro_rules! ctor {
    ($id:expr $(, $name:literal: $part:expr)* $(,)?) => {
        Part::Ctor($id, vec![$((const { field(shape($id), $name) }, $part)),*])
    };
}

/// The constructors of the prelude sums of errors, call origins and call outcomes, each with
/// where its fields sit in one schema.
pub(super) struct Sums {
    prelude: Prelude,
    ctors: BTreeMap<CatCtorId, Layout>,
}

/// Where a constructor sits in its type, and where each field [`SHAPES`] lists for it sits.
struct Layout {
    def: TypeId,
    index: u32,
    listed: Listed,
}

impl Sums {
    /// Returns the constructors [`SHAPES`] lists as `schema` declares them.
    ///
    /// Preconditions: `schema` declares each constructor `SHAPES` lists with exactly the fields
    /// it lists, in any order, and each sum among them with no other constructor.
    pub(super) fn new(schema: &Schema) -> Sums {
        let prelude = schema.prelude();
        assert!(
            matches!(
                &schema.ty(prelude.txn_id()).kind,
                TypeDefKind::Newtype {
                    base: Ty::Base(Base::I64),
                    ..
                }
            ),
            "the prelude's `TxnId` is a newtype of `I64`"
        );
        let mut ctors = BTreeMap::new();
        let mut listed: BTreeMap<TypeId, usize> = BTreeMap::new();
        for &fields in SHAPES {
            let id = fields.ctor();
            let c = schema
                .ids()
                .ctor_of(id)
                .unwrap_or_else(|| panic!("the prelude declares constructor {id}"));
            let def = schema.ty(c.def());
            let declared: Vec<(String, Ty)> = def
                .header()
                .iter()
                .chain(&def.ctors()[c.index() as usize].fields)
                .map(|f| (f.name.clone(), f.ty.clone()))
                .collect();
            let layout = Listed::new(fields, &declared, || {
                format!("`SHAPES` lists the fields of constructor {id}")
            });
            *listed.entry(c.def()).or_default() += 1;
            ctors.insert(
                id,
                Layout {
                    def: c.def(),
                    index: c.index(),
                    listed: layout,
                },
            );
        }
        for (def, n) in listed {
            assert_eq!(
                schema.ty(def).ctors().len(),
                n,
                "`SHAPES` lists each constructor of {}",
                schema.ty(def).name
            );
        }
        Sums { prelude, ctors }
    }

    /// Returns the value of `origin` of the prelude sum `Origin`.
    pub(super) fn origin(&self, origin: &CallOrigin) -> Val {
        let part = match origin {
            CallOrigin::Registered { bundle, query } => ctor!(
                k::ORIGIN_REGISTERED,
                "bundle": Part::Text(bundle),
                "query": Part::Int(i64::from(*query)),
            ),
            CallOrigin::Function { name } => ctor!(k::ORIGIN_FUNCTION, "name": Part::Text(name)),
            CallOrigin::AdHoc(text) => ctor!(k::ORIGIN_AD_HOC, "text": Part::Bytes(text)),
            CallOrigin::Textless => ctor!(k::ORIGIN_AD_HOC, "text": Part::Bytes(&[])),
            CallOrigin::Interactive => ctor!(k::ORIGIN_INTERACTIVE),
            CallOrigin::Migration { version } => {
                ctor!(k::ORIGIN_MIGRATION, "version": Part::Int(*version))
            }
        };
        self.whole(part, self.prelude.origin())
    }

    /// Returns the value of the prelude sum `Outcome` of a call that failed with `failed`, or
    /// succeeded.
    pub(super) fn outcome(&self, failed: Option<&Error>) -> Val {
        let part = match failed {
            Some(error) => ctor!(k::OUTCOME_FAILED, "error": error.part()),
            None => ctor!(k::OUTCOME_SUCCEEDED),
        };
        self.whole(part, self.prelude.outcome())
    }

    /// Returns the name of the reason of `failed` in `schema`, `None` of a call that succeeded, an
    /// `Option Text`.
    pub(super) fn reason(&self, schema: &Schema, failed: Option<&Error>) -> Val {
        let Some(Part::Ctor(_, of)) = failed.map(Error::part) else {
            return Val::none();
        };
        let [(_, Part::Ctor(id, _))] = &of[..] else {
            unreachable!("an error's value holds its reason alone");
        };
        let c = &self.ctors[id];
        Val::some(Val::text(&schema.ty(c.def).ctors()[c.index as usize].name))
    }

    fn whole(&self, part: Part<'_>, def: TypeId) -> Val {
        self.part(part, &data(def))
    }
}

/// Returns the refusal of a statement that violates `constraint`, whose query returns `rows` of
/// type `row` at `schema` and `redacted` more: `Violated` with their report, or `Internal` naming
/// why they have no wire encoding.
pub(super) fn violated(
    schema: &Schema,
    constraint: String,
    row: &Ty,
    rows: Vec<Val>,
    redacted: i64,
) -> RejectReason {
    match super::wire::report(schema, row, &rows) {
        Ok(WireReport { descriptor, body }) => RejectReason::Violated {
            constraint,
            report: Report::new(row.clone(), rows, descriptor, body),
            redacted,
        },
        Err(why) => unwired(Unwired::Report(constraint), why),
    }
}

/// Returns the refusal of values `of` that have no wire encoding, for `why`: an internal error.
pub(super) fn unwired(of: Unwired, why: Unencoded) -> RejectReason {
    internal(Broken::NoWire(of, why))
}

/// A field of an error's value, or the value itself.
enum Part<'a> {
    Text(&'a str),
    Int(i64),
    Bool(bool),
    Duration(Duration),
    Txn(TxnId),
    Position(Position),
    Fault(Fault),
    /// The bytes of a `Bytes` value or of a newtype over `Bytes`.
    Bytes(&'a [u8]),
    Ctor(CatCtorId, Vec<(Field, Part<'a>)>),
}

/// The prelude, its sums and the textual form of its `Error`.
static PRELUDE: LazyLock<(schema::Committed, Sums, Form)> = LazyLock::new(|| {
    let schema = schema::build(&[]).expect("the prelude builds");
    let form = Form::of(&schema, &data(schema.prelude().error()));
    let sums = Sums::new(&schema);
    (schema, sums, form)
});

impl Error {
    /// Returns the error as its value of the prelude sum `Error` in the textual syntax, on one
    /// line.
    pub fn value(&self) -> String {
        let (_, sums, form) = &*PRELUDE;
        print(&self.prelude_value(sums), form)
            .expect("a prelude value prints in the prelude's form")
    }

    /// Returns the error's wire encoding: its value of the prelude sum `Error` with the
    /// constructors' stable tags, each value nested in it encoded with no prefix of its own.
    ///
    /// Errors: `NonNfcText` when a text the error carries is not in NFC.
    pub fn encoded(&self) -> Result<Vec<u8>, wire::Error> {
        let (schema, sums, _) = &*PRELUDE;
        let ty = data(schema.prelude().error());
        let w =
            super::wire::result_type(schema, &ty).expect("the prelude's `Error` has a wire type");
        let v = super::wire::to_wire(schema, &ty, &w, &self.prelude_value(sums))
            .expect("an error's prelude value is a value of the prelude's `Error`");
        let mut out = wire::Writer::new();
        wire::encode(&w, &v, &mut out)?;
        Ok(out.into_bytes())
    }

    /// Returns the value of the prelude sum `Error` that `encoded` holds, as
    /// [`Error::encoded`] writes one, in the textual syntax on one line, or why it does not read
    /// as one.
    pub fn print_encoded(encoded: &[u8]) -> Result<String, String> {
        let (schema, _, form) = &*PRELUDE;
        let ty = data(schema.prelude().error());
        let w =
            super::wire::result_type(schema, &ty).expect("the prelude's `Error` has a wire type");
        let limits = wire::Limits {
            bytes: encoded.len(),
            items: encoded.len().saturating_add(1),
        };
        let mut r = wire::Reader::new(encoded, limits);
        let v = wire::decode(&w, &mut r)
            .and_then(|v| r.finish().map(|()| v))
            .map_err(|e| format!("the error does not decode: {e}"))?;
        let v = super::wire::from_wire(schema, &ty, &w, &v)
            .ok_or("the error is not a value of the prelude's `Error`")?;
        print(&v, form).map_err(|e| e.to_string())
    }

    /// Returns the error as its value of the prelude sum `Error` of `sums`.
    pub(super) fn prelude_value(&self, sums: &Sums) -> Val {
        sums.part(self.part(), &data(sums.prelude.error()))
    }

    fn part(&self) -> Part<'_> {
        match self {
            Error::Retry { reason } => ctor!(k::ERROR_RETRY, "reason": reason.part()),
            Error::Rejected { reason } => {
                ctor!(k::ERROR_REJECTED, "reason": reason.part())
            }
            Error::Fatal { reason } => ctor!(k::ERROR_FATAL, "reason": reason.part()),
        }
    }
}

impl RetryReason {
    fn part(&self) -> Part<'_> {
        use Part::{Duration as Dur, Text, Txn};
        match self {
            RetryReason::Serialization { txn, on } => {
                ctor!(k::RETRY_SERIALIZATION, "txn": Txn(*txn), "on": Text(on.name()))
            }
            RetryReason::SafePointTimeout { waited } => {
                ctor!(k::RETRY_SAFE_POINT_TIMEOUT, "waited": Dur(*waited))
            }
            RetryReason::Overloaded { retry_after } => {
                ctor!(k::RETRY_OVERLOADED, "retry_after": Dur(*retry_after))
            }
            RetryReason::StreamIdle { limit } => {
                ctor!(k::RETRY_STREAM_IDLE, "limit": Dur(*limit))
            }
            RetryReason::FileChanged { path } => {
                ctor!(k::RETRY_FILE_CHANGED, "path": Text(path))
            }
            RetryReason::Fenced => ctor!(k::RETRY_FENCED),
            RetryReason::ReplayConflict { waited } => {
                ctor!(k::RETRY_REPLAY_CONFLICT, "waited": Dur(*waited))
            }
            RetryReason::Shutdown => ctor!(k::RETRY_SHUTDOWN),
        }
    }
}

impl RejectReason {
    fn part(&self) -> Part<'_> {
        use Part::{Int, Text};
        use RejectReason as R;
        match self {
            R::Violated {
                constraint,
                report,
                redacted,
            } => {
                ctor!(k::REJECT_VIOLATED, "constraint": Text(constraint), "report": Part::Bytes(report.bytes()), "redacted": Int(*redacted))
            }
            R::KeyViolation { relation, key } => {
                ctor!(k::REJECT_KEY_VIOLATION, "relation": Text(relation), "key": Text(key))
            }
            R::KeyChanged { relation } => {
                ctor!(k::REJECT_KEY_CHANGED, "relation": Text(relation))
            }
            R::NotOpen { ctor, stage } => {
                ctor!(k::REJECT_NOT_OPEN, "ctor": Text(ctor), "stage": Text(stage))
            }
            R::UserError { message } => {
                ctor!(k::REJECT_USER_ERROR, "message": Text(message))
            }
            R::Faulted { fault } => ctor!(k::REJECT_FAULTED, "fault": Part::Fault(*fault)),
            R::Denied { detail } => ctor!(k::REJECT_DENIED, "detail": Text(detail)),
            R::Invalid { detail } => ctor!(k::REJECT_INVALID, "detail": Text(detail)),
            R::SchemaRefused { operator, detail } => {
                ctor!(k::REJECT_SCHEMA_REFUSED, "operator": Text(operator), "detail": Text(detail))
            }
            R::Untranslatable { query, detail } => {
                ctor!(k::REJECT_UNTRANSLATABLE, "query": Text(query), "detail": Text(detail))
            }
            R::BadInput {
                source,
                line,
                detail,
            } => {
                ctor!(k::REJECT_BAD_INPUT, "source": Text(source), "line": Int(*line), "detail": Text(detail))
            }
            R::SchemaMismatch { detail } => {
                ctor!(k::REJECT_SCHEMA_MISMATCH, "detail": Text(detail))
            }
            R::StatementLimit { limit } => {
                ctor!(k::REJECT_STATEMENT_LIMIT, "limit": limit.part())
            }
            R::TransactionExpired { limit, idle } => {
                ctor!(k::REJECT_TRANSACTION_EXPIRED, "limit": Part::Duration(*limit), "idle": Part::Bool(*idle))
            }
            R::TooOld { oldest } => {
                ctor!(k::REJECT_TOO_OLD, "oldest": Part::Position(*oldest))
            }
            R::HistoryUnavailable { oldest } => {
                ctor!(k::REJECT_HISTORY_UNAVAILABLE, "oldest": Part::Position(*oldest))
            }
            R::PositionNotOnHistory { position } => {
                ctor!(k::REJECT_POSITION_NOT_ON_HISTORY, "position": Part::Position(*position))
            }
            R::HistoryForgotten { position } => {
                ctor!(k::REJECT_HISTORY_FORGOTTEN, "position": Part::Position(*position))
            }
            R::RequestCommitted {
                position,
                unreturned,
            } => {
                ctor!(k::REJECT_REQUEST_COMMITTED, "position": Part::Position(*position), "unreturned": unreturned.part())
            }
            R::RestorePointUnavailable { oldest, newest } => {
                ctor!(k::REJECT_RESTORE_POINT_UNAVAILABLE, "oldest": Part::Position(*oldest), "newest": Part::Position(*newest))
            }
            R::RowTooLarge {
                relation,
                ctor,
                size,
                limit,
            } => {
                ctor!(k::REJECT_ROW_TOO_LARGE, "relation": Text(relation), "ctor": Text(ctor), "size": Int(*size), "limit": Int(*limit))
            }
            R::KeyTooLarge {
                relation,
                ctor,
                index,
                size,
                limit,
            } => {
                ctor!(k::REJECT_KEY_TOO_LARGE, "relation": Text(relation), "ctor": Text(ctor), "index": Text(index), "size": Int(*size), "limit": Int(*limit))
            }
            R::UnknownBundle { .. }
            | R::VersionMismatch { .. }
            | R::CatalogMismatch { .. }
            | R::Retired { .. }
            | R::BundleExpired { .. }
            | R::BundleStale { .. }
            | R::BundleSuperseded { .. }
            | R::DowngradeRefused { .. }
            | R::WrongVersion { .. }
            | R::ReadOnlyReplica { .. }
            | R::UnsupportedProtocol { .. }
            | R::UnknownDatabase { .. }
            | R::UnknownEdition { .. }
            | R::DumpDamaged { .. }
            | R::BackupDamaged { .. }
            | R::Internal { .. } => self.named_part(),
            R::Cancelled
            | R::Terminated
            | R::DeadlineExceeded
            | R::TransactionBusy
            | R::MixedVersions
            | R::UnknownQuery
            | R::UnknownTransaction
            | R::RequestExpired
            | R::RequestReused
            | R::AuthFailed
            | R::EditionLocked
            | R::MigrationInProgress
            | R::Closed => Part::Ctor(self.unit_id(), Vec::new()),
        }
    }

    fn named_part(&self) -> Part<'_> {
        use Part::{Int, Text};
        use RejectReason as R;
        match self {
            R::UnknownBundle { bundle } => {
                ctor!(k::REJECT_UNKNOWN_BUNDLE, "bundle": Text(bundle))
            }
            R::VersionMismatch { bundle, version } => {
                ctor!(k::REJECT_VERSION_MISMATCH, "bundle": Text(bundle), "version": Int(*version))
            }
            R::CatalogMismatch { bundle, catalog } => {
                ctor!(k::REJECT_CATALOG_MISMATCH, "bundle": Text(bundle), "catalog": Int(*catalog))
            }
            R::Retired { bundle } => ctor!(k::REJECT_RETIRED, "bundle": Text(bundle)),
            R::BundleExpired { bundle, query } => {
                ctor!(k::REJECT_BUNDLE_EXPIRED, "bundle": Text(bundle), "query": Text(query))
            }
            R::BundleStale { bundle, ctor } => {
                ctor!(k::REJECT_BUNDLE_STALE, "bundle": Text(bundle), "ctor": Text(ctor))
            }
            R::BundleSuperseded { bundle } => {
                ctor!(k::REJECT_BUNDLE_SUPERSEDED, "bundle": Text(bundle))
            }
            R::DowngradeRefused { cause } => {
                ctor!(k::REJECT_DOWNGRADE_REFUSED, "cause": Text(cause))
            }
            R::WrongVersion { version } => {
                ctor!(k::REJECT_WRONG_VERSION, "version": Int(*version))
            }
            R::ReadOnlyReplica { primary } => {
                ctor!(k::REJECT_READ_ONLY_REPLICA, "primary": Text(primary))
            }
            R::UnsupportedProtocol { min, max } => {
                ctor!(k::REJECT_UNSUPPORTED_PROTOCOL, "min": Text(min), "max": Text(max))
            }
            R::UnknownDatabase { database } => {
                ctor!(k::REJECT_UNKNOWN_DATABASE, "database": Text(database))
            }
            R::UnknownEdition { edition } => {
                ctor!(k::REJECT_UNKNOWN_EDITION, "edition": Text(edition))
            }
            R::DumpDamaged { part } => ctor!(k::REJECT_DUMP_DAMAGED, "part": Text(part)),
            R::BackupDamaged { part } => ctor!(k::REJECT_BACKUP_DAMAGED, "part": Text(part)),
            R::Internal { what } => ctor!(k::REJECT_INTERNAL, "what": Text(what)),
            other => {
                unreachable!("`part` sends only a reason of one text or number here, not {other:?}")
            }
        }
    }

    fn unit_id(&self) -> CatCtorId {
        use RejectReason as R;
        match self {
            R::Cancelled => k::REJECT_CANCELLED,
            R::Terminated => k::REJECT_TERMINATED,
            R::DeadlineExceeded => k::REJECT_DEADLINE_EXCEEDED,
            R::TransactionBusy => k::REJECT_TRANSACTION_BUSY,
            R::MixedVersions => k::REJECT_MIXED_VERSIONS,
            R::UnknownQuery => k::REJECT_UNKNOWN_QUERY,
            R::UnknownTransaction => k::REJECT_UNKNOWN_TRANSACTION,
            R::RequestExpired => k::REJECT_REQUEST_EXPIRED,
            R::RequestReused => k::REJECT_REQUEST_REUSED,
            R::AuthFailed => k::REJECT_AUTH_FAILED,
            R::EditionLocked => k::REJECT_EDITION_LOCKED,
            R::MigrationInProgress => k::REJECT_MIGRATION_IN_PROGRESS,
            R::Closed => k::REJECT_CLOSED,
            other => unreachable!("`part` sends only a reason without fields here, not {other:?}"),
        }
    }
}

impl Unreturned {
    fn part(self) -> Part<'static> {
        match self {
            Unreturned::NotPermitted => ctor!(k::UNRETURNED_NOT_PERMITTED),
            Unreturned::Retyped => ctor!(k::UNRETURNED_RETYPED),
            Unreturned::ZoneRulesChanged => ctor!(k::UNRETURNED_ZONE_RULES_CHANGED),
            Unreturned::Damaged => ctor!(k::UNRETURNED_DAMAGED),
        }
    }
}

impl Limit {
    fn part(&self) -> Part<'_> {
        match self {
            Limit::Time { after } => {
                ctor!(k::LIMIT_TIME, "after": Part::Duration(*after))
            }
            Limit::Memory { bytes } => {
                ctor!(k::LIMIT_MEMORY, "bytes": Part::Int(*bytes))
            }
            Limit::Rounds { rounds } => {
                ctor!(k::LIMIT_ROUNDS, "rounds": Part::Int(*rounds))
            }
        }
    }
}

impl FatalReason {
    fn part(&self) -> Part<'_> {
        use Part::Text;
        match self {
            FatalReason::Malformed { detail } => {
                ctor!(k::FATAL_MALFORMED, "detail": Text(detail))
            }
            FatalReason::Quarantined { what } => {
                ctor!(k::FATAL_QUARANTINED, "what": Text(what))
            }
            FatalReason::MissingFunction { function } => {
                ctor!(k::FATAL_MISSING_FUNCTION, "function": Text(function))
            }
            FatalReason::Storage { detail } => {
                ctor!(k::FATAL_STORAGE, "detail": Text(detail))
            }
        }
    }
}

impl Sums {
    /// Returns the value of `part` of type `ty`.
    fn part(&self, part: Part<'_>, ty: &Ty) -> Val {
        let prelude = self.prelude;
        let def = match ty {
            Ty::Data { def, .. } => Some(*def),
            _ => None,
        };
        match (part, ty) {
            (Part::Ctor(id, fields), _) => self.of_ctor(id, fields, ty),
            (Part::Text(t), Ty::Base(Base::Text)) => Val::text(t),
            (Part::Int(n), Ty::Base(Base::I64)) => Val::Int(n),
            (Part::Int(n), Ty::Base(Base::I32)) if i32::try_from(n).is_ok() => Val::Int(n),
            (Part::Bytes(b), Ty::Base(Base::Bytes) | Ty::Data { .. }) => Val::Bytes(Arc::from(b)),
            (Part::Duration(d), Ty::Base(Base::Duration)) => {
                Val::Duration(saturated(d.as_micros()))
            }
            (Part::Txn(t), _) if def == Some(prelude.txn_id()) => Val::Int(t.get()),
            (Part::Bool(b), _) if def == Some(prelude.bool()) => Val::bool(b),
            (Part::Fault(f), _) if def == Some(prelude.fault()) => Val::tag(f.ctor()),
            (Part::Position(p), _) => {
                let int = |n| Part::Int(saturated(n));
                let fields = ctor!(k::POSITION, "epoch": int(p.epoch), "lsn": int(p.lsn), "history": int(p.history));
                self.part(fields, ty)
            }
            (_, ty) => {
                panic!("the prelude's error sums declare each error field, not one of {ty:?}")
            }
        }
    }

    fn of_ctor(&self, id: CatCtorId, fields: Vec<(Field, Part<'_>)>, ty: &Ty) -> Val {
        let Some(layout) = self.ctors.get(&id) else {
            panic!("`SHAPES` lists constructor {id}")
        };
        assert!(
            matches!(ty, Ty::Data { def, .. } if *def == layout.def),
            "constructor {id} is of type {ty:?}"
        );
        let parts = listed(layout.listed.fields(), fields);
        let values = layout
            .listed
            .handles()
            .zip(parts)
            .map(|(f, part)| self.part(part, layout.listed.ty(f)))
            .collect();
        Val::ctor(layout.index, layout.listed.declared(values))
    }
}

fn data(def: TypeId) -> Ty {
    Ty::Data {
        def,
        args: Vec::new(),
        ctors: None,
    }
}

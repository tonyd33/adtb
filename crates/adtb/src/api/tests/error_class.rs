use std::collections::BTreeMap;

use super::*;
use crate::btree;
use crate::catalog;
use crate::exec::{self, Class, Exceeded};
use crate::mvcc::{self, Conflict, On, Xid};
use crate::plan::HeapId;
use crate::plan::Unnamed;
use crate::runtime::IoError;
use crate::write::{By, Rerun, Rot};
use adtb_lang::limit::{self, Pass, Spend, Spent};
use adtb_store::storage::{self, Damage, Life, Lsn, PageError, Pid, Quarantine};

const NAMES: &str = "the objects";

fn page() -> PageError {
    PageError {
        pid: Pid::from_raw(3),
        damage: Damage::Checksum,
    }
}

fn serialization() -> Conflict {
    Conflict::changed(0, Vec::new()).over(On::Deployment)
}

fn quarantined(by: By) -> write::Error {
    write::Error::Quarantined {
        objects: BTreeMap::from([(Quarantine::Database, None)]),
        by,
    }
}

fn storage_failure(detail: &str) -> Error {
    Error::Fatal {
        reason: FatalReason::Storage {
            detail: detail.into(),
        },
    }
}

fn reject(reason: RejectReason) -> Error {
    Error::Rejected { reason }
}

fn invalid(detail: &str) -> Error {
    reject(RejectReason::Invalid {
        detail: detail.into(),
    })
}

fn closed() -> Error {
    reject(RejectReason::Closed)
}

fn internal(what: &str) -> Error {
    reject(RejectReason::Internal { what: what.into() })
}

fn retry_serialization() -> Error {
    Error::Retry {
        reason: RetryReason::Serialization {
            txn: TxnId::from_raw(7),
            on: ConflictOn::Catalog,
        },
    }
}

fn quarantined_reply() -> Error {
    Error::Fatal {
        reason: FatalReason::Quarantined { what: NAMES.into() },
    }
}

/// One row of the class table: a failure, its class, whether it ends the transaction, and the
/// reply a client receives.
struct Row {
    error: write::Error,
    class: Class,
    ends: bool,
    /// `None` for a failure no caller maps to a reply.
    reply: Option<Error>,
}

fn row(error: write::Error, class: Class, ends: bool, reply: Error) -> Row {
    Row {
        error,
        class,
        ends,
        reply: Some(reply),
    }
}

fn exec_row(error: exec::Error, class: Class, ends: bool, reply: Error) -> Row {
    row(error.into(), class, ends, reply)
}

fn transaction_rows() -> Vec<Row> {
    vec![
        row(
            write::Error::Transactions(mvcc::Error::Corrupt(page())),
            Class::Transactions,
            true,
            storage_failure("a commit log page is damaged: page 3 fails its checksum"),
        ),
        row(
            write::Error::Transactions(mvcc::Error::Unread(PageError {
                pid: Pid::from_raw(3),
                damage: Damage::Unreadable,
            })),
            Class::Transactions,
            true,
            storage_failure("page 3 is unreadable"),
        ),
        row(
            write::Error::Transactions(mvcc::Error::Exhausted),
            Class::Transactions,
            true,
            storage_failure("every transaction id is spent"),
        ),
        row(
            write::Error::Transactions(mvcc::Error::History(btree::Error::Rot(
                btree::Rot::Malformed(Pid::from_raw(3)),
            ))),
            Class::Transactions,
            true,
            storage_failure(
                "the record of the retention window is damaged: page 3 is not a node of its tree",
            ),
        ),
        row(
            write::Error::Transactions(mvcc::Error::Closed),
            Class::Transactions,
            true,
            closed(),
        ),
    ]
}

fn storage_rows() -> Vec<Row> {
    vec![
        row(
            quarantined(By::Met),
            Class::Damage,
            true,
            quarantined_reply(),
        ),
        row(
            quarantined(By::Transactions),
            Class::Transactions,
            true,
            quarantined_reply(),
        ),
        row(
            quarantined(By::Found),
            Class::Found,
            true,
            quarantined_reply(),
        ),
        row(
            quarantined(By::Admitted),
            Class::Refused,
            false,
            quarantined_reply(),
        ),
        row(
            write::Error::Unarmed(storage::Unarmed::LogBlock(Lsn::from_raw(3))),
            Class::Refused,
            false,
            storage_failure("the log block holding LSN 3 cannot be read"),
        ),
        row(
            write::Error::Unread(storage::Unread::Page(PageError {
                pid: Pid::from_raw(3),
                damage: Damage::Unreadable,
            })),
            Class::Refused,
            false,
            storage_failure("page 3 is unreadable"),
        ),
        row(
            write::Error::Unread(storage::Unread::Log(storage::LogUnread::Block(
                Lsn::from_raw(3),
            ))),
            Class::Refused,
            false,
            storage_failure("the log block at LSN 3 is unreadable"),
        ),
        row(
            write::Error::Corrupt(Rot::NoKeyIndex("r".into())),
            Class::Damage,
            true,
            storage_failure("relation r has no key index"),
        ),
    ]
}

/// Returns the refusal of a plan past the allowance of its text.
fn spent() -> Spent {
    let _spend = Spend::of_tokens(0);
    limit::charge(Pass::Plan, usize::MAX).expect_err("no allowance is as large")
}

fn outcome_rows() -> Vec<Row> {
    vec![
        row(
            write::Error::Rejected(Rejection::UserError {
                message: "m".into(),
            }),
            Class::Reject,
            false,
            reject(RejectReason::UserError {
                message: "m".into(),
            }),
        ),
        row(
            write::Error::Denied("d".into()),
            Class::Reject,
            false,
            reject(RejectReason::Denied { detail: "d".into() }),
        ),
        row(
            write::Error::Spent(spent()),
            Class::Reject,
            false,
            invalid("the text spends past this build's limits planning it"),
        ),
        row(
            write::Error::Exec(exec::Error::Spent(spent())),
            Class::Reject,
            false,
            invalid(&spent().to_string()),
        ),
        row(
            write::Error::SequenceExhausted,
            Class::Reject,
            false,
            invalid("the generated counter exhausted its integer range"),
        ),
        row(
            write::Error::Refused(vec![("c".into(), "d".into())]),
            Class::Reject,
            false,
            reject(RejectReason::SchemaRefused {
                operator: String::new(),
                detail: "constraint c is not admitted: d".into(),
            }),
        ),
        row(
            write::Error::Unscanned {
                source: "f".into(),
                line: 2,
                detail: "d".into(),
            },
            Class::Reject,
            false,
            reject(RejectReason::BadInput {
                source: "f".into(),
                line: 2,
                detail: "d".into(),
            }),
        ),
        row(
            write::Error::FileChanged("f".into()),
            Class::Retry,
            true,
            Error::Retry {
                reason: RetryReason::FileChanged { path: "f".into() },
            },
        ),
        row(
            write::Error::Serialization {
                txn: 9,
                conflict: serialization(),
            },
            Class::Retry,
            true,
            Error::Retry {
                reason: RetryReason::Serialization {
                    txn: TxnId::from_raw(9),
                    on: ConflictOn::Catalog,
                },
            },
        ),
        row(write::Error::Closed, Class::Reject, false, closed()),
        Row {
            error: write::Error::Blocked {
                on: write::Awaited::Writer {
                    xid: Xid::from_raw(5),
                    heap: 0,
                },
                rerun: Rerun::at_start(),
            },
            class: Class::Suspended,
            ends: false,
            reply: None,
        },
    ]
}

fn past_rows() -> Vec<Row> {
    vec![
        exec_row(
            exec::Error::HistoryUnavailable {
                oldest: storage::Position {
                    epoch: 1,
                    lsn: Lsn::from_raw(2),
                    life: Life::from_le_bytes(3u64.to_le_bytes()),
                },
            },
            Class::Reject,
            false,
            reject(RejectReason::HistoryUnavailable {
                oldest: Position {
                    epoch: 1,
                    lsn: 2,
                    history: 3,
                },
            }),
        ),
        exec_row(
            exec::Error::OffHistory {
                at: storage::Position {
                    epoch: 1,
                    lsn: Lsn::from_raw(2),
                    life: Life::from_le_bytes(3u64.to_le_bytes()),
                },
                forgotten: true,
            },
            Class::Reject,
            false,
            reject(RejectReason::HistoryForgotten {
                position: Position {
                    epoch: 1,
                    lsn: 2,
                    history: 3,
                },
            }),
        ),
        exec_row(
            exec::Error::WrongVersion { version: 3 },
            Class::Reject,
            false,
            reject(RejectReason::WrongVersion { version: 3 }),
        ),
    ]
}

fn exec_rows() -> Vec<Row> {
    vec![
        exec_row(
            exec::Error::Fault(Fault::DivisionByZero),
            Class::Reject,
            false,
            reject(RejectReason::Faulted {
                fault: Fault::DivisionByZero,
            }),
        ),
        exec_row(
            exec::Error::StatementLimit(Exceeded::Spill {
                limit: 20,
                grant: 10,
            }),
            Class::Reject,
            false,
            reject(RejectReason::StatementLimit {
                limit: Limit::Memory { bytes: 10 },
            }),
        ),
        exec_row(
            exec::Error::Serialization(serialization()),
            Class::Retry,
            true,
            retry_serialization(),
        ),
        exec_row(
            exec::Error::Page(page()),
            Class::Damage,
            true,
            storage_failure("page 3 fails its checksum"),
        ),
        exec_row(
            exec::Error::OrphanEntry(9),
            Class::Found,
            true,
            storage_failure("an entry of index 9 names no version"),
        ),
        exec_row(
            exec::Error::Spill(IoError::Full),
            Class::Reject,
            false,
            storage_failure("the spill file failed: the device is full"),
        ),
        exec_row(
            exec::Error::Corrupt(exec::Rot::SpillShort),
            Class::Damage,
            true,
            storage_failure("a spilled extent reads back short"),
        ),
        exec_row(
            exec::Error::Unsupported("x".into()),
            Class::Reject,
            false,
            invalid("x does not run in this engine yet"),
        ),
        exec_row(
            exec::Error::NoCaller,
            Class::Reject,
            false,
            invalid("`caller` in a statement does not run in this engine yet"),
        ),
        exec_row(
            exec::Error::Rejected {
                source: String::new(),
                line: 0,
                detail: "r".into(),
            },
            Class::Reject,
            false,
            reject(RejectReason::BadInput {
                source: String::new(),
                line: 0,
                detail: "r".into(),
            }),
        ),
        exec_row(
            exec::Error::Cancelled,
            Class::Reject,
            false,
            reject(RejectReason::Cancelled),
        ),
        exec_row(
            exec::Error::Overloaded,
            Class::Retry,
            true,
            Error::Retry {
                reason: RetryReason::Overloaded {
                    retry_after: Duration::ZERO,
                },
            },
        ),
        exec_row(
            exec::Error::DeadlineExceeded,
            Class::Reject,
            false,
            reject(RejectReason::DeadlineExceeded),
        ),
        exec_row(
            exec::Error::TransactionExpired(Duration::from_secs(5)),
            Class::Reject,
            false,
            reject(RejectReason::TransactionExpired {
                limit: Duration::from_secs(5),
                idle: false,
            }),
        ),
        exec_row(
            exec::Error::MissingFunction("h".into()),
            Class::Reject,
            false,
            Error::Fatal {
                reason: FatalReason::MissingFunction {
                    function: "h".into(),
                },
            },
        ),
        exec_row(
            exec::Error::OtherVersion("h".into()),
            Class::Checker,
            false,
            internal("host function `h` is bound at the version its declaration names"),
        ),
        exec_row(
            exec::Broken::Unreachable.into(),
            Class::Checker,
            false,
            internal("an evaluation reaches no `Unreachable`"),
        ),
    ]
}

fn broken_row(b: write::Broken, class: Class, what: &str) -> Row {
    row(b.into(), class, false, internal(what))
}

/// Returns a row for each variant of `write::Broken`.
fn broken_rows() -> Vec<Row> {
    let mut rows = store_broken_rows();
    rows.extend(term_broken_rows());
    rows.extend(call_broken_rows());
    rows
}

fn store_broken_rows() -> Vec<Row> {
    use write::Broken as B;
    let plan = || crate::plan::Broken::GroupFieldMissing;
    let c = Class::Checker;
    vec![
        broken_row(B::StatementPlan(plan()), c, "a group has a key and rows"),
        broken_row(
            B::Unheld {
                call: "web-1.0::q".into(),
                term: adtb_lang::kernel::Tm(7),
            },
            c,
            "the stored plan of `web-1.0::q` holds each term its calls evaluate, not term 7",
        ),
        broken_row(
            B::Delta(crate::delta::Broken::Compile(exec::Broken::EmptyRange)),
            c,
            "an aggregate that is not an Option ranges over a nonempty range",
        ),
        broken_row(
            B::DuplicateKey(vec![1]),
            c,
            "a duplicate of key [1] in a unique index",
        ),
        broken_row(
            B::UnsortedBuild(vec![1]),
            c,
            "a bulk build's entry [1] is not above the one before it",
        ),
        broken_row(
            B::DenialNotSet(Val::Int(1)),
            c,
            "a denial query returns a set, found Int(1)",
        ),
        broken_row(
            B::UniqueUnindexed {
                position: 1,
                relation: "r".into(),
            },
            c,
            "unique 1 of relation r has an index",
        ),
        broken_row(
            B::IndexUndeclared {
                index: 7,
                relation: "r".into(),
            },
            c,
            "index 7 of relation r is declared as the catalog holds it",
        ),
    ]
}

/// Returns the refusal of a record node typed `I64`.
fn ill_typed() -> adtb_lang::kernel::Invalid {
    use adtb_lang::kernel::{Kind, Terms, validate_node};
    use adtb_lang::types::{Base, Ty};
    let mut terms = Terms::default();
    let t = terms.add_ill_typed(Kind::Record(Vec::new()), Ty::Base(Base::I64));
    validate_node(&catalog::engine_schema(), &terms, t).expect_err("the node breaks its rule")
}

fn term_broken_rows() -> Vec<Row> {
    use adtb_lang::kernel::Kind;
    use adtb_lang::textual::PrintError;
    use write::{Broken as B, TermKind};
    let kind = || TermKind(Kind::Record(Vec::new()));
    let c = Class::Checker;
    vec![
        broken_row(B::ReadOnly, c, "a read-only transaction runs no write"),
        broken_row(
            B::CommitRow("a commit inserts one `Commit` row"),
            c,
            "a commit inserts one `Commit` row",
        ),
        broken_row(
            B::CommitChanges("why".to_owned()),
            c,
            "a commit's change set is unencoded: why",
        ),
        broken_row(
            B::Untracked,
            c,
            "an untracked read runs no write and has no safety",
        ),
        broken_row(B::ScanPathNotText, c, "a file scan's path is a Text"),
        broken_row(
            B::RowsNotSet(Val::Int(1)),
            c,
            "a write's rows are a set, found Int(1)",
        ),
        broken_row(
            B::ResultNotSet(Val::Int(1)),
            c,
            "a set-valued item evaluates to a set, not Int(1)",
        ),
        broken_row(B::FailNotText, c, "`fail` takes a Text"),
        broken_row(B::NoArm(2), c, "a case has an arm for constructor 2"),
        broken_row(
            B::Unreachable,
            c,
            "evaluation reaches no position that exhaustiveness or a dominating test excludes",
        ),
        broken_row(
            B::NotAWrite(kind()),
            c,
            "a write term is a write, found Record([])",
        ),
        broken_row(B::ReplaceNotLam, c, "a replace's new value is a `Lam`"),
        broken_row(
            B::RejectsWraps(kind()),
            c,
            "`rejects into` wraps an insert or upsert, not Record([])",
        ),
        broken_row(
            B::NotABoundWrite(kind()),
            c,
            "a bound write is a replace, an upsert or `rejects into`, found Record([])",
        ),
        broken_row(
            B::ScanUnread,
            c,
            "each file scan is read before its statement runs",
        ),
        broken_row(
            B::DrawnOutsideRow(3),
            c,
            "fresh value 3 is drawn for the row of a set that holds it",
        ),
        broken_row(
            B::RejectedRowNotRecord,
            c,
            "`RejectedRow` is a declared record",
        ),
        broken_row(
            B::NoUnique(2),
            c,
            "an upsert names unique 2 of its relation",
        ),
        broken_row(
            B::ReferenceUnindexed {
                relation: "r".into(),
                field: "f".into(),
            },
            c,
            "a reference field has an index: r.f has none",
        ),
        broken_row(
            B::IllTyped(ill_typed()),
            c,
            "a constraint's kernel term Tm(0) satisfies its kind's typing rule: a record is not \
             typed by a record",
        ),
        broken_row(
            B::Unprintable(PrintError {
                message: "p".into(),
            }),
            c,
            "printing a cell: PrintError { message: \"p\" }",
        ),
        broken_row(
            B::Unexplained(Unnamed::Heap(HeapId::from_raw(7))),
            c,
            "explaining a plan: heap 7 is no heap of a relation",
        ),
    ]
}

fn call_broken_rows() -> Vec<Row> {
    use write::Broken as B;
    let c = Class::Checker;
    vec![
        broken_row(
            B::NoValueOutcome,
            c,
            "a statement of one item has one outcome",
        ),
        broken_row(
            B::NoSettingOutcome,
            c,
            "a statement of one item has one outcome",
        ),
        broken_row(
            B::NoPointOutcome,
            c,
            "a statement of one item has one outcome",
        ),
        broken_row(
            B::NoTrialOutcome,
            c,
            "a trial of one statement has one outcome",
        ),
        broken_row(
            B::KeyNotInt {
                relation: "sys::calls",
            },
            c,
            "a key of `sys::calls` is an I64",
        ),
        broken_row(B::ExportNotSetTyped, c, "an export's source is a set"),
        broken_row(B::ExportNotSet, c, "an export's source is a set"),
        broken_row(B::SettingNotRecord, c, "a setting's value is a record"),
        broken_row(
            B::SettingField("f".into()),
            c,
            "a setting's value has field `f`",
        ),
        broken_row(
            B::Catalog(Box::new(catalog::Broken::Unsettled)),
            c,
            "a settled source's schema takes no relation as added later",
        ),
        broken_row(
            B::EngineCtor {
                ctor: adtb_lang::ids::engine_ctor::ROLE,
                detail: "is not declared".into(),
            },
            c,
            &format!(
                "engine constructor {} is not declared",
                adtb_lang::ids::engine_ctor::ROLE
            ),
        ),
        broken_row(B::PlanRow, c, "a stored plan is a row of `catalog::plans`"),
        broken_row(
            B::Unserved("web-1.0::names".into()),
            c,
            "a registration serves `web-1.0::names`",
        ),
        broken_row(
            B::StatsUnkeyed(RelId(3)),
            c,
            "each constructor and field of relation 3 has an id",
        ),
        broken_row(
            B::PastRange {
                row: "sys::commit_times".into(),
                field: "lsn",
            },
            c,
            "`lsn` of a row of sys::commit_times is past the range of an I64",
        ),
        broken_row(
            B::NoDenial("app::c".into()),
            c,
            "constraint or check app::c has a checked term",
        ),
        broken_row(
            B::ChecksSpent,
            c,
            "the running schema's checks spend past no text",
        ),
        broken_row(
            B::Unadmitted {
                len: 9000,
                limit: 8000,
            },
            c,
            "a heap writes every row its admission passed, found 9000 bytes against the limit of 8000",
        ),
        broken_row(
            B::NoDirectory,
            c,
            "a heap the write path writes has a directory",
        ),
        broken_row(
            B::RetagOtherSum { from: 4, to: 9 },
            c,
            "a retag moves a row within its relation, found heap 4 to heap 9",
        ),
        broken_row(
            B::Unencodable(crate::heap::Unencodable::Arity {
                expected: 2,
                found: 3,
            }),
            c,
            "a heap is handed rows of its layout, found a row of 3 fields where its layout has 2",
        ),
        broken_row(
            B::KeptTooLarge {
                len: 9000,
                limit: 8000,
            },
            c,
            "a version vacuum moves fits its history heap, found 9000 bytes over the limit of 8000",
        ),
        broken_row(
            B::Undispatched("print schema"),
            c,
            "`print schema` runs before the write path's command runner",
        ),
    ]
}

/// The number of slots [`slot`] gives.
const SLOTS: usize = 97;

/// Returns the slot of `e`'s variant, of the variant it holds where its class depends on it.
/// Every arm has its own slot, numbered from 0 with none skipped.
fn slot(e: &write::Error) -> usize {
    use write::Broken as B;
    match e {
        write::Error::Rejected(_) => 0,
        write::Error::Quarantined { by, .. } => match by {
            By::Met => 1,
            By::Found => 2,
            By::Admitted => 3,
            By::Transactions => 4,
        },
        write::Error::Transactions(e) => match e {
            mvcc::Error::Corrupt(_) => 5,
            mvcc::Error::Unread(_) => 90,
            mvcc::Error::Exhausted => 6,
            mvcc::Error::History(_) => 7,
            mvcc::Error::Closed => 8,
        },
        write::Error::Corrupt(_) => 9,
        write::Error::Unarmed(_) => 74,
        write::Error::Unread(storage::Unread::Page(_)) => 88,
        write::Error::Unread(storage::Unread::Log(_)) => 89,
        write::Error::Denied(_) => 10,
        write::Error::Spent(_) => 93,
        write::Error::SequenceExhausted => 11,
        write::Error::Refused(_) => 12,
        write::Error::FileChanged(_) => 13,
        write::Error::Unscanned { .. } => 96,
        write::Error::Serialization { .. } => 91,
        write::Error::Closed => 14,
        write::Error::Blocked { .. } => 15,
        write::Error::Exec(e) => exec_slot(e),
        write::Error::Internal(b) => match b.as_ref() {
            B::Delta(_) => 33,
            B::StatementPlan(_) => 34,
            B::Unheld { .. } => 87,
            B::DuplicateKey(_) => 35,
            B::DenialNotSet(_) => 36,
            B::UniqueUnindexed { .. } => 37,
            B::ReadOnly => 39,
            B::ScanPathNotText => 40,
            B::RowsNotSet(_) => 41,
            B::FailNotText => 42,
            B::NoArm(_) => 43,
            B::Unreachable => 44,
            B::NotAWrite(_) => 45,
            B::ReplaceNotLam => 46,
            B::RejectsWraps(_) => 47,
            B::NotABoundWrite(_) => 48,
            B::ScanUnread => 49,
            B::DrawnOutsideRow(_) => 95,
            B::RejectedRowNotRecord => 50,
            B::NoUnique(_) => 51,
            B::ReferenceUnindexed { .. } => 52,
            B::IllTyped(_) => 53,
            B::Unprintable(_) => 54,
            B::Unexplained(_) => 80,
            B::NoValueOutcome => 55,
            B::NoSettingOutcome => 56,
            B::NoPointOutcome => 57,
            B::NoTrialOutcome => 58,
            B::KeyNotInt { .. } => 59,
            B::ExportNotSetTyped => 60,
            B::ExportNotSet => 61,
            B::SettingNotRecord => 62,
            B::SettingField(_) => 63,
            B::Catalog(_) => 64,
            B::EngineCtor { .. } => 78,
            B::PastRange { .. } => 79,
            B::StatsUnkeyed(_) => 82,
            B::Unserved(_) => 83,
            B::PlanRow => 84,
            B::Untracked => 85,
            B::NoDenial(_) => 66,
            B::ChecksSpent => 65,
            B::Unadmitted { .. } => 67,
            B::IndexUndeclared { .. } => 68,
            B::UnsortedBuild(_) => 69,
            B::CommitRow(_) => 92,
            B::CommitChanges(_) => 73,
            B::NoDirectory => 75,
            B::Unencodable(_) => 76,
            B::RetagOtherSum { .. } => 86,
            B::KeptTooLarge { .. } => 77,
            B::ResultNotSet(_) => 72,
            B::Undispatched(_) => 71,
        },
    }
}

/// Returns the slot of executor failure `e`, numbered with those of [`slot`].
fn exec_slot(e: &exec::Error) -> usize {
    match e {
        exec::Error::Fault(_) => 16,
        exec::Error::StatementLimit(_) => 17,
        exec::Error::Serialization(_) => 18,
        exec::Error::Page(_) => 19,
        exec::Error::OrphanEntry(_) => 20,
        exec::Error::Spill(_) => 21,
        exec::Error::Corrupt(_) => 22,
        exec::Error::Unsupported(_) => 23,
        exec::Error::NoCaller => 24,
        exec::Error::Rejected { .. } => 25,
        exec::Error::Cancelled => 26,
        exec::Error::DeadlineExceeded => 27,
        exec::Error::TransactionExpired(_) => 81,
        exec::Error::MissingFunction(_) => 28,
        exec::Error::OtherVersion(_) => 29,
        exec::Error::Internal(_) => 30,
        exec::Error::HistoryUnavailable { .. } => 31,
        exec::Error::WrongVersion { .. } => 32,
        exec::Error::OffHistory { .. } => 38,
        exec::Error::Overloaded => 70,
        exec::Error::Spent(_) => 94,
    }
}

#[test]
fn each_failure_is_of_its_class_and_ends_and_replies_as_its_row_states() {
    let schema = catalog::engine_schema();
    let rows: Vec<Row> = (transaction_rows().into_iter())
        .chain(storage_rows())
        .chain(outcome_rows())
        .chain(exec_rows())
        .chain(past_rows())
        .chain(broken_rows())
        .collect();
    let mut slots: Vec<usize> = rows.iter().map(|r| slot(&r.error)).collect();
    slots.sort_unstable();
    assert_eq!((0..SLOTS).collect::<Vec<_>>(), slots);
    let mut wrong = Vec::new();
    for Row {
        error,
        class,
        ends,
        reply,
    } in rows
    {
        let got_class = error.class();
        let got_ends = got_class.ends();
        let shown = format!("{error:?}");
        let got = reply.is_some().then(|| {
            Error::of_mapped(
                &schema,
                TxnId::from_raw(7),
                write::Mapped::unmapped_for_test(error),
                |_: &BTreeMap<_, _>| NAMES.into(),
                |_| None,
            )
        });
        if got_class != class || got_ends != ends || got != reply {
            wrong.push(format!(
                "{shown}: {got_class:?}, want {class:?}; ends {got_ends}, want {ends}; \
                 reply {got:?}, want {reply:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

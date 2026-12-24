use std::fmt;

use adtb_lang::ids::CatCtorId;
use adtb_lang::kernel::{Const, Invalid, Kind, Tm};
use adtb_lang::textual::PrintError;
use adtb_lang::types::RelId;

use crate::exec::{self, Val};
use crate::plan;
use crate::{catalog, delta};

use adtb_store::storage::Quarantine;

use super::{Awaited, Error, Rejection};

/// A guarantee of the checker, the planner or the write path that does not hold.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub enum Broken {
    /// Compiling a schema's incremental checks breaks a guarantee of the checker or the planner.
    Delta(delta::Broken),
    /// Planning a statement's read breaks a guarantee of the checker or the normaliser.
    StatementPlan(plan::Broken),
    /// A call of registered `call`, as `bundle::name`, evaluates term `term`, of which the
    /// programs of its `Current` plan hold none.
    Unheld {
        call: String,
        term: Tm,
    },
    DuplicateKey(Vec<u8>),
    /// A bulk build was handed this entry after one not below it.
    UnsortedBuild(Vec<u8>),
    DenialNotSet(Val),
    /// An incremental check of the named constraint whose triggering change is empty reports a
    /// violation.
    IdleDeltaReports(String),
    UniqueUnindexed {
        position: usize,
        relation: String,
    },
    /// A unique index of the catalog holds neither the key, a declared unique nor an old key.
    UniqueUnnamed {
        index: u64,
        relation: String,
    },
    KeyNotFields(String),
    ReadOnly,
    /// A commit's `Commit` row of `catalog::audit` breaks what the statement in place holds.
    CommitRow(&'static str),
    /// The change set of a commit has no encoding its `Commit` row holds, for this reason.
    CommitChanges(String),
    /// A read the serializer does not know wrote, committed or asked for its safety.
    Untracked,
    ScanPathNotText,
    RowsNotSet(Val),
    /// A set-typed item of a statement evaluates to another value.
    ResultNotSet(Val),
    FailNotText,
    NoArm(u32),
    Unreachable,
    NotAWrite(TermKind),
    ReplaceNotLam,
    RejectsWraps(TermKind),
    NotABoundWrite(TermKind),
    ScanUnread,
    RejectedRowNotRecord,
    NoUnique(u32),
    ReferenceUnindexed {
        relation: String,
        field: String,
    },
    /// A constraint's normal form, or a statement's term as the write path rewrites it, breaks a
    /// kernel typing rule or reads a variable nothing binds.
    IllTyped(Invalid),
    Unprintable(PrintError),
    /// A plan `explain` describes names what the schema or the catalog does not hold.
    Unexplained(plan::Unnamed),
    NoValueOutcome,
    NoSettingOutcome,
    NoPointOutcome,
    NoTrialOutcome,
    /// A key of the named engine relation was another value than an `I64`.
    KeyNotInt {
        relation: &'static str,
    },
    ExportNotSetTyped,
    ExportNotSet,
    SettingNotRecord,
    SettingField(String),
    /// A catalog call breaks a guarantee of the catalog.
    Catalog(Box<catalog::Broken>),
    /// The schema declares engine constructor `ctor` otherwise than the engine gives it, as
    /// `detail` states.
    EngineCtor {
        ctor: CatCtorId,
        detail: String,
    },
    /// A row of `catalog::plans` is not of its type, or the plan of a registered call has no
    /// principal or no root.
    PlanRow,
    /// The checker took this registered query, `BUNDLE::QUERY`, as served, and no registration
    /// serves it.
    Unserved(String),
    /// A constructor or field of the statistics of this relation has no catalog id.
    StatsUnkeyed(RelId),
    /// Field `field` of a row of the engine relation `row` takes a value from the transactions
    /// layer past the range of an `I64`.
    PastRange {
        row: String,
        field: &'static str,
    },
    /// The program of a checked schema holds no term of the constraint or check of this
    /// qualified name.
    NoDenial(String),
    /// Building the incremental checks of the schema the engine runs spent past a text's allowance.
    ChecksSpent,
    /// A heap refused as too large a row of a change set `check_sizes` admitted, `len` bytes long
    /// against the heap's `limit`.
    Unadmitted {
        len: usize,
        limit: usize,
    },
    /// A heap the write path writes has no directory.
    NoDirectory,
    /// A heap was handed a row its layout cannot encode.
    Unencodable(crate::heap::Unencodable),
    /// A retag from heap `from` named heap `to`, outside its relation.
    RetagOtherSum {
        from: u32,
        to: u32,
    },
    /// A version vacuum moves to its history heap is `len` bytes, past the `limit` of that heap.
    KeptTooLarge {
        len: usize,
        limit: usize,
    },
    /// The command of these words reached the write path's command runner, which its caller runs.
    Undispatched(&'static str),
}

/// A term's kind, equal to another when the kinds are equal, a float constant by its bits.
#[derive(Clone, Debug)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub struct TermKind(pub Kind);

impl PartialEq for TermKind {
    fn eq(&self, other: &TermKind) -> bool {
        match (self.0.as_const(), other.0.as_const()) {
            (Some(Const::Float(a)), Some(Const::Float(b))) => a.to_bits() == b.to_bits(),
            _ => self.0 == other.0,
        }
    }
}

impl Eq for TermKind {}

impl From<Broken> for Error {
    fn from(b: Broken) -> Error {
        Error::Internal(Box::new(b))
    }
}

impl From<delta::Broken> for Error {
    fn from(b: delta::Broken) -> Error {
        Broken::Delta(b).into()
    }
}

/// Returns `e` as a person reads it, each quarantined object named by `name`.
pub(super) fn detail_naming(e: &Error, name: impl Fn(Quarantine) -> String) -> String {
    match e {
        Error::Rejected(r) => rejection(r),
        Error::Quarantined { objects, .. } => {
            format!("{} is quarantined", super::quarantine::named(objects, name))
        }
        Error::Transactions(e) => e.to_string(),
        Error::Unarmed(why) => why.to_string(),
        Error::Unread(unread) => unread.to_string(),
        Error::Corrupt(r) => r.to_string(),
        Error::Denied(detail) => detail.clone(),
        Error::SequenceExhausted => "the generated counter exhausted its integer range".to_owned(),
        Error::Internal(b) => b.to_string(),
        Error::Exec(e) => exec::detail(e),
        Error::Refused(why) => why
            .iter()
            .map(|(c, d)| format!("constraint {c} is not admitted: {d}"))
            .collect::<Vec<_>>()
            .join("\n"),
        Error::FileChanged(path) => format!("`{path}` changed since the transaction read it"),
        Error::Serialization { txn, .. } => {
            format!("transaction {txn} conflicts with a concurrent one")
        }
        Error::Closed => "the engine is closed".to_owned(),
        Error::Blocked { on, .. } => match on {
            Awaited::Writer { xid, .. } => {
                format!("the statement waits for transaction {}", xid.get())
            }
            Awaited::Gate(gate) => {
                format!("the statement waits for transaction {}", gate.xid().get())
            }
            Awaited::SafeSnapshot => "the statement waits for a safe snapshot".to_owned(),
            Awaited::Vacuum => "the command waits for a vacuum".to_owned(),
            Awaited::BundleWriter => "the command waits to write the deployed bundles".to_owned(),
        },
    }
}

/// Returns `e` as a person reads it, each quarantined object named by its kind and id.
pub(crate) fn detail(e: &Error) -> String {
    detail_naming(e, |o| match o {
        Quarantine::Database => "the database".to_owned(),
        Quarantine::Heap(id) => format!("heap {id}"),
        Quarantine::Index(id) => format!("index {id}"),
    })
}

fn rejection(r: &Rejection) -> String {
    match r {
        Rejection::Violated { constraint, .. } => format!("constraint {constraint} is violated"),
        Rejection::KeyViolation { relation, .. } => {
            format!("two rows of relation {} hold one key", relation.0)
        }
        Rejection::KeyChanged { relation } => {
            format!(
                "an update gave a row of relation {} another key",
                relation.0
            )
        }
        Rejection::NotOpen { ctor, stage } => {
            format!("{ctor} takes no write while {}", stage.name())
        }
        Rejection::UserError { message } => message.clone(),
        Rejection::Invalid { detail } => detail.clone(),
        Rejection::RowTooLarge { size, limit, .. } => {
            format!("a row of {size} bytes is over the limit of {limit}")
        }
        Rejection::KeyTooLarge { size, limit, .. } => {
            format!("an index key of {size} bytes is over the limit of {limit}")
        }
    }
}

fn unheld(f: &mut fmt::Formatter<'_>, call: &str, term: Tm) -> fmt::Result {
    write!(
        f,
        "the stored plan of `{call}` holds each term its calls evaluate, not term {}",
        term.0
    )
}

impl fmt::Display for Broken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Broken::StatementPlan(b) => write!(f, "{b}"),
            Broken::Unheld { call, term } => unheld(f, call, *term),
            Broken::Delta(b) => write!(f, "{b}"),
            Broken::DuplicateKey(key) => write!(f, "a duplicate of key {key:?} in a unique index"),
            Broken::UnsortedBuild(entry) => write!(
                f,
                "a bulk build's entry {entry:?} is not above the one before it"
            ),
            Broken::DenialNotSet(v) => write!(f, "a denial query returns a set, found {v:?}"),
            Broken::IdleDeltaReports(c) => write!(
                f,
                "an incremental check of `{c}` whose triggering change is empty reports a violation"
            ),
            Broken::UniqueUnindexed { position, relation } => {
                write!(f, "unique {position} of relation {relation} has an index")
            }
            Broken::UniqueUnnamed { index, relation } => write!(
                f,
                "unique index {index} of relation {relation} holds a named unique"
            ),
            Broken::KeyNotFields(relation) => write!(f, "the key of {relation} is fields"),
            Broken::ReadOnly => f.write_str("a read-only transaction runs no write"),
            Broken::CommitRow(holds) => f.write_str(holds),
            Broken::CommitChanges(why) => write!(f, "a commit's change set is unencoded: {why}"),
            Broken::Untracked => f.write_str("an untracked read runs no write and has no safety"),
            Broken::ScanPathNotText => f.write_str("a file scan's path is a Text"),
            Broken::RowsNotSet(v) => write!(f, "a write's rows are a set, found {v:?}"),
            Broken::ResultNotSet(v) => write!(f, "a set-valued item evaluates to a set, not {v:?}"),
            Broken::FailNotText => f.write_str("`fail` takes a Text"),
            Broken::NoArm(c) => write!(f, "a case has an arm for constructor {c}"),
            Broken::Unadmitted { len, limit } => write!(
                f,
                "a heap writes every row its admission passed, found {len} bytes against the limit of {limit}"
            ),
            Broken::Unreachable => f.write_str(
                "evaluation reaches no position that exhaustiveness or a dominating test excludes",
            ),
            Broken::NotAWrite(k) => write!(f, "a write term is a write, found {:?}", k.0),
            Broken::ReplaceNotLam => f.write_str("a replace's new value is a `Lam`"),
            Broken::RejectsWraps(k) => {
                write!(f, "`rejects into` wraps an insert or upsert, not {:?}", k.0)
            }
            Broken::NotABoundWrite(k) => write!(
                f,
                "a bound write is a replace, an upsert or `rejects into`, found {:?}",
                k.0
            ),
            Broken::ScanUnread => f.write_str("each file scan is read before its statement runs"),
            Broken::RejectedRowNotRecord => f.write_str("`RejectedRow` is a declared record"),
            Broken::NoUnique(i) => write!(f, "an upsert names unique {i} of its relation"),
            Broken::NoDirectory => f.write_str("a heap the write path writes has a directory"),
            Broken::Unencodable(e) => write!(f, "a heap is handed rows of its layout, found {e}"),
            Broken::RetagOtherSum { from, to } => write!(
                f,
                "a retag moves a row within its relation, found heap {from} to heap {to}"
            ),
            Broken::KeptTooLarge { len, limit } => write!(
                f,
                "a version vacuum moves fits its history heap, found {len} bytes over the limit of {limit}"
            ),
            Broken::Undispatched(c) => {
                write!(f, "`{c}` runs before the write path's command runner")
            }
            Broken::ReferenceUnindexed { relation, field } => write!(
                f,
                "a reference field has an index: {relation}.{field} has none"
            ),
            Broken::IllTyped(e) => write!(
                f,
                "a constraint's kernel term {:?} satisfies its kind's typing rule: {}",
                e.at(),
                e.reason()
            ),
            Broken::Unprintable(e) => write!(f, "printing a cell: {e:?}"),
            Broken::Unexplained(e) => write!(f, "explaining a plan: {e}"),
            Broken::NoValueOutcome | Broken::NoSettingOutcome | Broken::NoPointOutcome => {
                f.write_str("a statement of one item has one outcome")
            }
            Broken::NoTrialOutcome => f.write_str("a trial of one statement has one outcome"),
            Broken::KeyNotInt { relation } => write!(f, "a key of `{relation}` is an I64"),
            Broken::ExportNotSetTyped | Broken::ExportNotSet => {
                f.write_str("an export's source is a set")
            }
            Broken::SettingNotRecord => f.write_str("a setting's value is a record"),
            Broken::SettingField(name) => write!(f, "a setting's value has field `{name}`"),
            Broken::Catalog(b) => write!(f, "{b}"),
            Broken::EngineCtor { ctor, detail } => write!(f, "engine constructor {ctor} {detail}"),
            Broken::Unserved(q) => write!(f, "a registration serves `{q}`"),
            Broken::PlanRow => f.write_str("a stored plan is a row of `catalog::plans`"),
            Broken::StatsUnkeyed(RelId(r)) => {
                write!(f, "each constructor and field of relation {r} has an id")
            }
            Broken::PastRange { row, field } => {
                write!(f, "`{field}` of a row of {row} is past the range of an I64")
            }
            Broken::NoDenial(name) => write!(f, "constraint or check {name} has a checked term"),
            Broken::ChecksSpent => f.write_str("the running schema's checks spend past no text"),
        }
    }
}

#[cfg(test)]
mod tests {
    use adtb_lang::kernel::{Const, Kind};

    use super::TermKind;

    #[test]
    fn a_term_kind_holding_a_nan_constant_equals_itself() {
        let nan = TermKind(Kind::Const(Const::Float(f64::NAN)));
        assert_eq!(nan, nan.clone());
        assert_ne!(nan, TermKind(Kind::Const(Const::Float(1.0))));
    }
}

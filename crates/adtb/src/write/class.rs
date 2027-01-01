use crate::exec::{self, Class};
use adtb_store::storage::Holder;
use adtb_store::storage::PageError;

use super::{Broken, By, Error, Rot};

impl Error {
    #[cfg_attr(
        not(any(test, feature = "testing")),
        expect(
            unreachable_pub,
            reason = "goes if the testing feature stops exposing it"
        )
    )]
    pub fn class(&self) -> Class {
        match self {
            Error::FileChanged(_) | Error::Serialization { .. } => Class::Retry,
            Error::Rejected(_)
            | Error::Unscanned { .. }
            | Error::Denied(_)
            | Error::Spent(_)
            | Error::SequenceExhausted
            | Error::Refused(_)
            | Error::Closed => Class::Reject,
            Error::Corrupt(_) => Class::Damage,
            Error::Transactions(_) => Class::Transactions,
            Error::Unarmed(_) | Error::Unread(_) => Class::Refused,
            Error::Quarantined { by, .. } => by.class(),
            Error::Internal(b) => b.class(),
            Error::Blocked { .. } => Class::Suspended,
            Error::Exec(e) => e.class(),
        }
    }

    /// Returns the damage the failure met, if it is one not yet mapped: the page that failed
    /// verification under a statement or the transactions layer, the index of an entry naming
    /// an unused slot, or the holder of a heap a kept row is absent from.
    pub(crate) fn met(&self) -> Option<Met> {
        use exec::Error as X;
        match self {
            Error::Exec(X::Page(p)) => Some(Met::Page(*p)),
            Error::Exec(X::OrphanEntry(index)) => Some(Met::Orphan(*index)),
            Error::Transactions(e) => transactions_page(e).map(Met::Transactions),
            Error::Corrupt(Rot::Catalog(r)) => r.absent_from().map(Met::Absent),
            Error::Corrupt(Rot::NoKeyIndex(_) | Rot::NoRoot(_) | Rot::Unkeyed(_))
            | Error::Rejected(_)
            | Error::Quarantined { .. }
            | Error::Unarmed(_)
            | Error::Unread(_)
            | Error::Denied(_)
            | Error::Spent(_)
            | Error::SequenceExhausted
            | Error::Internal(_)
            | Error::Refused(_)
            | Error::Unscanned { .. }
            | Error::FileChanged(_)
            | Error::Serialization { .. }
            | Error::Closed
            | Error::Blocked { .. }
            | Error::Exec(
                X::Fault(_)
                | X::StatementLimit(_)
                | X::Serialization(_)
                | X::Spill(_)
                | X::Corrupt(_)
                | X::Unsupported(_)
                | X::Spent(_)
                | X::NoCaller
                | X::Rejected { .. }
                | X::Cancelled
                | X::Overloaded
                | X::DeadlineExceeded
                | X::TransactionExpired(_)
                | X::MissingFunction(_)
                | X::OtherVersion(_)
                | X::Internal(_)
                | X::HistoryUnavailable { .. }
                | X::OffHistory { .. }
                | X::WrongVersion { .. },
            ) => None,
        }
    }
}

/// The damage a write-path failure met.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Met {
    /// A page a statement read that failed verification.
    Page(PageError),
    /// An entry of the index with this owner names an unused slot.
    Orphan(u32),
    /// A page of the commit log or of the record of the retention window.
    Transactions(PageError),
    /// The holder of the heap a row the writes keep is absent from.
    Absent(Holder),
}

/// Returns the page whose damage, or whose read the device failed, made the transactions layer
/// refuse a call.
fn transactions_page(e: &crate::mvcc::Error) -> Option<PageError> {
    use crate::btree::Error as B;
    use crate::mvcc::Error as T;
    match e {
        T::Corrupt(p) | T::Unread(p) | T::History(B::Page(p)) => Some(*p),
        T::History(B::Rot(_) | B::TooLong { .. } | B::Key(_)) | T::Exhausted | T::Closed => None,
    }
}

impl By {
    fn class(self) -> Class {
        match self {
            By::Met => Class::Damage,
            By::Found => Class::Found,
            By::Admitted => Class::Refused,
            By::Transactions => Class::Transactions,
        }
    }
}

impl Broken {
    fn class(&self) -> Class {
        match self {
            Broken::Delta(_)
            | Broken::StatementPlan(_)
            | Broken::Unheld { .. }
            | Broken::DuplicateKey(_)
            | Broken::UnsortedBuild(_)
            | Broken::DenialNotSet(_)
            | Broken::CommitRow(_)
            | Broken::CommitChanges(_)
            | Broken::UniqueUnindexed { .. }
            | Broken::IndexUndeclared { .. }
            | Broken::ReadOnly
            | Broken::Untracked
            | Broken::ScanPathNotText
            | Broken::RowsNotSet(_)
            | Broken::ResultNotSet(_)
            | Broken::FailNotText
            | Broken::NoArm(_)
            | Broken::Unreachable
            | Broken::NotAWrite(_)
            | Broken::ReplaceNotLam
            | Broken::RejectsWraps(_)
            | Broken::NotABoundWrite(_)
            | Broken::ScanUnread
            | Broken::DrawnOutsideRow(_)
            | Broken::RejectedRowNotRecord
            | Broken::NoUnique(_)
            | Broken::ReferenceUnindexed { .. }
            | Broken::IllTyped(_)
            | Broken::Unprintable(_)
            | Broken::Unexplained(_)
            | Broken::NoValueOutcome
            | Broken::NoSettingOutcome
            | Broken::NoPointOutcome
            | Broken::NoTrialOutcome
            | Broken::KeyNotInt { .. }
            | Broken::ExportNotSetTyped
            | Broken::ExportNotSet
            | Broken::SettingNotRecord
            | Broken::SettingField(_)
            | Broken::Catalog(_)
            | Broken::EngineCtor { .. }
            | Broken::StatsUnkeyed(_)
            | Broken::Unserved(_)
            | Broken::PlanRow
            | Broken::PastRange { .. }
            | Broken::NoDenial(_)
            | Broken::ChecksSpent
            | Broken::Unadmitted { .. }
            | Broken::NoDirectory
            | Broken::Unencodable(_)
            | Broken::RetagOtherSum { .. }
            | Broken::KeptTooLarge { .. }
            | Broken::Undispatched(_) => Class::Checker,
        }
    }
}

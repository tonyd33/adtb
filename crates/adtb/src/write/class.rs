use crate::exec::{self, Class};
use crate::storage::PageError;
use crate::storage::policy::Holder;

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
            Error::FileChanged(_) => Class::Retry,
            Error::Rejected(_)
            | Error::Denied(_)
            | Error::SequenceExhausted
            | Error::Refused(_)
            | Error::Closed => Class::Reject,
            Error::Corrupt(_) => Class::Damage,
            Error::Transactions(_) => Class::Transactions,
            Error::Unarmed(_) => Class::Refused,
            Error::Quarantined { by, .. } => by.class(),
            Error::Internal(b) => b.class(),
            Error::Blocked { .. } => Class::Suspended,
            Error::Exec(e) => e.class(),
        }
    }

    /// Returns the damaged page the failure met, if the failure is one not yet mapped.
    #[cfg_attr(
        not(any(test, feature = "testing")),
        expect(
            unreachable_pub,
            reason = "goes if the testing feature stops exposing it"
        )
    )]
    pub fn page(&self) -> Option<PageError> {
        match self {
            Error::Exec(exec::Error::Page(p)) => Some(*p),
            _ => None,
        }
    }

    /// Returns the owner of the index whose entry names an unused slot, if the failure is one
    /// not yet mapped.
    #[cfg_attr(
        not(any(test, feature = "testing")),
        expect(
            unreachable_pub,
            reason = "goes if the testing feature stops exposing it"
        )
    )]
    pub fn orphan(&self) -> Option<u32> {
        match self {
            Error::Exec(exec::Error::OrphanEntry(i)) => Some(*i),
            _ => None,
        }
    }

    /// Returns the holder of the heap a row its writes keep is absent from, if the failure is
    /// one not yet mapped.
    #[cfg_attr(
        not(any(test, feature = "testing")),
        expect(
            unreachable_pub,
            reason = "goes if the testing feature stops exposing it"
        )
    )]
    pub fn absent(&self) -> Option<Holder> {
        match self {
            Error::Corrupt(Rot::Catalog(r)) => r.absent_from(),
            _ => None,
        }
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
            Broken::BoundedPlan(_)
            | Broken::StatementPlan(_)
            | Broken::WholePlan(_)
            | Broken::Compile(_)
            | Broken::DuplicateKey(_)
            | Broken::UnsortedBuild(_)
            | Broken::DenialNotSet(_)
            | Broken::IdleDeltaReports(_)
            | Broken::UniqueUnindexed { .. }
            | Broken::UniqueUnnamed { .. }
            | Broken::KeyNotFields(_)
            | Broken::ReadOnly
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
            | Broken::CallKeyNotInt
            | Broken::ExportNotSetTyped
            | Broken::ExportNotSet
            | Broken::SettingNotRecord
            | Broken::SettingField(_)
            | Broken::Catalog(_)
            | Broken::EngineCtor { .. }
            | Broken::PastRange { .. }
            | Broken::EntryTooLong { .. }
            | Broken::NoDenial(_)
            | Broken::ChecksSpent
            | Broken::Unadmitted { .. }
            | Broken::NoDirectory
            | Broken::Unencodable(_)
            | Broken::KeptTooLarge { .. }
            | Broken::Undispatched(_) => Class::Checker,
        }
    }
}

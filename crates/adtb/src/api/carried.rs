//! What the calls of an interactive transaction leave on it for its later calls, besides what they
//! wrote: the version they run at, the temp relations they declared with their rows, and the files
//! they read.

use adtb_lang::check::Compiled;

use crate::write::Local;

use super::error::{Error, RejectReason};
use super::text::Prepared;

/// The schema version a statement of an interactive transaction runs at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RunsAt {
    /// Ad hoc text, at the versions of the transaction's snapshot.
    Snapshot,
    /// A registered call, at the schema version its registration pins.
    Pinned(u64),
}

/// What an interactive transaction's ended calls left on it.
#[derive(Debug, Default)]
pub(super) struct Carried {
    /// The version every statement runs at, once a call has fixed it.
    at: Option<RunsAt>,
    /// The schema extended with the temp relations the transaction's texts declared, once one
    /// has.
    temps: Option<Compiled>,
    local: Local,
}

/// What a running call carries, which [`Carried::leave`] alone puts on its transaction.
#[derive(Debug)]
pub(super) struct Carrying {
    at: RunsAt,
    /// The schema a text was checked against, its temp relations included.
    temps: Option<Compiled>,
    /// The transaction's temp relation rows and read files, as the call's statements change them.
    pub(super) local: Local,
}

impl Carried {
    /// Returns what a call of `p` running at `at` starts from, leaving the transaction as it is.
    ///
    /// Errors:
    /// - `MixedVersions` when an earlier call fixed another version.
    pub(super) fn admit(&self, at: RunsAt, p: &Prepared) -> Result<Carrying, Error> {
        if self.at.is_some_and(|fixed| fixed != at) {
            return Err(Error::rejected(RejectReason::MixedVersions));
        }
        Ok(Carrying {
            at,
            temps: (at == RunsAt::Snapshot).then(|| p.compiled.clone()),
            local: self.local.clone(),
        })
    }

    /// Keep what `call`, answered with `reply`, leaves the transaction's later calls: nothing
    /// when that is `Cancelled`, its version and the files it read when it failed otherwise, and
    /// its temp relations too when it ended.
    pub(super) fn leave(&mut self, call: Carrying, reply: Result<(), &Error>) {
        if let Err(Error::Rejected {
            reason: RejectReason::Cancelled,
        }) = reply
        {
            return;
        }
        self.at = Some(call.at);
        self.local = call.local;
        if let (Ok(()), Some(temps)) = (reply, call.temps) {
            self.temps = Some(temps);
        }
    }

    /// Returns the schema a text of the transaction is checked against, `None` before a text of it
    /// has ended.
    pub(super) fn temps(&self) -> Option<&Compiled> {
        self.temps.as_ref()
    }
}

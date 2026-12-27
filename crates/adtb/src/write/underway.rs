//! Refuse a call the program's code makes within work on a database that would wait for that work.

use std::time::Duration;

use adtb_lang::types::RelId;
use adtb_sys::outside;

use crate::mvcc::{Underway, Work, WorkHold, Xid};
use crate::runtime::Runtime;

use super::{Database, Error, Rejection};

/// Returns the refusal of a call the program's code makes within `by`, which holds `held` on the
/// calling thread.
fn own_hold(by: &str, held: &str) -> Error {
    Error::Rejected(Rejection::Invalid {
        detail: format!(
            "this call runs within the {by} under way, which holds {held} until it ends"
        ),
    })
}

impl<R: Runtime> Database<R> {
    fn enter(&self, by: Option<&'static str>, or: &'static str, hold: WorkHold) -> Underway {
        let depth = outside::depth();
        let part_of = || self.innermost(|e| (e.depth == depth && e.names).then_some(e.by));
        Work {
            db: std::ptr::from_ref(self).addr(),
            by: by.or_else(part_of).unwrap_or(or),
            names: by.is_some(),
            hold,
            depth,
        }
        .enter()
    }

    /// Count `by`, a command or a job, as run by the calling thread until the returned mark
    /// drops. What the thread enters within it is part of it.
    pub(crate) fn running(&self, by: &'static str) -> Underway {
        self.call_runs(by);
        self.enter(Some(by), by, WorkHold::Open)
    }

    /// Returns the command or job the calling thread runs.
    pub(super) fn running_command(&self) -> Option<&'static str> {
        self.innermost(|e| e.names.then_some(e.by))
    }

    /// Count a call as run by the calling thread until the returned mark drops.
    pub(crate) fn running_call(&self) -> Underway {
        self.enter(None, "call", WorkHold::Shared)
    }

    /// Count a statement of `xid`, its transaction when that writes, as run by the calling thread
    /// until the returned mark drops.
    pub(super) fn running_statement(&self, xid: Option<Xid>) -> Underway {
        self.enter(
            None,
            "statement",
            xid.map_or(WorkHold::Open, WorkHold::Transaction),
        )
    }

    /// Count `xid` as a transaction the calling thread holds open until the returned mark drops.
    pub(crate) fn holding_transaction(&self, xid: Xid) -> Underway {
        self.enter(None, "transaction", WorkHold::Transaction(xid))
    }

    /// Count the open gate as held alone by the calling thread until the returned mark drops.
    pub(crate) fn holding_gate(&self) -> Underway {
        self.enter(None, "call", WorkHold::Gate)
    }

    /// Count the vacuum lock as held by the calling thread until the returned mark drops.
    pub(super) fn holding_vacuum(&self) -> Underway {
        self.enter(None, "call", WorkHold::Vacuum)
    }

    /// Count writes to `rel` as held off by the calling thread until the returned mark drops.
    pub(super) fn holding_writes(&self, rel: RelId) -> Underway {
        self.enter(None, "call", WorkHold::Writes(rel.0))
    }

    fn innermost<T>(&self, f: impl Fn(&Work) -> Option<T>) -> Option<T> {
        let own = std::ptr::from_ref(self).addr();
        Work::innermost(|e| if e.db == own { f(e) } else { None })
    }

    /// Refuse a call the program's code makes within work of the calling thread on this database,
    /// as that work holds `held`.
    pub(crate) fn outside_own_work(&self, held: &str) -> Result<(), Error> {
        let depth = outside::depth();
        match self.innermost(|e| (e.depth < depth).then_some(e.by)) {
            Some(by) => Err(own_hold(by, held)),
            None => Ok(()),
        }
    }

    /// Returns whether the calling thread is within a call of this database, or runs the program's
    /// code within a command or a job on it.
    pub(crate) fn within_own_work(&self) -> bool {
        let depth = outside::depth();
        let within = |e: &Work| e.hold == WorkHold::Shared || (e.names && e.depth < depth);
        self.innermost(|e| within(e).then_some(())).is_some()
    }

    /// Refuse a call that has waited `waited` for this database, where `what` all the while, on a
    /// thread that holds another alone, which what this one waits for may wait for in turn.
    pub(crate) fn outside_other_gate(&self, waited: Duration, what: &str) -> Result<(), Error> {
        let gate = |e: &Work| (e.hold == WorkHold::Gate).then_some(e.by);
        Work::innermost(gate).map_or(Ok(()), |by| {
            let waited = waited.as_secs();
            Err(Error::Rejected(Rejection::Invalid {
                detail: format!(
                    "this call runs within the {by} under way, which holds another database \
                     alone, and in the database it calls {what} for {waited} seconds"
                ),
            }))
        })
    }

    fn outside_hold(&self, hold: WorkHold, held: &str) -> Result<(), Error> {
        match self.innermost(|e| (e.hold == hold).then_some(e.by)) {
            Some(by) => Err(own_hold(by, held)),
            None => Ok(()),
        }
    }

    /// Refuse a call on the thread that holds the open gate alone.
    pub(crate) fn outside_own_gate(&self) -> Result<(), Error> {
        self.outside_hold(WorkHold::Gate, "the database alone")
    }

    /// Refuse a call that takes the vacuum lock on the thread that holds it.
    pub(crate) fn outside_own_vacuum(&self) -> Result<(), Error> {
        self.outside_hold(WorkHold::Vacuum, "the vacuum lock")
    }

    /// Refuse a write to `rel` on the thread that holds off writes to it.
    pub(super) fn outside_own_writes(&self, rel: RelId) -> Result<(), Error> {
        self.outside_hold(WorkHold::Writes(rel.0), "writes to the relation")
    }

    /// Returns the innermost read-write transaction the program's code now running was called
    /// within.
    pub(super) fn calling_transaction(&self) -> Option<Xid> {
        let depth = outside::depth();
        self.innermost(|e| match e.hold {
            WorkHold::Transaction(xid) if e.depth < depth => Some(xid),
            _ => None,
        })
    }

    /// Refuse a write that would wait for transaction `on` to end when the program's code makes it
    /// on the thread that runs a statement of `on` or holds it open.
    pub(super) fn outside_transaction(&self, on: Xid) -> Result<(), Error> {
        let depth = outside::depth();
        if self
            .innermost(|e| (e.depth < depth).then_some(()))
            .is_none()
        {
            return Ok(());
        }
        self.outside_hold(WorkHold::Transaction(on), "a row or key this call writes")
    }

    /// Refuse a call that waits for every running writer when the calling thread holds one.
    pub(crate) fn outside_writer(&self) -> Result<(), Error> {
        let depth = outside::depth();
        let writer = |e: &Work| {
            matches!(e.hold, WorkHold::Transaction(_)).then_some((e.by, e.depth < depth))
        };
        match self.innermost(writer) {
            None => Ok(()),
            Some((by, true)) => Err(own_hold(by, "a read-write transaction")),
            Some((_, false)) => Err(Error::Rejected(Rejection::Invalid {
                detail: "this thread holds an open read-write transaction, which a verify or a \
                         deferrable read would wait for"
                    .to_owned(),
            })),
        }
    }
}

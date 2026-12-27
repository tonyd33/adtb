//! Refuse a call the program's code makes within work on a database that would wait for that work.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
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

/// The longest one transaction may stay open or one call run while a job or a migration waits for
/// a moment with none, and the longest such a wait keeps the door shut at once. Also how long a call
/// may wait in all when it is made within work that holds another database, which what it waits for
/// may wait for in turn.
pub(crate) const STAYS: Duration = Duration::from_secs(8);

/// How long a call has waited for what others hold, for one the program's code makes within engine
/// code, which alone may be within work that holds another database.
#[derive(Clone, Debug)]
pub(crate) struct Waited(Option<Arc<AtomicU64>>);

impl Waited {
    /// Returns the count of a call the calling thread now makes, which has waited for nothing.
    pub(crate) fn here() -> Waited {
        Waited((outside::depth() > 0).then(Arc::default))
    }

    /// Count `d` more. Its clones count it too.
    pub(super) fn add(&self, d: Duration) {
        if let Some(nanos) = &self.0 {
            let d = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
            nanos.fetch_add(d, Ordering::Relaxed);
        }
    }

    fn is_over(&self) -> bool {
        let nanos = self.0.as_ref().map(|n| n.load(Ordering::Relaxed));
        nanos.is_some_and(|n| Duration::from_nanos(n) >= STAYS)
    }
}

/// The line of a database: every engine its switches open in turn shares it, and no other database
/// of the process has it.
#[derive(Debug)]
pub(super) struct Line(AtomicU64);

impl Line {
    pub(super) fn new() -> Line {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Line(AtomicU64::new(NEXT.fetch_add(1, Ordering::Relaxed)))
    }

    fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

impl<R: Runtime> Database<R> {
    /// Take the line of `old`, whose engine this one's succeeds.
    pub(crate) fn succeeds(&self, old: &Database<R>) {
        self.line.0.store(old.line.get(), Ordering::Relaxed);
    }

    /// Count the calling thread as running the metrics callback of this database until the returned
    /// mark drops.
    pub(crate) fn reporting(&self) -> Underway {
        self.enter(None, "metrics callback", WorkHold::Reports(self.line.get()))
    }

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
        let works = |e: &Work| e.db == own && !matches!(e.hold, WorkHold::Reports(_));
        Work::innermost(|e| if works(e) { f(e) } else { None })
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

    /// Returns the work on another database the program's code that makes this call runs within, when
    /// that holds its database alone or is its metrics callback, with what it holds.
    pub(crate) fn within_other(&self) -> Option<(&'static str, &'static str)> {
        let (own, line, depth) = (
            std::ptr::from_ref(self).addr(),
            self.line.get(),
            outside::depth(),
        );
        Work::innermost(|e| match e.hold {
            _ if e.depth >= depth => None,
            WorkHold::Gate if e.db != own => Some((e.by, "holds another database alone")),
            WorkHold::Reports(of) if of != line => {
                Some((e.by, "a close of another database waits for"))
            }
            _ => None,
        })
    }

    /// Refuse a call that `waited` for [`STAYS`] and waits on for `what`, within work that holds
    /// another database, which what this one waits for may wait for in turn.
    pub(super) fn ends_within_other(&self, waited: &Waited, what: &str) -> Result<(), Error> {
        if !waited.is_over() {
            return Ok(());
        }
        self.within_other().map_or(Ok(()), |(by, holds)| {
            let stays = STAYS.as_secs();
            Err(Error::Rejected(Rejection::Invalid {
                detail: format!(
                    "this call runs within the {by} under way, which {holds}, and has waited \
                     {stays} seconds in the database it calls for {what}"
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

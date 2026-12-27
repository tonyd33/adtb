//! What stops the statements of a call, and what they do where they must wait.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use adtb_sys::worker::OwnThread;

use crate::exec;
use crate::runtime::Instant;

use super::eval::Kept;
use super::underway::Waited;
use super::{Place, Rerun};

/// What statements do where they must wait for another transaction, a lock holder or time.
#[derive(Clone, Copy, Debug)]
pub(crate) enum OnWait<T> {
    /// Fail with `Blocked`, holding no thread.
    Suspend(T),
    /// Park the calling thread.
    Park(OwnThread),
}

impl OnWait<Rerun> {
    /// Returns what work of no call does at a wait: park a thread that runs its own work, and
    /// fail with `Blocked` on a worker.
    pub(crate) fn here() -> OnWait<Rerun> {
        OwnThread::here().map_or(OnWait::UNMET, OnWait::Park)
    }

    /// What work that waits for nothing does at a wait.
    pub(crate) const UNMET: OnWait<Rerun> = OnWait::Suspend(Rerun {
        through: Place::item(0),
        since: Instant::from_nanos(0),
    });
}

impl<T> OnWait<T> {
    /// Returns the leave of the thread that waits for a memory grant, for a safe snapshot or for
    /// a vacuum's pace.
    ///
    /// Fail with `Overloaded` for a call that suspends, which holds its grant and its snapshot
    /// before it runs what needs them, and asks another thread to vacuum.
    pub(crate) fn parks(&self) -> Result<OwnThread, exec::Error> {
        match self {
            OnWait::Suspend(_) => Err(exec::Error::Overloaded),
            OnWait::Park(own) => Ok(*own),
        }
    }
}

/// What bounds the statements of one call, past the database's own bounds.
#[derive(Clone, Debug)]
pub(crate) struct Bounds {
    /// The rounds a fixpoint may take, else the database's limit.
    pub fix_rounds: Option<usize>,
    /// How long each statement may run, from its start, or from [`Bounds::rerun`].
    pub limit: Option<Duration>,
    /// Set to stop the statements with `Cancelled`.
    pub cancel: Option<Arc<AtomicBool>>,
    /// The instant of the runtime's clock at which the statements stop, and the failure they
    /// stop with: `DeadlineExceeded`, or `TransactionExpired` at the transaction limit of the
    /// interactive transaction they run in.
    pub deadline: Option<exec::Deadline>,
    pub wait: OnWait<()>,
    /// The command of the call's text that runs the statements, `None` for its items.
    pub command: Option<Place>,
    /// The generated values the items of a call of text keep from one run to the next.
    pub kept: Option<Arc<Kept>>,
    /// The `rerun` of the `Blocked` failure of an earlier run of the same statements.
    pub rerun: Option<Rerun>,
    /// The grant every execution of the statements takes its memory from, else one admitted
    /// for the run.
    pub grant: Option<Arc<exec::Grant>>,
    /// Read files only within the file roots.
    pub confined: bool,
    pub waited: Waited,
}

impl Bounds {
    /// Returns bounds that stop nothing, parking the thread `own` at a wait.
    pub(crate) fn parking(own: OwnThread) -> Bounds {
        Bounds {
            fix_rounds: None,
            limit: None,
            cancel: None,
            deadline: None,
            wait: OnWait::Park(own),
            command: None,
            kept: None,
            rerun: None,
            grant: None,
            confined: false,
            waited: Waited::here(),
        }
    }

    /// Returns bounds that stop nothing, under `grant`, for rows the engine writes of its own,
    /// which wait as [`OnWait::here`] says.
    pub(crate) fn here(grant: Arc<exec::Grant>) -> Bounds {
        match OwnThread::here() {
            Some(own) => Bounds {
                grant: Some(grant),
                ..Bounds::parking(own)
            },
            None => Bounds::suspending(grant),
        }
    }

    /// Returns bounds that stop nothing, failing with `Blocked` at a wait, under `grant`.
    pub(crate) fn suspending(grant: Arc<exec::Grant>) -> Bounds {
        Bounds {
            fix_rounds: None,
            limit: None,
            cancel: None,
            deadline: None,
            wait: OnWait::Suspend(()),
            command: None,
            kept: None,
            rerun: None,
            grant: Some(grant),
            confined: false,
            waited: Waited::here(),
        }
    }
}

impl Bounds {
    /// Returns what stops the item or command at `place`, which starts at `now`, `spent` after its
    /// run of the text did.
    pub(super) fn stop_at(&self, place: Place, now: Instant, spent: Duration) -> Stop {
        let fresh = Rerun {
            through: place,
            since: now,
        };
        let rerun = match self.rerun {
            Some(r) if place < r.through => r,
            Some(r) if place == r.through => Rerun {
                since: r.since + spent,
                ..r
            },
            _ => fresh,
        };
        let since = (place >= rerun.through).then_some(rerun.since);
        let wait = match self.wait {
            OnWait::Suspend(()) => OnWait::Suspend(rerun),
            OnWait::Park(own) => OnWait::Park(own),
        };
        Stop::of(self, since, wait)
    }
}

/// What stops one statement's executions early.
#[derive(Clone, Debug)]
pub(crate) struct Stop {
    /// Set to stop them with `Cancelled`.
    pub cancel: Arc<AtomicBool>,
    pub deadline: Option<exec::Deadline>,
    pub wait: OnWait<Rerun>,
    /// Read files only within the file roots.
    pub confined: bool,
    /// How long the call has waited, which bounds one made within work that holds another database.
    pub waited: Waited,
}

impl Stop {
    /// Returns what stops nothing, parking the thread `own` at a wait.
    pub(crate) fn parking(own: OwnThread) -> Stop {
        Stop {
            wait: OnWait::Park(own),
            ..Stop::unwaiting()
        }
    }

    /// Returns what stops nothing, for work that waits as [`OnWait::here`] says.
    pub(crate) fn here() -> Stop {
        Stop {
            wait: OnWait::here(),
            ..Stop::unwaiting()
        }
    }

    /// Returns what stops nothing, for a statement that only reads and so waits for nothing.
    pub(crate) fn unwaiting() -> Stop {
        Stop {
            cancel: Arc::default(),
            deadline: None,
            wait: OnWait::UNMET,
            confined: false,
            waited: Waited::here(),
        }
    }

    /// Fail with what stops the statement at `now`, if it is stopped.
    pub(crate) fn check(&self, now: Instant) -> Result<(), exec::Error> {
        self.halt().check(now)
    }

    /// Returns what stops the statement's executions and their spill files.
    pub(crate) fn halt(&self) -> exec::Stop {
        exec::Stop {
            cancel: self.cancel.clone(),
            deadline: self.deadline.clone(),
        }
    }

    /// Returns the earlier of `deadline` and the statement limit `limit` counted from `since`, the
    /// limit when both pass at once.
    pub(super) fn earlier(
        limit: Option<Duration>,
        deadline: Option<exec::Deadline>,
        since: Option<Instant>,
    ) -> Option<exec::Deadline> {
        let limit = since.zip(limit).map(|(since, after)| exec::Deadline {
            at: since + after,
            error: exec::Error::StatementLimit(exec::Exceeded::Time { after }),
        });
        [limit, deadline].into_iter().flatten().min_by_key(|d| d.at)
    }

    /// Returns what stops a statement under `bounds`, its statement limit counted from `since`
    /// and unlimited without it, doing what `wait` says at a wait.
    pub(crate) fn of(bounds: &Bounds, since: Option<Instant>, wait: OnWait<Rerun>) -> Stop {
        Stop {
            cancel: bounds.cancel.clone().unwrap_or_default(),
            deadline: Stop::earlier(bounds.limit, bounds.deadline.clone(), since),
            wait,
            confined: bounds.confined,
            waited: bounds.waited.clone(),
        }
    }
}

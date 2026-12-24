//! What stops the statements of a call, and what they do where they must wait.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use adtb_sys::worker::{HeldWait, OwnThread};

use crate::exec;
use crate::runtime::Instant;

use super::Rerun;

/// What statements do where they must wait for another transaction, a lock holder or time.
#[derive(Clone, Copy, Debug)]
pub(crate) enum OnWait<T> {
    /// Fail with `Blocked`, holding no thread.
    Suspend(T),
    /// Park the calling thread.
    Park(OwnThread),
}

impl OnWait<Rerun> {
    /// What work that waits for nothing does at a wait.
    pub(crate) const UNMET: OnWait<Rerun> = OnWait::Suspend(Rerun {
        through: 0,
        since: Instant::from_nanos(0),
    });
}

impl<T> OnWait<T> {
    /// Returns the leave to park for `wait`, which holds the thread even where others suspend.
    pub(crate) fn leave(&self, wait: HeldWait) -> OwnThread {
        match self {
            OnWait::Suspend(_) => OwnThread::held_by(wait),
            OnWait::Park(own) => *own,
        }
    }

    /// Returns the leave of the thread that waits for the call's memory grant.
    ///
    /// Panics:
    /// - The call suspends at a wait: it takes its grant before its statements run, and every
    ///   statement run for it takes that grant.
    pub(crate) fn for_grant(&self) -> OwnThread {
        match self {
            OnWait::Suspend(_) => panic!("a call that suspends runs under the grant it holds"),
            OnWait::Park(own) => *own,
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
    /// The first item that parks its thread at a wait although `wait` suspends.
    pub polls_from: Option<usize>,
    /// The `rerun` of the `Blocked` failure of an earlier run of the same statements.
    pub rerun: Option<Rerun>,
    /// The grant every execution of the statements takes its memory from, else one admitted
    /// for the run.
    pub grant: Option<Arc<exec::Grant>>,
    /// Read files only within the file roots.
    pub confined: bool,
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
            polls_from: None,
            rerun: None,
            grant: None,
            confined: false,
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
            polls_from: None,
            rerun: None,
            grant: Some(grant),
            confined: false,
        }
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
}

impl Stop {
    /// Returns what stops nothing, parking the thread `own` at a wait.
    pub(crate) fn parking(own: OwnThread) -> Stop {
        Stop {
            cancel: Arc::default(),
            deadline: None,
            wait: OnWait::Park(own),
            confined: false,
        }
    }

    /// Returns what stops nothing, for a statement that only reads and so waits for nothing.
    pub(crate) fn unwaiting() -> Stop {
        Stop {
            cancel: Arc::default(),
            deadline: None,
            wait: OnWait::UNMET,
            confined: false,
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
        }
    }
}

//! Cancellation tokens, deadlines and statement limits: what stops a call before it ends.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Waker;
use std::time::{Duration, SystemTime};

use crate::exec;
use crate::runtime::Runtime;
use crate::write::{self, Bounds, OnWait, Waited};

use super::Entered;
use super::error::{Error, RejectReason};

/// A token that stops every call carrying it. Clones share one token; once cancelled it stays
/// cancelled.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<Token>);

#[derive(Debug, Default)]
struct Token {
    cancelled: Arc<AtomicBool>,
    /// The wakers woken on cancel, by registration.
    wakers: Mutex<BTreeMap<u64, Waker>>,
    next: AtomicU64,
}

impl PartialEq for CancelToken {
    fn eq(&self, other: &CancelToken) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for CancelToken {}

impl CancelToken {
    pub fn new() -> CancelToken {
        CancelToken::default()
    }

    /// Stop every call carrying the token, from any thread. Each returns `Cancelled`, and a call
    /// started with it later returns `Cancelled` without running.
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
        let wakers = std::mem::take(&mut *self.wakers());
        for w in wakers.into_values() {
            w.wake();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }

    /// Register `waker` to be woken once the token is cancelled, at once if it is. Returns the
    /// registration, for [`forget`](CancelToken::forget).
    pub(super) fn on_cancel(&self, waker: Waker) -> u64 {
        let id = self.0.next.fetch_add(1, Ordering::Relaxed);
        self.wakers().insert(id, waker);
        if self.is_cancelled() {
            let w = self.wakers().remove(&id);
            if let Some(w) = w {
                w.wake();
            }
        }
        id
    }

    /// Withdraw the registration `id`.
    pub(super) fn forget(&self, id: u64) {
        self.wakers().remove(&id);
    }

    fn wakers(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, Waker>> {
        self.0
            .wakers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// What stops one call: its token, its deadline and its statement limit, and how long it has
/// waited, which bounds one made within work that holds another database.
#[derive(Clone, Debug)]
pub(super) struct Stops<'a> {
    pub(super) cancel: Option<&'a CancelToken>,
    pub(super) deadline: Option<SystemTime>,
    pub(super) limit: Option<Duration>,
    pub(super) waited: Waited,
}

impl Default for Stops<'_> {
    /// Returns the stops of a call the calling thread now makes, with no token, deadline or limit.
    fn default() -> Self {
        Stops {
            cancel: None,
            deadline: None,
            limit: None,
            waited: Waited::here(),
        }
    }
}

impl<'a> Stops<'a> {
    /// Refuse a call whose token is cancelled with `Cancelled`, and one whose deadline has
    /// passed on `rt`'s wall clock with `DeadlineExceeded`.
    pub(super) fn check<R: Runtime>(&self, rt: &R) -> Result<(), Error> {
        if self.cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(Error::rejected(RejectReason::Cancelled));
        }
        if self.deadline.is_some_and(|d| d <= rt.wall()) {
            return Err(Error::rejected(RejectReason::DeadlineExceeded));
        }
        Ok(())
    }

    /// Returns the bounds of the call's statements in `e`, each fixpoint bounded by
    /// `fix_rounds`, and each statement by the file setting `StatementLimit` when the stops
    /// state no limit, doing what `wait` says at a wait.
    pub(super) fn bounds<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        fix_rounds: Option<usize>,
        wait: OnWait<()>,
    ) -> Bounds {
        let rt = &e.rt;
        Bounds {
            fix_rounds,
            limit: self.limit.or_else(|| e.settings.lock(rt).statement()),
            cancel: self.cancel.map(|t| t.0.cancelled.clone()),
            deadline: self.deadline_on(rt),
            wait,
            command: None,
            kept: None,
            rerun: None,
            grant: None,
            confined: false,
            waited: self.waited.clone(),
        }
    }

    fn deadline_on<R: Runtime>(&self, rt: &R) -> Option<exec::Deadline> {
        self.deadline.map(|d| {
            let left = d.duration_since(rt.wall()).unwrap_or(Duration::ZERO);
            exec::Deadline {
                at: rt.now() + left,
                error: exec::Error::DeadlineExceeded,
            }
        })
    }

    /// Returns what stops a wait of the call that is no statement's, on the calling thread.
    pub(super) fn waiting<R: Runtime>(&self, rt: &R) -> write::Stop {
        write::Stop {
            cancel: self
                .cancel
                .map(|t| t.0.cancelled.clone())
                .unwrap_or_default(),
            deadline: self.deadline_on(rt),
            waited: self.waited.clone(),
            ..write::Stop::here()
        }
    }

    /// Returns the earlier deadline and the shorter limit of `self` and `other`, the token of
    /// `self`, else of `other`, and the wait of `self`.
    pub(super) fn within(self, other: Stops<'a>) -> Stops<'a> {
        Stops {
            cancel: self.cancel.or(other.cancel),
            deadline: least(self.deadline, other.deadline),
            limit: least(self.limit, other.limit),
            waited: self.waited,
        }
    }
}

fn least<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

//! The vacuums calls of a server ask for, run in turn on one thread of the engine's, each
//! stopped once no call waits for it.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::task::Waker;

use adtb_lang::types::RelId;
use adtb_store::daemon::Role;
use adtb_sys::lock::Lock;
use adtb_sys::worker::OwnThread;

use crate::mvcc::Watch;
use crate::runtime::Runtime;
use crate::write::{self, Awaited, Bounds, Charge, HoldWait, Rerun, Vacuumed};

use super::Engine;

/// The vacuums asked for and not begun, and whether the thread that runs them does.
#[derive(Default)]
pub(super) struct Vacuums(Lock<(VecDeque<Weak<Asked>>, bool)>);

/// A vacuum of one relation the calls that hold it wait for, asked to stop when the last of them
/// lets go of it.
#[derive(Debug)]
pub(super) struct Asked {
    rel: RelId,
    stop: Arc<AtomicBool>,
    /// What it did, `None` when a panic ended it.
    done: OnceLock<Option<Result<Vacuumed, write::Error>>>,
    wakers: Lock<Vec<Waker>>,
}

/// The vacuum a call waits for, from when it asks for it until it takes what it did.
pub(super) type Asking = RefCell<Option<Arc<Asked>>>;

impl Drop for Asked {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl Asked {
    /// Register `waker` to be woken once the vacuum has ended.
    pub(super) fn watch<R: Runtime>(&self, rt: &R, waker: &Waker) -> Watch {
        let mut wakers = self.wakers.lock(rt);
        if self.done.get().is_some() {
            return Watch::Ended;
        }
        wakers.push(waker.clone());
        Watch::Pending
    }
}

/// A vacuum the thread runs, ended when a panic drops it.
struct Ending<'e, R: Runtime>(&'e R, Weak<Asked>);

impl<R: Runtime> Ending<'_, R> {
    /// End it as `done`, unless it has ended, and wake every call that waits for it.
    fn end(&self, done: Option<Result<Vacuumed, write::Error>>) {
        let Some(asked) = self.1.upgrade() else {
            return;
        };
        asked.done.get_or_init(|| done);
        let wakers = std::mem::take(&mut *asked.wakers.lock(self.0));
        wakers.into_iter().for_each(Waker::wake);
    }
}

impl<R: Runtime> Drop for Ending<'_, R> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.end(None);
        }
    }
}

impl<R: Runtime> Engine<R> {
    /// Returns what `take` makes of what a vacuum of `rel` did that began after the call asked
    /// for it through `asking`, asking for one when it waits for none.
    ///
    /// Fail with `Blocked` until that vacuum has ended, and as it failed.
    pub(super) fn vacuum_asked<T>(
        &self,
        rel: RelId,
        (asking, rerun): (&Asking, Rerun),
        take: impl FnOnce(&Vacuumed) -> T,
    ) -> Result<T, write::Error> {
        let mut asking = asking.borrow_mut();
        let ended = asking.take_if(|a| a.done.get().is_some());
        if let Some(Some(done)) = ended.as_ref().and_then(|a| a.done.get()) {
            return done.as_ref().map(take).map_err(Clone::clone);
        }
        if asking.is_none() {
            *asking = Some(self.ask_vacuum(rel));
        }
        Err(write::Error::Blocked {
            on: Awaited::Vacuum,
            rerun,
        })
    }

    /// Returns the vacuum of `rel` asked for and not begun, else a new one, which the thread runs
    /// after those asked for before it.
    fn ask_vacuum(&self, rel: RelId) -> Arc<Asked> {
        let (asked, idle) = {
            let mut v = self.reindexing.vacuums.0.lock(&self.rt);
            let waiting = v.0.iter().filter_map(Weak::upgrade).find(|a| a.rel == rel);
            let asked = waiting.unwrap_or_else(|| {
                let asked = Arc::new(Asked {
                    rel,
                    stop: Arc::default(),
                    done: OnceLock::new(),
                    wakers: Lock::default(),
                });
                v.0.push_back(Arc::downgrade(&asked));
                asked
            });
            (asked, !std::mem::replace(&mut v.1, true))
        };
        if idle {
            self.join_finished();
            self.spawn_job(Role::ServedVacuum, |me, _| me.run_vacuums());
        }
        asked
    }

    /// Run the vacuums asked for, each in turn, until none is left. Once the engine closes or hands
    /// over, end no other: the scheduler that shuts down then stops the calls that wait.
    fn run_vacuums(&self) {
        loop {
            let next = {
                let mut v = self.reindexing.vacuums.0.lock(&self.rt);
                let next = v.0.pop_front();
                v.1 = next.is_some();
                next
            };
            let Some(next) = next else {
                return;
            };
            let run = next.upgrade().map(|a| (a.rel, a.stop.clone()));
            let ending = Ending(&self.rt, next);
            if let Some((rel, stop)) = run {
                let own = OwnThread::current();
                let bounds = Bounds {
                    cancel: Some(stop),
                    ..Bounds::parking(own)
                };
                let done = self.vacuum(rel, (HoldWait::of(&bounds), Charge::Own(own)));
                if self.db.rebuild_stopped().is_err() {
                    return;
                }
                ending.end(Some(done));
            }
        }
    }

    /// Vacuum `rel`, then replan the stored plans under the grant `charge` names when it gathered
    /// statistics.
    pub(super) fn vacuum(
        &self,
        rel: RelId,
        (waiting, charge): (HoldWait<'_>, Charge<'_>),
    ) -> Result<Vacuumed, write::Error> {
        let done = self.db.vacuum(rel, waiting)?;
        if done.gathered() {
            self.replan(charge)?;
        }
        Ok(done)
    }
}

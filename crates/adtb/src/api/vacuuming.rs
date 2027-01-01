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
use crate::write::{self, Awaited, Bounds, Charge, HoldWait, Leave, Rerun, Vacuumed};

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
    /// What it did, `None` when a fatal I/O failure or a panic ended the thread that runs it.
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

/// The thread that runs the vacuums asked for, and the one it runs. When a fatal I/O failure or a
/// panic ends the thread, that one and each asked for behind it end.
struct Serving<'e, R: Runtime> {
    engine: &'e Engine<R>,
    taken: Weak<Asked>,
}

impl<R: Runtime> Serving<'_, R> {
    /// Take the next vacuum asked for. Returns whether one was.
    fn take(&mut self) -> bool {
        let mut v = self.engine.reindexing.vacuums.0.lock(&self.engine.rt);
        let next = v.0.pop_front();
        v.1 = next.is_some();
        self.taken = next.unwrap_or_default();
        v.1
    }

    /// End `asked` as `done`, unless it has ended, and wake every call that waits for it.
    fn end(&self, asked: &Weak<Asked>, done: Option<Result<Vacuumed, write::Error>>) {
        let Some(asked) = asked.upgrade() else {
            return;
        };
        asked.done.get_or_init(|| done);
        let wakers = std::mem::take(&mut *asked.wakers.lock(&self.engine.rt));
        wakers.into_iter().for_each(Waker::wake);
    }
}

impl<R: Runtime> Drop for Serving<'_, R> {
    fn drop(&mut self) {
        let failed = self.engine.pager.stop().stopped().is_some();
        if !failed && !std::thread::panicking() {
            return;
        }
        let behind = {
            let mut v = self.engine.reindexing.vacuums.0.lock(&self.engine.rt);
            v.1 = false;
            std::mem::take(&mut v.0)
        };
        for asked in behind.iter().chain([&self.taken]) {
            self.end(asked, None);
        }
    }
}

impl<R: Runtime> Engine<R> {
    /// Returns what `take` makes of what a vacuum of `rel` did that began after the call asked
    /// for it through `asking`, asking for one when it waits for none.
    ///
    /// Fail with `Blocked` until that vacuum has ended, and as it failed. Raise the fatal I/O
    /// failure that stopped the database again once one has.
    pub(super) fn vacuum_asked<T>(
        &self,
        rel: RelId,
        asking: &Asking,
        leave: &Leave,
        rerun: Rerun,
        take: impl FnOnce(&Vacuumed) -> T,
    ) -> Result<T, write::Error> {
        self.pager.stop().check();
        let mut asking = asking.borrow_mut();
        let ended = asking.take_if(|a| a.done.get().is_some());
        if let Some(Some(done)) = ended.as_ref().and_then(|a| a.done.get()) {
            return done.as_ref().map(take).map_err(Clone::clone);
        }
        if asking.is_none() {
            *asking = Some(self.ask_vacuum(rel, leave));
        }
        Err(write::Error::Blocked {
            on: Awaited::Vacuum,
            rerun,
        })
    }

    /// Returns the vacuum of `rel` asked for and not begun, else a new one, which the thread runs
    /// after those asked for before it, spending `leave`.
    fn ask_vacuum(&self, rel: RelId, leave: &Leave) -> Arc<Asked> {
        leave.spend();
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
                v.0.retain(|a| a.strong_count() > 0);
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
        let mut serving = Serving {
            engine: self,
            taken: Weak::new(),
        };
        while serving.take() {
            let run = serving.taken.upgrade().map(|a| (a.rel, a.stop.clone()));
            if let Some((rel, stop)) = run {
                let bounds = Bounds {
                    cancel: Some(stop),
                    ..Bounds::parking(OwnThread::current())
                };
                let done = self.vacuum(rel, HoldWait::of(&bounds), Charge::Own);
                if self.db.rebuild_stopped().is_err() {
                    return;
                }
                serving.end(&serving.taken, Some(done));
            }
        }
    }

    /// Vacuum `rel`, then replan the stored plans that read statistics gathered, under the grant
    /// `charge` names.
    pub(super) fn vacuum(
        &self,
        rel: RelId,
        waiting: HoldWait<'_>,
        charge: Charge<'_>,
    ) -> Result<Vacuumed, write::Error> {
        let stop = waiting.stop(self.rt.now());
        let done = self.db.vacuum(rel, &stop)?;
        self.replan(charge, &stop)?;
        Ok(done)
    }
}

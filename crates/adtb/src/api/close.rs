//! How an engine closes: by a call, as its last handle drops, and on a thread of its own where the
//! caller may not wait for it.

use adtb_store::daemon::{self, Paused, Role};
use adtb_sys::gated::{Gated, Last};
use adtb_sys::lock::LockGuard;

use crate::runtime::Runtime;
use crate::write;

use super::entered::Handle;
use super::stop::Stops;
use super::{Close, Engine, Error};

/// How a close ended.
#[must_use]
pub(super) enum Shut {
    /// The engine is closed, or another close of it runs that ends so; or the failure of its
    /// last writes.
    Closed(Result<(), Error>),
    /// The engine serves on: the calling thread may not wait longer for what the close waits for.
    Refused {
        why: Error,
        /// Whether another close returned as this one ran, so the engine is to close still.
        promised: bool,
    },
}

/// How long the calling thread may wait for a close of an engine.
enum Waits {
    ToItsEnd,
    /// For [`write::STAYS`]: it runs within work that holds another database.
    Briefly,
    /// Not at all: the program's code calls within work of this database that the close waits for.
    Never(write::Error),
}

/// Shut the engine when the last handle goes, whatever else holds the engine, such as a rebuild
/// job whose thread must be stopped and joined to release the file.
#[derive(Debug)]
pub(super) struct LastHandle<R: Runtime>(Option<Handle<R>>);

impl<R: Runtime> LastHandle<R> {
    pub(super) fn new(engine: Handle<R>) -> LastHandle<R> {
        LastHandle(Some(engine))
    }

    /// Returns the engine, for the caller to shut.
    pub(super) fn given_up(mut self) -> Option<Handle<R>> {
        self.0.take()
    }
}

impl<R: Runtime> Drop for LastHandle<R> {
    fn drop(&mut self) {
        if let Some(engine) = self.0.take()
            && !std::thread::panicking()
        {
            // A drop has no caller to name a failed close to; `Database::close` names it.
            let shut = engine.enter().shut();
            if let Shut::Refused { .. } = shut {
                engine.shut_aside();
            }
        }
    }
}

impl<R: Runtime> Handle<R> {
    /// Shut the engine on a thread of its own.
    pub(super) fn shut_aside(self) {
        let rt = self.enter().rt.clone();
        daemon::spawn_job(&rt, Role::Close, move || drop(LastHandle::new(self)));
    }
}

impl<R: Runtime> Last for Engine<R> {
    /// Drop the engine, which shuts it, on a thread of its own where this thread may not wait for
    /// that.
    fn last(self) {
        let shuts = !std::thread::panicking() || self.pager.stop().stopped().is_some();
        if shuts && !matches!(self.waits_to_close(), Waits::ToItsEnd) {
            let rt = self.rt.clone();
            daemon::spawn_job(&rt, Role::Close, move || drop(Gated::new(self)));
        }
    }
}

/// An engine held for a close that waits for none of the program's code.
struct Stilled<'e, R: Runtime> {
    closing: LockGuard<'e, ()>,
    /// The hold on each metrics callback of an engine that was open until now, `None` when a close
    /// or a switch to its successor had closed it.
    reporters: Option<Vec<Paused<'e, R>>>,
}

impl<R: Runtime> Engine<R> {
    fn waits_to_close(&self) -> Waits {
        match self.db.outside_own_work("the database open") {
            Err(why) => Waits::Never(why),
            Ok(()) if self.db.within_other().is_some() => Waits::Briefly,
            Ok(()) => Waits::ToItsEnd,
        }
    }

    /// Close the engine once every running call has returned: end every connection attached to
    /// its workers, stop every submitted task, write every changed page, take a checkpoint, close
    /// the files and release the lock on the database file. Every later call is refused.
    ///
    /// A close on a scheduler thread, within the metrics callback, or on the thread already
    /// closing the engine, returns at once while another close runs, which may wait for its
    /// thread. The observers of the calls the close stops are woken once
    /// it has ended.
    ///
    /// Refuse a close at once, the engine open and nothing of it stopped, when the calling thread
    /// runs the program's code within a statement, a command or a job of the engine's database.
    /// Refuse one so when it runs that code within work that holds another database and what the
    /// close waits for has not ended after [`write::STAYS`], or a fatal I/O failure has stopped the
    /// database.
    ///
    /// Stop and join the threads of a database such a failure stopped instead, writing
    /// nothing, and raise the failure as [`Engine::enter`] does.
    ///
    /// Fail with `Storage` naming the windows of `sys::query_windows` owed to the file when their
    /// write fails; the close runs to its end first.
    pub(super) fn shut(&self) -> Shut {
        match self.waits_to_close() {
            Waits::Never(why) => {
                return Shut::Refused {
                    why: self.refused_call(why),
                    promised: false,
                };
            }
            Waits::Briefly => {
                return self.shut_within(&Stops::default().waiting(&self.rt), false);
            }
            Waits::ToItsEnd => {}
        }
        if self.pager.stop().stopped().is_some() {
            if let Some(_closing) = self.closing_alone() {
                self.halt();
            }
            if !std::thread::panicking() {
                self.pager.stop().check();
            }
            return Shut::Closed(Ok(()));
        }
        if self.closes_here() {
            return Shut::Closed(Ok(()));
        }
        match self.closing_alone() {
            Some(closing) => self.shut_holding(closing, None),
            None => Shut::Closed(Ok(())),
        }
    }

    /// Shut the engine, and each its switches opened meanwhile, by `stop`, `promised` when a close
    /// that returned at once counts on it.
    fn shut_within(&self, stop: &write::Stop, promised: bool) -> Shut {
        if self.closes_here() {
            return Shut::Closed(Ok(()));
        }
        if let Some(why) = self.failed_storage() {
            return Shut::Refused { why, promised };
        }
        let Some(closing) = self.closing_by(stop) else {
            return Shut::Closed(Ok(()));
        };
        let closing = match closing {
            Ok(closing) => closing,
            Err(why) => {
                let why = self.refused_call(why);
                return Shut::Refused { why, promised };
            }
        };
        let held = match self.stilled(closing, stop) {
            Ok(held) => held,
            Err((closing, why)) => {
                let why = self.refused_call(why);
                let promised = self.given_up(closing) || promised;
                return Shut::Refused { why, promised };
            }
        };
        match self.successor() {
            Some(next) if held.reporters.is_none() => {
                let promised = self.given_up(held.closing) || promised;
                next.enter().shut_within(stop, promised)
            }
            _ => self.shut_holding(held.closing, held.reporters),
        }
    }

    /// Returns the hold on the engine's close once no other close runs, waiting by `stop`. Returns
    /// `None` where [`Engine::closing_alone`] does.
    fn closing_by(&self, stop: &write::Stop) -> Option<Result<LockGuard<'_, ()>, write::Error>> {
        if self.is_waited_for() {
            return self.closing_alone().map(Ok);
        }
        loop {
            if let Some(closing) = self.closing.try_lock() {
                return Some(Ok(closing));
            }
            if let Err(e) = self.db.pause_past_close(stop, "another close to end") {
                return Some(Err(e));
            }
        }
    }

    /// Returns this engine closed to every later call once none of the program's code runs on it,
    /// in a call, a job or a metrics callback, for the close that holds `closing` to go on with,
    /// stopping nothing before.
    ///
    /// Fail with `closing` as [`write::Database::pause_past_close`] does by `stop`, the engine as
    /// it was.
    fn stilled<'e>(
        &'e self,
        closing: LockGuard<'e, ()>,
        stop: &write::Stop,
    ) -> Result<Stilled<'e, R>, (LockGuard<'e, ()>, write::Error)> {
        match self.reporters_stilled(stop) {
            Ok(reporters) => Ok(Stilled { closing, reporters }),
            Err(e) => Err((closing, e)),
        }
    }

    fn reporters_stilled(
        &self,
        stop: &write::Stop,
    ) -> Result<Option<Vec<Paused<'_, R>>>, write::Error> {
        let pause = |what| self.db.pause_past_close(stop, what);
        let paused: Result<Vec<_>, _> = (self.reporters.iter())
            .map(|r| r.pause(|| pause("a metrics callback to return")))
            .collect();
        let reporters = paused?;
        let shut = self.door.shut();
        loop {
            self.join_finished();
            let runs = self.db.open_now(true);
            shut.hold_steps(runs.calls().is_empty());
            let mut held = "running calls to return";
            if let Some(mut open) = self.open.try_write() {
                if !*open {
                    return Ok(None);
                }
                if self.reindexing.threads.lock(&self.rt).is_empty() {
                    *open = false;
                    return Ok(Some(reporters));
                }
                held = "a job to end";
            }
            pause(held)?;
        }
    }

    /// Returns whether the calling thread is within its own close of the engine.
    fn closes_here(&self) -> bool {
        let me = self.rt.current();
        (self.close.lock(&self.rt).as_ref()).is_some_and(|c| c.by == me)
    }

    /// Close the engine as [`Engine::shut`] does, holding `closing`, and `reporters` when it is
    /// closed to every call since they were paused.
    fn shut_holding(
        &self,
        closing: LockGuard<'_, ()>,
        reporters: Option<Vec<Paused<'_, R>>>,
    ) -> Shut {
        let linked = self.sched.lock(&self.rt).clone();
        // A connection's call holds the engine open until the connection stops it, and reaches
        // its connection only while no close has deferred its wakers.
        if let Some(s) = linked {
            s.end_connections();
        }
        *self.close.lock(&self.rt) = Some(Close {
            by: self.rt.current(),
            kept: Vec::new(),
        });
        self.stop_threads();
        let was_open =
            std::mem::replace(&mut *self.open.write(&self.rt), false) || reporters.is_some();
        let sched = self.sched.lock(&self.rt).clone();
        if let Some(s) = sched {
            s.shutdown();
        }
        self.stop_reindexing();
        let mut windows = Ok(());
        if was_open {
            windows = self.close_file();
            #[cfg(target_os = "linux")]
            {
                let held = self.held.lock(&self.rt).take();
                drop(held);
            }
        }
        let kept = self.close.lock(&self.rt).take().map(|c| c.kept);
        drop(closing);
        for w in kept.into_iter().flatten() {
            w.wake();
        }
        match self.successor().map(|next| next.enter().shut()) {
            None | Some(Shut::Closed(Ok(()))) => Shut::Closed(windows),
            Some(failed) => failed,
        }
    }

    /// Returns the hold on the engine's close once no other close runs, `None` while one does on
    /// the thread running it and on a thread it may wait for: a scheduler thread, or one within
    /// the metrics callback. The engine then closes though that close is refused.
    fn closing_alone(&self) -> Option<LockGuard<'_, ()>> {
        if !self.is_waited_for() {
            return Some(self.closing.lock(&self.rt));
        }
        let mut promised = self.promised.lock(&self.rt);
        let closing = self.closing.try_lock();
        *promised |= closing.is_none();
        closing
    }

    /// Let go of `closing`, the hold of a close that is refused or goes on to the successor. Returns
    /// whether another close returned as it was held, counting on it.
    fn given_up(&self, closing: LockGuard<'_, ()>) -> bool {
        let mut promised = self.promised.lock(&self.rt);
        drop(closing);
        std::mem::take(&mut *promised)
    }

    /// Returns whether a close of the engine may wait for the calling thread.
    fn is_waited_for(&self) -> bool {
        let me = self.rt.current();
        let sched = self.sched.lock(&self.rt).clone();
        let on_worker = sched.is_some_and(|s| s.runs_on(me));
        self.closes_here() || on_worker || self.reporters.iter().any(|r| r.in_step())
    }
}

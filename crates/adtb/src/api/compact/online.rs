//! Online compaction: the `compact` command's job, which copies the database at a snapshot into a
//! new file while calls run, catches the new file up with the commits made since, and switches to
//! it at a moment when no call runs and no transaction is open.

use std::collections::BTreeSet;
use std::convert::identity;
use std::sync::Arc;

use adtb_lang::check::Command;
use adtb_lang::ids::{engine_ctor, engine_rel};
use adtb_lang::schema::Schema;
use adtb_lang::textual::{Form, print};
use adtb_lang::types::{Base, RelId, Ty};

use crate::catalog::engine_relation;
use crate::exec::Val;
use crate::runtime::Runtime;
use crate::write;
use crate::write::{NetRows, RunningCall, STAYS};
use adtb_store::daemon::{Paused, Role};
use adtb_store::storage::{self, Compaction};
use adtb_sys::lock::WriteGuard;

use super::super::backup::refused;
use super::super::door::{Closing, Entrance};
use super::super::dump::{Swap, Swaps, build_copy, dumped, generated, unopened};
use super::super::entered::Handle;
use super::super::statements::Refusal;
use super::super::stop::Stops;
use super::super::text::{DynRows, Prepared};
use super::super::verify::{Job, Started};
use super::super::{
    Database, Engine, Error, LastHandle, Log, OpenError, OpenOptions, Sized, Stands, TxnId, entry,
};

/// The most changed rows left to copy at which the job waits for calls to switch.
const SETTLED: usize = 64;

/// The most catch-up passes a job runs while calls run. Past them, with more than [`SETTLED`]
/// rows left, it stops.
const PASSES: u32 = 8;

/// Why a job stops when commits change rows faster than it copies them.
pub(crate) const OUTPACED: &str = "writes outpaced the copy; the database stays the old file";

/// Why no moment came with no call running and no transaction open.
pub(in crate::api) enum Unquiet {
    /// What stayed open or ran on all the while, by name.
    Stayed(String),
    /// The wait failed, as it does once the engine closes.
    Failed(Error),
}

impl Unquiet {
    /// Returns what kept such a moment from coming, or the failure of the wait.
    pub(in crate::api) fn cause(self) -> Result<String, Error> {
        match self {
            Unquiet::Stayed(held) => Ok(held),
            Unquiet::Failed(e) => Err(e),
        }
    }

    /// Returns the refusal of the compaction the wait was for.
    fn of_compaction(self) -> Error {
        self.cause().map_or_else(identity, |cause| {
            Error::invalid(format!(
                "no moment came with no call running: {cause}; the database stays the old file"
            ))
        })
    }
}

/// The rows of user relations each switch of the process copied while calls waited.
#[cfg(test)]
pub(crate) static CAUGHT_WHILE_WAITING: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// What one compaction does.
struct Work {
    /// The path of the new file.
    into: String,
    /// The private name the new file is built at before it takes `into`.
    aside: String,
    /// The new file's id, once its build is whole and the file header names it.
    built: std::sync::OnceLock<[u8; 16]>,
    table: RelId,
    run: i64,
}

/// Why a compaction ended without switching to the new file, and whether the engine was closed
/// for the switch.
struct Ended {
    detail: String,
    closed: bool,
}

impl Ended {
    fn before(e: impl std::fmt::Display) -> Ended {
        Ended {
            detail: e.to_string(),
            closed: false,
        }
    }
}

impl<R: Runtime> Engine<R> {
    /// Returns the engine of the file a compaction switched this one to.
    pub(in crate::api) fn successor(&self) -> Option<&Handle<R>> {
        self.next.get().and_then(|next| next.as_ref().ok())
    }

    /// Returns whether a compaction has switched this engine to its successor or is switching it,
    /// waiting for neither it nor a call.
    pub(in crate::api) fn switched(&self) -> bool {
        // Read in this order, a close or a switch that ends meanwhile is seen by a later read.
        let stopped = self.db.rebuild_stopped().is_err();
        let closes = self.close.lock(&self.rt).is_some();
        let closed = self.open.try_read().is_some_and(|open| !*open);
        self.successor().is_some() || (stopped && !closes && !closed)
    }

    /// Returns why the database was lost when a compaction's switch left it no file that opens.
    pub(in crate::api) fn lost(&self) -> Option<&str> {
        self.next
            .get()
            .and_then(|next| next.as_ref().err())
            .map(String::as_str)
    }

    /// Run `c` when it is `compact`: start its job, or refuse it when `confined`, through a
    /// server. Returns its rows, `None` for any other command.
    pub(in crate::api) fn compact_command(
        &self,
        c: &Command,
        p: &Prepared,
        confined: bool,
    ) -> Option<Result<DynRows, Refusal>> {
        let Command::Compact(path) = c else {
            return None;
        };
        if confined {
            return Some(Err(Refusal::own(Error::invalid(
                "`compact into` runs only in process",
            ))));
        }
        Some(self.compact_job(p.schema(), path).map_err(Refusal::own))
    }

    /// Start a job compacting the database into the new file `path` names. Returns its key.
    ///
    /// Fail with `Invalid` when `path` names an entry or its log directory holds one, lies in a
    /// directory that does not exist or on another file system than the database, or a
    /// compaction or a reindex runs.
    fn compact_job(&self, schema: &Schema, path: &str) -> Result<DynRows, Error> {
        self.join_finished();
        let into = self.target(path)?;
        let options = self.compacting_options();
        super::refuse_taken(&self.rt, &into, &options)?;
        if !storage::parent_exists(&self.rt, &into).map_err(refused)? {
            return Err(Error::invalid(format!(
                "the directory of the compaction target `{into}` does not exist"
            )));
        }
        self.refuse_other_device(&into)?;
        match self.db.track_writes() {
            Ok(()) => {}
            Err(write::Busy::Compacting) => {
                return Err(Error::invalid("a compaction of the database runs already"));
            }
            Err(write::Busy::Reindexing) => {
                return Err(Error::invalid("a reindex of the database runs"));
            }
        }
        let started = self.start_compaction(schema, into, &options);
        if started.is_err() {
            self.db.untrack_writes();
        }
        started
    }

    fn start_compaction(
        &self,
        schema: &Schema,
        into: String,
        options: &OpenOptions,
    ) -> Result<DynRows, Error> {
        let log_dir = options.restore_storage(&into)?.log_dir();
        let (aside, made) = storage::restore_aside(&self.rt, &into, &log_dir).map_err(refused)?;
        let note = Compaction::Into {
            target: into.clone(),
            aside: aside.clone(),
            id: [0; 16],
        };
        if !self.pager.name_compaction(Some(&note)) {
            storage::discard_aside(&self.rt, &[], &made);
            return Err(Error::invalid(format!(
                "the compaction target `{into}` does not fit the file header of {}-byte pages",
                self.pager.page_size()
            )));
        }
        let table = engine_relation(schema, engine_rel::JOBS);
        let started = self
            .job_row(schema, table, engine_ctor::JOB_COMPACT, into.clone())
            .hand_over();
        let work = Work {
            into,
            aside,
            built: std::sync::OnceLock::new(),
            table,
            run: started.run,
        };
        let run = work.run;
        self.spawn_job(Role::Compact, move |me, mapping| {
            me.run_compaction(mapping, &work, started);
        });
        Ok(super::super::reindex::job_rows(schema, table, run))
    }

    /// Open the new file `name` with `options` as [`Database::open_in`] does, with no background
    /// worker and no sealer: the new file commits no row of its own while the catch-up copies
    /// this file's.
    fn open_quiet(&self, name: &str, options: &OpenOptions) -> Result<Database<R>, OpenError> {
        let rt = self.rt.clone();
        entry(move |marked| {
            let options = &Sized::of(options, || rt.host())?;
            let mut engine =
                Engine::open(rt, name, &Log::default(), options, &mut |_| Ok(()), marked)?;
            engine.stand(Stands::Within);
            engine.sealer.stop();
            let schema = engine.schema().clone();
            let handle = Handle::starting(engine, false);
            let handles = Arc::new(LastHandle::new(handle.clone()));
            Ok(Database {
                engine: handle,
                handles,
                schema,
            })
        })
    }

    /// Returns the options the new file opens with while the job builds it: no create, no
    /// registration, no metrics and no log archive.
    fn compacting_options(&self) -> OpenOptions {
        OpenOptions {
            create: None,
            registrations: Vec::new(),
            on_metrics: None,
            log_archive: None,
            ..self.options.clone()
        }
    }

    /// Run the compaction `work` names as its job, whose row of `sys::jobs` lasts until its
    /// outcome is recorded.
    fn run_compaction(&self, mapping: &write::Mapping<'_, R>, work: &Work, started: Started) {
        let schema = self.schema().clone();
        let job = self.job_row_of(&schema, work.table, engine_ctor::JOB_COMPACT, started);
        let ended = super::settled(|| self.compaction(mapping, work, &job));
        self.pager.stop().check();
        let ended = ended.unwrap_or_else(|e| Err(Ended::before(e)));
        if let Err(e) = &ended {
            job.phase(&format!("stopped: {}", e.detail), 1.0);
        }
        let at = |detail: &str| format!("compact into {}: {detail}", work.into);
        let ended = match ended {
            Ok(None) => return,
            Ok(Some(after)) => {
                self.successor_findings(work.run, at(&after));
                return;
            }
            Err(ended) => ended,
        };
        if ended.closed {
            self.successor_findings(work.run, at(&ended.detail));
            return;
        }
        let note = Compaction::Into {
            target: work.into.clone(),
            aside: work.aside.clone(),
            id: work.built.get().copied().unwrap_or_else(|| {
                storage::file_id_at(&self.rt, &work.aside)
                    .ok()
                    .flatten()
                    .unwrap_or([0; 16])
            }),
        };
        let settled = self.compacting_options().restore_storage(&self.file);
        let settled =
            settled.and_then(|o| storage::settle(&self.rt, &o, &note).map_err(Error::invalid));
        let at = match settled {
            Ok(()) => {
                self.pager.name_compaction(None);
                at(&ended.detail)
            }
            Err(e) => format!("{}; its partial new file stays: {e}", at(&ended.detail)),
        };
        self.db.untrack_writes();
        self.keep_compaction_findings(&schema, work.run, Some(at));
    }

    /// Keep `at` as the finding of compaction run `run` in the engine this one switched to, when
    /// one opened.
    fn successor_findings(&self, run: i64, at: String) {
        if let Some(next) = self.successor() {
            let next = next.enter();
            next.keep_compaction_findings(next.schema(), run, Some(at));
        }
    }

    /// Copy the database into the new file, catch it up and switch to it. Returns what failed
    /// after the switch.
    fn compaction(
        &self,
        mapping: &write::Mapping<'_, R>,
        work: &Work,
        job: &Job<'_, R>,
    ) -> Result<Option<String>, Ended> {
        let options = self.compacting_options();
        job.phase("waiting for older transactions", 0.0);
        self.wait_older(mapping).map_err(Ended::before)?;
        job.phase("copying", 0.05);
        {
            let by = &mut Entrance::beginning();
            let e = (self.enter_by(by, &Stops::default())).map_err(Ended::before)?;
            let id = e.txn_id();
            let (_, tx) = self
                .db
                .take_changes()
                .map_err(|w| e.write_error(id, w))
                .map_err(Ended::before)?;
            super::snapshot_copy(&e, id, tx, |copy| {
                build_copy(&self.rt, copy, &work.aside, &options)
            })
            .map_err(Ended::before)?;
        }
        let id = storage::file_id_at(&self.rt, &work.aside)
            .map_err(refused)
            .map_err(Ended::before)?
            .ok_or_else(|| Ended::before("the new file has no header"))?;
        let note = Compaction::Into {
            target: work.into.clone(),
            aside: work.aside.clone(),
            id,
        };
        self.pager.name_compaction(Some(&note));
        work.built.set(id).ok();
        let (into_log, aside_log) = (
            options.restore_storage(&work.into).map_err(Ended::before)?,
            options
                .restore_storage(&work.aside)
                .map_err(Ended::before)?,
        );
        storage::publish_database(
            &self.rt,
            &work.aside,
            &aside_log.log_dir(),
            &work.into,
            &into_log.log_dir(),
        )
        .map_err(refused)
        .map_err(Ended::before)?;
        let q = self
            .open_quiet(&work.into, &options)
            .map_err(|e| Ended::before(unopened(&work.into, e)))?;
        let mut passes = 0;
        let caught = self.settle_passes(mapping, &q, job, &mut passes);
        if let Err(e) = caught {
            let closed = q.close();
            return Err(Ended::before(closed.err().unwrap_or(e)));
        }
        self.switch(mapping, work, q, job, passes)
    }

    /// Catch `q` up, pass after pass, until the changes since the last pass are few enough to
    /// copy while calls wait, a pass leaves no fewer than the one before it, or [`PASSES`] passes
    /// have run, counting `passes`. Runs one pass at least unless `passes` is at [`PASSES`].
    fn settle_passes(
        &self,
        mapping: &write::Mapping<'_, R>,
        q: &Database<R>,
        job: &Job<'_, R>,
        passes: &mut u32,
    ) -> Result<(), Error> {
        let mut before = usize::MAX;
        while *passes < PASSES {
            *passes += 1;
            let done = 0.5 + 0.4 * f64::from(*passes) / f64::from(PASSES);
            job.phase(&format!("catching up, pass {passes}"), done);
            self.catch_up(mapping, q, false)?;
            let left = self.db.pending();
            if left <= SETTLED || left >= before {
                break;
            }
            before = left;
        }
        Ok(())
    }

    /// Make the new file `q` hold what the commits since the last pass changed: the last change
    /// of each row they inserted or deleted. When `last`, also make its key generators, deployment facts and kept rows of
    /// `verify` those of this file. Returns how many rows of user relations it copied.
    ///
    /// Fail with `Invalid` when the schema differs from the new file's, or a commit wrote rows it
    /// did not keep.
    fn catch_up(
        &self,
        mapping: &write::Mapping<'_, R>,
        q: &Database<R>,
        last: bool,
    ) -> Result<usize, Error> {
        use super::super::entered::Enters;
        let qe = &q.engine.call()?;
        if self.hash.get()? != qe.hash.get()? {
            return Err(Error::invalid(
                "the schema changed while the compaction ran",
            ));
        }
        let schema = self.schema();
        let failed = |w| self.job_error(mapping, w);
        let (changes, tx) = self.db.take_changes().map_err(failed)?;
        let here = last.then(|| self.db.deployed(&tx, &self.deployment));
        self.db.abort_returning(tx, Ok(())).map_err(failed)?;
        let facts = if let Some(here) = here {
            let there = qe.db.begin_read().and_then(|qtx| {
                let read = qe.db.deployed(&qtx, &qe.deployment).map_err(Into::into);
                qe.db.abort_returning(qtx, read)
            });
            let there = there.map_err(|w| qe.write_error(TxnId::NONE, w))?;
            here.map_err(|e| failed(e.into()))?.beyond(&there)
        } else {
            Vec::new()
        };
        if changes.lost() {
            return Err(Error::invalid(OUTPACED));
        }
        let swaps: Swaps = changes
            .net()
            .into_iter()
            .map(
                |NetRows {
                     rel: r,
                     deleted: gone,
                     inserted: added,
                 }| Swap {
                    rel: r,
                    removed: Some(gone),
                    inserted: added,
                },
            )
            .collect();
        let user: BTreeSet<RelId> = dumped(schema).collect();
        let copied = (swaps.iter())
            .filter(|Swap { rel: r, .. }| user.contains(r))
            .map(
                |Swap {
                     removed: gone,
                     inserted: added,
                     ..
                 }| gone.as_ref().map_or(0, BTreeSet::len) + added.len(),
            )
            .sum();
        if !swaps.is_empty() || !facts.is_empty() {
            qe.swap_rows_of(swaps, &facts, write::Recorded::Compaction)?;
        }
        if last {
            for r in generated(schema, true) {
                qe.db
                    .resume_sequence(r, self.db.sequence_next(r))
                    .map_err(|w| qe.write_error(TxnId::NONE, w))?;
            }
            self.windows.close_early()?;
            self.sealer.copy_into(qe).map_err(failed)?;
            let kept = self.verifier.carried_rows(schema);
            qe.verifier
                .carry_rows(&kept.map_err(|e| failed(e.into()))?)?;
        }
        Ok(copied)
    }
}

/// An engine held alone: no call runs on it, and one the holding thread makes is refused.
pub(in crate::api) struct Alone<'e, R: Runtime> {
    open: WriteGuard<'e, bool>,
    _running: write::Underway,
    /// Dropped last, so what waits at the door finds the engine open or closed for good.
    _shut: Closing<R>,
}

impl<R: Runtime> Alone<'_, R> {
    /// Leave the engine closed to every later call.
    fn shut(mut self) {
        *self.open = false;
    }
}

impl<R: Runtime> Engine<R> {
    /// Wait for a moment when no call runs and no transaction is open and few changes are left
    /// to copy, or [`PASSES`] passes have run, counting `passes`; copy what is left into `q`,
    /// close it and this engine's file, move the new file onto this one's names, and open it as
    /// this engine's successor, all while calls wait. Returns what failed after the switch.
    fn switch(
        &self,
        mapping: &write::Mapping<'_, R>,
        work: &Work,
        q: Database<R>,
        job: &Job<'_, R>,
        passes: u32,
    ) -> Result<Option<String>, Ended> {
        let paused = self.pause_reporters(mapping, &write::Stop::here());
        let quiet = (paused.map_err(Unquiet::of_compaction))
            .and_then(|paused| Ok((paused, self.quiet_for_switch(mapping, &q, job, passes)?)));
        let (_paused, open) = match quiet {
            Ok(quiet) => quiet,
            Err(e) => {
                let closed = q.close();
                return Err(Ended::before(closed.err().unwrap_or(e)));
            }
        };
        job.phase("switching", 0.95);
        let old = self
            .compacting_options()
            .restore_storage(&self.file)
            .map_err(Ended::before)?;
        let caught = self.catch_up(mapping, &q, true).and_then(|copied| {
            #[cfg(test)]
            CAUGHT_WHILE_WAITING.fetch_add(copied, std::sync::atomic::Ordering::Relaxed);
            #[cfg(not(test))]
            let _: usize = copied;
            let retired = Compaction::Replaced {
                log: storage::retired_log(&old.log_dir()),
            };
            use super::super::entered::Enters;
            let qe = q.engine.call()?;
            (qe.pager.continue_lives(&self.pager))
                .map_err(|e| Error::storage(super::super::cause::Failure::Page(e)))?;
            if qe.pager.name_compaction(Some(&retired)) {
                Ok(())
            } else {
                Err(Error::invalid(
                    "the old log's name is too long for the file header",
                ))
            }
        });
        let closed = q.close();
        if let Err(e) = caught.and(closed) {
            return Err(Ended::before(e));
        }
        self.db.untrack_writes();
        let left = || self.archiver.iter().try_for_each(|a| a.leave());
        let closed = self.close_for_switch();
        if let Err(e) = closed.and_then(|()| left().map_err(refused)) {
            let detail = format!("{e}; the database stays the old file");
            #[cfg(target_os = "linux")]
            {
                let held = self.held.lock(&self.rt).take();
                self.reopen(held, &detail);
            }
            #[cfg(not(target_os = "linux"))]
            self.reopen(&detail);
            self.hand_over_scheduler(open);
            return Err(Ended {
                detail,
                closed: true,
            });
        }
        #[cfg(target_os = "linux")]
        let mut held = self.held.lock(&self.rt).take();
        #[cfg(target_os = "linux")]
        if let Some(h) = held.as_mut() {
            let locked = h.hold(std::path::Path::new(&work.into));
            if let Err(e) = locked {
                let detail =
                    format!("the new file does not lock: {e}; the database stays the old file");
                self.reopen(held, &detail);
                self.hand_over_scheduler(open);
                return Err(Ended {
                    detail,
                    closed: true,
                });
            }
        }
        let switched = storage::switch_compacted(&self.rt, &old, &work.into);
        #[cfg(target_os = "linux")]
        if let Some(h) = held.as_mut() {
            h.published();
        }
        let outcome = match switched {
            Ok(None) => Ok(None),
            Ok(Some(after)) => Ok(Some(format!(
                "the switch took effect, then finishing it failed: {}",
                refused(after)
            ))),
            Err(before) => Err(Ended {
                detail: format!(
                    "the switch failed before the new file took the database's name: {}; \
                     the database stays the old file",
                    refused(before)
                ),
                closed: true,
            }),
        };
        let reopening = match &outcome {
            Ok(_) => "the database did not open after the switch",
            Err(_) => "the database did not open again after the failed switch",
        };
        #[cfg(target_os = "linux")]
        self.reopen(held, reopening);
        #[cfg(not(target_os = "linux"))]
        self.reopen(reopening);
        self.hand_over_scheduler(open);
        outcome
    }

    /// Let calls go again, on the engine this one switched to: leave this one closed, which `alone`
    /// holds, and shut its scheduler down, handing the connections attached later to the scheduler
    /// of the other. No connection of this one begins a call on the other.
    pub(in crate::api) fn hand_over_scheduler(&self, alone: Alone<'_, R>) {
        use super::super::entered::Enters;
        let sched = self.sched.lock(&self.rt).clone();
        if let Some(s) = &sched {
            if let Some(next) = self.successor().and_then(|h| h.serve().ok()) {
                s.hand_over(next.scheduler());
            }
            s.refuse_connections();
        }
        alone.shut();
        if let Some(s) = sched {
            s.shutdown();
        }
    }

    /// Returns this engine held alone at a moment when no transaction is open
    /// and at most [`SETTLED`] kept rows are left; catches `q` up while calls run between looks,
    /// counting `passes`.
    ///
    /// Fail with `Invalid` when more rows are left once [`PASSES`] passes have run, and as
    /// [`Engine::quiet`] fails.
    fn quiet_for_switch(
        &self,
        mapping: &write::Mapping<'_, R>,
        q: &Database<R>,
        job: &Job<'_, R>,
        mut passes: u32,
    ) -> Result<Alone<'_, R>, Error> {
        let (mut held, stop) = (self.db.open_now(true), write::Stop::here());
        loop {
            job.phase("waiting for calls", 0.9);
            let quiet = self.look(mapping, &mut held, &stop);
            let quiet = quiet.map_err(Unquiet::of_compaction)?;
            let settled = self.db.pending() <= SETTLED;
            match quiet {
                Some(open) if settled => return Ok(open),
                _ if !settled && passes >= PASSES => return Err(Error::invalid(OUTPACED)),
                _ => {}
            }
            self.settle_passes(mapping, q, job, &mut passes)?;
        }
    }

    /// Returns this engine held alone at a moment when no call runs and no transaction is open,
    /// as many [looks](Engine::look) as it takes.
    ///
    /// Fail with `Stayed` once one transaction was open or one call ran at every look for
    /// [`STAYS`], and with `Failed` of what ends a [`write::Database::pause`] by `stop`.
    pub(in crate::api) fn quiet(
        &self,
        mapping: &write::Mapping<'_, R>,
        stop: &write::Stop,
    ) -> Result<Alone<'_, R>, Unquiet> {
        let mut held = self.db.open_now(true);
        loop {
            let looked = self.look(mapping, &mut held, stop)?;
            if let Some(alone) = looked {
                return Ok(alone);
            }
        }
    }

    /// Shut the door and return this engine held alone at the first moment when no call runs and
    /// no transaction is open, each poll a look of the row `held`; `None` after [`STAYS`] without
    /// one, the door open again.
    ///
    /// Fail as [`Engine::quiet`] does.
    fn look(
        &self,
        mapping: &write::Mapping<'_, R>,
        held: &mut write::StayingOpen,
        stop: &write::Stop,
    ) -> Result<Option<Alone<'_, R>>, Unquiet> {
        let shut = self.door.shut();
        let until = self.rt.now() + STAYS;
        loop {
            self.goes_on(mapping, stop)?;
            self.db.look_again(held);
            if self.is_own(held) {
                self.db.press_gathers();
            }
            // A call that runs may wait for what a step gives back, a step for nothing.
            let only_steps = held.is_empty() && !shut.is_behind();
            shut.hold_steps(only_steps);
            if only_steps && let Some(open) = self.open.try_write() {
                if !*open {
                    return Err(Unquiet::Failed(Error::closed()));
                }
                self.db.look_again(held);
                if held.is_empty() {
                    return Ok(Some(Alone {
                        open,
                        _running: self.db.holding_gate(),
                        _shut: shut,
                    }));
                }
            }
            self.stayed(held)?;
            if self.rt.now() >= until {
                return Ok(None);
            }
            self.waits(mapping, stop, "calls and transactions to end")?;
        }
    }

    /// Returns whether every holder of the row `held` is a transaction of the engine's own.
    fn is_own(&self, held: &write::StayingOpen) -> bool {
        !held.is_empty() && held.calls().is_empty() && self.db.names(held).is_empty()
    }

    /// Fail with `Stayed` once a transaction or a call was there at every look of the row `held` for
    /// [`STAYS`].
    fn stayed(&self, held: &write::StayingOpen) -> Result<(), Unquiet> {
        if held.is_empty() || held.lasted(self.rt.now()) < STAYS {
            return Ok(());
        }
        let ids = self.db.names(held);
        let mut stayed = Vec::new();
        if !ids.is_empty() {
            let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
            stayed.push(format!("transactions {} stayed open", ids.join(", ")));
        }
        for RunningCall { since, by, .. } in held.calls() {
            let form = Form::of(self.schema(), &Ty::Base(Base::Instant));
            let since = print(&Val::Instant(*since), &form);
            let since = since.map_err(|e| Unquiet::Failed(Error::invalid(e.to_string())))?;
            let what = by.map_or_else(String::new, |by| format!(" running `{by}`"));
            stayed.push(format!("the call{what} begun at {since} ran on"));
        }
        if stayed.is_empty() {
            stayed.push("a transaction of a vacuum or a job stayed open".to_owned());
        }
        Err(Unquiet::Stayed(stayed.join(" and ")))
    }

    /// Fail with `Failed` of what `stop` stops a wait for a moment by or, once the engine closes,
    /// of a `Cancelled`.
    fn goes_on(&self, mapping: &write::Mapping<'_, R>, stop: &write::Stop) -> Result<(), Unquiet> {
        let on = (self.db.rebuild_stopped()).and_then(|()| Ok(stop.check(self.rt.now())?));
        on.map_err(|w| Unquiet::Failed(self.job_error(mapping, w)))
    }

    /// Wait for `what` as [`write::Database::pause`] does, failing with `Failed`.
    fn waits(
        &self,
        mapping: &write::Mapping<'_, R>,
        stop: &write::Stop,
        what: &str,
    ) -> Result<(), Unquiet> {
        let paused = self.db.pause(stop, what);
        paused.map_err(|w| Unquiet::Failed(self.job_error(mapping, w)))
    }

    /// Wait until every transaction running when the job began has ended.
    ///
    /// Fail with `Cancelled` once the engine closes.
    fn wait_older(&self, mapping: &write::Mapping<'_, R>) -> Result<(), Error> {
        let stop = write::Stop::here();
        while self.db.older_running() {
            (self.db.pause(&stop, "older transactions to end"))
                .map_err(|w| self.job_error(mapping, w))?;
        }
        Ok(())
    }

    /// Start no metrics callback until the holds drop, waiting for each one running to end but
    /// the one the calling thread runs.
    ///
    /// Fail with `Stayed` once one transaction, which the callback may wait for, has stayed open
    /// at every look for [`STAYS`] of that wait, and with `Failed` of what ends a
    /// [`write::Database::pause`] by `stop`.
    pub(in crate::api) fn pause_reporters(
        &self,
        mapping: &write::Mapping<'_, R>,
        stop: &write::Stop,
    ) -> Result<Vec<Paused<'_, R>>, Unquiet> {
        let mut held = None;
        let mut wait = || {
            let held = held.get_or_insert_with(|| self.db.open_now(false));
            self.db.look_again(held);
            self.stayed(held)?;
            self.waits(mapping, stop, "a metrics callback to return")
        };
        (self.reporters.iter())
            .map(|r| r.pause(&mut wait))
            .collect()
    }

    /// Stop every thread of this engine that reads its file and close the file as
    /// [`Engine::close_file`] does, leaving the engine to its successor.
    ///
    /// Precondition: the caller holds the open flag exclusively.
    ///
    /// Fail as [`Engine::close_file`] fails; the file is closed all the same.
    pub(in crate::api) fn close_for_switch(&self) -> Result<(), Error> {
        self.stop_reindexing();
        self.background.stop();
        self.stop_reporters();
        if let Some(a) = &self.archiver {
            a.stop();
        }
        self.close_file()
    }

    /// Keep the open query window and those owed in the file, seal the ledger's open block,
    /// close the file owing the mends due, and archive the log, as every close and switch does.
    ///
    /// Fail with `Storage` naming the windows when their write fails, else naming the ledger
    /// when its seal fails; the file is closed all the same.
    pub(in crate::api) fn close_file(&self) -> Result<(), Error> {
        let windows = self.windows.close_early();
        let sealed = self.sealer.close();
        self.pager.close_owing(self.background.owes_mend());
        if let Some(a) = &self.archiver {
            a.archive();
        }
        windows.and(sealed)
    }

    /// Open this engine's file again, as its successor, holding `held`. When it does not open,
    /// the database is lost to every later call, with `why` and the failure.
    #[cfg(target_os = "linux")]
    fn reopen(&self, held: Option<super::super::file::Held>, why: &str) {
        let targets = self.targets.lock(&self.rt).clone();
        let next = self.reopened_whole().inspect(|engine| {
            *engine.held.lock(&engine.rt) = held;
            *engine.targets.lock(&engine.rt) = targets;
        });
        self.succeed(next, why);
    }

    /// Open this engine's file again, as its successor. When it does not open, the database is
    /// lost to every later call, with `why` and the failure.
    #[cfg(not(target_os = "linux"))]
    fn reopen(&self, why: &str) {
        self.succeed(self.reopened_whole(), why);
    }

    /// Returns this engine's file opened again, a fatal I/O failure that stops the open one its
    /// refusal states.
    fn reopened_whole(&self) -> Result<Engine<R>, OpenError> {
        super::settled(|| self.reopened(&Log::default()))
            .unwrap_or_else(|e| Err(OpenError::Io(std::io::Error::other(e.to_string()))))
    }

    /// Returns this engine's file opened again with `log`, as its successor would open.
    pub(in crate::api) fn reopened(&self, log: &Log) -> Result<Engine<R>, OpenError> {
        let options = OpenOptions {
            create: None,
            ..self.options.clone()
        };
        entry(|marked| {
            let options = &Sized::of(&options, || self.rt.host())?;
            Engine::open(
                self.rt.clone(),
                &self.file,
                log,
                options,
                &mut |_| Ok(()),
                marked,
            )
        })
    }

    /// Returns the client error of write-path failure `w` of the job, the damage recorded mapped
    /// first.
    fn job_error(&self, mapping: &write::Mapping<'_, R>, w: write::Error) -> Error {
        Error::of_write(&self.db, self.schema(), TxnId::NONE, mapping.fail(w))
    }

    /// Take `next`, or `why` it did not open with its failure, as what serves this engine's calls
    /// from now on.
    ///
    /// Precondition: every metrics callback of this engine has ended but one the calling thread
    /// runs, which the successor's stops then wait for.
    pub(in crate::api) fn succeed(&self, next: Result<Engine<R>, OpenError>, why: &str) {
        let next = next.map(|mut next| {
            next.stand(Stands::Alone);
            next.door = self.door.clone();
            next.db.succeeds(&self.db);
            next.generation = self.generation + 1;
            let runs_on = self.reporters.iter().filter(|r| r.in_step());
            next.reporters.extend(runs_on.cloned());
            Handle::started(next)
        });
        let next = next.map_err(|e| format!("{why}: {e}"));
        if let Err(_twice) = self.next.set(next) {
            panic!("an engine switches to a successor once");
        }
        if let Some(next) = self.successor() {
            next.enter().report();
        }
    }

    /// Fail with `Invalid` when `into` lies on another file system than the database file.
    #[cfg(target_os = "linux")]
    fn refuse_other_device(&self, into: &str) -> Result<(), Error> {
        let Some(file) = self
            .held
            .lock(&self.rt)
            .as_ref()
            .map(|h| h.path().to_owned())
        else {
            return Ok(());
        };
        let into_path = std::path::Path::new(into);
        let io = |e: std::io::Error| Error::invalid(format!("{into}: {e}"));
        let at = super::device(super::nearest(into_path).map_err(io)?).map_err(io)?;
        if super::device(&file).map_err(io)? == at {
            Ok(())
        } else {
            Err(Error::invalid(format!(
                "the compaction target `{into}` is on another file system than the database"
            )))
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn refuse_other_device(&self, _: &str) -> Result<(), Error> {
        Ok(())
    }
}

//! The engine's background workers, holding no engine: one thread that runs the mend pass an
//! unclean shutdown owes and the background scrub, and one that vacuums each relation as it falls
//! due.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use adtb_lang::ids::engine_rel;
use adtb_lang::schema::Committed as CommittedSchema;
use adtb_lang::types::RelId;
use adtb_sys::fatal::serving;
use adtb_sys::gated::GatedWeak;
use adtb_sys::lock::Lock;

use crate::catalog::codec::{Codec, MigrationRow};
use crate::catalog::{self, Rot, engine_relation, saturated};
use crate::exec::{self, F64};
use crate::runtime::{Instant, Io, Op, Runtime, ThreadId};
use crate::verify::Mended;
use crate::write::{self, Due, Found, Target};
use adtb_store::storage::{Pid, RetainedLog, Unread};

use super::Engine;
use super::settings::Settings;
use super::verify::{Cursor, Job, Verifier};
use super::{Error, OpenError, TxnId, corrupt, micros};

/// The longest a pass runs between saves of its cursor.
const SAVE_EVERY: Duration = Duration::from_secs(60);

/// The longest the worker sleeps before it looks at the clock again.
const LONGEST_WAIT: Duration = Duration::from_secs(30 * 24 * 3600);

/// The longest the vacuum worker sleeps before it looks for a relation due.
const VACUUM_BACKSTOP: Duration = Duration::from_secs(60);

/// How long the mend pass waits between looks for a transaction's end or the vacuum lock.
const MEND_POLL: Duration = Duration::from_millis(5);

/// How long the vacuum worker waits after finding the vacuum lock held, and between its looks
/// whether the call it gave the lock up to has taken it.
const VACUUM_YIELD: Duration = Duration::from_millis(100);

/// The looks of the vacuum worker running whose truncation of the commit log fails before the
/// failure is a finding.
const TRUNCATION_FAILURES: u32 = 8;

/// What the worker is told.
struct Control {
    every: Option<Duration>,
    budget: F64,
    window: Duration,
    stop: bool,
    woken: bool,
    fail: Option<String>,
    thread: Option<ThreadId>,
    vacuum_thread: Option<ThreadId>,
    vacuums: bool,
    /// Whether this process owes the file a mend pass it has not finished.
    owed: bool,
    /// Whether the worker runs the mend pass owed.
    mends: bool,
    /// The ids assigned past the commit log's truncation bound past which every heap not
    /// vacuumed past the aborted id holding it is due; `None` for one status page of ids.
    lag: Option<u64>,
    /// What the mend pass of this process did, once it has run.
    mended: Option<Mended>,
}

/// The engine's background worker.
pub(super) struct Background<R: Runtime> {
    rt: R,
    verifier: Arc<Verifier<R>>,
    schema: Arc<CommittedSchema>,
    findings: RelId,
    jobs: RelId,
    /// The wall instant a file with no cursor counts its first interval from, in microseconds.
    born: i64,
    control: Lock<Control>,
    /// The engine whose stored plans a gather of statistics replans.
    engine: Lock<GatedWeak<Engine<R>>>,
    /// Set while a gather's replan has failed and the next vacuum owes it.
    replan_owed: AtomicBool,
}

/// One pass over the file.
struct Pass<'b, R: Runtime> {
    log: RetainedLog,
    end: u64,
    job: Job<'b, R>,
    stamp: (i64, i64),
    found: BTreeSet<Found>,
    /// Whether an earlier process read the start of this pass, so that what it found stays.
    resumed: bool,
}

/// Returns the instant the first migration of the file was applied, none when the file holds
/// none or its rows cannot be read.
///
/// Fail with `Corrupt` when a row of `catalog::migrations` is damaged.
fn first_migration<R: Runtime>(verifier: &Verifier<R>) -> Result<Option<i64>, OpenError> {
    let codec = Codec::<MigrationRow>::new(verifier.catalog.schema());
    match verifier
        .catalog
        .committed(&verifier.pager, verifier.db.txns(), &codec)
    {
        Ok(rows) => Ok(rows.iter().map(MigrationRow::applied).min()),
        Err(e @ catalog::Error::Corrupt(Rot::CatalogRow { .. })) => Err(corrupt(e)),
        Err(e) => match corrupt(e) {
            unreadable @ OpenError::Io(_) => Err(unreadable),
            _ => Ok(None),
        },
    }
}

impl<R: Runtime> Background<R> {
    /// Returns the workers of `verifier`'s file, not yet started, counting a file with no scrub
    /// cursor from the instant its first migration was applied.
    ///
    /// Fail with `Corrupt` when a row of `catalog::migrations` is damaged, and with `Io` when a
    /// page of it is unreadable.
    pub(super) fn new(
        verifier: Arc<Verifier<R>>,
        schema: Arc<CommittedSchema>,
        settings: &Settings,
    ) -> Result<Arc<Background<R>>, OpenError> {
        verifier.db.pacer().set(&verifier.rt, settings.budget.get());
        let wall = micros(verifier.pager.wall());
        let born = if verifier.cursor().is_some() {
            wall
        } else {
            first_migration(&verifier)?.unwrap_or(wall)
        };
        Ok(Arc::new(Background {
            rt: verifier.rt.clone(),
            findings: engine_relation(&schema, engine_rel::VERIFY_FINDINGS),
            jobs: engine_relation(&schema, engine_rel::JOBS),
            verifier,
            schema,
            born,
            engine: Lock::new(GatedWeak::new()),
            replan_owed: AtomicBool::new(false),
            control: Lock::new(Control {
                every: settings.scrub,
                budget: settings.budget,
                window: settings.window,
                stop: false,
                woken: false,
                fail: None,
                thread: None,
                vacuum_thread: None,
                vacuums: true,
                owed: false,
                mends: false,
                lag: None,
                mended: None,
            }),
        }))
    }

    /// Returns the workers owing the file a mend pass when `owed`, which the worker runs first
    /// when `mends`.
    pub(super) fn owing(self: Arc<Self>, owed: bool, mends: bool) -> Arc<Self> {
        let mut c = self.control.lock(&self.rt);
        c.owed = owed;
        c.mends = owed && mends;
        drop(c);
        self
    }

    /// Returns the workers, starting the vacuum worker only if `on`, which makes heaps due a
    /// vacuum for the truncation of the commit log once more than `lag` ids are assigned past its
    /// bound, or one status page of ids with `None`.
    pub(super) fn vacuuming(self: Arc<Self>, (on, lag): (bool, Option<u64>)) -> Arc<Self> {
        let mut c = self.control.lock(&self.rt);
        c.vacuums = on;
        c.lag = lag;
        drop(c);
        self
    }

    /// Start the worker, unless the settings ask for no work, replanning the stored plans of
    /// `engine` after each gather of statistics.
    pub(super) fn start(self: &Arc<Self>, engine: GatedWeak<Engine<R>>) {
        *self.engine.lock(&self.rt) = engine;
        let mut c = self.control.lock(&self.rt);
        self.spawn_if_wanted(&mut c);
    }

    /// Take the settings `settings`, with no reopen.
    pub(super) fn configure(self: &Arc<Self>, settings: &Settings) {
        let mut c = self.control.lock(&self.rt);
        c.every = settings.scrub;
        c.budget = settings.budget;
        c.window = settings.window;
        self.verifier
            .db
            .pacer()
            .set(&self.rt, settings.budget.get());
        c.woken = true;
        self.spawn_if_wanted(&mut c);
        for t in [c.thread, c.vacuum_thread].into_iter().flatten() {
            self.rt.unpark(t);
        }
    }

    fn spawn_if_wanted(self: &Arc<Self>, c: &mut Control) {
        if c.stop {
            return;
        }
        if (c.every.is_some() || c.mends) && c.thread.is_none() {
            let me = self.clone();
            c.thread = Some(
                self.rt
                    .spawn_daemon("background", serving(move || me.run())),
            );
        }
        if c.vacuums && c.vacuum_thread.is_none() {
            let me = self.clone();
            let t = self
                .rt
                .spawn_daemon("vacuum", serving(move || me.vacuums()));
            self.verifier.db.watch_dead(t);
            c.vacuum_thread = Some(t);
        }
    }

    /// Panic the worker's next read of a page with `text`.
    #[cfg(any(test, feature = "testing"))]
    pub(super) fn fail(&self, text: String) {
        let mut c = self.control.lock(&self.rt);
        c.fail = Some(text);
        c.woken = true;
        if let Some(t) = c.thread {
            self.rt.unpark(t);
        }
    }

    /// Returns whether this process owes the file a mend pass it has not finished.
    pub(super) fn owes_mend(&self) -> bool {
        self.control.lock(&self.rt).owed
    }

    /// Returns what the mend pass of this process did, once it has run.
    #[cfg(any(test, feature = "testing"))]
    pub(super) fn mended(&self) -> Option<Mended> {
        self.control.lock(&self.rt).mended.clone()
    }

    /// Returns whether a fatal I/O failure has stopped the database.
    fn halted(&self) -> bool {
        self.verifier.pager.stop().stopped().is_some()
    }

    /// Run the mend pass the file is owed, stopping once the worker is stopped.
    fn mend(&self) {
        let stopped = || self.control.lock(&self.rt).stop || self.halted();
        let mut io = self.rt.io();
        let mut pause = || self.wait(&mut io, self.rt.now() + MEND_POLL);
        let mended = {
            let _pass = self.verifier.db.mapping();
            self.verifier.db.mend(&stopped, &mut pause)
        };
        let mut c = self.control.lock(&self.rt);
        c.owed = !mended.finished();
        c.mends = false;
        c.mended = Some(mended);
    }

    /// Stop the worker and wait for it to save where it is. No later call starts it again.
    pub(super) fn stop(&self) {
        let threads = {
            let mut c = self.control.lock(&self.rt);
            c.stop = true;
            [c.thread.take(), c.vacuum_thread.take()]
        };
        for t in threads.into_iter().flatten() {
            self.rt.unpark(t);
            self.rt.join(t);
        }
    }

    /// Vacuum each relation and the catalog's rows heap as it falls due, within the budget,
    /// truncating the commit log as far as the vacuums let it before each look, a failed
    /// truncation tried again at the next. A truncation failing at [`TRUNCATION_FAILURES`] looks
    /// running is a `Structure` finding naming the failure until one succeeds. A target whose
    /// vacuum fails is not vacuumed again by this process.
    fn vacuums(&self) {
        let db = &self.verifier.db;
        let mut io = self.rt.io();
        let mut skipped = BTreeSet::new();
        let mut last = None;
        let mut failures = 0;
        let lag = self.control.lock(&self.rt).lag;
        let lag = lag.unwrap_or_else(|| db.txns().commit_log().ids_per_page());
        loop {
            let (stop, budget, window) = {
                let c = self.control.lock(&self.rt);
                (c.stop || self.halted(), c.budget.get(), c.window)
            };
            if stop {
                return;
            }
            failures = self.truncate(lag, failures);
            let until = match db.due_vacuum(window, &skipped, last) {
                Due::Now(target) if budget > 0.0 => match self.vacuum(target) {
                    Ok(Some(_)) => {
                        last = Some(target);
                        continue;
                    }
                    Ok(None) => self.rt.now() + VACUUM_YIELD,
                    Err(write::Error::Exec(exec::Error::Cancelled)) => {
                        self.vacuum_yield(&mut io);
                        continue;
                    }
                    Err(_) => {
                        skipped.insert(target);
                        continue;
                    }
                },
                Due::At(Some(at)) if budget > 0.0 => at.min(self.rt.now() + VACUUM_BACKSTOP),
                _ => self.rt.now() + VACUUM_BACKSTOP,
            };
            self.vacuum_wait(&mut io, until);
        }
    }

    /// Truncate the commit log as far as the vacuums let it, past `failures` looks running whose
    /// truncation failed. Returns the failures running after this one.
    fn truncate(&self, lag: u64, failures: u32) -> u32 {
        let v = &self.verifier;
        match v.db.truncate_log(lag) {
            Ok(_) => {
                if failures >= TRUNCATION_FAILURES {
                    v.keep_truncation_findings(&self.schema, self.findings, None);
                }
                0
            }
            Err(e) => {
                let failures = failures.saturating_add(1);
                if failures == TRUNCATION_FAILURES {
                    let names = |objects: &BTreeMap<_, _>| v.db.quarantined_names(objects);
                    let relation = |heap| v.db.relation_of(heap);
                    let e = Error::of_unmapped(&self.schema, TxnId(0), e, (names, relation));
                    let at =
                        format!("the commit log's truncation failed {failures} looks running: {e}");
                    v.keep_truncation_findings(&self.schema, self.findings, Some(at));
                }
                failures
            }
        }
    }

    /// Vacuum `target` in the background, a pass of its own, and replan the stored plans of the
    /// engine when the vacuum gathered statistics or an earlier replan failed. A failed replan
    /// leaves the vacuum's outcome as it was and is owed to the next vacuum.
    fn vacuum(&self, target: Target) -> Result<Option<write::Vacuumed>, write::Error> {
        let _pass = self.verifier.db.mapping();
        let done = self.verifier.db.vacuum_background(target)?;
        let engine = self.engine.lock(&self.rt).upgrade();
        let gathered = done.as_ref().is_some_and(write::Vacuumed::gathered);
        if (gathered || self.replan_owed.load(Ordering::Acquire))
            && let Some(e) = &engine
        {
            let failed = e.enter().replan().is_err();
            self.replan_owed.store(failed, Ordering::Release);
        }
        Ok(done)
    }

    /// Sleep after giving up the vacuum lock until a holder other than the background vacuum has
    /// taken it since, looking every `VACUUM_YIELD`, or `VACUUM_BACKSTOP`
    /// has passed, or a stop.
    fn vacuum_yield(&self, io: &mut R::Io) {
        let db = &self.verifier.db;
        let taken = db.vacuum_takes();
        let end = self.rt.now() + VACUUM_BACKSTOP;
        while db.vacuum_takes() == taken && self.rt.now() < end {
            if self.control.lock(&self.rt).stop {
                return;
            }
            self.vacuum_wait(io, end.min(self.rt.now() + VACUUM_YIELD));
        }
    }

    /// Sleep until `until`, an unpark by a commit, a change of the settings or a stop.
    fn vacuum_wait(&self, io: &mut R::Io, until: Instant) {
        io.submit(Op::Timer { at: until });
        if !self.control.lock(&self.rt).stop {
            self.rt.park();
        }
        while io.poll().is_some() {}
    }

    /// Run the worker.
    fn run(&self) {
        let mends = self.control.lock(&self.rt).mends;
        if mends {
            self.mend();
        }
        let mut io = self.rt.io();
        let saved = self.verifier.cursor();
        let mut cursor = saved.unwrap_or(Cursor {
            next: None,
            started: self.born,
        });
        let mut saved = saved.unwrap_or(cursor);
        let mut pass: Option<Pass<'_, R>> = None;
        let mut save_at = self.rt.now() + SAVE_EVERY;
        loop {
            let (every, budget, stop) = {
                let c = self.control.lock(&self.rt);
                (c.every, c.budget.get(), c.stop || self.halted())
            };
            if stop {
                break;
            }
            let Some(every) = every.filter(|_| budget > 0.0) else {
                pass = None;
                self.save(cursor, &mut saved);
                self.wait(&mut io, self.rt.now() + LONGEST_WAIT);
                continue;
            };
            let began = self.rt.now();
            if pass.is_none() {
                if let Some(wait) = self.begin_or_wait(&mut cursor, every) {
                    self.save(cursor, &mut saved);
                    let wait = wait.min(LONGEST_WAIT);
                    self.wait(&mut io, self.rt.now() + wait);
                    continue;
                }
                pass = Some(self.begin(cursor));
            }
            let current = pass.as_mut().expect("a pass began above");
            let page = cursor.next.expect("a running pass has a next page").0;
            let done = self.read_page(current, page);
            cursor.next = (!done).then_some(Pid(page + 1));
            if done {
                pass = None;
                self.save(cursor, &mut saved);
            } else if self.rt.now() >= save_at {
                self.save(cursor, &mut saved);
                save_at = self.rt.now() + SAVE_EVERY;
            }
            let longest = every.clamp(SAVE_EVERY, LONGEST_WAIT);
            let gap = self.verifier.db.pacer().charge(&self.rt, began);
            let gap = gap.map_or(longest, |g| g.min(longest));
            if !gap.is_zero() {
                self.wait(&mut io, self.rt.now() + gap);
            }
        }
        drop(pass);
        if !self.halted() {
            self.save(cursor, &mut saved);
        }
    }

    /// Returns how long until a pass is due, or moves `cursor` on to a pass due now.
    fn begin_or_wait(&self, cursor: &mut Cursor, every: Duration) -> Option<Duration> {
        if cursor.next.is_some() {
            return None;
        }
        let wall = micros(self.verifier.pager.wall());
        cursor.started = cursor.started.min(wall);
        let every = saturated(every.as_micros());
        let left = cursor.started.saturating_add(every).saturating_sub(wall);
        if left > 0 {
            return Some(Duration::from_micros(left.unsigned_abs()));
        }
        *cursor = Cursor {
            next: Some(Pid::FIRST_DATA),
            started: wall,
        };
        None
    }

    fn begin(&self, cursor: Cursor) -> Pass<'_, R> {
        let log = self.verifier.db.scrub_log();
        let end = self.verifier.pager.pages_within();
        let (job, run, at) = self.verifier.scrub_row(&self.schema, self.jobs);
        let first = cursor.next.map_or(Pid::FIRST_DATA.0, |p| p.0);
        job.phase("scrub", done(first, end));
        Pass {
            log,
            end,
            job,
            stamp: (run, at),
            found: BTreeSet::new(),
            resumed: first > Pid::FIRST_DATA.0,
        }
    }

    /// Check page `page`, mark and keep what it newly finds and map the damage recorded, and, at
    /// the end of the file, map it again and end the pass. Returns whether the pass has ended.
    fn read_page(&self, pass: &mut Pass<'_, R>, page: u64) -> bool {
        let v = &self.verifier;
        if page < pass.end {
            let fail = self.control.lock(&self.rt).fail.take();
            if let Some(text) = fail {
                panic!("{text}");
            }
            let read = v.db.scrub_page(Pid(page), &pass.log);
            // No finding, and the next pass reads the page again.
            let read = read.unwrap_or_else(|(Unread::Page(_) | Unread::Log(_))| Vec::new());
            let mut found: BTreeSet<Found> = read
                .into_iter()
                .filter(|f| !pass.found.contains(f))
                .collect();
            if !found.is_empty() && v.keeps() {
                let mapping = v.db.mapping();
                let mut failed = mapping.findings(&found);
                failed.extend(mapping.end());
                found.extend(failed.into_iter().filter(|f| !pass.found.contains(f)));
            }
            if !found.is_empty() {
                pass.found.extend(found);
                v.keep_scrub(&self.schema, self.findings, pass.stamp, &pass.found, true);
            }
            if percent(page + 1, pass.end) != percent(page, pass.end) {
                pass.job.phase("scrub", done(page + 1, pass.end));
            }
        }
        let ended = page + 1 >= pass.end;
        if ended {
            if v.keeps() {
                let failed = v.db.mapping().end();
                pass.found.extend(failed);
            }
            v.keep_scrub(
                &self.schema,
                self.findings,
                pass.stamp,
                &pass.found,
                pass.resumed,
            );
        }
        ended
    }

    fn save(&self, cursor: Cursor, saved: &mut Cursor) {
        if cursor != *saved
            && self
                .verifier
                .save_cursor(&self.schema, self.findings, cursor)
        {
            *saved = cursor;
        }
    }

    /// Sleep until `until`, or the settings change or the worker is stopped.
    fn wait(&self, io: &mut R::Io, until: Instant) {
        io.submit(Op::Timer { at: until });
        loop {
            while io.poll().is_some() {}
            {
                let mut c = self.control.lock(&self.rt);
                if c.stop || std::mem::take(&mut c.woken) {
                    return;
                }
            }
            if self.rt.now() >= until {
                return;
            }
            self.rt.park();
        }
    }
}

fn done(page: u64, end: u64) -> f64 {
    if end == 0 {
        return 0.0;
    }
    (page as f64 / end as f64).min(1.0)
}

fn percent(page: u64, end: u64) -> u64 {
    page * 100 / end.max(1)
}

#[cfg(test)]
#[path = "maintenance_tests.rs"]
mod tests;

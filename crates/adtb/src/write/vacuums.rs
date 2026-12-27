//! The vacuum running on a database, as `sys::vacuums` shows it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use adtb_lang::ids::{CatFieldId, engine_ctor as k, engine_field as f};
use adtb_lang::types::RelId;
use adtb_sys::worker::OwnThread;

use adtb_store::daemon::Poke;
use adtb_sys::lock::Lock;

use crate::catalog::saturated;
use crate::exec::{self, F64, Val};
use crate::key::CtorId;
use crate::mvcc::{Truncation, Xid};
use crate::plan::HeapId;
use crate::runtime::{Instant, Io, Op, Runtime};
use crate::vacuum::{self, Pacer, Phase, Progress, Step};

use super::{Database, EngineRow, Error, Stop, VacuumHold, Vacuumed};

/// The longest a vacuum sleeps before it looks again at what stops it.
pub(super) const NAP: Duration = Duration::from_millis(100);

/// One constructor relation of the running vacuum.
#[derive(Debug)]
struct Shown {
    id: i64,
    ctor: CtorId,
    heap: u32,
}

struct Running {
    relation: u64,
    started: i64,
    ctors: Vec<Shown>,
}

/// The vacuum a database runs.
#[derive(Default)]
pub(super) struct Vacuums {
    pub(super) progress: Progress,
    running: Lock<Option<Running>>,
    next_id: AtomicI64,
}

/// Shows a vacuum in `sys::vacuums` until dropped, an error or a panic included.
pub(super) struct ShownVacuum<'d, R: Runtime> {
    db: &'d Database<R>,
}

impl<R: Runtime> Drop for ShownVacuum<'_, R> {
    fn drop(&mut self) {
        *self.db.vacuums.running.lock(&self.db.rt) = None;
    }
}

fn phase_text(phase: Phase) -> &'static str {
    match phase {
        Phase::Scan => "scan",
        Phase::Indexes => "indexes",
        Phase::Prune => "prune",
        Phase::Done => "done",
    }
}

/// The fields of a row of `sys::vacuums`, in the order [`Shown::row`] gives them.
const VACUUM: [CatFieldId; 7] = [
    f::VACUUM_ID,
    f::VACUUM_RELATION,
    f::VACUUM_CTOR,
    f::VACUUM_PHASE,
    f::VACUUM_DONE,
    f::VACUUM_DEAD_VERSIONS,
    f::VACUUM_STARTED,
];

impl Shown {
    fn row(&self, layout: &EngineRow<7>, step: Option<&Step>, relation: u64, started: i64) -> Val {
        let key = |n: u64| Val::Int(saturated(n));
        let (phase, done, dead) = step.map_or(("scan", 0.0, 0), |s| {
            (phase_text(s.phase), s.done, s.dead_versions)
        });
        layout.row([
            Val::Int(self.id),
            key(relation),
            key(u64::from(self.ctor.get())),
            Val::text(phase),
            Val::F64(F64::new(done)),
            Val::Int(saturated(dead)),
            Val::Instant(started),
        ])
    }
}

impl<R: Runtime> Database<R> {
    /// Returns the budget every vacuum and the scrub run within.
    pub(crate) fn pacer(&self) -> &Pacer {
        &self.pacer
    }

    /// Charge the vacuum step that began at `began` to the pacer and sleep as it says on `io`,
    /// looking at `stop` and for a close at least every `NAP` and on each unpark; at a budget of
    /// 0, until one of them fails the vacuum, but no longer once `wakes` holds. Sets `began` to the end of the sleep, failed or not.
    pub(super) fn pace(
        &self,
        stop: &Stop,
        began: &mut Instant,
        io: &mut Option<R::Io>,
        wakes: &dyn Fn() -> bool,
    ) -> Result<(), Error> {
        let until = self
            .pacer
            .charge(&self.rt, *began)
            .map(|gap| self.rt.now() + gap);
        let slept = self.sleep_until(stop, until, io, wakes);
        *began = self.rt.now();
        slept
    }

    fn sleep_until(
        &self,
        stop: &Stop,
        until: Option<Instant>,
        io: &mut Option<R::Io>,
        wakes: &dyn Fn() -> bool,
    ) -> Result<(), Error> {
        loop {
            let left = until.map_or(NAP, |at| at.saturating_since(self.rt.now()));
            let left = if wakes() { Duration::ZERO } else { left };
            if left.is_zero() {
                self.rebuild_stopped()?;
                return Ok(stop.check(self.rt.now())?);
            }
            let from = self.rt.now();
            self.stopped_or_nap(stop, left, io, "a vacuum budget above 0")?;
            if until.is_none() {
                stop.waited.add(self.rt.now().saturating_since(from));
            }
        }
    }

    /// Fail with what stops the call, and with `Cancelled` once the engine closes; else park the
    /// calling thread until it is unparked, or `most` or `NAP` has passed, waiting on `io` for
    /// `what`. Raise the failure that stopped the database meanwhile on a thread of the program's.
    fn stopped_or_nap(
        &self,
        stop: &Stop,
        most: Duration,
        io: &mut Option<R::Io>,
        what: &str,
    ) -> Result<(), Error> {
        let _: OwnThread = stop.wait.parks()?;
        self.rebuild_stopped()?;
        stop.check(self.rt.now())?;
        self.ends_within_other(&stop.waited, what)?;
        let io = io.get_or_insert_with(|| self.rt.io());
        io.submit(Op::Timer {
            at: self.rt.now() + most.min(NAP),
        });
        self.rt.park();
        while io.poll().is_some() {}
        self.raise_stop();
        Ok(())
    }

    /// Wait on `io` for a writer that keeps a snapshot from being safe, until the calling thread is
    /// unparked or [`NAP`] has passed, or fail with what stops the call, and with `Cancelled` once
    /// the engine closes.
    pub(super) fn safe_or_nap(&self, stop: &Stop, io: &mut Option<R::Io>) -> Result<(), Error> {
        let from = self.rt.now();
        self.stopped_or_nap(stop, NAP, io, "a safe snapshot")?;
        stop.waited.add(self.rt.now().saturating_since(from));
        Ok(())
    }

    fn show_vacuum(&self, relation: u64, ctors: &[(CtorId, u32)]) -> ShownVacuum<'_, R> {
        let started = self
            .pager
            .wall()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| saturated(d.as_micros()));
        let ctors = ctors
            .iter()
            .map(|&(ctor, heap)| {
                self.vacuums.progress.start(heap);
                Shown {
                    id: self.vacuums.next_id.fetch_add(1, Ordering::Relaxed),
                    ctor,
                    heap,
                }
            })
            .collect();
        *self.vacuums.running.lock(&self.rt) = Some(Running {
            relation,
            started,
            ctors,
        });
        ShownVacuum { db: self }
    }

    fn vacuum_steps(&self) -> BTreeMap<u32, Step> {
        self.vacuums
            .progress
            .rows()
            .into_iter()
            .map(|s| (s.heap, s))
            .collect()
    }

    /// Returns the rows of `sys::vacuums`.
    pub(super) fn vacuum_rows(&self) -> Result<BTreeSet<Val>, Error> {
        let layout = EngineRow::new(&self.schema, k::VACUUM, VACUUM)?;
        let steps = self.vacuum_steps();
        let running = self.vacuums.running.lock(&self.rt);
        let Some(r) = running.as_ref() else {
            return Ok(BTreeSet::new());
        };
        Ok((r.ctors.iter())
            .map(|s| s.row(&layout, steps.get(&s.heap), r.relation, r.started))
            .collect())
    }
}

/// The least dead versions that make a relation due a background vacuum.
const LEAST_DEAD: u64 = 50;

/// The versions a transaction's statements changed in one heap.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Change {
    deleted: u64,
    inserted: u64,
    /// Inserted by statements that failed or were taken back.
    pub(super) undone: u64,
}

impl Change {
    pub(super) fn inserted(&self) -> u64 {
        self.inserted
    }

    pub(super) fn deleted(&self) -> u64 {
        self.deleted
    }
}

pub(super) type Changed = BTreeMap<HeapId, Change>;

/// The heaps of each relation, each with the id its watermark is held under.
pub(super) type RelHeaps = BTreeMap<RelId, Vec<(HeapId, u32)>>;

/// A finished vacuum of the catalog's rows heap.
#[derive(Clone, Copy, Debug)]
struct RowsVacuum {
    /// The versions written to the heap when it began.
    written: u64,
    /// The pages it left.
    pages: u64,
    /// The watermark it began under.
    horizon: Xid,
}

/// The vacuums of the rows heap finished since open, and the slots they freed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RowsFreed {
    pub(crate) vacuums: u64,
    pub(crate) slots: u64,
}

/// What makes each relation due a background vacuum.
#[derive(Default)]
pub(super) struct Dead {
    /// The versions made dead in each heap and not yet freed by a vacuum.
    heaps: BTreeMap<HeapId, u64>,
    /// An id above that of each transaction whose commit deleted a version in each heap.
    below: BTreeMap<HeapId, Xid>,
    /// The pages of each relation's heaps after its last finished vacuum. A relation absent has
    /// not been vacuumed since open and is due.
    pages: BTreeMap<RelId, u64>,
    /// The watermark each relation's last finished vacuum began under. Its dead versions make
    /// it due only once the watermark has passed it.
    horizon: BTreeMap<RelId, Xid>,
    /// When the last finished vacuum of each relation that left versions in history began.
    kept: BTreeMap<RelId, Instant>,
    /// The last finished vacuum of the catalog's rows heap, `None` while it has not been
    /// vacuumed since open.
    rows: Option<RowsVacuum>,
    rows_freed: RowsFreed,
    /// The relations vacuumed whose stale statistics are yet to be gathered.
    gathers: BTreeSet<RelId>,
    /// For each heap, by its watermark's id, an id below which no version of the heap names an
    /// aborted transaction or one ended with its abort unrecorded: the bound of its last finished
    /// vacuum.
    swept: BTreeMap<u32, Xid>,
    /// The aborted id the truncation of the commit log waits on while the ids assigned past its
    /// bound pass their lag: each heap not swept past it is due.
    sweeping: Option<Xid>,
    worker: Option<Poke>,
    /// Whether the worker found nothing due and sleeps.
    idle: bool,
}

impl Dead {
    /// Count the versions `changed` made dead: those it deleted on a commit, those it inserted
    /// on an abort, and those taken back either way. Only a commit's deletes move
    /// [`Dead::made_below`].
    ///
    /// Preconditions: `by` is the id of the committing transaction when it deleted a version.
    pub(super) fn add(&mut self, changed: &Changed, committed: bool, by: Option<Xid>) {
        for (heap, c) in changed {
            let dead = if committed { c.deleted } else { c.inserted };
            *self.heaps.entry(*heap).or_default() += dead + c.undone;
            if let (true, Some(x)) = (committed && c.deleted > 0, by) {
                let below = self.below.entry(*heap).or_insert(Xid::NONE);
                *below = (*below).max(x.next());
            }
        }
    }

    /// Returns the versions made dead in heap `h` and not yet freed by a vacuum since the open.
    pub(super) fn of(&self, h: HeapId) -> u64 {
        self.heaps.get(&h).copied().unwrap_or(0)
    }

    /// Returns an id above that of each transaction whose commit deleted a version of heap `h`,
    /// `None` when `h` holds no version a vacuum has not freed or no commit deleted one.
    pub(super) fn made_below(&self, h: HeapId) -> Option<Xid> {
        (self.of(h) > 0)
            .then(|| self.below.get(&h).copied())
            .flatten()
    }

    /// Record that no statistics of `rel` are left to gather.
    pub(super) fn gathered(&mut self, rel: RelId) {
        self.gathers.remove(&rel);
    }

    /// Mark the worker woken if it is idle. Returns the worker to poke.
    pub(super) fn wake(&mut self) -> Option<Poke> {
        std::mem::replace(&mut self.idle, false)
            .then(|| self.worker.clone())
            .flatten()
    }

    /// Returns whether `rel`, of `heaps`, is due a vacuum: never vacuumed since open, with a
    /// heap the truncation of the commit log waits on, or with dead versions past its pages and
    /// past `LEAST_DEAD` and `horizon` past the watermark its last vacuum began under.
    pub(super) fn due(
        &self,
        rel: RelId,
        heaps: &[(HeapId, u32)],
        horizon: impl FnOnce() -> Xid,
    ) -> bool {
        let Some(&pages) = self.pages.get(&rel) else {
            return true;
        };
        if self.sweeps(heaps.iter().map(|(_, id)| *id)) {
            return true;
        }
        let count: u64 = (heaps.iter())
            .map(|(h, _)| self.heaps.get(h).copied().unwrap_or(0))
            .sum();
        count >= pages.max(LEAST_DEAD) && self.horizon.get(&rel) < Some(&horizon())
    }

    /// Returns whether the catalog's rows heap, whose watermark's id is `id` and to which
    /// `written` versions have been written since open, is due a vacuum: with the truncation of
    /// the commit log waiting on it, or by the rule of [`Dead::due`] for dead versions, every
    /// version written counting as dead. Not vacuumed since open, it counts from the open with no
    /// pages.
    fn rows_due(&self, id: u32, written: u64, horizon: impl FnOnce() -> Xid) -> bool {
        let RowsVacuum {
            written: at,
            pages,
            horizon: began,
        } = self.rows.unwrap_or(RowsVacuum {
            written: 0,
            pages: 0,
            horizon: Xid::FIRST,
        });
        self.sweeps([id])
            || (written.saturating_sub(at) >= pages.max(LEAST_DEAD) && began < horizon())
    }

    /// Returns whether the truncation of the commit log waits on a vacuum of one of `heaps`, by
    /// their watermarks' ids.
    fn sweeps(&self, heaps: impl IntoIterator<Item = u32>) -> bool {
        self.sweeping.is_some_and(|aborted| {
            (heaps.into_iter()).any(|h| self.swept.get(&h).is_none_or(|&s| s <= aborted))
        })
    }

    /// Record that a vacuum of `heaps`, by their watermarks' ids, left no version naming an
    /// aborted or unresolved id below `clean`.
    fn swept(&mut self, heaps: impl IntoIterator<Item = u32>, clean: Xid) {
        for h in heaps {
            let at = self.swept.entry(h).or_insert(clean);
            *at = (*at).max(clean);
        }
    }
}

/// What a vacuum runs over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Target {
    /// The constructor relations of one relation.
    Rel(RelId),
    /// The catalog's rows heap, which also holds the kept rows.
    Rows,
    /// The stale statistics of a relation, which a vacuum left.
    Gather(RelId),
}

/// What is due a background vacuum, else when the next is due by the clock.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Due {
    Now(Target),
    At(Option<Instant>),
}

impl<R: Runtime> Database<R> {
    /// Add to `changed` the versions the statement of `o` deleted and inserted.
    pub(super) fn record_changed(&self, changed: &mut Changed, o: &super::Wrote) {
        let heap = |r: &RelId, c: &u32| self.rels.get(r).and_then(|rel| rel.ctors.get(*c as usize));
        for ((r, c), n) in &o.deleted {
            if let Some(ctor) = heap(r, c) {
                changed.entry(ctor.heap).or_default().deleted += *n as u64;
            }
        }
        for ((r, c), n) in &o.inserted {
            if let Some(ctor) = heap(r, c) {
                changed.entry(ctor.heap).or_default().inserted += *n as u64;
            }
        }
    }

    /// Returns the least watermark of the heaps of `rel`.
    pub(super) fn horizon(&self, rel: &super::schema::Rel) -> Xid {
        self.session.horizon(rel.id)
    }

    /// Poke `worker` when the end of a transaction makes a relation due while it is idle.
    pub(crate) fn watch_dead(&self, worker: Poke) {
        self.session.dead.lock(&self.rt).worker = Some(worker);
    }

    /// Returns the first target outside `skipped` after `last`, in turn, due a background
    /// vacuum at `now`, statistics left to gather first: by its dead versions or the truncation of the commit log, or, for a
    /// relation under a retention window of `window`, by a quarter of the window passing since
    /// its last vacuum that left history began. Marks the worker idle when none is due.
    pub(crate) fn due_vacuum(
        &self,
        window: Duration,
        skipped: &BTreeSet<Target>,
        last: Option<Target>,
    ) -> Due {
        let mut d = self.session.dead.lock(&self.rt);
        let now = self.rt.now();
        let left = d.gathers.iter().map(|&r| Target::Gather(r));
        if let Some(target) = left.into_iter().find(|t| !skipped.contains(t)) {
            d.idle = false;
            return Due::Now(target);
        }
        let mut next = None;
        let rows = self.structures.rows().map(|_| Target::Rows);
        let (after, before): (Vec<_>, Vec<_>) = (self.rels.keys().map(|&r| Target::Rel(r)))
            .chain(rows)
            .filter(|t| !skipped.contains(t))
            .partition(|t| last.is_some_and(|l| *t > l));
        for target in after.into_iter().chain(before) {
            let (due, clock) = match target {
                Target::Rel(rel) => (
                    self.session.dead_due(&d, rel),
                    d.kept.get(&rel).map(|&at| at + window / 4),
                ),
                Target::Rows | Target::Gather(_) => (self.rows_due(&d), None),
            };
            if due || clock.is_some_and(|at| at <= now) {
                d.idle = false;
                return Due::Now(target);
            }
            next = [next, clock].into_iter().flatten().min();
        }
        d.idle = true;
        Due::At(next)
    }

    /// Record that a vacuum of `heaps`, by their watermarks' ids, left no version naming an
    /// aborted or unresolved id below `clean`.
    pub(super) fn swept(&self, heaps: impl IntoIterator<Item = u32>, clean: Xid) {
        self.session.dead.lock(&self.rt).swept(heaps, clean);
    }

    /// Returns the vacuums of the catalog's rows heap finished since open, and the slots they
    /// freed.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn rows_vacuumed(&self) -> RowsFreed {
        self.session.dead.lock(&self.rt).rows_freed
    }

    /// Returns whether the catalog's rows heap is due a vacuum by what `d` counts.
    fn rows_due(&self, d: &Dead) -> bool {
        let Some(rows) = self.structures.rows() else {
            return false;
        };
        let id = rows.id().get();
        d.rows_due(id, self.structures.rows_written(), || {
            self.session.txns.watermark(id)
        })
    }

    /// Truncate the commit log below what every heap's last finished vacuum swept, as
    /// [`crate::mvcc::Transactions::truncate_swept`] does, and make each heap not vacuumed past
    /// the aborted id that holds the bound due while more than `lag` ids are assigned past it.
    /// Fail as [`Database::admit_database`] does, writing nothing.
    pub(crate) fn truncate_log(&self, lag: u64) -> Result<Truncation, Error> {
        self.admit_database()?;
        let txns = &self.session.txns;
        let heaps = self.structures.current_heaps();
        let swept = {
            let d = self.session.dead.lock(&self.rt);
            heaps
                .map(|h| d.swept.get(&h).copied().unwrap_or(Xid::FIRST))
                .min()
                .unwrap_or(Xid::FIRST)
        };
        let truncation = txns.truncate_swept(&self.pager, swept)?;
        let lagging = txns.next().get().saturating_sub(truncation.bound().get()) > lag;
        self.session.dead.lock(&self.rt).sweeping = truncation.aborted().filter(|_| lagging);
        Ok(truncation)
    }

    /// Record a vacuum of `rel` that began at `began` under watermark `horizon`, freed `freed`
    /// versions of each heap, left `pages` pages in its heaps, and left versions in history if
    /// `kept`.
    pub(super) fn vacuumed(
        &self,
        rel: RelId,
        began: Instant,
        horizon: Xid,
        freed: &BTreeMap<HeapId, u64>,
        pages: u64,
        kept: bool,
    ) {
        let at = self.wall_micros();
        self.stats.vacuumed(&self.rt, rel, at);
        let mut d = self.session.dead.lock(&self.rt);
        for (heap, n) in freed {
            if let Some(count) = d.heaps.get_mut(heap) {
                *count = count.saturating_sub(*n);
            }
        }
        d.gathers.insert(rel);
        d.pages.insert(rel, pages);
        d.horizon.insert(rel, horizon);
        if kept {
            d.kept.insert(rel, began);
        } else {
            d.kept.remove(&rel);
        }
    }
}

impl<'d, R: Runtime> VacuumHold<'d, R> {
    /// Vacuum the catalog's rows heap under this lock, within the budget of
    /// [`Database::pacer`], stopping as `stop` says.
    ///
    /// Panics:
    /// - The database lists no rows heap; a catalog that could not be read names none to vacuum.
    pub(super) fn vacuum_rows(&self, stop: &Stop) -> Result<Vacuumed, Error> {
        let db = self.db();
        db.admit_database()?;
        let rows = (db.structures.rows())
            .expect("only a catalog that lists its rows heap names it due a vacuum");
        let id = rows.id().get();
        let written = db.structures.rows_written();
        let horizon = db.session.txns.watermark(id);
        let ledger: Vec<_> = db.structures.ledger().map(|(_, h)| h.clone()).collect();
        let heaps = std::iter::once(&rows).chain(&ledger).zip(0..);
        let sum = vacuum::Sum {
            heaps: heaps.map(|(h, c)| (CtorId::from_raw(c), &**h)).collect(),
            indexes: Vec::new(),
        };
        let mut began = db.rt.now();
        let mut io = None;
        let halted = std::cell::Cell::new(None);
        let ran = vacuum::vacuum(
            self.vacuuming(),
            &sum,
            db.grant,
            &db.vacuums.progress,
            &mut || {
                let paced = db.pace(stop, &mut began, &mut io, &|| false);
                paced.map_err(|e| halted.set(Some(e))).is_ok()
            },
        );
        db.pacer.charge(&db.rt, began);
        let report = ran.map_err(|e| match e {
            vacuum::Error::Stopped => halted.take().unwrap_or(Error::Exec(exec::Error::Cancelled)),
            e => e.into(),
        })?;
        let pages = (report.scanned - report.removed) as u64;
        let mut d = db.session.dead.lock(&db.rt);
        d.rows = Some(RowsVacuum {
            written,
            pages,
            horizon,
        });
        d.rows_freed.vacuums += 1;
        d.rows_freed.slots += report.freed as u64;
        d.swept(
            std::iter::once(id).chain(ledger.iter().map(|h| h.id().get())),
            report.clean_below,
        );
        drop(d);
        Ok(Vacuumed {
            ctors: Vec::new(),
            report,
            gathered: false,
        })
    }

    /// Show a vacuum of the constructor relations `ctors`, each its id with its heap, of the
    /// relation whose catalog key is `relation`, under this lock, until the guard returned drops.
    pub(super) fn show_vacuum(&self, relation: u64, ctors: &[(CtorId, u32)]) -> ShownVacuum<'d, R> {
        self.db().show_vacuum(relation, ctors)
    }
}

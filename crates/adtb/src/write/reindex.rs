//! The rebuild of one index: runs of entries from each heap, a new tree, a catch-up with writes
//! made meanwhile, and the swap into the root page that never moves.
//!
//! Every physical version enters the new tree, whichever snapshot sees it.
//!
//! The last catch-up holds the index's latch from before it reads the heaps until the swap. A
//! writer writes a version before its entry and holds that latch across the entry, so a version
//! the catch-up misses has its entry inserted after the swap, into the new tree.
//!
//! SIREAD locks on an index are key ranges on its root page, whose id the swap keeps.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use adtb_lang::ids::engine_rel;
use adtb_lang::types::RelId;
use adtb_sys::lock::HeldRank;
use adtb_sys::worker::OwnThread;

use crate::btree::{self, BTree};
use crate::btree::{BuildError, IndexLatched, LatchedTree, Merged, RunEntry, retire};
use crate::exec;
use crate::heap::{Heap, Refused};
use crate::key::{CtorId, Entry};
use crate::mvcc::{Gate, Gated};
use crate::plan::IndexId;
use crate::ranks;
use crate::runtime::{Instant, Io, Op, Runtime, ThreadId};
use crate::steps::{Reindex, Step};
use crate::vacuum::{Busy, Holder, Vacuuming};
use adtb_store::storage::{self, Damage, Lsn, Pid, Quarantine};

use super::schema::{Indexed, Rel};
use super::{Bounds, Broken, Database, Error, Mapping, OnWait, Place, Stop, Txn, Underway};
use crate::catalog::{Retained, engine_relation};

/// One index to rebuild, how, and who follows it.
pub(crate) struct Rebuild<'a> {
    pub rel: RelId,
    pub index: IndexId,
    pub online: bool,
    /// Told each phase as it starts.
    pub phase: &'a dyn Fn(Reindex),
}

/// Why a rebuild kept the old index.
#[derive(Debug)]
pub(crate) struct Failure {
    /// What went wrong, `None` for a rebuild stopped by its caller.
    pub cause: Option<String>,
    /// Whether every page it allocated is free again.
    pub reclaimed: bool,
}

/// How many catch-ups run while writes continue before the one that holds them.
const CATCH_UPS: usize = 2;

/// How often a statement that cannot suspend looks at what it waits for and at what stops it.
pub(super) const GATE_POLL: Duration = Duration::from_millis(5);

/// What stops a call that waits for the vacuum lock.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HoldWait<'b>(Result<&'b Bounds, OwnThread>);

impl<'b> HoldWait<'b> {
    /// Returns the wait of the command `bounds` name, stopped by them.
    pub(crate) fn of(bounds: &'b Bounds) -> HoldWait<'b> {
        HoldWait(Ok(bounds))
    }

    /// Returns a wait of the thread `own` that only a close stops.
    pub(crate) fn unbounded(own: OwnThread) -> HoldWait<'static> {
        HoldWait(Err(own))
    }

    /// Returns what stops the wait, from `now`.
    pub(crate) fn stop(&self, now: Instant) -> Stop {
        match self.0 {
            Ok(bounds) => {
                let place = bounds.command.unwrap_or(Place::item(0));
                bounds.stop_at(place, now, Duration::ZERO)
            }
            Err(own) => Stop::parking(own),
        }
    }
}

/// The vacuum lock. Holds off vacuum, the one other writer that removes entries and frees slots,
/// every other rebuild, and every other holder.
pub(crate) struct VacuumHold<'d, R: Runtime> {
    db: &'d Database<R>,
    vacuuming: Vacuuming<'d, R>,
    _rank: HeldRank,
    _running: Underway,
}

adtb_sys::debug_name!([R: Runtime] VacuumHold<'_, R>);

/// A turn of the one rebuild at a time the vacuum lock admits, held while the lock is.
#[derive(Debug)]
pub(crate) struct RebuildTurn<'h>(std::marker::PhantomData<&'h ()>);

impl RebuildTurn<'static> {
    /// Returns a turn for a test that runs one rebuild with no database to hold the lock of.
    #[cfg(test)]
    pub(crate) fn alone() -> RebuildTurn<'static> {
        RebuildTurn(std::marker::PhantomData)
    }
}

impl<'d, R: Runtime> VacuumHold<'d, R> {
    /// Returns the turn of the rebuild that holds the lock.
    pub(crate) fn turn(&self) -> RebuildTurn<'_> {
        RebuildTurn(std::marker::PhantomData)
    }

    /// Returns the database whose lock this is.
    pub(super) fn db(&self) -> &'d Database<R> {
        self.db
    }

    /// Returns the lock as the vacuum, the sweep of a large-value store and a copy to a history
    /// heap take it.
    pub(super) fn vacuuming(&self) -> &Vacuuming<'d, R> {
        &self.vacuuming
    }

    /// Rebuild one index under this lock within `grant` and swap it in, clearing its mark in the
    /// same atomic step. Returns whether every old page was freed.
    ///
    /// Precondition: `grant` was taken before this lock.
    pub(crate) fn rebuild(
        &self,
        job: &Rebuild<'_>,
        grant: &Arc<exec::Grant>,
        mapping: &Mapping<'_, R>,
    ) -> Result<bool, Failure> {
        self.db.rebuild(job, grant, mapping)
    }
}

/// What a rebuild has allocated and replaced so far.
struct Pages {
    built: Vec<Pid>,
    built_past: Vec<Pid>,
    old: Replaced,
}

/// The pages of the trees a rebuild has replaced.
struct Replaced {
    /// Each tree's pages in the order [`retire`] asks.
    pages: Vec<Pid>,
    /// Whether `pages` holds every page of those trees.
    found: bool,
}

/// The writes an offline rebuild holds, and those of the engine's own it waits for.
#[derive(Default)]
pub(super) struct OfflineWrites {
    /// The relations an offline rebuild holds writes to, with the rebuild's thread.
    held: BTreeMap<RelId, ThreadId>,
    /// How many hold each of [`OwnRows`] open.
    open: [usize; 2],
}

/// Rows the engine writes of its own on a worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OwnRows {
    /// Those a step of any call or connection may write: of `catalog::audit` and
    /// `catalog::requests`.
    Step,
    /// Those a holder of the bundle writer lock writes, of any relation.
    Deployed,
}

/// Holds writes of [`OwnRows`] open: no offline rebuild of a relation of them begins to hold its
/// writes until this drops.
pub(crate) struct OwnRowsHold<'d, R: Runtime>(&'d Database<R>, OwnRows);

impl<R: Runtime> Drop for OwnRowsHold<'_, R> {
    fn drop(&mut self) {
        self.0.offline.lock(&self.0.rt).open[self.1 as usize] -= 1;
    }
}

/// Remove a relation from the offline set and open the gate when dropped, a panic included.
struct Offline<'d, R: Runtime> {
    db: &'d Database<R>,
    rel: RelId,
    /// Ended once the relation has left the offline set.
    _gated: Gated<'d, R>,
    _running: Underway,
}

/// The wait of the calling thread on a hold of another, recorded until dropped.
struct Waiting<'d, R: Runtime> {
    db: &'d Database<R>,
}

impl<R: Runtime> Drop for Waiting<'_, R> {
    fn drop(&mut self) {
        let me = self.db.rt.current();
        self.db.waiting.lock(&self.db.rt).remove(&me);
    }
}

impl<R: Runtime> Drop for Offline<'_, R> {
    fn drop(&mut self) {
        self.db.offline.lock(&self.db.rt).held.remove(&self.rel);
    }
}

/// How the rows of one index's constructors give its entries, held in a grant and spilled.
pub(super) struct Scan<'d, R: Runtime> {
    pub(super) db: &'d Database<R>,
    pub(super) rel: &'d Rel,
    pub(super) id: IndexId,
    pub(super) ix: &'d Indexed,
    grant: Arc<exec::Grant>,
    spill: exec::Spill<R>,
}

impl<'d, R: Runtime> Scan<'d, R> {
    /// Returns the scan of index `id` of `rel`, under `grant`.
    pub(super) fn new(
        db: &'d Database<R>,
        rel: &'d Rel,
        id: IndexId,
        ix: &'d Indexed,
        grant: Arc<exec::Grant>,
    ) -> Result<Scan<'d, R>, Error> {
        Ok(Scan {
            db,
            rel,
            id,
            ix,
            spill: exec::Spill::new(
                db.pager.drives(),
                grant.clone(),
                db.options.spill_bytes,
                exec::Stop::default(),
            ),
            grant,
        })
    }

    /// Add to `out` the entries of every version in the constructor's heap, on pages changed at
    /// or after `since`. An entry counts when `tx` sees its version.
    ///
    /// Fail with `Cancelled` once rebuilds are stopped.
    fn run(
        &self,
        heap: &Heap,
        ctor: CtorId,
        c: u32,
        since: Option<Lsn>,
        tx: Option<&Txn>,
        out: &mut exec::Distinct,
    ) -> Result<(), Error> {
        let db = self.db;
        let stored = &db.bindings.indexes()[&self.id];
        let schema = stored.index.schema();
        let types: Vec<_> = schema.components().iter().map(|(t, _)| t.clone()).collect();
        let reader = tx.map(|tx| db.session.txns.reader(&db.pager, tx.hold(), None));
        for pid in heap.pages(&db.pager)? {
            db.rebuild_stopped()?;
            if let Some(since) = since
                && storage::lsn(&db.pager.read(pid)?) < since
            {
                continue;
            }
            let on_page = 'read: loop {
                let mut versions = Vec::new();
                heap.scan_rooted(&db.pager, pid, |v, roots| versions.push((v, roots)))?;
                let mut on_page = Vec::new();
                for (v, roots) in versions {
                    let Some(key) = self.ix.keys.key(c, &v.row, &types)? else {
                        continue;
                    };
                    let counted = match reader.as_ref().map(|r| r.sees(&v.header.writers)) {
                        Some(Ok(seen)) => seen.visible(),
                        Some(Err(e)) => match v.refuse(&db.pager, e) {
                            Refused::Page(e) => return Err(e.into()),
                            Refused::Gone => continue 'read,
                        },
                        None => false,
                    };
                    on_page.push((key, roots, counted));
                }
                break on_page;
            };
            for (key, roots, counted) in on_page {
                for root in roots {
                    let entry = Entry {
                        key: key.clone(),
                        ctor,
                        tid: root,
                    };
                    let run = RunEntry::encoded(schema, &entry, counted)?;
                    out.insert(held(&run), &self.spill)?;
                }
            }
        }
        Ok(())
    }

    /// Returns the entries of every version in the heaps of the index's constructors, on pages
    /// changed at or after `since`, each counting when `tx` sees its version.
    pub(super) fn runs(
        &self,
        since: Option<Lsn>,
        tx: Option<&Txn>,
    ) -> Result<exec::Distinct, Error> {
        let mut out = exec::Distinct::new(&self.grant);
        for (&ctor, &c) in &self.db.bindings.indexes()[&self.id].ctors {
            let heap = &self.db.bindings.heaps()[&self.rel.ctors[c as usize].heap].heap;
            self.run(heap, ctor, c, since, tx, &mut out)?;
        }
        Ok(out)
    }

    /// Returns the entries of every version in each history heap of `retained`.
    fn past_runs(&self, retained: &Retained) -> Result<exec::Distinct, Error> {
        let mut out = exec::Distinct::new(&self.grant);
        for (&ctor, &c) in &self.db.bindings.indexes()[&self.id].ctors {
            let heap = &retained.heaps[&self.rel.ctors[c as usize].heap].heap;
            self.run(heap, ctor, c, None, None, &mut out)?;
        }
        Ok(out)
    }

    /// Returns the entries of `runs` in order and each once, as [`Merged`] does.
    pub(super) fn merged<'s>(
        &'s self,
        runs: exec::Distinct,
        unique: bool,
        stop: &'s dyn Fn() -> bool,
    ) -> Result<impl Iterator<Item = Result<Vec<u8>, Error>> + 's, Error> {
        let mut m = runs.merge(&self.spill)?;
        let sorted = std::iter::from_fn(move || match m.pop() {
            Ok(v) => v.map(unheld),
            Err(e) => Some(Err(e.into())),
        });
        Ok(Merged::new(sorted, unique, stop))
    }

    /// Returns whether a page of a heap of the index's constructors changed at or after `since`.
    fn changed(&self, since: Lsn) -> Result<bool, Error> {
        for &c in self.db.bindings.indexes()[&self.id].ctors.values() {
            let heap = &self.db.bindings.heaps()[&self.rel.ctors[c as usize].heap].heap;
            for pid in heap.pages(&self.db.pager)? {
                if storage::lsn(&self.db.pager.read(pid)?) >= since {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Insert into `tree` the entries of versions on pages changed at or after `since`. Returns
    /// the log's end when it started.
    fn catch_up(&self, tree: BTree, since: Lsn) -> Result<Lsn, Error> {
        let end = self.db.pager.appended();
        let runs = self.runs(Some(since), None)?;
        for e in self.merged(runs, false, &|| false)? {
            tree.insert(&self.db.pager, &e?)?;
        }
        Ok(end)
    }
}

/// Returns `e` as a value a spilling set holds, ordered as entries are.
fn held(e: &RunEntry) -> exec::Val {
    exec::Val::record(vec![
        exec::Val::Bytes(Arc::from(e.entry())),
        exec::Val::Int(i64::try_from(e.key_len()).expect("a key is shorter than 2^63 bytes")),
        exec::Val::bool(e.counted()),
    ])
}

/// Returns the entry of a value [`held`] returned.
fn unheld(v: exec::Val) -> Result<RunEntry, Error> {
    let rot = || Error::Exec(exec::Rot::SpillUndecoded.into());
    let exec::Val::Record(fs) = v else {
        return Err(rot());
    };
    match &fs[..] {
        [exec::Val::Bytes(entry), exec::Val::Int(key_len), counted] => RunEntry::new(
            entry.to_vec(),
            usize::try_from(*key_len).map_err(|_| rot())?,
            counted.truth().map_err(|_| rot())?,
        )
        .ok_or_else(rot),
        _ => Err(rot()),
    }
}

impl<R: Runtime> Database<R> {
    /// Returns the indexes of `rel` at `positions` among its declared indexes, or every index of
    /// it, its key index included, when `None`.
    pub(crate) fn reindexed_ids(
        &self,
        rel: RelId,
        positions: Option<&[usize]>,
    ) -> Result<Vec<IndexId>, Error> {
        let r = (self.rels.get(&rel))
            .unwrap_or_else(|| panic!("a relation a reindex names has heaps: {rel:?} has none"));
        let Some(positions) = positions else {
            return Ok(r.indexes.iter().map(|(id, _)| *id).collect());
        };
        let mut ids = BTreeSet::new();
        for &i in positions {
            let id = (self.schema.ids().index_id(rel, i))
                .unwrap_or_else(|| panic!("index {i} of {} is stored", r.name));
            ids.insert(IndexId::of(id));
        }
        Ok(ids.into_iter().collect())
    }

    /// Fail if a rebuild over `rel` cannot start: the database or a heap of `rel` is quarantined.
    /// A quarantined index does not stop it, as a build reads only heaps.
    pub(crate) fn admit_reindex(&self, rel: RelId) -> Result<(), Error> {
        self.admit_database()?;
        let Some(r) = self.rels.get(&rel) else {
            return Ok(());
        };
        let marks = self.pager.quarantined();
        for c in &r.ctors {
            let object = Quarantine::Heap(self.bindings.heaps()[&c.heap].heap.id().get());
            if marks.contains(&object) {
                return Err(Error::admitted(object));
            }
        }
        Ok(())
    }

    /// Returns the vacuum lock for a rebuild job as [`Database::hold_vacuum`] does, waiting until
    /// the engine closes.
    pub(crate) fn holding_off_vacuum(&self) -> Result<VacuumHold<'_, R>, Error> {
        self.hold_vacuum(HoldWait::unbounded(OwnThread::current()))
    }

    /// Returns the vacuum lock unless another holds it, else the holder's thread.
    /// [`Gate::VacuumHolder`] runs exactly while one does, so a call that watches it and finds it
    /// ended finds the lock free.
    pub(super) fn try_hold_vacuum(&self) -> Result<VacuumHold<'_, R>, ThreadId> {
        self.try_hold(Holder::Keeps {
            thread: self.rt.current(),
        })
    }

    /// Returns the vacuum lock as [`Database::try_hold_vacuum`] does, for the calling thread to
    /// give up once `asked` is set. Another call that fails to take it sets `asked` and unparks
    /// the calling thread.
    pub(super) fn try_hold_yielding(&self, asked: Arc<AtomicBool>) -> Option<VacuumHold<'_, R>> {
        self.try_hold(Holder::Yields {
            asked,
            thread: self.rt.current(),
        })
        .ok()
    }

    fn try_hold(&self, holder: Holder) -> Result<VacuumHold<'_, R>, ThreadId> {
        let keeps = matches!(holder, Holder::Keeps { .. });
        match self.session.txns.take_vacuum(holder) {
            Ok(vacuuming) => {
                if keeps {
                    self.vacuum_takes.fetch_add(1, Ordering::Relaxed);
                }
                Ok(VacuumHold {
                    db: self,
                    vacuuming,
                    _rank: ranks::VACUUM.hold(),
                    _running: self.holding_vacuum(),
                })
            }
            Err(Busy::Kept(thread)) => Err(thread),
            Err(Busy::Asked(thread)) => {
                self.vacuum_yields.fetch_add(1, Ordering::Relaxed);
                self.rt.unpark(thread);
                Err(thread)
            }
        }
    }

    /// Returns the vacuum lock for a call.
    ///
    /// Fail on the thread that holds it with a refusal naming the work it holds it for, and while
    /// another holds it: with `Blocked` on a call that suspends, whose rerun waits with
    /// no worker; else with what stops the call, looking every few milliseconds; and with
    /// `Cancelled` once rebuilds are stopped.
    pub(crate) fn hold_vacuum(&self, waiting: HoldWait<'_>) -> Result<VacuumHold<'_, R>, Error> {
        self.hold_vacuum_until(&waiting.stop(self.rt.now()))
    }

    /// Returns the vacuum lock as [`Database::hold_vacuum`] does, stopping as `stop` says.
    pub(super) fn hold_vacuum_until(&self, stop: &Stop) -> Result<VacuumHold<'_, R>, Error> {
        self.outside_own_vacuum()?;
        ranks::VACUUM.check();
        let _waiting = self.waiting();
        loop {
            let holder = match self.try_hold_vacuum() {
                Ok(hold) => return Ok(hold),
                Err(holder) => holder,
            };
            self.rebuild_stopped()?;
            if let OnWait::Suspend(rerun) = stop.wait {
                return Err(Error::Blocked {
                    on: super::Awaited::Gate(Gate::VacuumHolder),
                    rerun,
                });
            }
            self.pause_for_rebuild(holder, stop, "the vacuum lock")?;
        }
    }

    /// Returns a grant for the rebuilds of one job, waiting in the budget's queue. Fail with
    /// the cause of the failure, `None` once the engine closes.
    ///
    /// Precondition: the caller holds no vacuum lock.
    pub(crate) fn rebuild_grant(
        &self,
        mapping: &Mapping<'_, R>,
    ) -> Result<Arc<exec::Grant>, Option<String>> {
        self.admit_grant(
            exec::Priority::Background,
            self.rt.now(),
            None,
            &Stop::parking(OwnThread::current()),
        )
        .map_err(|e| match e {
            Error::Exec(exec::Error::Cancelled) => None,
            e => Some(self.detail(mapping.fail(e).error())),
        })
    }

    /// Returns how many pauses calls have made at a rebuild's gate or for the vacuum lock.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn rebuild_waits(&self) -> u64 {
        self.rebuild_waits.load(Ordering::Relaxed)
    }

    /// Returns how many times a holder that does not yield took the vacuum lock.
    pub(crate) fn vacuum_takes(&self) -> u64 {
        self.vacuum_takes.load(Ordering::Relaxed)
    }

    /// Returns how many times a call asked a background vacuum to give up the vacuum lock.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn vacuum_yields(&self) -> u64 {
        self.vacuum_yields.load(Ordering::Relaxed)
    }

    /// Returns the thread of an offline rebuild that holds writes to any of `rels`.
    pub(super) fn writes_held_by(&self, mut rels: impl Iterator<Item = RelId>) -> Option<ThreadId> {
        let offline = self.offline.lock(&self.rt);
        rels.find_map(|r| {
            let holder = offline.held.get(&r).copied()?;
            (!self.held_open(&offline, r)).then_some(holder)
        })
    }

    /// Returns whether a hold on writes of the engine's own keeps writes to `rel` open.
    fn held_open(&self, offline: &OfflineWrites, rel: RelId) -> bool {
        offline.open[OwnRows::Deployed as usize] > 0
            || (offline.open[OwnRows::Step as usize] > 0 && self.step_writes(rel))
    }

    fn step_writes(&self, rel: RelId) -> bool {
        [engine_rel::AUDIT, engine_rel::REQUESTS]
            .iter()
            .any(|r| engine_relation(&self.schema, *r) == rel)
    }

    /// Returns a hold on `rows`, whose writes then wait for no offline rebuild; `None` while one
    /// holds writes to a relation of them.
    pub(crate) fn hold_own_rows(&self, rows: OwnRows) -> Option<OwnRowsHold<'_, R>> {
        let mut offline = self.offline.lock(&self.rt);
        let met = |r: &RelId| rows == OwnRows::Deployed || self.step_writes(*r);
        if offline.held.keys().any(met) {
            return None;
        }
        offline.open[rows as usize] += 1;
        Some(OwnRowsHold(self, rows))
    }

    /// Stop every rebuild before its swap and refuse statements its gate holds, from now on.
    pub(crate) fn stop_rebuilds(&self) {
        self.rebuilds_stopped.store(true, Ordering::Release);
    }

    /// Fail with `Cancelled` once [`Database::stop_rebuilds`] has run or a fatal I/O failure has
    /// stopped the database, which a thread of the program's raises instead.
    pub(crate) fn rebuild_stopped(&self) -> Result<(), Error> {
        self.raise_stop();
        if self.rebuilds_stopped.load(Ordering::Acquire) || self.pager.stop().stopped().is_some() {
            Err(Error::Exec(exec::Error::Cancelled))
        } else {
            Ok(())
        }
    }

    /// Returns the record of the calling thread's wait on a hold, cleared when dropped.
    pub(super) fn waiting(&self) -> impl Drop + '_ {
        Waiting { db: self }
    }

    /// Count a wait for a rebuild, record the calling thread as waiting on a hold of `holder`,
    /// and wait as [`Database::pause`] does.
    ///
    /// Precondition: the caller holds what [`Database::waiting`] returned for the whole wait.
    pub(super) fn pause_for_rebuild(
        &self,
        holder: ThreadId,
        stop: &Stop,
        what: &str,
    ) -> Result<(), Error> {
        self.rebuild_waits.fetch_add(1, Ordering::Relaxed);
        let me = self.rt.current();
        self.waiting.lock(&self.rt).insert(me, holder);
        self.pause(stop, what)
    }

    /// Returns whether a thread waits on a hold of `holder` or on a transaction begun on it.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn waits_on(&self, holder: ThreadId) -> bool {
        let gated = self.waiting.lock(&self.rt).values().any(|h| *h == holder);
        gated || self.session.waits().watched_on(holder)
    }

    /// Raise the fatal I/O failure that stopped the database again on a thread of the program's,
    /// unless it unwinds.
    pub(super) fn raise_stop(&self) {
        if !adtb_sys::fatal::serves() && !std::thread::panicking() {
            self.pager.stop().check();
        }
    }

    /// Block a call that waits for `what`, which another call, a transaction, a job or the
    /// program's code holds, until `GATE_POLL` has passed, for it to look again.
    ///
    /// Fail with what `stop` stops it by, with `Invalid` once it has waited for [`STAYS`] in all
    /// within work that holds another database, and with `Cancelled` once the engine closes. Raise
    /// the failure that stopped the database on a thread of the program's.
    ///
    /// [`STAYS`]: super::STAYS
    pub(crate) fn pause(&self, stop: &Stop, what: &str) -> Result<(), Error> {
        self.rebuild_stopped()?;
        self.pause_past_close(stop, what)
    }

    /// Block a call as [`Database::pause`] does, but fail with nothing of a close, which the caller
    /// looks for.
    pub(crate) fn pause_past_close(&self, stop: &Stop, what: &str) -> Result<(), Error> {
        let own = stop.wait.parks()?;
        let from = self.rt.now();
        stop.check(from)?;
        self.ends_within_other(&stop.waited, what)?;
        self.nap(GATE_POLL, own);
        stop.waited.add(self.rt.now().saturating_since(from));
        self.raise_stop();
        Ok(())
    }

    /// Block the calling thread, `own`, until `d` has passed.
    fn nap(&self, d: Duration, _own: OwnThread) {
        let mut io = self.rt.io();
        io.submit(Op::Timer {
            at: self.rt.now() + d,
        });
        while io.poll().is_none() {
            self.rt.park();
        }
    }

    /// Returns how a client names index `id` of `rel`.
    pub(crate) fn index_clause(&self, rel: RelId, id: IndexId) -> String {
        let r = &self.rels[&rel];
        let clause = r.indexes.iter().find(|(i, _)| *i == id);
        format!(
            "{} {}",
            r.qualified,
            clause.map_or("", |(_, x)| x.clause.as_str())
        )
    }

    fn began(&self, job: &Rebuild<'_>, phase: Reindex) {
        (job.phase)(phase);
        self.pager.steps().at(Step::Reindex(phase));
    }

    fn rebuild(
        &self,
        job: &Rebuild<'_>,
        grant: &Arc<exec::Grant>,
        mapping: &Mapping<'_, R>,
    ) -> Result<bool, Failure> {
        let mut pages = Pages {
            built: Vec::new(),
            built_past: Vec::new(),
            old: Replaced {
                pages: Vec::new(),
                found: true,
            },
        };
        match self.rebuild_and_swap(job, grant, &mut pages) {
            Ok(()) => {
                self.began(job, Reindex::Reclaim);
                let freed = retire(&self.pager, &pages.old.pages);
                Ok(pages.old.found && freed.is_ok())
            }
            Err(e) => {
                let mut reclaimed = self.free_built(
                    self.bindings.indexes()[&job.index].index.tree().owner(),
                    &pages.built,
                );
                if let Some(past) = self.history_tree(job.index) {
                    reclaimed &= self.free_built(past.owner(), &pages.built_past);
                }
                reclaimed &= pages.old.found && retire(&self.pager, &pages.old.pages).is_ok();
                let cause = match e {
                    Error::Exec(exec::Error::Cancelled) => None,
                    Error::Exec(exec::Error::StatementLimit(exec::Exceeded::Memory { limit })) => {
                        Some(format!(
                            "the build needs more than its memory grant of {limit} bytes"
                        ))
                    }
                    Error::Exec(exec::Error::StatementLimit(exec::Exceeded::Spill {
                        limit,
                        grant,
                    })) => Some(format!(
                        "the build needs more than its memory grant of {grant} bytes and its spill \
                         bound of {limit} bytes"
                    )),
                    e => Some(self.detail(mapping.fail(e).error())),
                };
                Err(Failure { cause, reclaimed })
            }
        }
    }

    /// Free the pages of an abandoned build. Returns whether all of them were.
    pub(super) fn free_built(&self, owner: u32, made: &[Pid]) -> bool {
        let top = made.last().map(|p| BTree::open(*p, owner));
        let mut pages: BTreeSet<Pid> = made.iter().copied().collect();
        let mut complete = true;
        if let Some(top) = top {
            let (reached, all) = top.reachable(&self.pager);
            pages.extend(reached);
            complete = all;
        }
        for p in pages {
            complete &= self.pager.free(p).is_ok();
        }
        complete
    }

    fn rebuild_and_swap(
        &self,
        job: &Rebuild<'_>,
        grant: &Arc<exec::Grant>,
        pages: &mut Pages,
    ) -> Result<(), Error> {
        self.admit_reindex(job.rel)?;
        let r = &self.rels[&job.rel];
        let (_, ix) = r
            .indexes
            .iter()
            .find(|(i, _)| *i == job.index)
            .unwrap_or_else(|| panic!("{:?} is an index of {}", job.index, r.name));
        let tree = self.bindings.indexes()[&job.index].index.tree();
        let scan = Scan::new(self, r, job.index, ix, grant.clone())?;
        let mut offline = match job.online {
            true => None,
            false => Some(self.hold_writes(job.rel)?),
        };
        self.began(job, Reindex::Scan);
        let mut since = self.pager.appended();
        let snapshot = self.session.begin_reader(false)?;
        let runs = scan.runs(None, Some(&snapshot));
        let runs = self.abort_returning(snapshot, runs)?;
        self.rebuild_stopped()?;
        self.began(job, Reindex::Build);
        let stop = self.build_stop();
        let entries = scan.merged(runs, ix.desc.unique, &stop)?;
        let built = BTree::bulk(&self.pager, tree.owner(), entries, &mut pages.built, &stop)?;
        self.began(job, Reindex::CatchUp);
        if job.online {
            for _ in 0..CATCH_UPS {
                since = scan.catch_up(built, since)?;
                self.rebuild_stopped()?;
            }
        }
        let past = self.mended_history(job, &scan, pages)?;
        self.began(job, Reindex::Swap);
        let held = self.latched_caught_up(job, &scan, built, since, &mut offline)?;
        self.rebuild_stopped()?;
        self.admit_reindex(job.rel)?;
        if let (Some(past), Some(latched)) = (past, held.history()) {
            self.swap_in(
                latched,
                past,
                None,
                job,
                &mut pages.built_past,
                &mut pages.old,
            )?;
        }
        let release = Some(Quarantine::Index(tree.owner()));
        self.swap_in(
            held.index(),
            built,
            release,
            job,
            &mut pages.built,
            &mut pages.old,
        )
    }

    /// Hold off writes to `rel` until the returned hold drops, once the engine's own that wait for
    /// no rebuild have ended.
    fn hold_writes(&self, rel: RelId) -> Result<Offline<'_, R>, Error> {
        let gated = self.session.waits().gate(Gate::Offline);
        let me = self.rt.current();
        self.offline.lock(&self.rt).held.insert(rel, me);
        let hold = Offline {
            db: self,
            rel,
            _gated: gated,
            _running: self.holding_writes(rel),
        };
        while self.held_open(&self.offline.lock(&self.rt), rel) {
            self.pause(&Stop::here(), "the engine's own rows to be written")?;
        }
        Ok(hold)
    }

    /// Returns the latch of the job's index taken with the entries of every version in `built`,
    /// which holds those on pages changed before `since`.
    ///
    /// Computes no key by an expression under the latch, since one may run the program's code:
    /// it releases the latch to compute them while pages changed, holding off writes in `offline`
    /// once [`CATCH_UPS`] looks have each found some.
    fn latched_caught_up<'d>(
        &'d self,
        job: &Rebuild<'_>,
        scan: &Scan<'_, R>,
        built: BTree,
        mut since: Lsn,
        offline: &mut Option<Offline<'d, R>>,
    ) -> Result<IndexLatched<'d>, Error> {
        let latch = &self.latches[&job.index];
        if !scan.ix.keys.evaluates() {
            let held = latch.lock(&self.rt);
            scan.catch_up(built, since)?;
            return Ok(held);
        }
        let mut looks = 0;
        loop {
            let held = latch.lock(&self.rt);
            if !scan.changed(since)? {
                return Ok(held);
            }
            drop(held);
            self.rebuild_stopped()?;
            looks += 1;
            if looks >= CATCH_UPS && offline.is_none() {
                *offline = Some(self.hold_writes(job.rel)?);
            }
            since = scan.catch_up(built, since)?;
        }
    }

    /// Returns whether a build should stop.
    fn build_stop(&self) -> impl Fn() -> bool + '_ {
        || self.rebuild_stopped().is_err()
    }

    /// Returns the history key index tree of `id`, if it has one.
    fn history_tree(&self, id: IndexId) -> Option<BTree> {
        let retained = self.retained.as_deref()?;
        Some(retained.indexes.get(&id)?.tree())
    }

    /// Returns the history key index of the job's index rebuilt from the history heaps if that
    /// tree is damaged, leaving any mark, `None` when it is whole. Only holders of the vacuum lock
    /// write that tree and the history heaps: vacuum, the sweep of a large-value store, a copy to
    /// a history heap and the mend pass's finish of its splits. So while vacuum is held off a walk
    /// that fails on anything but an I/O error shows damage, and the rebuild needs no index latch.
    fn mended_history(
        &self,
        job: &Rebuild<'_>,
        scan: &Scan<'_, R>,
        pages: &mut Pages,
    ) -> Result<Option<BTree>, Error> {
        let (Some(retained), Some(tree)) = (self.retained.as_deref(), self.history_tree(job.index))
        else {
            return Ok(None);
        };
        match tree.pages(&self.pager) {
            Ok(_) => return Ok(None),
            Err(btree::Error::Page(e)) if e.damage == Damage::Unreadable => return Err(e.into()),
            Err(_) => {}
        }
        let stop = self.build_stop();
        let entries = scan.merged(scan.past_runs(retained)?, false, &stop)?;
        let built = BTree::bulk(
            &self.pager,
            tree.owner(),
            entries,
            &mut pages.built_past,
            &stop,
        )?;
        Ok(Some(built))
    }

    /// Replace the contents of `tree` with those of `built`, recording the old pages in `old`.
    /// Empties `made`, the pages of `built`, which from the swap on belong to `tree`.
    fn swap_in(
        &self,
        latched: LatchedTree<'_>,
        built: BTree,
        release: Option<Quarantine>,
        job: &Rebuild<'_>,
        made: &mut Vec<Pid>,
        old: &mut Replaced,
    ) -> Result<(), Error> {
        let tree = latched.tree();
        let (reached_pages, reached) = tree.reachable(&self.pager);
        self.pager.retire(reached_pages.iter().copied());
        if let Err(e) = latched.take_over(&self.pager, built, release) {
            self.pager.unretire(&reached_pages);
            return Err(e.into());
        }
        made.clear();
        old.pages.extend(reached_pages);
        if reached {
            return Ok(());
        }
        self.began(job, Reindex::Sweep);
        let (strays, judged) = tree.strays(&self.pager).unwrap_or((Vec::new(), false));
        self.pager.retire(strays.iter().copied());
        append_strays(&mut old.pages, strays);
        old.found &= judged;
        Ok(())
    }
}

impl From<BuildError> for Error {
    fn from(e: BuildError) -> Error {
        match e {
            BuildError::Stopped => Error::Exec(exec::Error::Cancelled),
            BuildError::Page(e) => e.into(),
            BuildError::Duplicate(key) => Broken::DuplicateKey(key).into(),
            BuildError::Unsorted(entry) => Broken::UnsortedBuild(entry).into(),
        }
    }
}

/// Append to `old` the pages of `strays` it does not hold, keeping its order.
fn append_strays(old: &mut Vec<Pid>, strays: Vec<Pid>) {
    let held: BTreeSet<Pid> = old.iter().copied().collect();
    old.extend(strays.into_iter().filter(|p| !held.contains(p)));
}

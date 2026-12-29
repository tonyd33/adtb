//! The reads of the past: the stores that read at a safe snapshot marker, and the vacuum that
//! moves versions into history.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use adtb_lang::ids::{CatRelId, engine_ctor as k, engine_field as f, engine_rel, held_id};
use adtb_lang::types::RelId;

use crate::catalog::Retained;
use crate::exec::{self, Histories, PastReads, Store, Val};
use crate::heap::{Heap, Refused, Slots};
use crate::history::History;
use crate::key::{CtorId, Value};
use crate::mvcc::{Marker, PastError, Pinned, Transactions, Xid};
use crate::plan::{self, HeapId};
use crate::runtime::Runtime;
use crate::vacuum;
use adtb_store::storage::{Life, Lsn, Pager, Pid, Position};

use super::reindex::VacuumHold;
use super::schema::Rel;
use super::{Broken, Database, EngineRow, Error};

const VACUUMS: CatRelId = engine_rel::VACUUMS.id();
const REQUEST_MARKS: CatRelId = engine_rel::REQUEST_MARKS.id();
const CTOR_STATS: CatRelId = engine_rel::CTOR_STATS.id();
const FIELD_STATS: CatRelId = engine_rel::FIELD_STATS.id();
const FIELD_VALUES: CatRelId = engine_rel::FIELD_VALUES.id();
const QUERY_STATS: CatRelId = engine_rel::QUERY_STATS.id();
const QUERY_CTOR_STATS: CatRelId = engine_rel::QUERY_CTOR_STATS.id();
const QUERY_WINDOWS: CatRelId = engine_rel::QUERY_WINDOWS.id();
const ARCHIVE: CatRelId = engine_rel::ARCHIVE.id();
const CONFLICTS: CatRelId = engine_rel::CONFLICTS.id();
const HORIZONS: CatRelId = engine_rel::HORIZONS.id();
const SESSIONS: CatRelId = engine_rel::SESSIONS.id();
const CALLS: CatRelId = engine_rel::CALLS.id();
const WAIT_SAMPLES: CatRelId = engine_rel::WAIT_SAMPLES.id();
const WAIT_TOTALS: CatRelId = engine_rel::WAIT_TOTALS.id();
const JOBS: CatRelId = engine_rel::JOBS.id();
const VERIFY_FINDINGS: CatRelId = engine_rel::VERIFY_FINDINGS.id();
const FORMAT: CatRelId = engine_rel::FORMAT.id();
const PROCESS_OPTIONS: CatRelId = engine_rel::PROCESS_OPTIONS.id();
const PENDING_DROPS: CatRelId = engine_rel::PENDING_DROPS.id();
const COMMIT_TIMES: CatRelId = engine_rel::COMMIT_TIMES.id();
const SAFE_SNAPSHOTS: CatRelId = engine_rel::SAFE_SNAPSHOTS.id();

/// The reads of the past of one statement, whose transaction reads commits up to `upto`.
pub(super) struct Pasts<R: Runtime> {
    pub(super) pager: Pager<R>,
    pub(super) txns: Arc<Transactions<R>>,
    pub(super) retained: Arc<Retained>,
    pub(super) bindings: exec::Bindings,
    pub(super) upto: Position,
}

/// Returns the position `v`, a value of the prelude's `Position`, or `None` when no commit can
/// have it.
pub(crate) fn position(v: &Val) -> Result<Option<Position>, exec::Error> {
    let [Val::Int(epoch), Val::Int(lsn), Val::Int(history)] = v.fields()? else {
        return Err(exec::Broken::NotPosition(v.clone()).into());
    };
    let parts = [epoch, lsn, history].map(|n| u64::try_from(*n));
    let [Ok(epoch), Ok(lsn), Ok(life)] = parts else {
        return Ok(None);
    };
    Ok(Some(Position {
        epoch,
        lsn: Lsn::from_raw(lsn),
        life: Life::from_le_bytes(life.to_le_bytes()),
    }))
}

/// Returns the wall time `micros` microseconds from the Unix epoch.
pub(super) fn wall(micros: i64) -> SystemTime {
    let d = Duration::from_micros(micros.unsigned_abs());
    if micros < 0 {
        SystemTime::UNIX_EPOCH
            .checked_sub(d)
            .unwrap_or(SystemTime::UNIX_EPOCH)
    } else {
        SystemTime::UNIX_EPOCH + d
    }
}

impl<R: Runtime> Pasts<R> {
    /// Returns the marker `at` names, pinned.
    fn pin(&self, at: &Val, instant: bool) -> Result<Pinned, exec::Error> {
        let pinned = match (instant, at) {
            (true, Val::Instant(t)) => self.txns.pin_time(&self.pager, wall(*t), self.upto),
            (true, other) => {
                return Err(exec::Broken::NotInstant(other.clone()).into());
            }
            (false, p) => match position(p)? {
                Some(at) => {
                    let on = self.pager.on_history(at);
                    if at <= self.upto && on != Some(true) {
                        let forgotten = on.is_none();
                        return Err(exec::Error::OffHistory { at, forgotten });
                    }
                    self.txns.pin(&self.pager, at, self.upto)
                }
                None => Err(PastError::Unavailable { oldest: None }),
            },
        };
        pinned.map_err(|e| match e {
            PastError::Unavailable { oldest } => exec::Error::HistoryUnavailable {
                oldest: oldest.unwrap_or(self.upto),
            },
            PastError::Damaged(d) => exec::Error::of_tree(d, exec::Rot::RetentionWindow),
        })
    }

    /// Returns whether the snapshot of `marker` sees the commit of `x`, the writer of the roots
    /// version `slots` holds on page `at`.
    fn sees_commit(
        &self,
        marker: &Marker,
        x: Xid,
        at: Pid,
        slots: Slots,
    ) -> Result<bool, exec::Error> {
        match self.txns.counts_committed(&self.pager, &marker.snapshot, x) {
            Ok(counted) => Ok(counted),
            Err(e) => match Heap::refuse_unreserved(&self.pager, at, slots, (), e) {
                Refused::Page(e) => Err(e.into()),
                Refused::Gone => Err(exec::Rot::MigrationWriter(x.get()).into()),
            },
        }
    }

    /// Returns the schema version at the state `marker` reads.
    fn version_at(&self, marker: &Marker) -> Result<u64, exec::Error> {
        for (&v, &(x, (at, slots))) in self.retained.migrations.iter().rev() {
            if self.sees_commit(marker, x, at, slots)? {
                return Ok(v);
            }
        }
        Ok(0)
    }

    /// Returns the oldest position a read of the past may name and see the migration that made
    /// version `v`, or the reader's own when none.
    fn oldest_since(&self, v: u64) -> Result<Position, exec::Error> {
        let (Some(record), Some(cutoff)) = (self.txns.history(), self.txns.cutoff()) else {
            return Ok(self.upto);
        };
        let made = self.retained.migrations.get(&v).copied();
        let markers = record
            .markers(&self.pager)
            .map_err(|e| exec::Error::of_tree(e, exec::Rot::Markers))?;
        let mut oldest = self.upto;
        for m in markers
            .iter()
            .filter(|m| m.time >= cutoff && m.at <= self.upto)
        {
            match made {
                Some((x, (at, slots))) if !self.sees_commit(m, x, at, slots)? => break,
                _ => oldest = m.at,
            }
        }
        Ok(oldest)
    }
}

impl<R: Runtime> PastReads<R> for Pasts<R> {
    fn store(
        &self,
        at: &Val,
        instant: bool,
        pins: Option<u64>,
        reads: &Arc<plan::Reads>,
    ) -> Result<Arc<Store<R>>, exec::Error> {
        let retained = &self.retained;
        if let Some(v) = pins.filter(|v| *v > retained.version) {
            return Err(exec::Error::Unsupported(format!(
                "an `at` block pinned at version {v}, after the database's version {}",
                retained.version
            )));
        }
        let pinned = self.pin(at, instant)?;
        let version = self.version_at(pinned.marker())?;
        let typed = pins.unwrap_or(version);
        let made = (reads.heaps.iter())
            .filter_map(|h| retained.born.get(h))
            .max()
            .copied()
            .unwrap_or(0);
        if made > version && made > typed {
            return Err(exec::Error::HistoryUnavailable {
                oldest: self.oldest_since(made)?,
            });
        }
        if made > version.min(typed) {
            return Err(exec::Error::WrongVersion { version });
        }
        let reader = self.txns.reader_at(&self.pager, &pinned);
        let history = Histories::of(&retained.heaps, &retained.indexes, reads);
        let store = Store::past(reader, self.bindings.clone(), reads, history)?;
        Ok(Arc::new(store))
    }
}

impl<R: Runtime> Database<R> {
    /// Returns the rows of volatile relation `rel` now.
    ///
    /// Fail with `Unsupported` naming `rel` when nothing fills it: no filler of this engine, an
    /// activity or window filler not watching, or rows the open did not hold.
    pub(super) fn volatile_rows(&self, rel: RelId) -> Result<BTreeSet<Val>, Error> {
        let id = held_id(self.schema.ids().relation_id(rel));
        let unfilled = || {
            let r = self.schema.relation(rel);
            let module = &self.schema.module(r.module).name;
            Error::Exec(exec::Error::Unsupported(format!(
                "a read of `{module}::{}`",
                r.name
            )))
        };
        let held = |absent: Option<BTreeSet<Val>>| {
            let rows = self.volatile.lock(&self.rt).get(&rel).cloned();
            rows.or(absent).ok_or_else(unfilled)
        };
        match id {
            VACUUMS => self.vacuum_rows(),
            CTOR_STATS => self.ctor_stats(),
            FIELD_STATS => self.field_stats(),
            FIELD_VALUES => self.field_values(),
            QUERY_STATS => self.query_stats(),
            QUERY_CTOR_STATS => self.query_ctor_stats(),
            ARCHIVE => self.archive_rows(),
            REQUEST_MARKS => self.request_marks(),
            CONFLICTS => self.conflict_rows(),
            HORIZONS => self.horizon_rows(),
            SESSIONS | CALLS | WAIT_SAMPLES | WAIT_TOTALS => {
                self.activity_rows(id).unwrap_or_else(|| Err(unfilled()))
            }
            JOBS => held(Some(BTreeSet::new())),
            VERIFY_FINDINGS => match self.findings.get() {
                Some(source) => source.rows().ok_or_else(unfilled),
                None => held(None),
            },
            FORMAT | PROCESS_OPTIONS | PENDING_DROPS => held(None),
            QUERY_WINDOWS => self.window_rows().unwrap_or_else(|| Err(unfilled())),
            COMMIT_TIMES | SAFE_SNAPSHOTS => self.past_marks(rel, id),
            _ => Err(unfilled()),
        }
    }

    /// Returns the rows of `sys::commit_times` or `sys::safe_snapshots`, `rel` of catalog id
    /// `id`.
    fn past_marks(&self, rel: RelId, id: CatRelId) -> Result<BTreeSet<Val>, Error> {
        let (Some(past), Some(cutoff)) = (self.session.txns.history(), self.session.txns.cutoff())
        else {
            return Ok(BTreeSet::new());
        };
        let ranged = |n: u64, field: &'static str| {
            i64::try_from(n).map_err(|_| {
                let row = self.schema.relation(rel).name.clone();
                Error::from(Broken::PastRange { row, field })
            })
        };
        let position = EngineRow::new(
            &self.schema,
            k::POSITION,
            [f::POSITION_EPOCH, f::POSITION_LSN, f::POSITION_HISTORY],
        )?;
        let position = |at: Position| -> Result<Val, Error> {
            Ok(position.row([
                Val::Int(ranged(at.epoch, "position.epoch")?),
                Val::Int(ranged(at.lsn.get(), "position.lsn")?),
                Val::Int(ranged(at.life.get(), "position.history")?),
            ]))
        };
        if id == COMMIT_TIMES {
            let row = EngineRow::new(
                &self.schema,
                k::COMMIT_TIME,
                [f::COMMIT_TIME_POSITION, f::COMMIT_TIME_AT],
            )?;
            past.commits(&self.pager)?
                .into_iter()
                .filter(|c| c.time >= cutoff && self.pager.on_history(c.at) == Some(true))
                .map(|c| {
                    let at = Val::Instant(ranged(c.time / 1000, "at")?);
                    Ok(row.row([position(c.at)?, at]))
                })
                .collect()
        } else {
            let row = EngineRow::new(
                &self.schema,
                k::SAFE_SNAPSHOT_MARK,
                [f::SAFE_SNAPSHOT_POSITION],
            )?;
            past.markers(&self.pager)?
                .into_iter()
                .filter(|m| m.time >= cutoff)
                .map(|m| Ok(row.row([position(m.at)?])))
                .collect()
        }
    }

    /// Returns the row of `sys::archive`: the archive's destination, the position past the last
    /// segment it holds, the bytes of durable log past that, and why its last pass stopped. None
    /// without an archive.
    fn archive_rows(&self) -> Result<BTreeSet<Val>, Error> {
        let Some(archive) = self.archive.get() else {
            return Ok(BTreeSet::new());
        };
        let status = archive.status();
        let durable = self.pager.durable();
        let int = |n: u64, field: &'static str| {
            i64::try_from(n).map(Val::Int).map_err(|_| {
                let row = "sys::archive".to_owned();
                Error::from(Broken::PastRange { row, field })
            })
        };
        let archived = match status.through {
            Some(at) => {
                let position = EngineRow::new(
                    &self.schema,
                    k::POSITION,
                    [f::POSITION_EPOCH, f::POSITION_LSN, f::POSITION_HISTORY],
                )?;
                let at = self.pager.position(at);
                let at = [
                    int(at.epoch, "archived.epoch")?,
                    int(at.lsn.get(), "archived.lsn")?,
                    int(at.life.get(), "archived.history")?,
                ];
                Val::some(position.row(at))
            }
            None => Val::none(),
        };
        let lag = durable.get() - status.through.map_or(0, |at| at.get().min(durable.get()));
        let row = EngineRow::new(
            &self.schema,
            k::ARCHIVE_STATE,
            [
                f::ARCHIVE_DESTINATION,
                f::ARCHIVE_ARCHIVED,
                f::ARCHIVE_LAG,
                f::ARCHIVE_FAILURE,
            ],
        )?;
        let failure = status
            .failure_text()
            .map_or_else(Val::none, |t| Val::some(Val::text(&t)));
        let row = row.row([
            Val::text(archive.dest()),
            archived,
            int(lag, "lag")?,
            failure,
        ]);
        Ok(BTreeSet::from([row]))
    }

    /// Returns the reads of the past of a statement reading commits up to `upto`, when the
    /// database keeps history structures.
    pub(super) fn pasts(&self, upto: Position) -> Option<Arc<dyn PastReads<R>>> {
        let retained = self.retained.clone()?;
        Some(Arc::new(Pasts {
            pager: self.pager.clone(),
            txns: self.session.txns.clone(),
            retained,
            bindings: self.bindings.clone(),
            upto,
        }))
    }

    fn set_retention(&self, window: Duration) -> Result<(), Error> {
        if self.session.txns.history().is_some() {
            self.session.txns.set_window(window);
            return Ok(());
        }
        match &self.retained {
            Some(r) if !window.is_zero() => {
                self.session
                    .txns
                    .keep_history(&self.pager, r.record, window)?;
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

impl<R: Runtime> VacuumHold<'_, R> {
    /// Vacuum the heaps of `sum`, of constructors of `rel`, under this lock, moving each version the
    /// retention window keeps to its history heap when history is kept, and then expire the
    /// history heaps of the same constructors. Returns what the vacuum of the current heaps did,
    /// and whether the history heaps keep a page.
    pub(super) fn vacuum_sum(
        &self,
        rel: &Rel,
        sum: &vacuum::Sum,
        pace: &mut dyn FnMut() -> bool,
    ) -> Result<(vacuum::Report, bool), vacuum::Error> {
        let (db, held) = (self.db(), self.vacuuming());
        let progress = &db.vacuums.progress;
        let kept = db
            .retained
            .as_ref()
            .filter(|_| db.session.txns.history().is_some());
        let Some(retained) = kept else {
            let report = vacuum::vacuum(held, sum, db.grant, progress, pace)?;
            return Ok((report, false));
        };
        let key_index = rel.key_index;
        let ctors = &db.bindings.indexes()[&key_index].ctors;
        let keyed = rel
            .indexes
            .iter()
            .find(|(i, _)| *i == key_index)
            .map(|(_, indexed)| &indexed.keys);
        if let (None, Some(&(ctor, _))) = (keyed, sum.heaps.first()) {
            return Err(vacuum::Error::Unkeyed(ctor));
        }
        let types: Vec<_> = db.bindings.indexes()[&key_index]
            .index
            .schema()
            .components()
            .iter()
            .map(|(t, _)| t.clone())
            .collect();
        let key = |ctor: CtorId, row: &[Value]| -> Option<Vec<Value>> {
            keyed?.key(*ctors.get(&ctor)?, row, &types).ok().flatten()
        };
        let pasts: Vec<(CtorId, &Heap)> = sum
            .heaps
            .iter()
            .map(|(id, h)| (*id, &*retained.heaps[&HeapId::of(h.id())].heap))
            .collect();
        let index = &retained.indexes[&key_index];
        let into = History {
            heaps: pasts.clone(),
            index,
            key: &key,
        };
        let report = vacuum::vacuum_keeping(held, sum, &into, db.grant, progress, pace)?;
        let past = vacuum::Sum {
            heaps: pasts,
            indexes: vec![index],
        };
        let left = vacuum::expire(held, &past, db.grant, progress, pace)?;
        Ok((report, left.scanned + left.skipped > left.removed))
    }

    /// Keep history for a retention window of `window` from now on: begin keeping it when it is
    /// not kept and `window` is not zero.
    ///
    /// Fail if the record of the window is damaged.
    pub(crate) fn set_retention(&self, window: Duration) -> Result<(), Error> {
        self.db().set_retention(window)
    }
}

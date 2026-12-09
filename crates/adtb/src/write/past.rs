//! The reads of the past: the stores that read at a safe snapshot marker, and the vacuum that
//! moves versions into history.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use adtb_lang::ids::{engine_ctor as k, engine_field as f, engine_rel, held_id};
use adtb_lang::types::RelId;

use crate::catalog::Retained;
use crate::exec::{self, Histories, PastReads, Store, Val};
use crate::heap::{Heap, Refused, Slots};
use crate::history::History;
use crate::key::{CtorId, Value};
use crate::mvcc::{Marker, PastError, Pinned, Transactions, Xid};
use crate::plan::{self, HeapId};
use crate::runtime::Runtime;
use crate::storage::{Lsn, Pager, Pid, Position};
use crate::vacuum;

use super::reindex::VacuumHold;
use super::schema::Rel;
use super::{Broken, Database, EngineRow, Error};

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
    let [Val::Int(epoch), Val::Int(lsn)] = v.fields()? else {
        return Err(exec::Broken::NotPosition(v.clone()).into());
    };
    Ok(u64::try_from(*epoch)
        .ok()
        .zip(u64::try_from(*lsn).ok())
        .map(|(epoch, lsn)| Position {
            epoch,
            lsn: Lsn(lsn),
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
                Some(p) => self.txns.pin(&self.pager, p, self.upto),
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
    /// version at `at`.
    fn sees_commit(
        &self,
        marker: &Marker,
        (x, at): (Xid, (Pid, Slots)),
    ) -> Result<bool, exec::Error> {
        match self.txns.counts_committed(&self.pager, &marker.snapshot, x) {
            Ok(counted) => Ok(counted),
            Err(e) => match Heap::refuse_unreserved(&self.pager, at, (), e) {
                Refused::Page(e) => Err(e.into()),
                Refused::Gone => Err(exec::Rot::MigrationWriter(x.0).into()),
            },
        }
    }

    /// Returns the schema version at the state `marker` reads.
    fn version_at(&self, marker: &Marker) -> Result<u64, exec::Error> {
        for (&v, &made) in self.retained.migrations.iter().rev() {
            if self.sees_commit(marker, made)? {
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
                Some(made) if !self.sees_commit(m, made)? => break,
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
    pub(super) fn volatile_rows(&self, rel: RelId) -> Result<BTreeSet<Val>, Error> {
        let id = held_id(self.schema.ids().relation_id(rel));
        if id == engine_rel::VACUUMS.id() {
            return self.vacuum_rows();
        }
        if id == engine_rel::CTOR_STATS.id() {
            return self.ctor_stats();
        }
        if id == engine_rel::FIELD_STATS.id() {
            return self.field_stats();
        }
        if id == engine_rel::FIELD_VALUES.id() {
            return self.field_values();
        }
        if id == engine_rel::QUERY_STATS.id() {
            return self.query_stats();
        }
        if id == engine_rel::ARCHIVE.id() {
            return self.archive_rows();
        }
        if id == engine_rel::CONFLICTS.id() {
            return self.conflict_rows();
        }
        if id == engine_rel::HORIZONS.id() {
            return self.horizon_rows();
        }
        if let Some(rows) = self.activity_rows(id) {
            return rows;
        }
        if id != engine_rel::COMMIT_TIMES.id() && id != engine_rel::SAFE_SNAPSHOTS.id() {
            return Ok(self
                .volatile
                .lock(&self.rt)
                .get(&rel)
                .cloned()
                .unwrap_or_default());
        }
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
            [f::POSITION_EPOCH, f::POSITION_LSN],
        )?;
        let position = |at: Position| -> Result<Val, Error> {
            Ok(position.row([
                Val::Int(ranged(at.epoch, "position.epoch")?),
                Val::Int(ranged(at.lsn.0, "position.lsn")?),
            ]))
        };
        if id == engine_rel::COMMIT_TIMES.id() {
            let row = EngineRow::new(
                &self.schema,
                k::COMMIT_TIME,
                [f::COMMIT_TIME_POSITION, f::COMMIT_TIME_AT],
            )?;
            past.commits(&self.pager)?
                .into_iter()
                .filter(|c| c.time >= cutoff)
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
                    [f::POSITION_EPOCH, f::POSITION_LSN],
                )?;
                let at = self.pager.position(at);
                let at = [
                    int(at.epoch, "archived.epoch")?,
                    int(at.lsn.0, "archived.lsn")?,
                ];
                Val::some(position.row(at))
            }
            None => Val::none(),
        };
        let lag = durable.0 - status.through.map_or(0, |at| at.0.min(durable.0));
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
            .map(|(id, h)| (*id, &*retained.heaps[&HeapId(u64::from(h.id().0))].heap))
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

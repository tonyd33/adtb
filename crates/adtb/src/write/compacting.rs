//! The changes commits make while a compaction copies the database, which its catch-up replays
//! into the new file.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use adtb_lang::types::RelId;
use adtb_store::storage::Position;
use adtb_sys::lock::Lock;

use crate::exec::{Footprint, Val};
use crate::runtime::Runtime;

use super::admit::Admitted;
use super::stamping::Placed;
use super::{Database, Error, Txn};

/// A row a statement inserted or deleted.
#[derive(Clone, Debug)]
pub(crate) struct RowChange {
    pub(crate) rel: RelId,
    pub(crate) row: Val,
    pub(crate) inserted: bool,
}

/// The most bytes of kept rows a compaction holds at once. Past it a statement keeps no rows and
/// the compaction stops.
const KEPT_BYTES: usize = 64 << 20;

/// The bytes of kept rows past which a compaction stops in a test, in place of [`KEPT_BYTES`],
/// when not zero.
#[cfg(test)]
pub(crate) static KEPT_LIMIT: AtomicUsize = AtomicUsize::new(0);

fn kept_limit() -> usize {
    #[cfg(test)]
    {
        let n = KEPT_LIMIT.load(Ordering::Relaxed);
        if n > 0 {
            return n;
        }
    }
    KEPT_BYTES
}

/// The bytes the rows kept for a compaction hold, charged as rows are kept and released as the
/// lists holding them drop.
#[derive(Debug, Default)]
pub(super) struct Budget {
    bytes: AtomicUsize,
}

impl Budget {
    /// Charge `bytes`. Returns false, charging nothing, when that would pass [`KEPT_BYTES`].
    fn charge(&self, bytes: usize) -> bool {
        let limit = kept_limit();
        let fits = |held: usize| held.checked_add(bytes).filter(|&n| n <= limit);
        (self.bytes)
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, fits)
            .is_ok()
    }

    fn release(&self, bytes: usize) {
        self.bytes.fetch_sub(bytes, Ordering::Relaxed);
    }
}

/// Rows kept for a compaction, with the bytes charged for them to its budget.
#[derive(Debug)]
pub(crate) struct Charged {
    rows: Vec<RowChange>,
    bytes: usize,
    budget: Arc<Budget>,
}

impl Charged {
    /// Move the rows of `other` and their charge to the end of this list.
    fn append(&mut self, mut other: Charged) {
        self.rows.append(&mut other.rows);
        self.bytes += std::mem::take(&mut other.bytes);
    }
}

impl Drop for Charged {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

/// The rows a statement wrote: every row, and those charged to the compaction's budget, which
/// once the budget is spent keeps none.
#[derive(Debug)]
pub(super) struct StmtRows {
    kept: Option<Charged>,
    all: Vec<RowChange>,
}

impl StmtRows {
    /// Returns the rows of a statement of `db`, which keeps them for a compaction while one runs.
    pub(super) fn of<R: Runtime>(db: &Database<R>) -> StmtRows {
        let kept = db.tracking().then(|| Charged {
            rows: Vec::new(),
            bytes: 0,
            budget: db.kept.budget.clone(),
        });
        StmtRows {
            kept,
            all: Vec::new(),
        }
    }

    /// Returns the rows of a statement that keeps none for a compaction.
    pub(super) fn none() -> StmtRows {
        StmtRows {
            kept: None,
            all: Vec::new(),
        }
    }

    /// Record the rows `set` inserts and deletes. Once they do not fit the compaction's budget,
    /// keep none for it.
    pub(super) fn record(&mut self, set: &Admitted) {
        let plus = set.plus().iter().map(|((r, _), v)| (*r, v, true));
        let minus = set.minus().iter().map(|((r, _), v)| (*r, v, false));
        for (r, v, inserted) in plus.chain(minus) {
            self.all.push(RowChange {
                rel: r,
                row: v.clone(),
                inserted,
            });
            let Some(kept) = self.kept.as_mut() else {
                continue;
            };
            let bytes = size_of::<RowChange>() + v.footprint();
            if !kept.budget.charge(bytes) {
                self.kept = None;
                continue;
            }
            kept.bytes += bytes;
            kept.rows.push(RowChange {
                rel: r,
                row: v.clone(),
                inserted,
            });
        }
    }

    /// Returns the rows recorded, leaving it holding none and keeping none for a compaction.
    pub(super) fn take(&mut self) -> Taken {
        Taken {
            kept: self.kept.take(),
            all: std::mem::take(&mut self.all),
        }
    }
}

/// The rows a statement wrote: `kept` those a compaction keeps, `None` when it kept none.
#[derive(Debug, Default)]
pub(super) struct Taken {
    kept: Option<Charged>,
    all: Vec<RowChange>,
}

/// What one transaction changed, for the compaction's catch-up and its `Commit` row.
#[derive(Debug, Default)]
pub(super) struct TxnChanges {
    rows: Option<Charged>,
    /// Whether a statement wrote without keeping its rows.
    untracked: bool,
    set: ChangeRows,
}

impl TxnChanges {
    /// Add what a statement wrote: `rows`, and whether it wrote, `wrote`.
    pub(super) fn add(&mut self, rows: Taken, wrote: bool) {
        for RowChange {
            rel: r,
            row: v,
            inserted,
        } in rows.all
        {
            self.set.change(r, v, inserted);
        }
        match (rows.kept, self.rows.as_mut()) {
            (Some(rows), Some(held)) => held.append(rows),
            (Some(rows), None) => self.rows = Some(rows),
            (None, _) => self.untracked |= wrote,
        }
    }

    /// Returns the rows the transaction's statements left inserted and deleted.
    pub(super) fn set(&self) -> &ChangeRows {
        &self.set
    }

    /// Put `at` in the position field of the `Commit` row `placed` names, which the statement
    /// kept with its position all ones.
    pub(super) fn stamped(&mut self, placed: &Placed, at: Position) {
        let Some(held) = self.rows.as_mut() else {
            return;
        };
        let position = Val::ctor(
            0,
            vec![
                Val::Int(at.epoch.cast_signed()),
                Val::Int(at.lsn.get().cast_signed()),
            ],
        );
        for RowChange {
            rel: r,
            row: v,
            inserted,
        } in &mut held.rows
        {
            if let (true, Val::Ctor(c, fields)) = (*inserted && *r == placed.rel, &*v)
                && *c == placed.ctor
            {
                let mut fields = fields.to_vec();
                fields[placed.field] = position.clone();
                *v = Val::ctor(*c, fields);
            }
        }
    }
}

/// The rows of a relation inserted and deleted.
#[derive(Debug, Default)]
struct RelationRows {
    inserted: BTreeSet<Val>,
    deleted: BTreeSet<Val>,
}

/// The rows a transaction's statements left inserted and deleted, by relation: a row a later
/// statement deletes that an earlier one inserted is in neither, and so is one it inserts again.
#[derive(Debug, Default)]
pub(crate) struct ChangeRows(BTreeMap<RelId, RelationRows>);

/// The rows of a relation a transaction leaves inserted and deleted.
pub(crate) struct ChangedRows<'r> {
    pub(crate) rel: RelId,
    pub(crate) inserted: &'r BTreeSet<Val>,
    pub(crate) deleted: &'r BTreeSet<Val>,
}

impl ChangeRows {
    fn change(&mut self, r: RelId, v: Val, inserted: bool) {
        let RelationRows {
            inserted: ins,
            deleted: del,
        } = self.0.entry(r).or_default();
        let (to, from) = if inserted { (ins, del) } else { (del, ins) };
        if !from.remove(&v) {
            to.insert(v);
        }
    }

    /// Returns the rows inserted, then the rows deleted, of each relation a row of which changed.
    pub(crate) fn rows(&self) -> impl Iterator<Item = ChangedRows<'_>> {
        (self.0.iter())
            .filter(
                |(
                    _,
                    RelationRows {
                        inserted: ins,
                        deleted: del,
                    },
                )| !ins.is_empty() || !del.is_empty(),
            )
            .map(
                |(
                    r,
                    RelationRows {
                        inserted: ins,
                        deleted: del,
                    },
                )| ChangedRows {
                    rel: *r,
                    inserted: ins,
                    deleted: del,
                },
            )
    }
}

/// What the commits since the last take changed.
#[derive(Debug, Default)]
pub(crate) struct Changes {
    /// The rows each commit inserted and deleted, by its commit LSN.
    commits: Vec<(u64, Charged)>,
    /// Whether a commit wrote rows it did not keep.
    lost: bool,
}

/// The rows of a relation commits leave deleted and those they leave inserted, against the state
/// before the first.
pub(crate) struct NetRows {
    pub(crate) rel: RelId,
    pub(crate) deleted: BTreeSet<Val>,
    pub(crate) inserted: BTreeSet<Val>,
}

impl Changes {
    /// Returns whether a commit wrote rows it did not keep.
    pub(crate) fn lost(&self) -> bool {
        self.lost
    }

    /// Returns the rows the commits leave deleted and those they leave inserted, by relation,
    /// against the state before the first.
    pub(crate) fn net(mut self) -> Vec<NetRows> {
        self.commits.sort_by_key(|(lsn, _)| *lsn);
        let mut last = BTreeMap::new();
        for (_, mut kept) in std::mem::take(&mut self.commits) {
            for RowChange {
                rel: r,
                row: v,
                inserted,
            } in std::mem::take(&mut kept.rows)
            {
                last.entry((r, v))
                    .and_modify(|(_, now)| *now = inserted)
                    .or_insert((!inserted, inserted));
            }
        }
        let mut out: BTreeMap<RelId, (BTreeSet<Val>, BTreeSet<Val>)> = BTreeMap::new();
        for ((r, v), (before, after)) in last {
            let (gone, added) = out.entry(r).or_default();
            match (before, after) {
                (true, false) => gone.insert(v),
                (false, true) => added.insert(v),
                _ => continue,
            };
        }
        out.into_iter()
            .map(|(r, (g, a))| NetRows {
                rel: r,
                deleted: g,
                inserted: a,
            })
            .collect()
    }

    /// Returns how many rows the commits changed.
    pub(crate) fn len(&self) -> usize {
        self.commits.iter().map(|(_, kept)| kept.rows.len()).sum()
    }
}

/// The job that runs when a compaction or a reindex job is refused its start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Busy {
    Compacting,
    Reindexing,
}

/// What the database keeps for a running compaction, and how many reindex jobs run.
#[derive(Debug)]
pub(super) struct Kept {
    /// Set exactly while `state` holds changes.
    on: AtomicBool,
    budget: Arc<Budget>,
    state: Lock<State>,
}

impl Default for Kept {
    fn default() -> Kept {
        Kept {
            on: AtomicBool::default(),
            budget: Arc::default(),
            state: Lock::ranked(crate::ranks::COMPACTING, State::default()),
        }
    }
}

#[derive(Debug, Default)]
struct State {
    changes: Option<Changes>,
    /// The transactions running when the keeping began.
    older: BTreeSet<crate::mvcc::Xid>,
    reindexes: usize,
}

impl<R: Runtime> Database<R> {
    /// Start keeping the changes of commits.
    ///
    /// Fail with the job that runs when a compaction or a reindex job runs.
    pub(crate) fn track_writes(&self) -> Result<(), Busy> {
        let mut state = self.kept.state.lock(&self.rt);
        if state.changes.is_some() {
            return Err(Busy::Compacting);
        }
        if state.reindexes > 0 {
            return Err(Busy::Reindexing);
        }
        state.changes = Some(Changes::default());
        self.kept.on.store(true, Ordering::SeqCst);
        state.older = self.session.txns.running();
        Ok(())
    }

    /// Returns whether a transaction running when the keeping began still runs.
    pub(crate) fn older_running(&self) -> bool {
        let state = self.kept.state.lock(&self.rt);
        let running = self.session.txns.running();
        !state.older.is_disjoint(&running)
    }

    /// Count a reindex job started, until [`Database::reindex_ended`].
    ///
    /// Fail with `Compacting` when a compaction runs.
    pub(crate) fn reindex_started(&self) -> Result<(), Busy> {
        let mut state = self.kept.state.lock(&self.rt);
        if state.changes.is_some() {
            return Err(Busy::Compacting);
        }
        state.reindexes += 1;
        Ok(())
    }

    pub(crate) fn reindex_ended(&self) {
        let mut state = self.kept.state.lock(&self.rt);
        state.reindexes = state.reindexes.saturating_sub(1);
    }

    /// Returns whether commits' changes are kept.
    pub(crate) fn tracking(&self) -> bool {
        self.kept.on.load(Ordering::SeqCst)
    }

    /// Stop keeping the changes of commits.
    pub(crate) fn untrack_writes(&self) {
        let mut state = self.kept.state.lock(&self.rt);
        self.kept.on.store(false, Ordering::SeqCst);
        state.changes = None;
        state.older.clear();
    }

    /// Returns the changes the commits since the last take made, and a read-only transaction
    /// whose snapshot holds exactly those commits, with no commit between the two.
    pub(crate) fn take_changes(&self) -> Result<(Changes, Txn), Error> {
        let _gate = self.stats.commit_pause(&self.rt);
        let tx = self.begin_read()?;
        let mut state = self.kept.state.lock(&self.rt);
        let taken = state.changes.as_mut().map(std::mem::take);
        Ok((taken.unwrap_or_default(), tx))
    }

    /// Keep `changes`, what the transaction committing at `lsn` changed.
    ///
    /// Precondition: the caller holds the commit gate.
    pub(super) fn note_commit(&self, lsn: u64, changes: TxnChanges) {
        if !self.tracking() {
            return;
        }
        let mut state = self.kept.state.lock(&self.rt);
        if let Some(kept) = state.changes.as_mut() {
            kept.lost |= changes.untracked;
            if let Some(rows) = changes.rows.filter(|r| !r.rows.is_empty()) {
                kept.commits.push((lsn, rows));
            }
        }
    }

    /// Returns how many rows the commits since the last take changed, `usize::MAX` when one wrote
    /// rows it did not keep.
    pub(crate) fn pending(&self) -> usize {
        match self.kept.state.lock(&self.rt).changes.as_ref() {
            Some(c) if !c.lost => c.len(),
            Some(_) => usize::MAX,
            None => 0,
        }
    }

    /// Returns whether no transaction is running and no snapshot is held.
    pub(crate) fn idle(&self) -> bool {
        let txns = &self.session.txns;
        txns.running().is_empty() && txns.held_labels().is_empty()
    }
}

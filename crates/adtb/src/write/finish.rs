use crate::runtime::Runtime;
use adtb_store::storage::Position;

use super::session::SerialEnd;
use super::stamping::Placed;
use super::{Database, Error, Held, Txn};
use crate::mvcc::Serializer;

/// What records a commit in `catalog::audit`.
pub(crate) enum Recorded<'a> {
    /// A commit whose statements stored a row outside `catalog::audit` first inserts its `Commit`
    /// row through this, by a statement of the transaction given, the row's position all ones.
    By(&'a mut dyn FnMut(&Txn) -> Result<(), Error>),
    /// A commit whose statements store rows of `catalog::audit` alone, or none. Rows a heap
    /// stores outside any statement count as none.
    AuditOnly,
    /// A restore, writing the rows a dump holds, its audit rows as dumped.
    Restore,
    /// A compaction, copying the rows of the file it compacts.
    Compaction,
    /// A repair of the catalog by `verify`.
    Repair,
    /// The engine's own rows of plans, bundle leases or deployment state.
    Deployment,
    /// Rows a test plants.
    #[cfg(test)]
    Planted,
}

impl<R: Runtime> Database<R> {
    /// Commit `tx`, recorded as `recorded` says. Returns its commit position once the log is
    /// durable past its commit and every commit it read; for a read-only transaction, the
    /// position of the latest commit it read, else of the log's durable end.
    ///
    /// Postcondition: on success a `Commit` row `recorded` inserted holds the commit's position.
    ///
    /// Fail with `Quarantined` if a mark set before its commit record stops what `tx` wrote, by
    /// the rule that stops a statement, and with the failure of the insert of its `Commit` row.
    /// On any failure, abandon `tx` as [`Database::abandon`] does: fail with the commit's
    /// failure, or with the abort record's when it fails.
    pub(crate) fn commit(&self, tx: Txn, recorded: Recorded<'_>) -> Result<Position, Error> {
        self.commit_ending(tx, recorded).map_err(either)
    }

    /// Commit `tx` as [`Database::commit`] does. On a failure, returns `Ok` with the commit's
    /// failure once the abort is recorded, else `Err` with the abort record's failure.
    pub(crate) fn commit_ending(
        &self,
        tx: Txn,
        recorded: Recorded<'_>,
    ) -> Result<Position, Result<Error, Error>> {
        let placed = match self.commit_row(&tx, recorded) {
            Ok(placed) => placed,
            Err(e) => return Err(self.abandon(tx, || e, |r| r)),
        };
        self.commit_stamped(tx, placed)
    }

    /// Commit `tx` as [`Database::commit_ending`] does, `placed` the `Commit` row
    /// [`Database::commit_row`] inserted.
    pub(super) fn commit_stamped(
        &self,
        tx: Txn,
        placed: Option<Placed>,
    ) -> Result<Position, Result<Error, Error>> {
        let (sid, upto, tag) = (tx.serial().map_err(Ok)?, tx.taken.upto(), tx.named());
        let written = tx.written.take();
        let mut copied = tx.copied.take();
        let mut held = tx.end();
        let begun = held.begun.take();
        let by = begun.as_ref().map(crate::mvcc::Begun::xid);
        let gate = self.stats.commit_gate(&self.rt);
        let check = |ser: &mut Serializer| {
            self.map_committing(ser.ordered());
            self.admit_commit(ser, written)?;
            ser.precommit(sid).map_err(Error::from)
        };
        let then = |ser: &mut Serializer| {
            (self.session).end_serial(ser, &mut held, SerialEnd::Committed);
        };
        let txns = &self.session.txns;
        let committed = match (begun, &placed) {
            (Some(begun), Some(p)) => {
                txns.commit_stamped(&self.pager, (begun, upto), &[p.stamp], check, then)
            }
            (begun, _) => txns.commit_with(&self.pager, begun, upto, check, then),
        };
        match committed {
            Ok(c) => {
                let changed = held.changed.take();
                drop(held);
                self.stats.committed(&self.rt, &changed);
                let at = self.pager.position(c.lsn());
                if let Some(p) = &placed {
                    copied.stamped(p, at);
                }
                self.note_commit(c.lsn().get(), copied);
                drop(gate);
                self.session.count_dead(&changed, true, by);
                Ok(self.pager.position(c.lsn()))
            }
            Err(Ok(e)) => {
                drop(gate);
                let e = self.conflicted(tag, e);
                Err(self.abandon_held(held, || e, |r| r))
            }
            Err(Err(record)) => {
                drop(gate);
                Err(Err(either(self.abandon_held(held, || record, |r| r))))
            }
        }
    }

    /// Abort `tx` and release what it holds.
    ///
    /// Fail when its abort record fails, as [`crate::mvcc::Transactions::abort`] fails. The commit
    /// log then still says `tx`'s id is in progress, and this process counts it aborted.
    pub(crate) fn abort(&self, tx: Txn) -> Result<(), Error> {
        self.abort_held(tx.end())
    }

    fn abort_held(&self, held: Held) -> Result<(), Error> {
        let changed = held.changed.take();
        let aborted = held.close();
        self.session.count_dead(&changed, false, None);
        aborted?;
        Ok(())
    }

    /// Abort `tx` after its call failed, or as the call releases it open, releasing what it
    /// holds, and count its abort record if it fails. Returns the call's reply: `Ok` with
    /// `cause()` once the record is written, else `Err` with the record's failure as `reply`
    /// makes it.
    pub(crate) fn abandon<E>(
        &self,
        tx: Txn,
        cause: impl FnOnce() -> E,
        reply: impl FnOnce(Error) -> E,
    ) -> Result<E, E> {
        self.abandon_held(tx.end(), cause, reply)
    }

    fn abandon_held<E>(
        &self,
        held: Held,
        cause: impl FnOnce() -> E,
        reply: impl FnOnce(Error) -> E,
    ) -> Result<E, E> {
        match self.abort_held(held) {
            Ok(()) => Ok(cause()),
            Err(e) => {
                self.session.txns.count_unrecorded();
                Err(reply(e))
            }
        }
    }

    /// Abandon `tx` after its call failed with `cause`, as [`Database::abandon`] does. Returns
    /// the call's reply, `cause` or the abort record's failure.
    pub(crate) fn abandoned(&self, tx: Txn, cause: Error) -> Error {
        let cause = self.conflicted(tx.named(), cause);
        either(self.abandon(tx, || cause, |r| r))
    }

    /// Abort `tx` and return `done`, abandoning `tx` when `done` is a failure.
    pub(crate) fn abort_returning<T>(&self, tx: Txn, done: Result<T, Error>) -> Result<T, Error> {
        match done {
            Ok(v) => self.abort(tx).map(|()| v),
            Err(e) => Err(self.abandoned(tx, e)),
        }
    }
}

/// Returns the value either arm of `r` holds.
pub(crate) fn either<E>(r: Result<E, E>) -> E {
    r.unwrap_or_else(|e| e)
}

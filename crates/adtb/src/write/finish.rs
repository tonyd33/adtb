use crate::runtime::Runtime;
use adtb_store::storage::{Position, Stamp};

use super::session::SerialEnd;
use super::stamping::Placed;
use super::{Database, Error, Held, Txn};
use crate::mvcc::{self, Serializer};

/// What records a commit in `catalog::audit`.
pub(crate) enum Recorded<'a> {
    /// A commit whose statements stored a row of a user relation first inserts its `Commit` row
    /// through this, by a statement of the transaction given, the row's position all ones.
    By(&'a mut dyn FnMut(&Txn) -> Result<(), Error>),
    /// A commit whose statements store rows of the engine's relations alone, or none. Rows a
    /// heap stores outside any statement count as none.
    EngineOnly,
    /// A restore, writing the rows a dump holds, its audit rows as dumped.
    Restore,
    /// A compaction, copying the rows of the file it compacts.
    Compaction,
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
        match self.recorded_rows(&tx, recorded) {
            Ok((placed, described)) => self.commit_placed(tx, placed, described),
            Err(e) => Err(self.abandon(tx, || e, |r| r)),
        }
    }

    /// Insert the `Commit` row of `tx` as [`Database::commit_row`] does, then, unless `recorded`
    /// copies rows, its descriptor as [`Database::described`] does. Returns where each is.
    pub(super) fn recorded_rows(
        &self,
        tx: &Txn,
        recorded: Recorded<'_>,
    ) -> Result<(Option<Placed>, Option<Stamp>), Error> {
        let ledgered = matches!(recorded, Recorded::By(_) | Recorded::EngineOnly);
        let placed = self.commit_row(tx, recorded)?;
        let described = if ledgered { self.described(tx)? } else { None };
        Ok((placed, described))
    }

    /// Commit `tx` as [`Database::commit_ending`] does, `placed` the `Commit` row
    /// [`Database::commit_row`] inserted and `described` the stamp of the descriptor
    /// [`Database::described`] inserted.
    pub(super) fn commit_placed(
        &self,
        tx: Txn,
        placed: Option<Placed>,
        described: Option<Stamp>,
    ) -> Result<Position, Result<Error, Error>> {
        let (sid, taken, tag) = (tx.serial().map_err(Ok)?, tx.taken, tx.named());
        let written = tx.written.take();
        let mut copied = tx.copied.take();
        let also = tx.also.take();
        let mut held = tx.end();
        let begun = held.begun.take();
        let by = begun.as_ref().map(mvcc::Begun::xid);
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
        let placed_rows = || placed.iter().chain(&also);
        let stamped: Vec<Stamp> = (placed_rows().map(|p| p.stamp)).chain(described).collect();
        let committed = match begun {
            Some(begun) if !stamped.is_empty() => {
                let also = mvcc::CommitChanges {
                    pids: &[],
                    stamps: &stamped,
                    change: |_: &mut [&mut [u8]]| {},
                };
                txns.commit_stamped(&self.pager, begun, also, check, then)
            }
            begun => {
                let of = begun.map_or(mvcc::Ending::Reader(taken), mvcc::Ending::Writer);
                txns.commit_with(&self.pager, of, check, then)
            }
        };
        match committed {
            Ok(c) => {
                let changed = held.changed.take();
                drop(held);
                self.stats.committed(&self.rt, &changed);
                let at = self.pager.position(c.lsn());
                for p in placed_rows() {
                    copied.stamped(p, at);
                }
                self.note_commit(c.lsn().get(), copied);
                drop(gate);
                self.session.count_dead(&changed, true, by);
                if let Some(ledger) = self.structures.book().filter(|_| described.is_some()) {
                    ledger.landed(&self.rt);
                }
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

use crate::runtime::Runtime;
use adtb_store::storage::Position;

use super::session::SerialEnd;
use super::{Database, Error, Held, Txn};

impl<R: Runtime> Database<R> {
    /// Commit `tx`. Returns its commit position once the log is durable past its commit and
    /// every commit it read; for a read-only transaction, the position of the latest commit it
    /// read, else of the log's durable end.
    ///
    /// Fail with `Quarantined` if a mark set before its commit record stops what `tx` wrote, by
    /// the rule that stops a statement. On any failure, abandon `tx` as [`Database::abandon`]
    /// does: fail with the commit's failure, or with the abort record's when it fails.
    pub(crate) fn commit(&self, tx: Txn) -> Result<Position, Error> {
        self.commit_ending(tx).map_err(either)
    }

    /// Commit `tx` as [`Database::commit`] does. On a failure, returns `Ok` with the commit's
    /// failure once the abort is recorded, else `Err` with the abort record's failure.
    pub(crate) fn commit_ending(&self, tx: Txn) -> Result<Position, Result<Error, Error>> {
        let (sid, upto, tag) = (tx.serial().map_err(Ok)?, tx.taken.upto(), tx.named());
        let written = tx.written.take();
        let copied = tx.copied.take();
        let mut held = tx.end();
        let begun = held.begun.take();
        let by = begun.as_ref().map(crate::mvcc::Begun::xid);
        let gate = self.stats.commit_gate(&self.rt);
        let committed = self.session.txns.commit_with(
            &self.pager,
            begun,
            upto,
            |ser| {
                self.map_committing(ser.ordered());
                self.admit_commit(ser, written)?;
                ser.precommit(sid).map_err(Error::from)
            },
            |ser| (self.session).end_serial(ser, &mut held, SerialEnd::Committed),
        );
        match committed {
            Ok(c) => {
                let changed = held.changed.take();
                drop(held);
                self.stats.committed(&self.rt, &changed);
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

//! The reads and writes of the ledger a sealer makes.

use crate::catalog::LedgerRead;
use crate::runtime::Runtime;
use adtb_store::daemon::Poke;

use super::{Broken, Database, Error, Txn};

impl<R: Runtime> Database<R> {
    /// Returns how many commits that inserted a descriptor were counted since the open.
    pub(crate) fn ledger_described(&self) -> u64 {
        self.structures
            .book()
            .map_or(0, crate::catalog::Ledger::described)
    }

    /// Keep `poke` for the next commit that inserts a descriptor as
    /// [`crate::catalog::Ledger::wait_past`] does. Returns whether it is kept, or the database
    /// holds no ledger.
    pub(crate) fn wait_described(&self, passed: u64, poke: Poke) -> bool {
        (self.structures.book()).is_none_or(|l| l.wait_past(&self.rt, passed, poke))
    }

    /// Returns what the snapshot of `tx`, with its own writes, sees of the ledger.
    ///
    /// Fail with `Corrupt` when a row does not read as the ledger writes it.
    pub(crate) fn ledger_seen(&self, tx: &Txn) -> Result<LedgerRead, Error> {
        let hold = (tx.held.hold.as_ref())
            .ok_or(Broken::CommitRow("a running transaction holds a snapshot"))?;
        let seen = self
            .structures
            .ledger_seen(&self.pager, &self.session.txns, hold, tx.xid);
        Ok(seen?)
    }

    /// Insert the descriptors and seals of `read` into the ledger as `tx`, as they are.
    pub(crate) fn write_ledger(&self, tx: &Txn, read: &LedgerRead) -> Result<(), Error> {
        let ledger =
            (self.structures.book()).ok_or(Broken::CommitRow("the database holds a ledger"))?;
        let x = tx
            .xid
            .ok_or(Broken::CommitRow("a transaction that writes has an id"))?;
        Ok(ledger.write(&self.pager, &self.session.txns, x, read)?)
    }

    /// Delete the descriptors and seals of `gone` from the ledger as `tx`.
    ///
    /// Fail with `Corrupt` when one is not what the snapshot of `tx` sees.
    pub(crate) fn remove_ledger(&self, tx: &Txn, gone: &LedgerRead) -> Result<(), Error> {
        let hold = (tx.held.hold.as_ref())
            .ok_or(Broken::CommitRow("a running transaction holds a snapshot"))?;
        let x = tx
            .xid
            .ok_or(Broken::CommitRow("a transaction that writes has an id"))?;
        let removed =
            (self.structures).ledger_remove(&self.pager, &self.session.txns, hold, x, gone);
        Ok(removed?)
    }
}

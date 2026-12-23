//! A deferrable read's wait for its snapshot to be safe, holding no worker.

use std::task::Waker;

use crate::mvcc::{Watch, Xid};
use crate::runtime::{Instant, Runtime};
use crate::write::{Deferral, Txn};

use super::super::{Engine, Entered, Error, TxnId};

/// A deferrable read until its snapshot is safe, and once it is.
pub(super) struct Deferring {
    pub(super) id: TxnId,
    pub(super) tx: Txn,
    pub(super) since: Instant,
    /// Whether the snapshot of `tx` is safe.
    pub(super) safe: bool,
    /// The transaction the waker is registered on.
    watched: Option<(Xid, Waker)>,
}

impl Deferring {
    pub(super) fn begin<R: Runtime>(e: &Entered<'_, R>, id: TxnId) -> Result<Deferring, Error> {
        let tx = (e.db.begin_deferrable()).map_err(|err| e.write_error(id, err))?;
        Ok(Deferring {
            id,
            since: tx.began(),
            tx,
            safe: false,
            watched: None,
        })
    }

    /// Decide its snapshot. Returns it safe, or waiting with `waker` registered on the writer it
    /// waits for.
    pub(super) fn poll<R: Runtime>(
        mut self,
        e: &Entered<'_, R>,
        waker: &Waker,
    ) -> Result<Deferring, Error> {
        self.watched = None;
        while !self.safe {
            match (e.db.defer(self.tx)).map_err(|err| e.write_error(self.id, err))? {
                Deferral::Safe(tx) => (self.tx, self.safe) = (tx, true),
                Deferral::Wait { tx, on } => {
                    self.tx = tx;
                    if e.db.watch_as_reader(on, waker) == Watch::Pending {
                        self.watched = Some((on, waker.clone()));
                        break;
                    }
                }
            }
        }
        Ok(self)
    }

    /// Withdraw its waker. Returns its transaction, still open.
    pub(super) fn withdrawn<R: Runtime>(self, e: &Engine<R>) -> (TxnId, Txn) {
        if let Some((on, waker)) = &self.watched {
            e.db.withdraw(None, *on, waker);
        }
        (self.id, self.tx)
    }
}

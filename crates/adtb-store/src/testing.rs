//! Observe a pager and a set of transactions for tests, reading memory only but where an
//! observation says otherwise.

use std::collections::{BTreeMap, BTreeSet};

use crate::mvcc::{Snapshot, Writers, Xid};
use crate::runtime::Runtime;
use crate::storage::Holder;
use crate::storage::{
    Damage, LogFinding, LoggedCommit, Lsn, PageError, Pager, Pid, Position, Quarantine,
};

/// The damage recorded and not cleared at one instant.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Records {
    pages: BTreeMap<Pid, Damage>,
    log: BTreeSet<LogFinding>,
    full: bool,
}

impl Records {
    /// Returns each recorded page with its damage.
    pub fn pages(&self) -> &BTreeMap<Pid, Damage> {
        &self.pages
    }

    /// Returns the stale blocks recovery found past the end of the log.
    pub fn log(&self) -> &BTreeSet<LogFinding> {
        &self.log
    }

    /// Returns whether the damage list ran out of room, so the whole file counts as damaged.
    pub fn full(&self) -> bool {
        self.full
    }
}

/// The observations of one pager.
#[derive(Debug)]
pub struct Probe<'a, R: Runtime> {
    pager: &'a Pager<R>,
}

impl<R: Runtime> Clone for Probe<'_, R> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<R: Runtime> Copy for Probe<'_, R> {}

impl<'a, R: Runtime> Probe<'a, R> {
    pub fn of(pager: &'a Pager<R>) -> Probe<'a, R> {
        Probe { pager }
    }

    /// Returns every object marked quarantined, in memory or in the file, or held for this open
    /// only.
    pub fn marks(self) -> BTreeSet<Quarantine> {
        self.pager.quarantined()
    }

    /// Returns whether `object` is quarantined, by its own mark or the database's.
    pub fn marked(self, object: Quarantine) -> bool {
        self.pager.is_quarantined(object)
    }

    /// Returns the pages refused this open, each with what is wrong with it.
    pub fn refusals(self) -> BTreeMap<Pid, Damage> {
        self.pager.damaged()
    }

    /// Returns every damage recorded and not cleared: the list's, the log's since and this
    /// open's, in one snapshot.
    pub fn records(self) -> Records {
        let r = self.pager.recorded();
        Records {
            pages: r.pages,
            log: r.log,
            full: r.full,
        }
    }

    /// Returns every commit record in the retained log with the stamps its batch logged before
    /// it, as [`Pager::logged_commit_records`] does.
    pub fn logged_commits(self) -> Vec<LoggedCommit> {
        self.pager.logged_commit_records()
    }

    /// Returns each safe snapshot marker in the retained log, in log order, after writing the
    /// log: the commit position it covers and its snapshot. Nothing when its segments cannot be
    /// listed or opened.
    ///
    /// Panic at a marker or a batch of the log that does not decode.
    pub fn safe_snapshots(self) -> Vec<(Position, Snapshot)> {
        self.pager.flush_log();
        self.pager
            .logged_safe_snapshots()
            .into_iter()
            .map(|(at, bytes)| {
                let snapshot = Snapshot::decode(&bytes).expect("a marker's snapshot decodes");
                (at, snapshot)
            })
            .collect()
    }

    /// Returns the LSN the next record appended takes.
    pub fn appended(self) -> Lsn {
        self.pager.appended()
    }

    /// Returns the LSN below which every record is durable.
    pub fn durable(self) -> Lsn {
        self.pager.durable()
    }

    /// Returns each dirty page with the LSN of the change that first dirtied it.
    pub fn dirty(self) -> BTreeMap<Pid, Lsn> {
        self.pager.dirty_pages()
    }

    /// Returns the bytes of `page` as a reader sees them, refusing it as any read does.
    pub fn page(self, page: Pid) -> Result<Vec<u8>, PageError> {
        Ok(self.pager.read(page)?.to_vec())
    }

    /// Returns whether a read or latch of `page` has met its refusal since the database opened.
    pub fn refusal_met(self, page: Pid) -> bool {
        self.pager.refusal_met(page)
    }

    /// Returns the objects the damage of `page` was mapped to, `None` while it is not mapped.
    pub fn mapped_to(self, page: Pid) -> Option<BTreeSet<Quarantine>> {
        self.pager.mapped_to(page)
    }

    /// Returns how many damaged pages this open has walked the objects for.
    pub fn walks(self) -> u64 {
        self.pager.walked()
    }
}

/// Returns the writers of a version `xmin` inserted and `xmax` deleted, none when `xmax` is 0.
pub fn writers(xmin: u64, xmax: u64) -> Writers {
    let inserted = Writers::inserted(Xid::from_raw(xmin));
    match xmax {
        0 => inserted,
        x => inserted.superseded_by(Xid::from_raw(x)),
    }
}

/// Returns no holder of any page, for a backup of a pager no catalog walks, which copies an
/// unreadable allocated page damaged.
pub fn held_by_nothing(_: Pid) -> Option<BTreeSet<Holder>> {
    Some(BTreeSet::new())
}

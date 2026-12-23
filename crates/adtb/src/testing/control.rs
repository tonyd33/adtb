use std::collections::BTreeSet;
use std::sync::Arc;

use crate::api::{DynRows, Error};
use crate::exec;
use crate::key::{Entry, Value};
use crate::mvcc::Xid;
use crate::runtime::Runtime;
use crate::write::{self, Found, HoldWait, VerifyScope};
use adtb_store::storage::{
    ArchiveStatus, BackupError, BackupRun, Envelope, Finding, Manifest, PageError, PageExclusive,
    Pid, Unread, Verification,
};
use adtb_store::storage::{Holder, Phase};
use adtb_sys::worker::OwnThread;

use super::{Failed, Object, Probe, Testing};

/// The vacuum lock, held until dropped.
#[derive(Debug)]
pub struct VacuumHold<'a, R: Runtime> {
    _hold: write::VacuumHold<'a, R>,
}

/// The exclusive latch of one page, held until dropped.
pub struct PageHold<'a, R: Runtime> {
    _latch: PageExclusive<'a, R>,
}

impl<R: Runtime> std::fmt::Debug for PageHold<'_, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PageHold")
    }
}

impl<'a, R: Runtime> Testing<'a, R> {
    /// Write the log, then every changed page.
    pub fn flush(self) {
        let pager = self.db.tested_pager();
        pager.flush_log();
        pager.flush_pages(usize::MAX);
    }

    /// Returns whether the allocation bitmap calls `page` free.
    pub fn is_free(self, page: Pid) -> Result<bool, PageError> {
        Probe::of(self.db.tested_pager()).is_free(page)
    }

    /// Returns every page the allocation bitmap calls allocated.
    pub fn allocated(self) -> Result<Vec<Pid>, PageError> {
        self.db.tested_pager().allocated()
    }

    /// Returns the pages of trees a swap replaced that no sweep has freed.
    pub fn retired(self) -> Vec<Pid> {
        self.db.tested_pager().retired()
    }

    /// Returns what holds `page` during `phase` as a mapping of its damage finds it, reading the
    /// pages of every structure the mapping walks, `None` when the walk is incomplete and found
    /// no holder.
    pub fn holders(self, page: Pid, phase: Phase) -> Option<BTreeSet<Holder>> {
        let w = self.db.tested_db();
        w.structures()
            .holders(
                self.db.tested_pager(),
                w.txns(),
                &BTreeSet::from([page]),
                phase,
            )
            .remove(&page)
            .flatten()
    }

    /// Returns each page held with no walk, with its holder: an allocation bitmap page, the damage
    /// list's page, the marks page or a page of the page LSN map, up to the end of the pages
    /// `verify` checks.
    pub fn unwalked(self) -> Vec<(Pid, Holder)> {
        let pager = self.db.tested_pager();
        (0..pager.pages_within())
            .map(Pid::from_raw)
            .filter_map(|p| Some((p, pager.held_unwalked(p)?)))
            .collect()
    }

    /// Returns what the mend pass of this process did, `None` until it has run: an open schedules
    /// one when the log shows the last process did not close the file.
    pub fn mended(self) -> Option<crate::verify::Mended> {
        self.db.mended()
    }

    /// Write the log.
    pub fn flush_log(self) {
        self.db.tested_pager().flush_log();
    }

    /// Write at most `max` changed pages whose changes are durable in the log. Returns how many
    /// it wrote.
    pub fn flush_pages(self, max: usize) -> usize {
        self.db.tested_pager().flush_pages(max)
    }

    /// Remove the log segments no recovery or archive needs. Returns how many it removed.
    pub fn recycle_log(self) -> usize {
        self.db.tested_pager().recycle_log()
    }

    /// Take a checkpoint.
    pub fn checkpoint(self) {
        self.db.tested_pager().checkpoint();
    }

    /// Returns the vacuum lock once no other holds it, holding off vacuum, the background
    /// worker's included, and every rebuild.
    pub fn hold_vacuum(self) -> VacuumHold<'a, R> {
        VacuumHold {
            _hold: self.db.tested_db().holding_off_vacuum(),
        }
    }

    /// Returns the exclusive latch of `page`, which every reader and writer of it waits on.
    pub fn hold_page(self, page: Pid) -> Result<PageHold<'a, R>, PageError> {
        Ok(PageHold {
            _latch: self.db.tested_pager().exclusive(page)?,
        })
    }

    /// Begin a transaction and abort it, writing nothing. Returns the id it took.
    pub fn take_xid(self) -> Result<Xid, Failed> {
        let (pager, txns) = (self.db.tested_pager(), self.db.tested_db().txns());
        let begun = txns.begin(pager).map_err(Failed::Txn)?;
        let x = begun.xid();
        txns.abort(pager, begun).map_err(Failed::Txn)?;
        Ok(x)
    }

    /// Call `hook` with each later step of the engine's work, on the thread that reaches it.
    pub fn on_step(self, hook: impl Fn(super::Step) + Send + Sync + 'static) {
        self.db.tested_db().set_step_hook(Arc::new(hook));
    }

    /// Run `hook` once on the calling thread, at its next refusal of a read through an index
    /// entry, before that looks at the slot the entry names.
    pub fn before_next_refusal(self, hook: impl FnOnce() + 'static) {
        crate::heap::before_next_refusal(hook);
    }

    /// Returns the log archive's status as its last pass left it, `None` with no archive set.
    pub fn archive_status(self) -> Option<ArchiveStatus> {
        self.db.archive_state()
    }

    /// Run `verify` over the whole database with the checks of the allocation bitmap, the heaps
    /// and the large values that hold only with no writer, holding off vacuum for the whole run.
    /// Returns the rows it wrote.
    ///
    /// Precondition: no other call runs on this database while it runs.
    pub fn verify_holding(self) -> Result<DynRows, Error> {
        self.db.verify_holding()
    }

    /// Returns what storage's check of the file's pages and the retained log finds.
    pub fn verify_pages(self) -> Verification {
        self.db.tested_pager().verify()
    }

    /// Back the database up to `target` under `envelope`, calling `visit` with each page as it
    /// is first read, as storage's page copy does.
    pub fn backup(
        self,
        target: &str,
        envelope: Envelope,
        visit: &mut dyn FnMut(Pid, &mut [u8]) -> bool,
    ) -> Result<Manifest, BackupError> {
        self.db.tested_pager().backup(
            &mut BackupRun {
                target,
                envelope,
                visit,
                name: &|q| format!("{q:?}"),
            },
            &|p| self.db.tested_db().holders(p),
        )
    }

    /// Returns what a check of `page` against the retained log finds, as storage reports it, or
    /// the page when the device failed to read it.
    pub fn check_page(self, page: Pid) -> Result<Vec<Finding>, PageError> {
        let pager = self.db.tested_pager();
        pager.check_page(page, &pager.read_log(true))
    }

    /// Returns what the background scrub's check of `page` finds, while writers run, or the read
    /// the device failed.
    pub fn scrub_page(self, page: Pid) -> Result<Vec<Found>, Unread> {
        let w = self.db.tested_db();
        w.scrub_page(page, &w.scrub_log())
    }

    /// Run the check of the indexes of the relation index `index` belongs to, at a snapshot
    /// taken before `began` is called, holding off vacuum across each index. Returns what it
    /// found.
    pub fn check_indexes(self, index: Object, began: impl FnOnce()) -> Result<Vec<Found>, Failed> {
        let w = self.db.tested_db();
        let Object::Index(id) = index else {
            return Err(Failed::Absent(index));
        };
        let rel = w.relation_of_index(id).ok_or(Failed::Absent(index))?;
        let snapshot = w
            .begin_verify(None, &write::Stop::parking(OwnThread::current()))
            .map_err(Failed::Write)?;
        began();
        let mut found = Vec::new();
        let scope = VerifyScope::Relation(rel);
        w.check_indexes(
            snapshot.txn(),
            scope,
            HoldWait::unbounded(OwnThread::current()),
            &mut found,
        )
        .map_err(Failed::Write)?;
        Ok(found)
    }

    /// Probe key index `index` from its relation's heaps, as a read of a relation whose key
    /// index is marked does, for the entries of key prefix `key`, at the snapshot of a run of
    /// `verify`, with a grant of `grant` bytes, the call cancelled when `cancelled` is set.
    pub fn probe_heaps(
        self,
        index: Object,
        key: &[Value],
        grant: usize,
        cancelled: bool,
    ) -> Result<Result<(), exec::Error>, Failed> {
        let w = self.db.tested_db();
        let Object::Index(id) = index else {
            return Err(Failed::NotKey(index));
        };
        let routes = w.key_routes(id).ok_or(Failed::NotKey(index))?;
        let snapshot = w
            .begin_verify(None, &write::Stop::parking(OwnThread::current()))
            .map_err(Failed::Write)?;
        let store = snapshot.store();
        let grant = exec::Budget::new(grant)
            .admit(grant)
            .expect("a budget admits its whole limit");
        let check = || {
            if cancelled {
                Err(exec::Error::Cancelled)
            } else {
                Ok(())
            }
        };
        let bounds = exec::ProbeBounds {
            grant: &grant,
            check: &check,
        };
        Ok(store.probe(id, key, &routes, bounds).map(drop))
    }

    /// Run the check a read makes of the version `entry` of `index` names in heap `heap`
    /// before it refuses the index as orphaned, the index's naming of `entry` read when the
    /// check asks.
    pub fn refuse_named(self, heap: Object, index: Object, entry: &Entry) -> Result<(), Failed> {
        let pager = self.db.tested_pager();
        let heap = self.heap_object(heap)?;
        let ix = self.index_object(index)?;
        let named = || Ok::<_, Failed>(ix.probe(pager, &entry.key)?.contains(entry));
        crate::heap::refuse_named(pager, (&heap, entry.tid), ix.tree().owner(), named)
    }
}

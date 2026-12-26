//! The one write transaction of the catalog: its id, its snapshot hold, the structures it makes,
//! its mark on the catalog root, and its commit or abandon.

use crate::faults;
use crate::mvcc::{self, Begun, Committed, Scope, Transactions};
use crate::runtime::Runtime;
use crate::write::RebuildTurn;
use adtb_store::storage::{Lsn, Pager, Pid, Release, Stamp};

use super::root::{self, Changing, Root};
use super::{Catalog, Error, Migrating, update_root};

/// A catalog transaction under way.
pub(super) struct Change<'a, R: Runtime> {
    begun: Begun,
    m: Migrating<'a, R>,
    mark: Mark,
}

/// The change a transaction recorded on the catalog root page, which an open after a crash
/// frees the pages of.
enum Mark {
    Unmarked,
    Began(root::Begun),
    /// A change the root recorded before the transaction began, which it ends as its own.
    Joined,
}

/// A committed catalog transaction whose mark is not yet ended.
#[must_use = "end it with `Catalog::end_landed`"]
pub(super) struct Landed<'a> {
    committed: Committed<'a>,
    mark: Mark,
}

impl<'a, R: Runtime> Change<'a, R> {
    /// Begin a transaction that reads the catalog at a snapshot holding `scope`.
    ///
    /// Fail as [`Transactions::begin`] and [`Transactions::take`] do, abandoning the
    /// transaction when the hold fails.
    pub(super) fn begin(
        pager: &'a Pager<R>,
        txns: &'a Transactions<R>,
        scope: Scope,
    ) -> Result<Change<'a, R>, Error> {
        let begun = txns.begin(pager)?;
        let hold = match txns.take(scope) {
            Ok(hold) => hold,
            Err(e) => {
                txns.abandon_failed(pager, begun)?;
                return Err(e.into());
            }
        };
        let m = Migrating {
            pager,
            txns,
            x: begun.xid(),
            hold,
            top: Default::default(),
        };
        Ok(Change {
            begun,
            m,
            mark: Mark::Unmarked,
        })
    }

    /// Record this transaction's schema change on the catalog root page `root`, or join the
    /// change it records, so an open after a crash frees every page the transaction allocated.
    ///
    /// Fail with the page's failure, abandoning the transaction.
    pub(super) fn mark(mut self, root: Pid) -> Result<Change<'a, R>, Error> {
        let kind = Changing::Schema(self.m.x);
        match root::begin_or_join(self.m.pager, root, kind) {
            Ok(Some(began)) => self.mark = Mark::Began(began),
            Ok(None) => self.mark = Mark::Joined,
            Err(e) => return Err(self.abandon(e.into())),
        }
        Ok(self)
    }

    /// Returns the writes of this transaction, read at its snapshot.
    pub(super) fn writes(&self) -> &Migrating<'a, R> {
        &self.m
    }

    /// Raise the root page's `next_heap` of `catalog` to `next_heap`, which the catalog this
    /// transaction builds holds, before it commits.
    pub(super) fn reserve(&self, catalog: &Catalog, next_heap: u32) -> Result<(), Error> {
        if next_heap > catalog.next_heap {
            update_root(self.m.pager, catalog.root, |r| {
                r.next_heap = r.next_heap.max(next_heap);
            })?;
        }
        Ok(())
    }

    /// Release the snapshot and commit. Returns the commit, its mark still recorded.
    ///
    /// Fail as [`Transactions::commit`] does, the transaction aborted and its mark kept.
    pub(super) fn commit(self) -> Result<Landed<'a>, Error> {
        let Change { begun, m, mark } = self;
        let (pager, txns) = (m.pager, m.txns);
        drop(m);
        let committed = txns.commit(pager, begun)?;
        Ok(Landed { committed, mark })
    }

    /// Name `version` in the change's commit record as the schema version it brings the database
    /// to.
    pub(super) fn migrating(&self, version: u64) {
        self.m.txns.migrating(&self.begun, version);
    }

    /// Release the snapshot and commit, changing the catalog root page `root` through `also`,
    /// removing the marks of `release`, and stamping each of `stamps` with the commit's position,
    /// in the log batch of the commit record. Returns the commit, its mark still recorded.
    ///
    /// Preconditions: the transaction drops each heap and index `release` names, or builds it
    /// again whole; it inserted the version each of `stamps` names, and no two lie on one page.
    ///
    /// Fail as [`Transactions::commit`] does, the transaction aborted, nothing stamped, its mark
    /// and every mark of `release` kept.
    pub(super) fn commit_naming(
        self,
        root: Pid,
        release: Option<Release>,
        stamps: &[Stamp],
        also: impl FnOnce(&mut Root),
    ) -> Result<Landed<'a>, Error> {
        let Change { begun, m, mark } = self;
        let (pager, txns) = (m.pager, m.txns);
        drop(m);
        let name = |p: &mut [u8]| {
            let mut named = Root::read(p);
            also(&mut named);
            named.write(p);
        };
        let pids: Vec<Pid> = std::iter::once(root)
            .chain(release.as_ref().map(Release::page))
            .collect();
        let change = |p: &mut [&mut [u8]]| {
            name(&mut *p[0]);
            if let Some(release) = &release {
                pager.release_on(release, &mut *p[1]);
            }
        };
        let committed = txns.commit_stamped(
            pager,
            begun,
            mvcc::CommitChanges {
                pids: &pids,
                stamps,
                change,
            },
            |_| Ok::<(), mvcc::Error>(()),
            |_| {},
        );
        match committed {
            Ok(committed) => Ok(Landed { committed, mark }),
            Err(Ok(e) | Err(e)) => {
                if let Some(release) = &release {
                    pager.unrelease(release);
                }
                Err(e.into())
            }
        }
    }

    /// Release the snapshot and commit, changing the page `pid` through `also` in the log batch
    /// of the commit record, as [`Transactions::commit_changing`] does.
    pub(super) fn commit_changing(
        self,
        pid: Pid,
        also: impl FnOnce(&mut [u8]),
    ) -> Result<Committed<'a>, Error> {
        let Change { begun, m, mark: _ } = self;
        let (pager, txns) = (m.pager, m.txns);
        drop(m);
        Ok(txns.commit_changing(pager, begun, pid, also)?)
    }

    /// Release the snapshot and abandon the transaction whole after its work failed with `e`,
    /// keeping any mark for the next open. Returns `e`, or the failure of the abort record in its
    /// place.
    pub(super) fn abandon(self, e: Error) -> Error {
        let Change { begun, m, mark: _ } = self;
        let (pager, txns) = (m.pager, m.txns);
        drop(m);
        match txns.abandon_failed(pager, begun) {
            Ok(()) => e,
            Err(unrecorded) => unrecorded.into(),
        }
    }

    /// Abandon the transaction whole after its work failed with `e`, then raise `next_heap` of
    /// `catalog` past every heap id it took, free every page no structure of `catalog` reaches,
    /// and end its mark. Returns `e`, or the failure of the abort record in its place.
    ///
    /// Postcondition: the mark stays on the root page when the raise or the free fails, and the
    /// next open frees what is left.
    pub(super) fn fail(self, catalog: &mut Catalog, e: Error) -> Error {
        let top = self.m.top.get();
        let Change { begun, m, mark } = self;
        let (pager, txns) = (m.pager, m.txns);
        drop(m);
        if let Err(unrecorded) = txns.abandon_failed(pager, begun) {
            return unrecorded.into();
        }
        if top > catalog.next_heap {
            if update_root(pager, catalog.root, |r| r.next_heap = top).is_err() {
                return e;
            }
            catalog.next_heap = top;
        }
        let ended = match mark {
            Mark::Unmarked => return e,
            Mark::Began(began) => Some(began),
            Mark::Joined => None,
        };
        let freed = match faults::injected(faults::Step::FreeLeaked) {
            Some(e) => Err(Error::from(e)),
            None => catalog.free_leaked(pager, txns),
        };
        if freed.is_ok_and(|f| f.released)
            && let Ok(lsn) = root::end_freed(pager, catalog.root, ended)
        {
            pager.wait_durable(lsn);
        }
        e
    }
}

impl Catalog {
    /// Mark the catalog as rebuilding indexes, so an open after a crash frees the pages no
    /// structure names. Returns the change begun, or `None`, marking nothing, when the root page
    /// records a change no transaction of `txns` runs, or another rebuild, which an open after a
    /// crash frees as well.
    ///
    /// Fail with [`Error::Refused`], marking nothing, when the root page records the schema
    /// change of a transaction `txns` runs.
    pub(crate) fn begin_reindexing<R: Runtime>(
        &self,
        _turn: &RebuildTurn<'_>,
        pager: &Pager<R>,
        txns: &Transactions<R>,
    ) -> Result<Option<root::Begun>, Error> {
        match root::begin(pager, self.root, Changing::Reindexing) {
            Ok(began) => Ok(Some(began)),
            Err(root::Unbegun::Kept(Changing::Schema(x))) if txns.running().contains(&x) => {
                Err(Error::Refused(vec![format!(
                    "the schema change of transaction {} is in progress",
                    x.get()
                )]))
            }
            Err(root::Unbegun::Kept(_)) => Ok(None),
            Err(root::Unbegun::Page(e)) => Err(e.into()),
        }
    }

    /// End the change [`Catalog::begin_reindexing`] began.
    ///
    /// Fail with [`Broken::ChangeMoved`], writing nothing, when the root page records another
    /// change in progress.
    pub(crate) fn end_reindexing<R: Runtime>(
        &self,
        _turn: &RebuildTurn<'_>,
        pager: &Pager<R>,
        began: root::Begun,
    ) -> Result<(), Error> {
        root::end(pager, began, |_| {})?;
        Ok(())
    }

    /// Mark the catalog whose root page is `root` as changing, before the write path allocates
    /// its page of generated counters, so an open after a crash frees that page until
    /// [`Catalog::name_sequences`] names it.
    ///
    /// Fail with [`root::Unbegun::Kept`], marking nothing, when the root page records a change in
    /// progress.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn naming_sequences<R: Runtime>(
        pager: &Pager<R>,
        root: Pid,
    ) -> Result<root::Begun, root::Unbegun> {
        root::begin(pager, root, Changing::NamingSequences)
    }

    /// Name `pid` as the write path's page of generated counters in the catalog whose root page
    /// is `root`, ending `naming` in the same write. With no `naming`, the change in progress
    /// stays for the next open to free. Returns once the naming is durable.
    ///
    /// Fail with [`Broken::ChangeMoved`], naming nothing, when the root page records another
    /// change in progress than `naming`.
    pub(crate) fn name_sequences<R: Runtime>(
        pager: &Pager<R>,
        root: Pid,
        pid: Pid,
        naming: Option<root::Begun>,
    ) -> Result<(), Error> {
        let lsn = match naming {
            Some(begun) => root::end(pager, begun, |r| r.sequences = pid)?,
            None => update_root(pager, root, |r| r.sequences = pid)?,
        };
        pager.wait_durable(lsn);
        Ok(())
    }

    /// Returns the page of the database's id counters. When the root page names none, allocate
    /// one, advance the counter of each relation whose single key field is generated by
    /// `sequence` past every key the relation holds, and name the page, durably. A change in
    /// progress the root page already records stays there for the next open to free.
    ///
    /// Precondition: no `write::Database` holds the page of id counters.
    pub(crate) fn counters<R: Runtime>(&mut self, pager: &Pager<R>) -> Result<Pid, Error> {
        if let Some(pid) = self.sequences() {
            return Ok(pid);
        }
        let naming = root::begin_or_join(pager, self.root, Changing::NamingSequences)?;
        let pid = self.counter_page(pager)?;
        Catalog::name_sequences(pager, self.root, pid, naming)?;
        self.sequences = pid;
        Ok(pid)
    }

    /// Allocate a page of id counters whose counter of each relation with a single key field
    /// generated by `sequence` is past every key the relation holds. Returns the page, named by
    /// nothing.
    pub(super) fn counter_page<R: Runtime>(&self, pager: &Pager<R>) -> Result<Pid, Error> {
        let ids = &self.schema().ids();
        let pid = crate::sequence::counter_page(pager, self.schema(), |r| {
            ids.key_id(r).map(|k| &self.indexes[&k].index)
        })?;
        Ok(pid)
    }

    /// Free every page a schema change `landed` left unreached and remove the mark of each heap
    /// and index no structure holds; then end its mark and wait until the end is durable. Leave
    /// the mark on the root for the next open when the free fails or a mark stays. Returns the
    /// LSN the log is durable past.
    #[track_caller]
    pub(super) fn end_landed<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        landed: Landed<'_>,
    ) -> Lsn {
        self.end_grown(pager, txns, landed, false)
    }

    /// End `landed` as [`Catalog::end_landed`] does, looking for no page and no mark when it
    /// kept every structure, as `grown` says, and no change before it left its mark.
    #[track_caller]
    pub(super) fn end_grown<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        landed: Landed<'_>,
        grown: bool,
    ) -> Lsn {
        let Landed { committed, mark } = landed;
        let ended = match mark {
            Mark::Unmarked => return committed.done(),
            Mark::Began(began) => Some(began),
            Mark::Joined => None,
        };
        let released = committed.then(faults::Step::FreeLeaked, || {
            if grown && ended.is_some() {
                return Ok(true);
            }
            self.free_leaked(pager, txns).map(|f| f.released)
        });
        if released != Some(true) {
            return committed.done();
        }
        let ended = committed.then(faults::Step::EndChange, || {
            root::end_freed(pager, self.root, ended)
        });
        if let Some(lsn) = ended {
            pager.wait_durable(lsn);
        }
        committed.done()
    }
}

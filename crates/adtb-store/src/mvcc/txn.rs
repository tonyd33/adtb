use super::vacuuming::{Busy, Holder, VacuumLock, Vacuuming};
use super::watermark::FirstHold;
use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, SystemTime};

use adtb_sys::fatal::{contain, reraise};
use adtb_sys::lock::{Lock, ReadGuard, RwLock};

use crate::btree;
use crate::daemon::Standstill;
use crate::faults::{self, Step};
use crate::runtime::Runtime;
use crate::storage::{Damage, Lsn, PageError, Pager, Pid, Position, Stamp};

use super::past::{Commit, Marker, Past};
use super::{
    CommitLog, Error, Holds, Label, Scope, Serializer, Snapshot, SnapshotId, Standing, Status,
    StatusError, Waits, Writers, Xid,
};

/// What a commit changes in the log batch of its commit record.
#[derive(Debug)]
pub struct CommitChanges<'a, F> {
    pub pids: &'a [Pid],
    /// The stamps it fills.
    pub stamps: &'a [Stamp],
    /// The change it makes to the pages `pids`, given in that order.
    pub change: F,
}

/// The number of ids one xid allocation record reserves.
pub(crate) const RESERVATION: u64 = 1024;

/// Returns the reservation that follows one ending at `reserved`, or `None` once ids are spent.
pub(crate) fn extend(reserved: Xid) -> Option<Xid> {
    (reserved.get() < u64::MAX).then(|| Xid::from_raw(reserved.get().saturating_add(RESERVATION)))
}

/// What `begin` does with `next`, the next id, in a reservation ending at `reserved`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Assign {
    Next,
    /// Reserve the ids below this one first.
    Reserve(Xid),
    /// Every id below the sentinels is spent; no sentinel is assigned, so `next` never overflows.
    Exhausted,
}

pub(crate) fn assign(next: Xid, reserved: Xid) -> Assign {
    if Xid::SENTINELS.iter().any(|s| next >= *s) {
        Assign::Exhausted
    } else if next == reserved {
        extend(reserved).map_or(Assign::Exhausted, Assign::Reserve)
    } else {
        Assign::Next
    }
}

impl State {
    /// Returns the least id running or unresolved with its end unrecorded, else the next id.
    fn resolved(&self, unresolved: &Unresolved) -> Xid {
        let first = self
            .running
            .first()
            .into_iter()
            .chain(unresolved.open.first());
        first.min().copied().unwrap_or(self.next)
    }
}

/// The ids out of the running ones whose end the commit log did not record when they ended.
#[derive(Debug, Default)]
struct Unresolved {
    /// Those whose end no record holds yet.
    open: BTreeSet<Xid>,
    /// Those whose abort was recorded after they ended, until the commit log is truncated past
    /// them.
    recorded: BTreeSet<Xid>,
}

impl Unresolved {
    fn contains(&self, x: Xid) -> bool {
        self.open.contains(&x) || self.recorded.contains(&x)
    }
}

/// A bound the commit log is next truncated below, with how many snapshots had been held and
/// markers pinned when it was set aside.
#[derive(Clone, Copy, Debug)]
struct SetAside {
    bound: Xid,
    held: u64,
    pinned: u64,
}

#[derive(Debug)]
struct State {
    next: Xid,
    running: BTreeSet<Xid>,
    holds: Holds,
    /// The LSN of the latest commit record, including retained commits recovered at open.
    last_commit: Option<Lsn>,
    /// The recorded time of the latest commit, in nanoseconds since the Unix epoch.
    last_time: u64,
    /// The log was durable below this LSN when the commit log was opened, every commit before
    /// the open among it.
    opened: Lsn,
    /// The time of each marker a read of the past reads at, with the number of reads at it.
    pins: BTreeMap<u64, usize>,
    /// The length of the retention window.
    window: Duration,
    /// The schema version the migration of each running transaction that applies one brings the
    /// database to.
    migrating: BTreeMap<Xid, u64>,
    /// The pins of markers taken so far, and the number of each one still held.
    pinned: (u64, BTreeSet<u64>),
    /// The bound set aside for truncation: it is due once none of the snapshots and pins from
    /// before it is held.
    truncating: Option<SetAside>,
    /// The looks at a bound set aside that found a snapshot or a pin from before it still held.
    deferred: u64,
}

/// What [`Transactions::truncate_swept`] left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Truncation {
    /// The truncation bound.
    bound: Xid,
    /// The first id at or past the bound that neither committed, runs nor is unresolved, when
    /// it is below the oldest running or unresolved id: an aborted id, which holds the bound
    /// until every heap is vacuumed past it.
    aborted: Option<Xid>,
}

impl Truncation {
    /// Returns the truncation bound.
    pub fn bound(&self) -> Xid {
        self.bound
    }

    /// Returns the aborted id holding the bound, if any.
    pub fn aborted(&self) -> Option<Xid> {
        self.aborted
    }
}

/// Why a read of the past is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PastError {
    /// The position is outside the retention window or after the reader's snapshot. `oldest` is
    /// the oldest position a read may name, if any.
    Unavailable { oldest: Option<Position> },
    /// A page of the record of the window is damaged.
    Damaged(btree::Error),
}

/// Returns `t` in nanoseconds since the Unix epoch.
fn nanos(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Returns the damage recorded of a page of `clog` that it does not settle.
fn recorded_damage<R: Runtime>(pager: &Pager<R>, clog: &CommitLog) -> Option<PageError> {
    let recorded = pager.recorded();
    clog.pages().into_iter().find_map(|pid| {
        let damage = *recorded.pages.get(&pid)?;
        let settled = matches!(damage, Damage::Settled { .. });
        (!settled).then_some(PageError { pid, damage })
    })
}

/// The transactions of one database: id assignment, the commit log, running transactions and
/// the snapshots that hold back reclamation. Any number of threads share it.
///
/// A status lookup takes only a shared hold on the commit log, which a commit or abort also
/// takes shared; a reservation of more ids and a truncation take it alone. Every other call
/// takes the lock over running transactions and snapshots, then, if it needs it, the commit log.
///
/// Once any commit log page fails verification the database is quarantined: from then on every
/// call that starts, ends or reads for a transaction fails with [`Error::Corrupt`], naming the
/// first page found damaged. The commit log stays readable through [`Transactions::commit_log`]
/// for verification and repair.
///
/// Every clone is a handle on one set of transactions.
#[derive(Debug)]
pub struct Transactions<R: Runtime>(Arc<Shared<R>>);

impl<R: Runtime> Clone for Transactions<R> {
    fn clone(&self) -> Self {
        Transactions(self.0.clone())
    }
}

impl<R: Runtime> std::ops::Deref for Transactions<R> {
    type Target = Shared<R>;

    fn deref(&self) -> &Shared<R> {
        &self.0
    }
}

/// The state every handle on one set of transactions shares.
#[derive(Debug)]
pub struct Shared<R: Runtime> {
    rt: R,
    pager: Pager<R>,
    clog: RwLock<CommitLog>,
    /// Taken by every commit, around its record and its publication.
    ser: Arc<Lock<Serializer>>,
    /// Holds every id from its begin until its end.
    waits: Waits<R>,
    state: Lock<State>,
    /// The ids out of the running ones whose abort the commit log did not record when they
    /// ended.
    unresolved: Lock<Unresolved>,
    /// The next id, as the state holds it: every id below it has begun.
    begun_below: AtomicU64,
    history: OnceLock<Past>,
    /// The first damage found keeping a marker; every read of the past fails with it after.
    lost: OnceLock<btree::Error>,
    /// The end of the log once the latest marker was kept, held while one is being kept.
    marked: Lock<Lsn>,
    /// The abort records that failed or were skipped on a panicking thread, of transactions
    /// dropped, of failed commits, and of transactions a call abandons when it fails or releases
    /// them open.
    unrecorded: AtomicUsize,
    vacuum: VacuumLock,
    standstill: Arc<Standstill>,
}

impl<R: Runtime> Transactions<R> {
    /// Fail as [`Transactions::begin`] refuses a transaction before taking an id: once closed,
    /// and with the damage of the commit log that refuses the database whole.
    pub fn admits(&self) -> Result<(), Error> {
        self.admit()
    }

    pub fn create(rt: R, pager: &Pager<R>) -> Result<Transactions<R>, PageError> {
        Ok(Transactions::over(rt, pager, CommitLog::create(pager)?))
    }

    /// Open the commit log rooted at `root` in a recovered pager.
    ///
    /// Postconditions:
    ///
    /// - Every id assigned before the crash reads as committed exactly when its status page or a
    ///   commit record of the retained log says so, and as aborted otherwise.
    /// - No id assigned before the crash is assigned again.
    /// - If a status page is damaged, or the retained log is too damaged to settle an id in
    ///   progress or does not prove the status of one on a status page that lost a write, the
    ///   database is quarantined.
    /// - A file with a damaged status page, a log that cannot settle an id in progress, the
    ///   database's mark or an unarmed read-in gate, or opened only to read, has nothing written,
    ///   and an id running at the crash still reads as in progress.
    ///
    /// Fail if the commit log's root or a directory page is damaged, or a status page cannot
    /// be read.
    pub fn open(rt: R, pager: &Pager<R>, root: Pid) -> Result<Transactions<R>, PageError> {
        let mut clog = CommitLog::load(pager, root)?;
        let damage = if pager.withholds() {
            clog.unresolved(pager).err()
        } else {
            clog.settle_unresolved(pager).err()
        };
        if let Some(e) = damage.filter(|e| e.damage == Damage::Unreadable) {
            return Err(e);
        }
        let damage = damage
            .or_else(|| recorded_damage(pager, &clog))
            .filter(|_| pager.unarmed().is_none());
        let txns = Transactions::over(rt, pager, clog);
        if let Some(e) = damage {
            pager.refuse_whole(e);
        }
        Ok(txns)
    }

    /// Returns the transactions layer of a file whose commit log cannot be read, refusing every
    /// transaction with the first damage the pager keeps, `e` when it keeps none.
    pub fn refusing(rt: R, pager: &Pager<R>, e: PageError) -> Transactions<R> {
        let txns = Transactions::over(rt, pager, CommitLog::unread(pager));
        pager.refuse_whole(e);
        txns
    }

    /// Returns whether `x` committed, by its ended status or by `logged`, the commit records of
    /// the retained log, as [`settles`] decides. Returns `None` when neither settles it.
    ///
    /// A commit log that reserves nothing, as an unread one, has only `logged` settle `x`. Fail
    /// with [`StatusError::Unreserved`] when `x` is not reserved by a log that reserves some id.
    pub(super) fn settled(
        &self,
        pager: &Pager<R>,
        logged: &BTreeSet<u64>,
        x: Xid,
    ) -> Result<Option<bool>, StatusError> {
        let clog = self.clog.read(&self.rt);
        let status = match clog.status(pager, x) {
            Ok(status) => Some(status),
            Err(StatusError::Page(_)) => None,
            Err(StatusError::Unreserved(_)) if clog.reserved() == Xid::FIRST => None,
            Err(e @ StatusError::Unreserved(_)) => return Err(e),
        };
        Ok(settles(status, logged.contains(&x.get())))
    }

    /// Take the database's vacuum lock for `holder`, starting
    /// [`Gate::VacuumHolder`](super::Gate::VacuumHolder) while no other can take it. The lock is
    /// free again once the returned [`Vacuuming`] drops, and the gate ends after.
    ///
    /// Fail while another holds it, setting a yielding holder's `asked` first.
    pub fn take_vacuum(&self, holder: Holder) -> Result<Vacuuming<'_, R>, Busy> {
        self.vacuum.take(&self.rt, &self.pager, self, holder)
    }

    /// Returns what holds off every daemon that may change the file.
    pub fn standstill(&self) -> &Arc<Standstill> {
        &self.standstill
    }

    fn over(rt: R, pager: &Pager<R>, clog: CommitLog) -> Transactions<R> {
        let state = State {
            next: clog.reserved(),
            running: BTreeSet::new(),
            holds: Holds::default(),
            last_commit: None,
            last_time: 0,
            opened: pager.durable(),
            pins: BTreeMap::new(),
            window: Duration::ZERO,
            migrating: BTreeMap::new(),
            pinned: (0, BTreeSet::new()),
            truncating: None,
            deferred: 0,
        };
        Transactions(Arc::new(Shared {
            waits: Waits::new(rt.clone()),
            rt,
            pager: pager.clone(),
            clog: RwLock::ranked(crate::ranks::COMMIT_LOG, clog),
            ser: Arc::new(Lock::ranked(
                crate::ranks::SERIALIZER,
                Serializer::default(),
            )),
            begun_below: AtomicU64::new(state.next.get()),
            state: Lock::ranked(crate::ranks::STATE, state),
            unresolved: Lock::ranked(crate::ranks::UNRESOLVED, Unresolved::default()),
            history: OnceLock::new(),
            lost: OnceLock::new(),
            marked: Lock::ranked(crate::ranks::MARKED, Lsn::MIN),
            unrecorded: AtomicUsize::new(0),
            vacuum: VacuumLock::new(),
            standstill: Arc::default(),
        }))
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn pager(&self) -> &Pager<R> {
        &self.pager
    }

    /// Returns the commit log, held shared until the guard drops.
    pub fn commit_log(&self) -> ReadGuard<'_, CommitLog> {
        self.clog.read(&self.rt)
    }

    /// Returns the serializer, whose lock every commit takes.
    pub fn serializer(&self) -> &Arc<Lock<Serializer>> {
        &self.ser
    }

    /// Returns the waits on running transactions: each id is started in them as it begins and
    /// ended as its end is recorded or kept unresolved.
    pub fn waits(&self) -> &Waits<R> {
        &self.waits
    }

    /// Returns an id above that of every transaction begun so far, read without a lock.
    pub fn begun_below(&self) -> Xid {
        Xid::from_raw(self.begun_below.load(Ordering::Acquire))
    }

    /// Returns the id the next transaction gets.
    pub fn next(&self) -> Xid {
        self.state.lock(&self.rt).next
    }

    /// Name `version` in the commit record of `begun` as the schema version its migration brings
    /// the database to.
    pub fn migrating(&self, begun: &Begun, version: u64) {
        self.state
            .lock(&self.rt)
            .migrating
            .insert(begun.xid, version);
    }

    pub fn running(&self) -> BTreeSet<Xid> {
        self.state.lock(&self.rt).running.clone()
    }

    /// Returns the least running id, else the next id: every id below it has committed, aborted
    /// or ended with its abort unrecorded.
    pub fn ended_below(&self) -> Xid {
        let st = self.state.lock(&self.rt);
        st.running.first().copied().unwrap_or(st.next)
    }

    /// Start a transaction, first reserving more ids and forcing the log when the reservation is
    /// spent. Returns the guard of its id, which is running until the guard is given to
    /// [`Transactions::commit`] or [`Transactions::abort`], or dropped.
    ///
    /// Errors:
    /// - [`Error::Exhausted`] once every id below [`Xid::SENTINELS`] is spent; snapshots and reads
    ///   go on.
    pub fn begin(&self, pager: &Pager<R>) -> Result<Begun, Error> {
        self.admit()?;
        let mut st = self.state.lock(&self.rt);
        let reserved = self.clog.read(&self.rt).reserved();
        match assign(st.next, reserved) {
            Assign::Next => {}
            Assign::Exhausted => return Err(Error::Exhausted),
            Assign::Reserve(upto) => {
                let reserved = self.clog.write(&self.rt).reserve(
                    pager,
                    upto,
                    st.resolved(&self.unresolved.lock(&self.rt)),
                );
                self.checked(reserved)?;
            }
        }
        let x = st.next;
        st.next = x.next();
        st.running.insert(x);
        self.begun_below.store(st.next.get(), Ordering::Release);
        drop(st);
        self.waits.started(x);
        let txns: Weak<dyn Release> = Arc::<Shared<R>>::downgrade(&self.0);
        Ok(Begun {
            xid: x,
            ended: false,
            txns,
        })
    }

    /// Commit the transaction of `begun` as [`Transactions::commit_with`] does, with nothing of
    /// its own to check or end in the serializer.
    pub fn commit(&self, pager: &Pager<R>, begun: Begun) -> Result<Committed<'_>, Error> {
        self.commit_with(pager, Some(begun), None, |_| Ok(()), |_| {})
            .map_err(either)
    }

    /// Commit the transaction of `begun` as [`Transactions::commit`] does, changing the page
    /// `pid` through `also` in the log batch of its commit record: the change is durable exactly
    /// when the commit is.
    ///
    /// Fail as [`Transactions::commit`] does, changing nothing. A damaged `pid` refuses the whole
    /// database, as a damaged status page does, and fails the commit with [`Error::Corrupt`].
    pub fn commit_changing(
        &self,
        pager: &Pager<R>,
        begun: Begun,
        pid: Pid,
        also: impl FnOnce(&mut [u8]),
    ) -> Result<Committed<'_>, Error> {
        self.commit_also(
            pager,
            Some(begun),
            None,
            |_| Ok(()),
            |_| {},
            CommitChanges {
                pids: &[pid],
                stamps: &[],
                change: |p: &mut [&mut [u8]]| also(&mut *p[0]),
            },
        )
        .map_err(either)
    }

    /// Commit a transaction: a writer by `begun`, a reader by `begun` of `None`, whose snapshot
    /// reads the commits up to `read`. Under the serializer's lock, run `check`, then record the
    /// writer's commit with its time when history is kept, publish its position, and run `then`.
    /// Out of the lock, return once the log is durable past the commit record and `read`, or,
    /// for a reader that read no commit, past the log's durable end.
    ///
    /// Fail with the failure of `check`, or with the commit's when the database is quarantined
    /// or the record of the window is damaged. The writer is then aborted: the failure is `Ok`
    /// with either once its abort is recorded, else `Err` with the abort record's failure, as
    /// [`Transactions::abort`] fails.
    ///
    /// Panic if `begun` did not begin in these transactions.
    pub fn commit_with<E: From<Error>>(
        &self,
        pager: &Pager<R>,
        begun: Option<Begun>,
        read: Option<Lsn>,
        check: impl FnOnce(&mut Serializer) -> Result<(), E>,
        then: impl FnOnce(&mut Serializer),
    ) -> Result<Committed<'_>, Result<E, E>> {
        self.commit_also(
            pager,
            begun,
            read,
            check,
            then,
            CommitChanges {
                pids: &[],
                stamps: &[],
                change: |_: &mut [&mut [u8]]| {},
            },
        )
    }

    /// Commit the writer of `begun` as [`Transactions::commit_with`] does, the stamps
    /// and the pages of `also` changed in the log batch of its commit record.
    ///
    /// Postconditions:
    /// - On success the commit record, every stamp and the change of `also` lie in one log
    ///   batch, and each stamp's field holds the epoch of the log and the LSN of the commit
    ///   record.
    /// - On failure nothing is stamped or changed and the transaction is aborted, as
    ///   `commit_with` fails.
    ///
    /// Panics:
    /// - A stamp's page does not hold, at its TID, a version the transaction inserted, or two
    ///   stamps lie on one page, or a stamp lies on a page of `pids`.
    pub fn commit_stamped<E: From<Error>>(
        &self,
        pager: &Pager<R>,
        begun: Begun,
        read: Option<Lsn>,
        also: CommitChanges<'_, impl FnOnce(&mut [&mut [u8]])>,
        check: impl FnOnce(&mut Serializer) -> Result<(), E>,
        then: impl FnOnce(&mut Serializer),
    ) -> Result<Committed<'_>, Result<E, E>> {
        self.commit_also(pager, Some(begun), read, check, then, also)
    }

    /// Commit as [`Transactions::commit_with`] does, a writer's commit record logged in one batch
    /// with the change `also` makes to its pages.
    fn commit_also<E: From<Error>>(
        &self,
        pager: &Pager<R>,
        begun: Option<Begun>,
        read: Option<Lsn>,
        check: impl FnOnce(&mut Serializer) -> Result<(), E>,
        then: impl FnOnce(&mut Serializer),
        also: CommitChanges<'_, impl FnOnce(&mut [&mut [u8]])>,
    ) -> Result<Committed<'_>, Result<E, E>> {
        let mut ser = self.ser.lock(&self.rt);
        let checked = check(&mut ser);
        let own = match begun {
            None => checked.map(|()| None).map_err(Ok)?,
            Some(b) => Some(self.commit_running(pager, self.end(b), checked, also)?),
        };
        then(&mut ser);
        drop(ser);
        if own.is_some() {
            pager.steps().at(crate::steps::Step::Logged);
        }
        if own.is_some() && self.history.get().is_some() {
            pager.flush_below(pager.appended());
        }
        let lsn = own.max(read).unwrap_or_else(|| pager.durable());
        pager.wait_durable(lsn);
        Ok(Committed {
            lsn,
            txns: PhantomData,
        })
    }

    /// End the running `x`: once `checked`, record its commit and publish it, else record its
    /// abort. Returns the LSN of its commit record.
    ///
    /// Fail with `Ok` with the failure of `checked` or of the commit record once the abort is
    /// recorded, else with `Err` with the abort record's, counted.
    fn commit_running<E: From<Error>>(
        &self,
        pager: &Pager<R>,
        x: Xid,
        checked: Result<(), E>,
        also: CommitChanges<'_, impl FnOnce(&mut [&mut [u8]])>,
    ) -> Result<Lsn, Result<E, E>> {
        let ended = self.conclude(
            x,
            |st| {
                let committed = checked.and_then(|()| {
                    self.admit()
                        .and_then(|()| self.record_commit(st, pager, x, also))
                        .map_err(E::from)
                });
                match committed {
                    Ok(lsn) => Ok(Ok(lsn)),
                    Err(e) => self.record_abort(pager, x).map(|_| Err(e)),
                }
            },
            |st, done| {
                if let Ok(lsn) = done {
                    self.publish(st, pager, x, *lsn);
                }
            },
        );
        match ended {
            Ok(done) => done.map_err(Ok),
            Err(unrecorded) => {
                self.count_unrecorded();
                Err(Err(E::from(unrecorded)))
            }
        }
    }

    /// Abort the transaction of `begun` after its work failed, as a failed commit is aborted:
    /// count a failed record. Returns the record's failure, for its caller to return in place of
    /// the work's.
    ///
    /// Panic if `begun` did not begin in these transactions.
    pub fn abandon_failed(&self, pager: &Pager<R>, begun: Begun) -> Result<(), Error> {
        let x = self.end(begun);
        self.abandon_running(pager, x)
    }

    /// Record the commit of `x` at a time no earlier than the latest commit's. Returns the LSN
    /// of its commit record.
    fn record_commit(
        &self,
        st: &mut State,
        pager: &Pager<R>,
        x: Xid,
        also: CommitChanges<'_, impl FnOnce(&mut [&mut [u8]])>,
    ) -> Result<Lsn, Error> {
        let migrated = st.migrating.get(&x).copied();
        let time = (nanos(self.rt.wall()) / 1000 * 1000).max(st.last_time);
        if let Some(past) = self.history.get() {
            past.record_commit(pager, x, time).map_err(Error::History)?;
        }
        let committed = (self.clog.read(&self.rt)).commit_at(pager, x, time, migrated, also);
        let lsn = self.checked(committed)?;
        st.last_commit = Some(lsn);
        st.last_time = time;
        Ok(lsn)
    }

    /// Abort the transaction of `begun`: take its id out of the running transactions, record it
    /// in the commit log and log its abort record.
    ///
    /// Fail when the record fails: the database is quarantined already, a commit log page fails
    /// verification, which quarantines it, the device fails to read one, or the pager is closed.
    /// The id is then no longer running and the commit log still says it is in progress.
    ///
    /// Panic if `begun` did not begin in these transactions.
    pub fn abort(&self, pager: &Pager<R>, begun: Begun) -> Result<Lsn, Error> {
        let x = self.end(begun);
        self.conclude(x, |_| self.record_abort(pager, x), |_, _| {})
    }

    /// Count a failed abort record of a transaction a call abandons when it fails or releases it
    /// open.
    pub fn count_unrecorded(&self) {
        self.0.count_unrecorded();
    }

    /// Returns the id of `begun`, ended so that dropping it aborts nothing.
    fn end(&self, mut begun: Begun) -> Xid {
        assert!(
            std::ptr::addr_eq(begun.txns.as_ptr(), Arc::as_ptr(&self.0)),
            "{:?} began in these transactions",
            begun.xid
        );
        begun.ended = true;
        begun.xid
    }

    /// Returns how many abort records failed or were skipped on a panicking thread, of
    /// transactions dropped, of failed commits, of transactions a call abandons when it fails
    /// or releases them open.
    #[cfg(any(test, feature = "testing"))]
    pub fn unrecorded_aborts(&self) -> usize {
        self.unrecorded.load(Ordering::Relaxed)
    }

    /// Returns the commit log status of `x` as [`Transactions::status`] does.
    #[cfg(any(test, feature = "testing"))]
    pub fn status_tested(&self, pager: &Pager<R>, x: Xid) -> Result<Status, StatusError> {
        self.status(pager, x)
    }

    /// Returns the commit log status of `x`.
    ///
    /// Fail with the first damage found once the database is quarantined, quarantining it when
    /// the status page of `x` fails verification, with the page's failure, quarantining nothing,
    /// when the device fails to read it, and with [`StatusError::Unreserved`] when `x` is not
    /// reserved.
    pub(super) fn status(&self, pager: &Pager<R>, x: Xid) -> Result<Status, StatusError> {
        if let Some(e) = self.quarantined() {
            return Err(StatusError::Page(e));
        }
        let found = self.clog.read(&self.rt).status(pager, x);
        match found {
            Err(StatusError::Page(e)) => {
                Err(StatusError::Page(self.refuse(e).unwrap_or_else(|e| e)))
            }
            found => found,
        }
    }

    /// Returns how this process counts `x`: as its status says, or, while the commit log says it
    /// is in progress, as running or as ended with its abort unrecorded. Takes no state lock: an
    /// id that has begun and is not kept unresolved counts as running until the commit log
    /// records its end.
    ///
    /// Fail as [`Transactions::status`] does.
    pub(super) fn standing(&self, pager: &Pager<R>, x: Xid) -> Result<Standing, StatusError> {
        let status = self.status(pager, x)?;
        if status != Status::InProgress {
            return Ok(status.into());
        }
        let begun = x.get() < self.begun_below.load(Ordering::Acquire);
        if begun && !self.unresolved.lock(&self.rt).contains(x) {
            return Ok(Standing::Running);
        }
        Ok(match self.status(pager, x)? {
            Status::InProgress => Standing::Unrecorded,
            status => status.into(),
        })
    }

    /// Returns the deleter of `w` when the commit log records it in progress and it runs in this
    /// process, whether or not the database is quarantined.
    ///
    /// Fail with the damage of the deleter's status page.
    pub fn running_deleter(&self, pager: &Pager<R>, w: &Writers) -> Result<Option<Xid>, PageError> {
        let Some(x) = w.deleter() else {
            return Ok(None);
        };
        let status = self.commit_log().status(pager, x);
        match status {
            Ok(Status::InProgress) => {
                Ok(self.state.lock(&self.rt).running.contains(&x).then_some(x))
            }
            Ok(Status::Committed | Status::Aborted) | Err(StatusError::Unreserved(_)) => Ok(None),
            Err(StatusError::Page(e)) => Err(e),
        }
    }

    /// Returns what the commit log records of `x`, whether or not the database is quarantined.
    #[cfg(any(test, feature = "testing"))]
    pub fn recorded(&self, pager: &Pager<R>, x: Xid) -> Result<Status, StatusError> {
        self.commit_log().status(pager, x)
    }

    /// Take a snapshot of the transactions now committed and hold back the heaps of `scope` for
    /// it until the returned [`Hold`] and every reader built from it drop.
    ///
    /// Errors:
    /// - The database is quarantined.
    pub fn take(&self, scope: Scope) -> Result<Hold, Error> {
        self.take_labelled(scope, Arc::default())
    }

    /// Take a snapshot as [`Transactions::take`] does, its holder named by `label`.
    ///
    /// Errors:
    /// - The database is quarantined.
    pub fn take_labelled(&self, scope: Scope, label: Arc<Label>) -> Result<Hold, Error> {
        self.admit()?;
        let mut st = self.state.lock(&self.rt);
        let in_progress: Vec<Xid> = st.running.iter().copied().collect();
        let xmin = in_progress.first().copied().unwrap_or(st.next);
        let snapshot = Snapshot::new(xmin, st.next, in_progress);
        let id = st
            .holds
            .hold(xmin, scope.clone(), self.pager.wall(), label.clone());
        let taken = Taken {
            upto: st.last_commit,
            opened: st.opened,
            time: st.last_time,
        };
        drop(st);
        let txns: Weak<dyn Release> = Arc::<Shared<R>>::downgrade(&self.0);
        Ok(Hold(Arc::new(Holding {
            id,
            label,
            scope,
            snapshot,
            taken,
            txns,
        })))
    }

    /// Returns whether the snapshot counts the writer `x` as committed, consulting the commit
    /// log only for an id below its `xmax` and not in progress.
    pub fn counts_committed(
        &self,
        pager: &Pager<R>,
        snapshot: &Snapshot,
        x: Xid,
    ) -> Result<bool, StatusError> {
        snapshot.counts_committed(x, |x| self.status(pager, x))
    }

    /// Log a safe snapshot marker for `snapshot`, which `taken` describes, covering every commit
    /// it reads. Returns the marker's LSN.
    ///
    /// Precondition: the serializer found the snapshot safe.
    pub fn log_safe_snapshot(&self, pager: &Pager<R>, taken: Taken, snapshot: &Snapshot) -> Lsn {
        let at = pager.position(taken.reached());
        let time = taken.time;
        let lsn = pager.log_safe_snapshot(at, &snapshot.encode());
        if self.history.get().is_some() {
            let marker = Marker {
                at,
                time,
                snapshot: snapshot.clone(),
            };
            self.record_marker(pager, &marker);
        }
        lsn
    }

    /// Publish the retained commit position of `xid`, which `st` holds as its latest commit at
    /// `lsn`, and a safe snapshot when no writer is running.
    fn publish(&self, st: &State, pager: &Pager<R>, xid: Xid, lsn: Lsn) {
        let Some(past) = self.history.get() else {
            return;
        };
        let at = pager.position(lsn);
        if let Err(e) = past.record_position(
            pager,
            Commit {
                xid,
                at,
                time: st.last_time,
            },
        ) {
            self.lost.get_or_init(|| e);
        }
        if st.window.is_zero() || !st.running.is_empty() {
            return;
        }
        // A snapshot with no running writers is safe from future serialization conflicts.
        let marker = Marker {
            at,
            time: st.last_time,
            snapshot: Snapshot::new(st.next, st.next, Vec::new()),
        };
        pager.log_safe_snapshot(marker.at, &marker.snapshot.encode());
        self.record_marker(pager, &marker);
    }

    fn record_marker(&self, pager: &Pager<R>, marker: &Marker) {
        let mut end = self.marked.lock(&self.rt);
        if let Err(e) = self
            .history
            .get()
            .expect("history is kept")
            .record_marker(pager, marker)
        {
            self.lost.get_or_init(|| e);
        }
        *end = pager.appended();
    }

    /// Returns the snapshot holding back `heap` that was taken first.
    pub fn first_hold(&self, heap: u32) -> Option<FirstHold> {
        self.state.lock(&self.rt).holds.first(heap)
    }

    /// Returns the label of each snapshot held.
    pub fn held_labels(&self) -> Vec<Arc<Label>> {
        self.state.lock(&self.rt).holds.labels()
    }

    /// Returns how many times a bound set aside for truncation was found still held back by a
    /// snapshot or a pin from before it.
    #[cfg(any(test, feature = "testing"))]
    pub fn truncation_deferrals(&self) -> u64 {
        self.state.lock(&self.rt).deferred
    }

    /// Returns the watermark of `heap`: the oldest snapshot xmin any snapshot or replica holding
    /// `heap` has, or the next id when none holds it.
    pub fn watermark(&self, heap: u32) -> Xid {
        let st = self.state.lock(&self.rt);
        st.holds.watermark(heap, st.next)
    }

    /// Truncate the commit log below `bound`, as [`Transactions::truncate_to`] does.
    #[cfg(test)]
    pub(crate) fn truncate(&self, pager: &Pager<R>, bound: Xid) -> Result<(), Error> {
        self.truncate_to(pager, bound)
    }

    /// Truncate the commit log below `bound`.
    ///
    /// Preconditions: those of [`CommitLog::truncate`].
    ///
    /// Panic if a transaction below `bound` is running or unresolved, or if `bound` is not
    /// assigned yet.
    fn truncate_to(&self, pager: &Pager<R>, bound: Xid) -> Result<(), Error> {
        self.admit()?;
        let st = self.state.lock(&self.rt);
        assert!(bound <= st.next, "{bound:?} is not assigned yet");
        assert!(
            st.running.first().is_none_or(|&r| r >= bound)
                && (self.unresolved.lock(&self.rt).open.first()).is_none_or(|&r| r >= bound),
            "a transaction below {bound:?} is running or unresolved"
        );
        let truncated = self.clog.write(&self.rt).truncate(pager, bound);
        self.checked(truncated)?;
        let mut unresolved = self.unresolved.lock(&self.rt);
        unresolved.recorded = unresolved.recorded.split_off(&bound);
        Ok(())
    }

    /// Record the abort of each id that ended unresolved, unless a fatal I/O failure has stopped
    /// the database. Stop at the first record that fails; that id and those after it stay
    /// unresolved, each counted once already, as it ended.
    fn record_unresolved(&self, pager: &Pager<R>) {
        if self.pager.stop().stopped().is_some() {
            return;
        }
        let st = self.state.lock(&self.rt);
        let open = self.unresolved.lock(&self.rt).open.clone();
        for x in open {
            if self.record_abort(pager, x).is_err() {
                break;
            }
            let mut unresolved = self.unresolved.lock(&self.rt);
            unresolved.open.remove(&x);
            unresolved.recorded.insert(x);
        }
        drop(st);
    }

    /// Truncate the commit log below the bound the call before set aside, once no snapshot held
    /// and no marker pinned at that call is held any more, then record the abort of each id that
    /// ended unresolved, as [`Transactions::record_unresolved`] does, then set aside the next
    /// bound unless one waits: the least of the oldest running id, the oldest id still
    /// unresolved, and the greater of `swept` and the first id at or past the bound that did not
    /// commit.
    ///
    /// Preconditions: no version of any heap names an aborted id, or one ended with its abort
    /// unrecorded, below `swept`, as its inserter or its deleter.
    ///
    /// Fail with [`Error::Corrupt`] once a commit log page fails verification, quarantining the
    /// database as every status lookup does.
    pub fn truncate_swept(&self, pager: &Pager<R>, swept: Xid) -> Result<Truncation, Error> {
        self.admit()?;
        let due = {
            let mut st = self.state.lock(&self.rt);
            let st = &mut *st;
            let held = |t: &SetAside| {
                st.holds.holds_any_of(t.held) || st.pinned.1.first().is_some_and(|&p| p < t.pinned)
            };
            match st.truncating {
                Some(t) if held(&t) => {
                    st.deferred += 1;
                    None
                }
                Some(SetAside { bound, .. }) => {
                    st.truncating = None;
                    Some(bound)
                }
                None => None,
            }
        };
        if let Some(bound) = due {
            self.truncate_to(pager, bound)?;
        }
        self.record_unresolved(pager);
        let (ended, issued, pinned) = {
            let st = self.state.lock(&self.rt);
            let ended = st.resolved(&self.unresolved.lock(&self.rt));
            (ended, st.holds.issued(), st.pinned.0)
        };
        let clog = self.clog.read(&self.rt);
        let bound = clog.bound();
        let committed = clog.committed_until(pager, ended);
        drop(clog);
        let committed = self.checked(committed)?;
        let next = ended.min(committed.max(swept));
        if next > bound {
            let mut st = self.state.lock(&self.rt);
            st.truncating.get_or_insert(SetAside {
                bound: next,
                held: issued,
                pinned,
            });
        }
        Ok(Truncation {
            bound,
            aborted: (committed < ended).then_some(committed),
        })
    }
    /// Keep history in `past` from now on, for a retention window of `window`: record the time
    /// of every commit and keep every safe snapshot marker logged.
    ///
    /// Postconditions: every commit from now on records a time no less than the latest `past`
    /// records, whatever the clock reads.
    ///
    /// Fail if a page of `past` is damaged.
    ///
    /// Panic if history is kept already.
    pub fn keep_history(
        &self,
        pager: &Pager<R>,
        past: Past,
        window: Duration,
    ) -> Result<(), Error> {
        let latest = past.latest_commit(pager).map_err(Error::History)?;
        let commits = past.commits(pager).map_err(Error::History)?;
        let mut st = self.state.lock(&self.rt);
        if st.last_commit.is_none() {
            st.last_commit = commits.last().map(|c| c.at.lsn);
        }
        st.last_time = st.last_time.max(latest);
        st.window = window;
        if self.history.set(past).is_err() {
            panic!("history is kept already");
        }
        Ok(())
    }

    /// Make the retention window `window` long from now on.
    pub fn set_window(&self, window: Duration) {
        self.state.lock(&self.rt).window = window;
    }

    /// Returns the record of the retention window, if history is kept.
    pub fn history(&self) -> Option<&Past> {
        self.history.get()
    }

    /// Returns the least commit time the retention window keeps now: the window's length before
    /// the latest of now and the latest commit, or the time of the oldest marker a read of the
    /// past reads at, whichever is less. Returns `None` if history is not kept.
    pub fn cutoff(&self) -> Option<u64> {
        self.history.get()?;
        let st = self.state.lock(&self.rt);
        Some(self.cutoff_in(&st))
    }

    fn cutoff_in(&self, st: &State) -> u64 {
        let now = nanos(self.rt.wall()).max(st.last_time);
        let window = u64::try_from(st.window.as_nanos()).unwrap_or(u64::MAX);
        let edge = now.saturating_sub(window);
        st.pins.keys().next().map_or(edge, |&p| p.min(edge))
    }

    /// Returns whether the retention window bounded by `cutoff` keeps the versions `xmax`
    /// deleted: `xmax` committed at or after `cutoff`. A record found malformed keeps them, and
    /// every read of the past fails after.
    pub fn retains(
        &self,
        pager: &Pager<R>,
        xmax: Xid,
        cutoff: Option<u64>,
    ) -> Result<bool, PageError> {
        let (Some(past), Some(cutoff)) = (self.history.get(), cutoff) else {
            return Ok(false);
        };
        match past.committed_at(pager, xmax) {
            Ok(t) => Ok(t.is_some_and(|t| t >= cutoff)),
            Err(btree::Error::Page(e)) => Err(e),
            Err(e) => {
                self.lost.get_or_init(|| e);
                Ok(true)
            }
        }
    }

    /// Returns the marker a read of the past at `at` reads, pinned so that what it sees stays
    /// until the pin drops: the latest marker at or before `at`, durable before it returns.
    ///
    /// Fail with [`PastError::Unavailable`] when `at` is after `upto` or no marker within the
    /// window is at or before it, and with [`PastError::Damaged`] when the record is damaged or
    /// a marker could not be kept.
    pub fn pin(&self, pager: &Pager<R>, at: Position, upto: Position) -> Result<Pinned, PastError> {
        let found = self.pin_with(pager, |past| {
            if at > upto {
                return Ok(None);
            }
            past.marker_at(pager, at)
        });
        found?.map_or_else(|| Err(self.unavailable(pager)), Ok)
    }

    /// Returns the marker a read of the past at `time` reads, pinned as [`Transactions::pin`]
    /// pins one: the latest marker whose time is at or before `time`.
    pub fn pin_time(
        &self,
        pager: &Pager<R>,
        time: SystemTime,
        upto: Position,
    ) -> Result<Pinned, PastError> {
        let found = self.pin_with(pager, |past| {
            let m = past.marker_by_time(pager, nanos(time))?;
            Ok(m.filter(|m| m.at <= upto))
        });
        found?.map_or_else(|| Err(self.unavailable(pager)), Ok)
    }

    fn pin_with(
        &self,
        pager: &Pager<R>,
        find: impl FnOnce(&Past) -> Result<Option<Marker>, btree::Error>,
    ) -> Result<Option<Pinned>, PastError> {
        let Some(past) = self.history.get() else {
            return Ok(None);
        };
        if let Some(e) = self.lost.get() {
            return Err(PastError::Damaged(*e));
        }
        let found = find(past).map_err(PastError::Damaged)?;
        if found.is_some() {
            let end = *self.marked.lock(&self.rt);
            pager.flush_below(end);
        }
        let mut st = self.state.lock(&self.rt);
        let Some(m) = found.filter(|m| m.time >= self.cutoff_in(&st)) else {
            return Ok(None);
        };
        *st.pins.entry(m.time).or_default() += 1;
        let seq = st.pinned.0;
        st.pinned.0 += 1;
        st.pinned.1.insert(seq);
        drop(st);
        let txns: Weak<dyn Release> = Arc::<Shared<R>>::downgrade(&self.0);
        Ok(Some(Pinned(Arc::new(Pinning {
            marker: m,
            seq,
            txns,
        }))))
    }

    fn unavailable(&self, pager: &Pager<R>) -> PastError {
        let Some(past) = self.history.get() else {
            return PastError::Unavailable { oldest: None };
        };
        let Some(cutoff) = self.cutoff() else {
            return PastError::Unavailable { oldest: None };
        };
        match past.markers(pager) {
            Ok(ms) => PastError::Unavailable {
                oldest: ms.iter().rev().find(|m| m.time >= cutoff).map(|m| m.at),
            },
            Err(e) => PastError::Damaged(e),
        }
    }
}

/// The latest commit a snapshot reads, as it stood when the snapshot was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Taken {
    upto: Option<Lsn>,
    opened: Lsn,
    time: u64,
}

impl Taken {
    /// Returns the LSN of the commit record of the latest commit the snapshot may read, or `None`
    /// when no commit position is known. A transaction reading at the snapshot is acknowledged
    /// only once the log is durable past this LSN.
    pub fn upto(self) -> Option<Lsn> {
        self.upto
    }

    /// Returns the LSN every commit the snapshot reads lies at or below, and every other commit
    /// above: that of the latest commit it reads, or of the log's durable end at the open when it
    /// knows of none.
    pub fn reached(self) -> Lsn {
        self.upto.unwrap_or(self.opened)
    }
}

impl<R: Runtime> Shared<R> {
    /// Returns the damage that quarantined the database, if any.
    fn quarantined(&self) -> Option<PageError> {
        self.pager.whole_cause()
    }

    fn admit(&self) -> Result<(), Error> {
        if self.pager.is_closed() {
            return Err(Error::Closed);
        }
        self.quarantined()
            .map_or(Ok(()), |e| Err(Error::Corrupt(e)))
    }

    /// Quarantine the database for `e`, keeping the first damage found. Returns the damage kept.
    ///
    /// Fail with `e`, refusing nothing, when the device failed to read its page.
    fn refuse(&self, e: PageError) -> Result<PageError, PageError> {
        if e.damage == Damage::Unreadable {
            return Err(e);
        }
        Ok(self.pager.refuse_whole(e))
    }

    fn checked<T>(&self, r: Result<T, PageError>) -> Result<T, Error> {
        r.map_err(|e| self.refuse(e).map_or_else(Error::Unread, Error::Corrupt))
    }

    /// End the running `x`: run `record` with the state locked, take `x` out of the running
    /// transactions, then run `then` on what `record` returned when it succeeded, else keep `x`
    /// unresolved. Once the state is unlocked, wake the waiters of `x`. Returns what `record`
    /// returned.
    ///
    /// Panic if `x` is not running. A panic in `record` leaves `x` running, except a fatal I/O
    /// failure: `x` then ends unresolved and the failure is raised again. Once `x` has left the
    /// running transactions, its waiters are woken on every exit, a raise in `then` included.
    fn conclude<T, E>(
        &self,
        x: Xid,
        record: impl FnOnce(&mut State) -> Result<T, E>,
        then: impl FnOnce(&State, &T),
    ) -> Result<T, E> {
        let mut wake = WakeOn {
            waits: &self.waits,
            x: None,
        };
        let mut st = self.state.lock(&self.rt);
        assert!(st.running.contains(&x), "{x:?} is not running");
        self.pager.steps().at(crate::steps::Step::Recording);
        let recorded = contain(AssertUnwindSafe(|| record(&mut st)));
        st.running.remove(&x);
        st.migrating.remove(&x);
        wake.x = Some(x);
        let recorded = match recorded {
            Ok(recorded) => recorded,
            Err(failure) => {
                self.unresolved.lock(&self.rt).open.insert(x);
                drop(st);
                reraise(failure);
            }
        };
        match &recorded {
            Ok(done) => then(&st, done),
            Err(_) => {
                self.unresolved.lock(&self.rt).open.insert(x);
            }
        }
        drop(st);
        recorded
    }

    /// Record the abort of `x` in the commit log once the database admits it.
    fn record_abort(&self, pager: &Pager<R>, x: Xid) -> Result<Lsn, Error> {
        self.admit()?;
        let aborted = self.clog.read(&self.rt).abort(pager, x);
        self.checked(aborted)
    }

    /// End the running `x` by its abort, counting a failed record. Returns the record's failure.
    fn abandon_running(&self, pager: &Pager<R>, x: Xid) -> Result<(), Error> {
        let aborted = self.conclude(x, |_| self.record_abort(pager, x), |_, _| {});
        if aborted.is_err() {
            self.count_unrecorded();
        }
        aborted.map(drop)
    }

    fn count_unrecorded(&self) {
        self.unrecorded.fetch_add(1, Ordering::Relaxed);
    }
}

trait Release: Send + Sync {
    fn release(&self, id: SnapshotId);

    /// Release a pin [`Transactions::pin`] took on `marker`.
    ///
    /// Panic if `marker` is not pinned.
    fn unpin(&self, marker: &Marker, seq: u64);

    /// Abort `x` best effort: take it out of the running transactions and, unless the thread is
    /// panicking or a fatal I/O failure has stopped the database, attempt its record.
    fn abandon(&self, x: Xid);
}

impl<R: Runtime> Release for Shared<R> {
    fn release(&self, id: SnapshotId) {
        self.state.lock(&self.rt).holds.release(id);
    }

    fn unpin(&self, marker: &Marker, seq: u64) {
        let mut st = self.state.lock(&self.rt);
        st.pinned.1.remove(&seq);
        let n = st
            .pins
            .get_mut(&marker.time)
            .unwrap_or_else(|| panic!("no read of the past holds the marker at {:?}", marker.at));
        *n -= 1;
        if *n == 0 {
            st.pins.remove(&marker.time);
        }
    }

    fn abandon(&self, x: Xid) {
        if !std::thread::panicking() && self.pager.stop().stopped().is_none() {
            self.abandon_running(&self.pager, x).ok();
        } else if self.conclude(x, |_| Err::<(), ()>(()), |_, ()| {}).is_err() {
            self.count_unrecorded();
        }
    }
}

/// Wake the waiters of the transaction it names, once set, when it drops.
struct WakeOn<'a, R: Runtime> {
    waits: &'a Waits<R>,
    x: Option<Xid>,
}

impl<R: Runtime> Drop for WakeOn<'_, R> {
    fn drop(&mut self) {
        if let Some(x) = self.x {
            self.waits.ended(x);
        }
    }
}

/// A running transaction's id, aborted best effort if it drops before
/// [`Transactions::commit`] or [`Transactions::abort`] takes it: its id always leaves the
/// running transactions, and the abort is recorded in the commit log unless the thread is
/// panicking, the pager is closed or a fatal I/O failure has stopped the database. An abort left unrecorded is counted, not returned.
///
/// Dropping it takes the lock over running transactions, then the commit log shared, then the
/// status page of its id as the pager logs the abort.
#[must_use = "dropping it aborts the transaction"]
pub struct Begun {
    xid: Xid,
    ended: bool,
    /// Empty once the transactions are gone, when nothing is left to abort.
    txns: Weak<dyn Release>,
}

impl Begun {
    pub fn xid(&self) -> Xid {
        self.xid
    }
}

impl std::fmt::Debug for Begun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Begun")
            .field("xid", &self.xid)
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

impl Drop for Begun {
    fn drop(&mut self) {
        if !self.ended
            && let Some(txns) = self.txns.upgrade()
        {
            txns.abandon(self.xid);
        }
    }
}

/// A snapshot's hold on the heaps of its scope, shared with every reader built from it and
/// released when the last of them drops.
pub struct Hold(Arc<Holding>);

struct Holding {
    id: SnapshotId,
    label: Arc<Label>,
    scope: Scope,
    snapshot: Snapshot,
    taken: Taken,
    /// Empty once the transactions are gone, when nothing is left to release.
    txns: Weak<dyn Release>,
}

impl Hold {
    /// Returns the latest commit the held snapshot reads.
    pub fn taken(&self) -> Taken {
        self.0.taken
    }

    pub fn label(&self) -> &Arc<Label> {
        &self.0.label
    }

    pub fn snapshot(&self) -> &Snapshot {
        &self.0.snapshot
    }

    /// Returns whether the snapshot holds back heap `heap`.
    pub fn covers(&self, heap: u32) -> bool {
        self.0.scope.covers(heap)
    }

    pub(super) fn share(&self) -> Hold {
        Hold(self.0.clone())
    }
}

impl std::fmt::Debug for Hold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hold")
            .field("id", &self.0.id)
            .field("scope", &self.0.scope)
            .field("taken", &self.0.taken)
            .finish_non_exhaustive()
    }
}

impl Drop for Holding {
    fn drop(&mut self) {
        if let Some(txns) = self.txns.upgrade() {
            txns.release(self.id);
        }
    }
}

/// A read of the past's hold on a safe snapshot marker, shared with every reader built from it:
/// what the marker's snapshot sees stays until the last of them drops.
pub struct Pinned(Arc<Pinning>);

struct Pinning {
    marker: Marker,
    /// The number of the pin among those taken since open.
    seq: u64,
    /// Empty once the transactions are gone, when nothing is left to release.
    txns: Weak<dyn Release>,
}

impl Pinned {
    pub fn marker(&self) -> &Marker {
        &self.0.marker
    }

    /// Returns whether the pin keeps what the marker's snapshot sees of heap `heap`. It keeps it
    /// of every heap.
    pub fn covers(&self, _heap: u32) -> bool {
        true
    }

    pub(super) fn share(&self) -> Pinned {
        Pinned(self.0.clone())
    }
}

impl std::fmt::Debug for Pinned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pinned")
            .field("marker", &self.0.marker)
            .finish_non_exhaustive()
    }
}

impl Drop for Pinning {
    fn drop(&mut self) {
        if let Some(txns) = self.txns.upgrade() {
            txns.unpin(&self.marker, self.seq);
        }
    }
}

/// A transaction's commit, durable: a crash from here on keeps it and every commit it read,
/// and its caller is told it succeeded. Only [`Transactions::commit_with`] makes one.
///
/// A step after the commit runs through [`Committed::then`], which hands back no error: a
/// failed step is left for the next open to finish, never returned to the caller.
#[derive(Debug)]
#[must_use = "a step after the commit runs through `then`, and `done` ends the change"]
pub struct Committed<'t> {
    lsn: Lsn,
    txns: PhantomData<&'t ()>,
}

impl Committed<'_> {
    /// Returns the LSN the log is durable past: a writer's commit record, else the latest commit
    /// the reader read or the log's durable end.
    pub fn lsn(&self) -> Lsn {
        self.lsn
    }

    /// End the change once every step after the commit ran. Returns [`Committed::lsn`].
    pub fn done(self) -> Lsn {
        self.lsn
    }

    /// Run `step` after the commit and drop its error. Returns its value, `None` when it failed.
    ///
    /// Precondition: the catalog root records the change in progress until a step that ran ends
    /// it, so the next open finishes what a failed step left.
    #[track_caller]
    pub fn then<T, E>(&self, step: Step, run: impl FnOnce() -> Result<T, E>) -> Option<T> {
        if faults::struck(step) {
            return None;
        }
        run().ok()
    }
}

/// Returns whether a transaction committed, given its status, `None` when no status page could
/// be read, and whether a commit record of the retained log names it. Returns `None` when neither
/// settles it: an in-progress status is the state of a writer nothing settled.
pub(super) fn settles(status: Option<Status>, logged: bool) -> Option<bool> {
    match status {
        Some(Status::Committed) => Some(true),
        Some(Status::Aborted) => Some(false),
        Some(Status::InProgress) | None => logged.then_some(true),
    }
}

/// Returns the value either arm of `r` holds.
fn either<E>(r: Result<E, E>) -> E {
    r.unwrap_or_else(|e| e)
}

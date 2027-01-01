//! The engine held open for one call.

use std::sync::Arc;

use adtb_store::daemon::Role;
use adtb_sys::gated::{Gated, GatedWeak};
use adtb_sys::lock::ReadGuard;
use adtb_sys::panics::Inside;
use adtb_sys::worker::OwnThread;

use crate::catalog::{self, VersionHash};
use crate::runtime::Runtime;
use crate::write::{self, Bounds, Local, OnWait, Txn, Waited};

use super::admitted::{Admitted, Allowed};
use super::door::Entrance;
use super::server::CommitBy;
use super::stated::Hashes;
use super::statements::Failure;
use super::stop::Stops;
use super::text::{DynRows, Prepared};
use super::{
    CallOptions, Committed, Engine, Error, OWNER_ROLE, Position, RejectReason, TxnId, cause,
};

/// An engine held open for one call, the call's mapping point. Dropping it ends the call: it
/// maps the damage recorded and not yet mapped, whatever the call returned.
///
/// Precondition: the dropping thread holds no page latch and not the serialization lock.
pub(super) struct Entered<'e, R: Runtime> {
    engine: &'e Engine<R>,
    mapping: write::Mapping<'e, R>,
    /// Set for a step of a worker, whose rows of the engine's own then wait for no rebuild.
    _rows: Option<write::OwnRowsHold<'e, R>>,
    /// Set for a call that is no step of a worker, which may wait.
    _runs: Option<write::RunsCall<'e, R>>,
    _open: ReadGuard<'e, bool>,
    _running: write::Underway,
    waited: Waited,
    /// Dropped last, so the mapping at the drop runs marked.
    inside: Option<Inside>,
}

/// The calls of the process that found their engine closed by a switch and ran on its successor.
#[cfg(test)]
pub(crate) static MOVED_TO_SUCCESSOR: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// The engine every handle on a database shares, reached only with the calling thread marked as
/// running engine code. A compaction's switch closes the engine and names the engine of the new
/// file its successor; a handle reaches the last successor.
#[derive(Debug)]
pub(super) struct Handle<R: Runtime>(Gated<Engine<R>>);

/// A weak [`Handle`], which upgrades while a handle on the database it was taken from lives.
#[derive(Debug)]
pub(super) struct WeakHandle<R: Runtime>(GatedWeak<Engine<R>>);

/// The engine a [`Handle`] reaches, the calling thread marked as running engine code while it is
/// borrowed.
pub(super) struct Live<'h, R: Runtime> {
    engine: &'h Engine<R>,
    inside: Inside,
}

impl<R: Runtime> Handle<R> {
    /// Returns the handle on `engine`, its background worker, log archiver and rebuild jobs
    /// started.
    pub(super) fn started(engine: Engine<R>) -> Handle<R> {
        Handle::starting(engine, true)
    }

    /// Returns the handle on `engine` as [`Handle::started`] does, its background worker started
    /// only when `background`.
    pub(super) fn starting(engine: Engine<R>, background: bool) -> Handle<R> {
        let handle = Handle(Gated::new(engine));
        let (engine, _inside) = handle.0.enter().detach();
        *engine.reindexing.me.lock(&engine.rt) = handle.own();
        if background {
            engine.background.start(handle.own());
        }
        engine.reaper.start(handle.own());
        engine.windows.serve(handle.own());
        if let Some(a) = &engine.archiver
            && engine.options.starts(Role::Archive)
        {
            a.start();
        }
        handle
    }

    /// Returns the engine that serves calls: this handle's, or its last successor.
    pub(super) fn enter(&self) -> Live<'_, R> {
        let (mut engine, mut inside) = self.0.enter().detach();
        while let Some(next) = engine.successor() {
            (engine, inside) = next.0.enter().detach();
        }
        Live { engine, inside }
    }

    /// Returns a weak handle on this handle's own engine, which reaches no successor.
    pub(super) fn own(&self) -> GatedWeak<Engine<R>> {
        self.0.downgrade()
    }

    pub(super) fn downgrade(&self) -> WeakHandle<R> {
        WeakHandle(self.0.downgrade())
    }

    /// Returns whether `self` and `other` are handles on one database.
    #[cfg(any(test, feature = "testing"))]
    pub(super) fn ptr_eq(&self, other: &Handle<R>) -> bool {
        self.0.ptr_eq(&other.0)
    }

    /// Returns the engine held open for one call by `open`, `engine.enter` or a kin of it, on the
    /// engine that serves calls, again on its successor when a switch closed it meanwhile.
    fn opened<'h, T>(
        &'h self,
        mut open: impl FnMut(&'h Engine<R>) -> Result<T, Error>,
    ) -> Result<(T, Inside), Error> {
        loop {
            let (engine, inside) = self.enter().detach();
            match open(engine) {
                Err(_) if engine.successor().is_some() => {
                    #[cfg(test)]
                    MOVED_TO_SUCCESSOR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Err(_) if let Some(lost) = engine.lost() => {
                    return Err(Error::storage(cause::Failure::Lost(lost.to_owned())));
                }
                done => return done.map(|t| (t, inside)),
            }
        }
    }
}

impl<R: Runtime> Clone for Handle<R> {
    fn clone(&self) -> Self {
        Handle(self.0.clone())
    }
}

impl<R: Runtime> WeakHandle<R> {
    /// Returns a handle that upgrades to nothing.
    #[cfg(test)]
    pub(super) fn new() -> WeakHandle<R> {
        WeakHandle(GatedWeak::new())
    }

    pub(super) fn upgrade(&self) -> Option<Handle<R>> {
        self.0.upgrade().map(Handle)
    }

    /// Returns whether `self` and `other` are handles on one database.
    pub(super) fn ptr_eq(&self, other: &WeakHandle<R>) -> bool {
        self.0.ptr_eq(&other.0)
    }

    /// Returns whether `self` is a handle on the database of `handle`.
    pub(super) fn is(&self, handle: &Handle<R>) -> bool {
        self.0.is(&handle.0)
    }
}

impl<R: Runtime> Clone for WeakHandle<R> {
    fn clone(&self) -> Self {
        WeakHandle(self.0.clone())
    }
}

impl<'h, R: Runtime> Live<'h, R> {
    /// Returns the engine for the whole borrow of its handle, with the mark that keeps the
    /// calling thread marked.
    ///
    /// Precondition: the caller keeps the mark for as long as it uses the engine.
    pub(super) fn detach(self) -> (&'h Engine<R>, Inside) {
        (self.engine, self.inside)
    }
}

impl<R: Runtime> std::ops::Deref for Live<'_, R> {
    type Target = Engine<R>;

    fn deref(&self) -> &Engine<R> {
        self.engine
    }
}

/// How soon work on a worker looks again whether the engine lets it in.
pub(super) const RETRY: std::time::Duration = std::time::Duration::from_millis(5);

/// Open a call on the engine of a [`Handle`].
pub(super) trait Enters<R: Runtime> {
    /// Returns the engine held open for one call, the calling thread marked as running engine
    /// code until it drops, or refuses a call of a closed database.
    ///
    /// On the program's own thread, outside every call, wait while a switch waits for its moment
    /// and switches.
    fn call(&self) -> Result<Entered<'_, R>, Error> {
        self.call_until(&Stops::default())
    }

    /// Returns the engine held open as [`Enters::call`] does, failing with what `stops` the call
    /// while it waits.
    fn call_until(&self, stops: &Stops<'_>) -> Result<Entered<'_, R>, Error>;

    /// Returns the engine held open as [`Enters::call`] does, for a call within an open
    /// transaction or the row of the audit of a call that ended: it waits for no switch before
    /// the switch has its moment.
    fn within(&self) -> Result<Entered<'_, R>, Error> {
        self.within_until(&Stops::default())
    }

    /// Returns the engine held open as [`Enters::within`] does, failing with what `stops` the call
    /// while it waits.
    fn within_until(&self, stops: &Stops<'_>) -> Result<Entered<'_, R>, Error>;

    /// Returns the engine held open for one call as [`Enters::call`] does, for a thread that runs
    /// no caller's code: fail the call of a stopped database with its storage failure instead of
    /// raising it.
    fn serve(&self) -> Result<Entered<'_, R>, Error>;

    /// Returns the engine held open for one step of a call or a connection on a worker as
    /// [`Enters::serve`] does, `None`, to look again after [`RETRY`] with the same `entrance`,
    /// while a switch holds back what comes by it or an offline rebuild holds writes to a
    /// relation any such step may write.
    ///
    /// Postcondition: until it drops, no call within the step waits for a switch, nor its write of
    /// such a relation for a rebuild.
    fn step(&self, entrance: &mut Entrance<R>) -> Result<Option<Entered<'_, R>>, Error>;

    /// Returns the engine held open for one call as [`Enters::serve`] does, `None` when it is
    /// closed, closing or stopped.
    fn try_serve(&self) -> Option<Entered<'_, R>>;
}

impl<R: Runtime> Enters<R> for Handle<R> {
    fn call_until(&self, stops: &Stops<'_>) -> Result<Entered<'_, R>, Error> {
        let mut entrance = Entrance::beginning();
        let (mut entered, inside) = self.opened(|engine| engine.enter_by(&mut entrance, stops))?;
        entered.inside = Some(inside);
        Ok(entered)
    }

    fn within_until(&self, stops: &Stops<'_>) -> Result<Entered<'_, R>, Error> {
        let (mut entered, inside) =
            self.opened(|engine| engine.enter_by(&mut Entrance::within(), stops))?;
        entered.inside = Some(inside);
        Ok(entered)
    }

    fn serve(&self) -> Result<Entered<'_, R>, Error> {
        let (mut entered, inside) = self.opened(|engine| match engine.failed_storage() {
            Some(failed) => Err(failed),
            None => engine.held(&mut Entrance::within(), &Stops::default()),
        })?;
        entered.inside = Some(inside);
        Ok(entered)
    }

    fn step(&self, entrance: &mut Entrance<R>) -> Result<Option<Entered<'_, R>>, Error> {
        let (entered, inside) = self.opened(|engine| match engine.failed_storage() {
            Some(failed) => Err(failed),
            None => engine.stepped(entrance),
        })?;
        Ok(entered.map(|mut entered| {
            entered.inside = Some(inside);
            entered
        }))
    }

    fn try_serve(&self) -> Option<Entered<'_, R>> {
        let (entered, inside) = self
            .opened(|engine| {
                if engine.failed_storage().is_some() {
                    return Ok(None);
                }
                engine.try_held().map_or_else(
                    || match engine.successor() {
                        Some(_) => Err(Error::closed()),
                        None => Ok(None),
                    },
                    |e| Ok(Some(e)),
                )
            })
            .ok()?;
        let mut entered = entered?;
        entered.inside = Some(inside);
        Some(entered)
    }
}

impl<R: Runtime> std::ops::Deref for Entered<'_, R> {
    type Target = Engine<R>;

    fn deref(&self) -> &Engine<R> {
        self.engine
    }
}

/// Returns the stored hashes `hash` of the database `db`, a call whose read of them fails
/// failing as a call that meets the failure writing catalog rows.
pub(super) fn call_hashes<R: Runtime>(
    hash: VersionHash,
    db: Arc<write::Database<R>>,
    schema: Arc<adtb_lang::schema::Committed>,
) -> Hashes {
    Hashes::new(hash, move |e| {
        Error::of_write(&db, &schema, TxnId::NONE, db.mapping().fail(e.into()))
    })
}

impl<R: Runtime> Engine<R> {
    /// Returns the engine held open for one call, or refuses a call of a closed database. Raise
    /// the fatal I/O failure that stopped the database again once one has; while the thread
    /// unwinds, refuse the call as of a closed database instead. It waits for no switch before the
    /// switch has its moment.
    pub(super) fn enter(&self) -> Result<Entered<'_, R>, Error> {
        self.enter_by(&mut Entrance::within(), &Stops::default())
    }

    /// Returns the engine held open as [`Engine::enter`] does, for a call that comes by `entrance`
    /// and waits until `stops` stops it.
    pub(super) fn enter_by(
        &self,
        entrance: &mut Entrance<R>,
        stops: &Stops<'_>,
    ) -> Result<Entered<'_, R>, Error> {
        if self.stopped() {
            return Err(Error::closed());
        }
        self.held(entrance, stops)
    }

    /// Returns the engine held open for one call that comes by `entrance`, or refuses a call of a
    /// closed database and one on the thread that holds the open gate alone. A call waits at the
    /// door, and while a switch runs, until `stops` stops it; on a worker, which enters by
    /// [`Enters::step`] first, it is refused instead. One made within work of this database never
    /// waits at the door, on whatever thread of that work.
    fn held(&self, entrance: &mut Entrance<R>, stops: &Stops<'_>) -> Result<Entered<'_, R>, Error> {
        (self.db.outside_own_gate()).map_err(|e| self.refused_call(e))?;
        if OwnThread::here().is_none() {
            return self.try_held().ok_or_else(Error::closed);
        }
        let mut within = Entrance::within();
        let entrance = if self.db.within_own_work() {
            &mut within
        } else {
            entrance
        };
        let mut stop = None;
        loop {
            if entrance.passes(&self.door)
                && let Some(open) = self.open.try_read()
            {
                if !*open {
                    return Err(Error::closed());
                }
                entrance.entered();
                return Ok(self.entered(open, None, stops.waited.clone()));
            }
            let stop = stop.get_or_insert_with(|| stops.waiting(&self.rt));
            let paused = self.db.pause_past_close(stop, "a switch to end");
            paused.map_err(|e| self.refused_call(e))?;
        }
    }

    /// Returns the engine held open as [`Enters::step`] does.
    pub(super) fn stepped(
        &self,
        entrance: &mut Entrance<R>,
    ) -> Result<Option<Entered<'_, R>>, Error> {
        if !entrance.passes(&self.door) || self.door.holds_steps() {
            return Ok(None);
        }
        let Some(rows) = self.db.hold_own_rows(write::OwnRows::Step) else {
            // A rebuild lasts longer than a switch may wait for what the door lets in.
            entrance.entered();
            return Ok(None);
        };
        match self.open.try_read() {
            Some(open) if *open => {
                entrance.entered();
                Ok(Some(self.entered(open, Some(rows), Waited::here())))
            }
            Some(_) => Err(Error::closed()),
            None => Ok(None),
        }
    }

    fn entered<'e>(
        &'e self,
        open: ReadGuard<'e, bool>,
        rows: Option<write::OwnRowsHold<'e, R>>,
        waited: Waited,
    ) -> Entered<'e, R> {
        Entered {
            engine: self,
            mapping: self.db.mapping(),
            _runs: match &rows {
                Some(_) => None,
                None => self.db.runs_call(),
            },
            _rows: rows,
            _open: open,
            _running: self.db.running_call(),
            waited,
            inside: None,
        }
    }

    /// Returns the failure of every call but `verify` and `dump` on a database quarantined
    /// whole, mapping no damage. `None` while the database is not quarantined whole.
    pub(super) fn refused_whole(&self) -> Option<Error> {
        let refused = self.db.refused_whole()?;
        Some(Error::of_write(
            &self.db,
            self.schema(),
            TxnId::NONE,
            refused,
        ))
    }

    /// Returns the engine held open for one call, `None` when it is closed or closing.
    fn try_held(&self) -> Option<Entered<'_, R>> {
        let open = self.open.try_read()?;
        (*open).then(|| self.entered(open, None, Waited::here()))
    }

    /// Abandon `tx`, the transaction `id` past a limit with `cause`, held open as a call is,
    /// mapping the damage its abort record meets. Returns `cause` once the abort is recorded,
    /// else the record's failure, or `tx` back when the engine is closed or closing.
    pub(super) fn abandon_expired(
        &self,
        id: TxnId,
        tx: Box<Txn>,
        cause: Error,
    ) -> Result<Result<Error, Error>, Box<Txn>> {
        match self.try_held() {
            Some(e) => Ok(e.abandon(id, *tx, || cause)),
            None => Err(tx),
        }
    }

    /// Raise the fatal I/O failure that stopped the database again, unless the thread unwinds.
    /// Returns whether one has stopped it.
    fn stopped(&self) -> bool {
        let stop = self.pager.stop();
        if !std::thread::panicking() {
            stop.check();
        }
        stop.stopped().is_some()
    }

    /// Returns the client error of `refused`, the refusal of a call before it starts.
    pub(super) fn refused_call(&self, refused: write::Error) -> Error {
        Error::of_write(
            &self.db,
            self.schema(),
            TxnId::NONE,
            self.db.mapping().fail(refused),
        )
    }

    /// Returns the fatal I/O failure that stopped the database as a call's storage failure,
    /// `None` while none has.
    pub(super) fn failed_storage(&self) -> Option<Error> {
        let failure = self.pager.stop().stopped()?;
        Some(Error::stopped(failure))
    }
}

impl<R: Runtime> Entered<'_, R> {
    /// Returns how long the call has waited, for a wait of it that no deadline or token stops.
    pub(super) fn waited(&self) -> Waited {
        self.waited.clone()
    }

    /// Returns the call's mapping point.
    pub(super) fn mapping(&self) -> &write::Mapping<'_, R> {
        &self.mapping
    }

    /// Returns the failure of every call but `verify` and `dump` on a database quarantined whole.
    pub(super) fn refusal(&self) -> Option<Error> {
        let refused = self.db.admit_database().err()?;
        Some(self.write_error(TxnId::NONE, refused))
    }

    /// Returns the client error of `e`, met writing catalog rows in transaction `txn`.
    pub(super) fn catalog_error(&self, txn: TxnId, e: catalog::Error) -> Error {
        self.write_error(txn, e.into())
    }

    /// Begin read-write transaction `id` of the program's calls in process.
    pub(super) fn begin(&self, id: TxnId) -> Result<Txn, Error> {
        let tx = self.db.begin().map_err(|e| self.write_error(id, e))?;
        self.db.tag(&tx, id.get(), self.process.id(), false);
        Ok(tx)
    }

    /// Begin read-only transaction `id` of the program's calls in process.
    pub(super) fn begin_read(&self, id: TxnId) -> Result<Txn, Error> {
        self.named_read(id, self.db.begin_read())
    }

    /// Begin deferrable read-only transaction `id` as [`Entered::begin_read`] does, parking the
    /// thread as [`write::Database::begin_safe`] does.
    pub(super) fn begin_safe(&self, id: TxnId, stop: &write::Stop) -> Result<Txn, Error> {
        self.named_read(id, self.db.begin_safe(stop))
    }

    fn named_read(&self, id: TxnId, tx: Result<Txn, write::Error>) -> Result<Txn, Error> {
        let tx = tx.map_err(|e| self.write_error(id, e))?;
        self.db.tag(&tx, id.get(), self.process.id(), false);
        Ok(tx)
    }

    pub(super) fn abort(&self, id: TxnId, tx: Txn) -> Result<(), Error> {
        self.db.abort(tx).map_err(|e| self.write_error(id, e))
    }

    /// Returns the run of `verify` that `p` is, when `p` is nothing else and the commit log's
    /// damage refuses every transaction, waiting as `waiting` says.
    pub(super) fn verify_without_transaction(
        &self,
        p: &Prepared,
        waiting: write::HoldWait<'_>,
    ) -> Option<Result<DynRows, write::Error>> {
        self.pager.whole_cause()?;
        let ([], [c]) = (p.items(), p.commands()) else {
            return None;
        };
        let adtb_lang::check::Command::Verify(rel) = c.command else {
            return None;
        };
        let _running = self.db.running("verify");
        Some(self.verified(p.schema(), rel, waiting, None))
    }

    /// Run `allowed` in `tx`, the transaction `id`, bounded by `bounds`, and commit it, or abort it on
    /// any failure. Returns the rows of each item that yields a result and the commit position.
    pub(super) fn run(
        &self,
        id: TxnId,
        tx: Txn,
        allowed: Allowed<'_>,
        bounds: Bounds,
        own: OwnThread,
    ) -> Result<(Vec<DynRows>, Position), Failure> {
        let p = allowed.admitted.prepared();
        let (cancel, deadline) = (bounds.cancel.clone(), bounds.deadline.clone());
        let grant = bounds.grant.clone();
        let past_commands = |error| Failure {
            error,
            ends: true,
            commanded: !p.commands().is_empty(),
        };
        let rows = self
            .statements(id, &tx, allowed, &mut Local::default(), bounds, own)
            .and_then(|rows| {
                if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
                    Err(past_commands(Error::rejected(RejectReason::Cancelled)))
                } else if let Some(d) = deadline.filter(|d| self.rt.now() >= d.at) {
                    Err(past_commands(self.write_error(id, d.error.into())))
                } else {
                    Ok(rows)
                }
            });
        let failed = |e| past_commands(self.write_error(id, e));
        match rows {
            Ok(rows) => {
                let role = (p.issuer.as_ref()).map_or(OWNER_ROLE, |i| i.role.as_str());
                let by = CommitBy {
                    role,
                    caller: p.caller(),
                    origin: &p.audit,
                };
                let at = (self.commit_by(id, tx, &by, grant.as_ref()))
                    .map_err(|e| past_commands(write::either(e)))?;
                Ok((rows, Position::from(at)))
            }
            Err(f) => Err(write::either(self.db.abandon(tx, || f, failed))),
        }
    }

    /// Returns `p`, the checked text of a call. On a database quarantined whole, fail with
    /// `Quarantined` whether or not it checked, unless it is a run of `verify` or `dump` alone.
    pub(super) fn admit_text(&self, p: Result<Prepared, Error>) -> Result<Prepared, Error> {
        let Some(refused) = self.refusal() else {
            return p;
        };
        match p {
            Ok(p) if self.lone_verify(&p) || Engine::<R>::lone_dump(&p) => Ok(p),
            _ => Err(refused),
        }
    }

    /// Run `admitted` as one transaction of its own under `opts` until `stops` stops it: read-only
    /// when it only reads, else rerun on a serialization failure before any command ran, up to
    /// `opts.retry`, else its `retry n`, else the file setting `RetryLimit`. Returns the rows of each
    /// item that yields a result, with the commit position and the attempts made.
    ///
    /// A call whose token is cancelled, or whose deadline passes, before it commits fails with
    /// `Cancelled` or `DeadlineExceeded` and has no effect.
    /// Invoke `judge` once the call holds its grant and before each rerun, and run nothing more when
    /// it refuses the call.
    pub(super) fn call(
        &self,
        admitted: &Admitted,
        opts: &CallOptions,
        stops: &Stops<'_>,
        judge: impl Fn() -> Result<(), Error>,
    ) -> Result<Committed<Vec<DynRows>>, Error> {
        let p = admitted.prepared();
        stops.check(&self.rt)?;
        self.reads_after(opts.after)?;
        let own = OwnThread::current();
        let bounds = stops.bounds(self, opts.fix_rounds, OnWait::Park(own));
        let (bounds, mut leave) = self.granted(admitted, None, bounds, &judge)?;
        if let Some(rows) = self.verify_without_transaction(p, write::HoldWait::of(&bounds)) {
            let rows = rows.map_err(|e| self.write_error(TxnId::NONE, e));
            return rows.map(|rows| Committed {
                value: vec![rows],
                position: Position::from(self.pager.position(self.pager.durable())),
                attempts: 1,
            });
        }
        if !p.writes {
            let id = self.txn_id();
            let tx = if p.deferrable {
                let stop = write::Stop::of(&bounds, Some(self.rt.now()), OnWait::Park(own));
                self.begin_safe(id, &stop)?
            } else {
                self.begin_read(id)?
            };
            return self
                .run(id, tx, admitted.under(&leave), bounds, own)
                .map(|(value, position)| Committed {
                    value,
                    position,
                    attempts: 1,
                })
                .map_err(|f| f.error);
        }
        let reruns = self.reruns(p, opts.retry);
        let mut attempts = 1;
        loop {
            stops.check(&self.rt)?;
            let id = self.txn_id();
            let tx = self.begin(id)?;
            match self.run(id, tx, admitted.under(&leave), bounds.clone(), own) {
                Err(f) if super::reruns_after(p, reruns, attempts, &f.error, f.commanded) => {
                    attempts += 1;
                    (_, leave) = self.granted(admitted, None, bounds.clone(), &judge)?;
                }
                done => {
                    return done
                        .map(|(value, position)| Committed {
                            value,
                            position,
                            attempts,
                        })
                        .map_err(|f| f.error);
                }
            }
        }
    }

    /// Returns the client error of write-path failure `e` of transaction `txn`, the damage
    /// recorded mapped first.
    pub(super) fn write_error(&self, txn: TxnId, e: write::Error) -> Error {
        Error::of_write(&self.db, self.schema(), txn, self.mapping.fail(e))
    }
}

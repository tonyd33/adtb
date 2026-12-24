use std::sync::Arc;
use std::time::{Duration, SystemTime};

use adtb_lang::check::Compiled;
use adtb_lang::types::Ty;
use adtb_sys::worker::OwnThread;

use crate::exec::{self, Priority, Val};
use crate::runtime::Runtime;
use crate::write::{self, Bounds, Local, OnWait, Txn, Writing};

use super::admitted::{Admitted, Authority, CALL_BYTES, Queued};
use super::entered::{Enters, Handle};
use super::error::{FatalReason, RejectReason};
use super::expiry::{Expiry, Lent, Slot, Took};
use super::server::{CallOrigin, CommitBy};
use super::stop::{CancelToken, Stops};
use super::text::{DynRows, Prepared};
use super::{Database, Durability, Entered, Error, OWNER_ROLE, Position, TxnId};

/// The options of an interactive transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TxnOptions {
    /// Refuse every call that writes.
    pub read_only: bool,
    /// Wait for a safe snapshot before the first read; only with `read_only`.
    pub deferrable: bool,
    pub deadline: Option<SystemTime>,
    pub limit: Option<Duration>,
    pub priority: Option<u8>,
    pub durability: Durability,
    /// Read no snapshot older than this commit position.
    pub after: Option<Position>,
    /// An end-user or anonymous principal every call of the transaction runs for, a value of
    /// the schema's `Principal`.
    pub assert: Option<Val>,
}

/// The options of one call inside an interactive transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TxnCallOptions {
    pub deadline: Option<SystemTime>,
    pub limit: Option<Duration>,
    pub priority: Option<u8>,
    /// The rounds a fixpoint of the call may take, else the limit the database was opened with.
    pub fix_rounds: Option<usize>,
    /// A cancelled call has no effect and leaves the transaction open.
    pub cancel: Option<CancelToken>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Committed<T> {
    pub value: T,
    pub position: Position,
    pub attempts: u32,
}

/// The result of a call that only read, with the position of the snapshot it was evaluated at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evaluated<T> {
    pub value: T,
    pub snapshot: Position,
}

/// What ad hoc text run as a transaction of its own returned.
#[derive(Debug)]
pub struct TextResults {
    /// The rows of each item that yields a result, in item order.
    pub items: Vec<DynRows>,
    /// The times the engine ran the text, 1 when not rerun.
    pub attempts: u32,
    /// The commit position of text that wrote.
    pub commit: Option<Position>,
    /// The position of the snapshot text that only read was evaluated at.
    pub snapshot: Option<Position>,
}

impl<R: Runtime> AdHocTransaction<'_, R> {
    /// Returns each row left of `rows`, a result of this transaction's text, in the wire encoding
    /// at its schema with the temp relations its texts declared, as a Rows message holds it.
    ///
    /// Fail with an internal error naming why when the rows' type has no wire encoding or a row
    /// is no value of it.
    #[cfg(any(test, feature = "testing"))]
    pub fn wire_rows(&self, rows: &DynRows) -> Result<Vec<Vec<u8>>, Error> {
        match &self.temps {
            Some(c) => rows.wire_rows(c.schema()),
            None => rows.wire_rows(self.engine.call()?.compiled.schema()),
        }
    }
}

impl TextResults {
    /// Returns the results of text that ran as `done`, a commit when it `wrote`, else a read.
    pub(super) fn of(done: Committed<Vec<DynRows>>, wrote: bool) -> TextResults {
        TextResults {
            items: done.value,
            attempts: done.attempts,
            commit: wrote.then_some(done.position),
            snapshot: (!wrote).then_some(done.position),
        }
    }
}

/// An interactive transaction of ad hoc text. Dropping it without a commit rolls it back.
#[derive(Debug)]
pub struct AdHocTransaction<'a, R: Runtime = adtb_sys::os::OsRuntime> {
    pub(super) engine: &'a Handle<R>,
    id: TxnId,
    pub(super) read_only: bool,
    /// The principal every call of the transaction runs for.
    pub(super) caller: Val,
    slot: Arc<Slot<R>>,
    /// The count of a read-write transaction on the thread that began it, until it ends.
    writing: Option<Writing>,
    /// The schema extended with the temp relations the transaction's texts declared, once one
    /// has.
    temps: Option<Compiled>,
    local: Local,
    /// The deadline and statement limit of every call of the transaction.
    deadline: Option<SystemTime>,
    limit: Option<Duration>,
    versions: Versions,
}

/// The schema version a statement of an interactive transaction runs at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RunsAt {
    /// Ad hoc text, at the versions of the transaction's snapshot.
    Snapshot,
    /// A registered call, at the schema version its registration pins.
    Pinned(u64),
}

/// The version an interactive transaction's statements run at, fixed by the first admitted.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Versions(Option<RunsAt>);

impl Versions {
    /// Admit a statement running at `at`, fixing the transaction's version unless an earlier
    /// statement fixed it.
    ///
    /// Errors:
    /// - `MixedVersions` when an earlier statement runs at another version.
    pub(super) fn admit(&mut self, at: RunsAt) -> Result<(), Error> {
        if self.0.is_some_and(|fixed| fixed != at) {
            return Err(Error::rejected(RejectReason::MixedVersions));
        }
        self.0 = Some(at);
        Ok(())
    }
}

/// A call's failure, and whether it ends the transaction.
struct Failed {
    error: Error,
    ends: bool,
}

impl Failed {
    /// Returns the failure `error`, which leaves the transaction open.
    fn kept(error: Error) -> Failed {
        Failed { error, ends: false }
    }
}

/// Returns whether `e` is the refusal of a transaction past its limits.
pub(super) fn expired(e: &Error) -> bool {
    matches!(
        e,
        Error::Rejected {
            reason: RejectReason::TransactionExpired { .. }
        }
    )
}

impl<R: Runtime> Database<R> {
    /// Begin an interactive transaction.
    ///
    /// A database without replicas commits at `local` whatever level the options name.
    pub fn begin(&self, opts: &TxnOptions) -> Result<AdHocTransaction<'_, R>, Error> {
        self.begun(opts, true)
    }

    /// Begin an interactive transaction with no transaction or idle limit.
    pub(super) fn begin_unlimited(
        &self,
        opts: &TxnOptions,
    ) -> Result<AdHocTransaction<'_, R>, Error> {
        self.begun(opts, false)
    }

    /// Begin an interactive transaction, under the file's transaction and idle limits when
    /// `limited`.
    fn begun(&self, opts: &TxnOptions, limited: bool) -> Result<AdHocTransaction<'_, R>, Error> {
        if opts.deferrable && !opts.read_only {
            return Err(Error::invalid("only a read-only transaction is deferrable"));
        }
        let e = &self.engine.call()?;
        let id = e.txn_id();
        e.db.admit_database()
            .map_err(|err| e.write_error(id, err))?;
        let txn = Stops {
            cancel: None,
            deadline: opts.deadline,
            limit: None,
        };
        txn.check(&e.rt)?;
        let caller = e.principal(opts.assert.as_ref())?;
        e.reads_after(opts.after)?;
        let expiry = if limited {
            Expiry::new(e.rt.now(), &e.settings.lock(&e.rt))
        } else {
            Expiry::default()
        };
        let tx = match (opts.read_only, opts.deferrable) {
            (true, true) => {
                let own = OwnThread::current();
                let bounds = txn.bounds(e, None, OnWait::Park(own));
                e.begin_safe(id, &write::Stop::of(&bounds, None, OnWait::Park(own)))?
            }
            (true, false) => e.begin_read(id)?,
            (false, _) => e.begin(id)?,
        };
        e.db.tag(&tx, id.get(), e.process.id(), true);
        let slot = Slot::new(e.rt.clone(), id, tx, expiry, &e.reaper);
        Ok(AdHocTransaction {
            engine: &self.engine,
            id,
            read_only: opts.read_only,
            caller,
            slot,
            writing: (!opts.read_only).then(Writing::enter),
            temps: None,
            local: Local::default(),
            deadline: opts.deadline,
            limit: opts.limit,
            versions: Versions::default(),
        })
    }

    /// Run `f` in a new interactive transaction and commit it, running it again in a fresh
    /// transaction while it fails with a serialization failure, at most `attempts` times in all.
    ///
    /// Preconditions: `f` has no effect outside the database.
    pub fn transact<T>(
        &self,
        opts: &TxnOptions,
        attempts: u32,
        mut f: impl FnMut(&mut AdHocTransaction<'_, R>) -> Result<T, Error>,
    ) -> Result<Committed<T>, Error> {
        let mut attempt = 1;
        loop {
            let mut t = self.begin(opts)?;
            let done = f(&mut t).and_then(|value| t.commit(None).map(|position| (value, position)));
            match done {
                Ok((value, position)) => {
                    return Ok(Committed {
                        value,
                        position,
                        attempts: attempt,
                    });
                }
                Err(e) if e.is_serialization() && attempt < attempts => attempt += 1,
                Err(e) => return Err(e),
            }
        }
    }
}

impl<R: Runtime> AdHocTransaction<'_, R> {
    /// Returns the id that names the transaction in its errors.
    pub fn id(&self) -> TxnId {
        self.id
    }

    /// Take the open transaction for a call, ending it with the refusal of the limit it is past
    /// at the runtime's now. Fail with what ended it when it has ended.
    fn take(&mut self, e: &Entered<'_, R>) -> Result<Lent<R>, Error> {
        let failed = match self.slot.take(e.rt.now()) {
            Took::Open(tx) => return Ok(Lent::new(&self.slot, tx)),
            Took::Expired(tx, cause) => write::either(e.abandon(self.id, *tx, || cause)),
            Took::Ended(cause) => cause,
            Took::Closed => unreachable!("a transaction is closed only as it is consumed"),
        };
        self.writing = None;
        Err(failed)
    }

    /// End the transaction with the refusal of the limit it is past at the runtime's now, if it
    /// is open and past one. Fail with what ended it when it has ended.
    pub(super) fn expire(&mut self, e: &Entered<'_, R>) -> Result<(), Error> {
        drop(self.take(e)?);
        Ok(())
    }

    /// Run ad hoc text as one call of the transaction, each item one statement, each free name
    /// bound by `params`. Returns the rows of each item that yields a result, in item order.
    ///
    /// A call that fails applies none of its items and leaves the transaction open, except on a
    /// failure that ends the transaction, such as a serialization failure, which aborts it; every
    /// later call and the commit fail with that failure.
    pub fn query_text(
        &mut self,
        text: &str,
        params: &[(&str, Ty, Val)],
        opts: &TxnCallOptions,
    ) -> Result<Vec<DynRows>, Error> {
        self.call_text(text, params, opts, false)
    }

    /// Run `text` as [`Txn::query_text`] does, as a bulk load: the rows it touches are held
    /// outside its grant.
    pub(super) fn load_text(
        &mut self,
        text: &str,
        params: &[(&str, Ty, Val)],
        opts: &TxnCallOptions,
    ) -> Result<Vec<DynRows>, Error> {
        self.call_text(text, params, opts, true)
    }

    fn call_text(
        &mut self,
        text: &str,
        params: &[(&str, Ty, Val)],
        opts: &TxnCallOptions,
        load: bool,
    ) -> Result<Vec<DynRows>, Error> {
        let e = &self.engine.call()?;
        self.expire(e)?;
        let compiled = self.temps.as_ref().unwrap_or(&e.compiled);
        let p = Prepared::new(
            &e.over(compiled),
            &e.explained(),
            text,
            params,
            self.caller.clone(),
        )?;
        for c in p.commands() {
            super::command::outside_transaction(&c.command)?;
        }
        if p.deferrable {
            return Err(Error::invalid(
                "a read_only deferrable block does not run inside an interactive transaction",
            ));
        }
        if self.read_only && p.writes {
            return Err(Error::invalid("a read-only transaction does not write"));
        }
        let compiled = p.compiled.clone();
        let queued = Queued::new(
            Priority::AdHoc,
            opts.priority,
            opts.deadline,
            CALL_BYTES + text.len() + p.bytes(),
        );
        let admitted = e.admit_program(p, &queued, Authority::Owner)?;
        let admitted = if load { admitted.loading() } else { admitted };
        let rows = self.run(e, &admitted, RunsAt::Snapshot, opts, || {})?;
        self.temps = Some(compiled);
        Ok(rows.value)
    }

    /// Run the items of `admitted`, a statement running at `at`, as one call of the transaction
    /// under `opts` and the transaction's own deadline and limit, once its grant is admitted.
    /// Returns the rows of each item that yields a result, in item order, with the position of
    /// the transaction's snapshot. Invoke `on_ready` once after checking the open engine,
    /// transaction and call options and taking the grant, while holding the engine open and
    /// before beginning execution.
    ///
    /// Refuse with `MixedVersions`, leaving the transaction open, a statement whose `at` differs
    /// from that of the first statement admitted, once its grant is admitted. A statement refused
    /// before then fixes no version.
    pub(super) fn run(
        &mut self,
        e: &Entered<'_, R>,
        admitted: &Admitted,
        at: RunsAt,
        opts: &TxnCallOptions,
        on_ready: impl FnOnce(),
    ) -> Result<Evaluated<Vec<DynRows>>, Error> {
        let lent = self.take(e)?;
        match self.run_taken(e, lent.txn(), (admitted, at), opts, on_ready) {
            Ok(rows) => Ok(rows),
            Err(Failed { error, ends: true }) => Err(self.end(e, lent.consume(), error)),
            Err(Failed { error, ends: false }) => Err(error),
        }
    }

    /// Run the call as [`AdHocTransaction::run`] does on `tx`, taken for it, fixing the
    /// transaction's version at `at` once its grant is admitted.
    fn run_taken(
        &mut self,
        e: &Entered<'_, R>,
        tx: &Txn,
        (admitted, at): (&Admitted, RunsAt),
        opts: &TxnCallOptions,
        on_ready: impl FnOnce(),
    ) -> Result<Evaluated<Vec<DynRows>>, Failed> {
        let call = Stops {
            cancel: opts.cancel.as_ref(),
            deadline: opts.deadline,
            limit: opts.limit,
        };
        let stops = call.within(Stops {
            cancel: None,
            deadline: self.deadline,
            limit: self.limit,
        });
        stops.check(&e.rt).map_err(Failed::kept)?;
        let own = OwnThread::current();
        let bounds = stops.bounds(e, opts.fix_rounds, OnWait::Park(own));
        let expires = self.slot.ends().map(|(at, limit)| exec::Deadline {
            at,
            error: exec::Error::TransactionExpired(limit),
        });
        let bounds = Bounds {
            deadline: [bounds.deadline.clone(), expires]
                .into_iter()
                .flatten()
                .min_by_key(|d| d.at),
            ..bounds
        };
        let bounds = e
            .granted(admitted, Some(tx), bounds)
            .map_err(|error| Failed {
                ends: expired(&error),
                error,
            })?;
        self.versions.admit(at).map_err(Failed::kept)?;
        on_ready();
        let ran = e.statements(self.id, tx, admitted, &mut self.local, (bounds, own));
        self.slot.rest(e.rt.now());
        let value = ran.map_err(|failed| Failed {
            ends: failed.ends || expired(&failed.error),
            error: failed.error,
        })?;
        Ok(Evaluated {
            value,
            snapshot: Position::from(e.db.read_position(tx)),
        })
    }

    /// Commit the transaction. Returns its commit position.
    ///
    /// A database without replicas commits at `local` whatever level `_durability` names.
    pub fn commit(mut self, _durability: Option<Durability>) -> Result<Position, Error> {
        let e = &self.engine.call()?;
        let tx = self.take(e)?.consume();
        self.writing = None;
        let by = CommitBy {
            role: OWNER_ROLE,
            caller: &self.caller,
            origin: &CallOrigin::Interactive,
        };
        (e.commit_by((self.id, *tx), &by, None))
            .map(Position::from)
            .map_err(write::either)
    }

    /// Roll the transaction back. A transaction of a closed database ended uncommitted when it
    /// closed, and one the engine aborted ended then: its rollback succeeds. One past its
    /// transaction or idle limit is aborted at the limit or by the rollback, and its rollback fails
    /// only as that abort fails.
    pub fn rollback(mut self) -> Result<(), Error> {
        self.writing = None;
        let (tx, unrecorded) = self.slot.close();
        if let Some(failed) = unrecorded {
            return Err(failed);
        }
        match (tx, self.engine.call()) {
            #[expect(
                clippy::disallowed_methods,
                reason = "permanent: a rollback ends the transaction with no failure"
            )]
            (Some(tx), Ok(e)) => e.abort(self.id, *tx),
            (_, _) => Ok(()),
        }
    }

    /// Returns `f` of the write path's transaction, `None` once it has ended.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn with_tested_txn<T>(&self, f: impl FnOnce(&Txn) -> T) -> Option<T> {
        self.slot.with_open(f)
    }

    /// Returns whether the engine ended the transaction with a serialization failure.
    pub(super) fn serialization_failed(&self) -> bool {
        self.slot.serialization_failed()
    }

    /// Abandon `tx`, taken for a call that failed with `cause`, as
    /// [`crate::write::Database::abandon`] does, leaving every later call and the commit to fail
    /// with `cause`. Returns the failing call's reply.
    fn end(&mut self, e: &Entered<'_, R>, tx: Box<Txn>, cause: Error) -> Error {
        self.slot.ended(cause.clone());
        self.writing = None;
        write::either(e.abandon(self.id, *tx, || cause))
    }
}

/// Returns whether `e` is how an abort fails on a quarantined database or a failing disk.
fn expected_abort_failure(e: &Error) -> bool {
    matches!(
        e,
        Error::Fatal {
            reason: FatalReason::Storage { .. } | FatalReason::Quarantined { .. }
        }
    )
}

impl<R: Runtime> Drop for AdHocTransaction<'_, R> {
    #[expect(
        clippy::disallowed_methods,
        reason = "permanent: a dropped transaction ends with no failure"
    )]
    fn drop(&mut self) {
        let _inside = self.engine.enter();
        self.writing = None;
        if let (Some(tx), _) = self.slot.close()
            && let Ok(entered) = self.engine.call()
            && let Err(e) = entered.abort(self.id, *tx)
            && !std::thread::panicking()
        {
            assert!(
                expected_abort_failure(&e),
                "an abort fails only on a quarantined database, which refuses every later call: \
                 {e:?}"
            );
        }
    }
}

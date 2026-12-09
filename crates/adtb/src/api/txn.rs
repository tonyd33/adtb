use std::time::{Duration, SystemTime};

use adtb_lang::check::Compiled;
use adtb_lang::types::Ty;

use crate::exec::{self, Priority, Val};
use crate::runtime::{Instant, Runtime};
use crate::write::{Bounds, Local, Txn, Writing};

use super::admitted::{Admitted, Authority, CALL_BYTES, Queued};
use super::entered::{Enters, Handle};
use super::error::{FatalReason, RejectReason};
use super::settings::Settings;
use super::stop::{CancelToken, Stops};
use super::text::{DynRows, Prepared};
use super::{Database, Durability, Entered, Error, Position, TxnId};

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

#[derive(Debug)]
enum State {
    Open {
        tx: Box<Txn>,
        /// The count of a read-write transaction on the thread that began it.
        _writing: Option<Writing>,
    },
    /// Aborted by the engine with this error.
    Ended(Error),
    Closed,
}

/// An interactive transaction of ad hoc text. Dropping it without a commit rolls it back.
#[derive(Debug)]
pub struct AdHocTransaction<'a, R: Runtime = adtb_sys::os::OsRuntime> {
    pub(super) engine: &'a Handle<R>,
    id: TxnId,
    pub(super) read_only: bool,
    /// The principal every call of the transaction runs for.
    pub(super) caller: Val,
    state: State,
    /// The schema extended with the temp relations the transaction's texts declared, once one
    /// has.
    temps: Option<Compiled>,
    local: Local,
    /// The deadline and statement limit of every call of the transaction.
    deadline: Option<SystemTime>,
    limit: Option<Duration>,
    expiry: Expiry,
}

/// When an interactive transaction passes its transaction limit and its idle limit.
#[derive(Clone, Copy, Debug, Default)]
struct Expiry {
    /// When the transaction began, and its transaction limit.
    open: Option<(Instant, Duration)>,
    /// When the transaction's last call ended, else when it began, and its idle limit.
    idle: Option<(Instant, Duration)>,
}

impl Expiry {
    /// Returns the expiry of a transaction beginning at `now` under the file settings `s`.
    fn new(now: Instant, s: &Settings) -> Expiry {
        Expiry {
            open: s.transaction().map(|l| (now, l)),
            idle: s.idle().map(|l| (now, l)),
        }
    }

    /// Returns when the transaction passes its transaction limit, and the limit.
    fn ends(&self) -> Option<(Instant, Duration)> {
        self.open.map(|(began, limit)| (began + limit, limit))
    }

    /// Start the idle limit again at `now`, as a call ends.
    fn rest(&mut self, now: Instant) {
        if let Some((since, _)) = &mut self.idle {
            *since = now;
        }
    }

    /// Returns the refusal of a transaction past a limit at `now`, naming the one it passed
    /// first, or the transaction limit when it passed both at once.
    fn passed(&self, now: Instant) -> Option<Error> {
        let open = self.ends().map(|(at, limit)| (at, limit, false));
        let idle = self.idle.map(|(since, limit)| (since + limit, limit, true));
        [open, idle]
            .into_iter()
            .flatten()
            .filter(|(at, ..)| *at <= now)
            .min_by_key(|(at, ..)| *at)
            .map(|(_, limit, idle)| {
                Error::rejected(RejectReason::TransactionExpired { limit, idle })
            })
    }
}

/// Returns whether `e` is the refusal of a transaction past its limits.
fn expired(e: &Error) -> bool {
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
        let expiry = Expiry::new(e.rt.now(), &e.settings.lock(&e.rt));
        let tx = if opts.read_only {
            e.begin_read(id, opts.deferrable)?
        } else {
            e.begin(id)?
        };
        e.db.tag(&tx, id.0, e.process.id(), true);
        Ok(AdHocTransaction {
            engine: &self.engine,
            id,
            read_only: opts.read_only,
            caller,
            state: State::Open {
                tx: Box::new(tx),
                _writing: (!opts.read_only).then(Writing::enter),
            },
            temps: None,
            local: Local::default(),
            deadline: opts.deadline,
            limit: opts.limit,
            expiry,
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

    /// Returns the transaction with no transaction or idle limit.
    pub(super) fn unlimited(mut self) -> Self {
        self.expiry = Expiry::default();
        self
    }

    /// End the transaction with the refusal of the limit it is past at the runtime's now, if it
    /// is open and past one.
    pub(super) fn expire(&mut self, e: &Entered<'_, R>) -> Result<(), Error> {
        let past = match self.state {
            State::Open { .. } => self.expiry.passed(e.rt.now()),
            State::Ended(_) | State::Closed => None,
        };
        match past {
            Some(cause) => Err(self.end(e, cause)),
            None => Ok(()),
        }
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
            compiled,
            &e.hash,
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
        let rows = self.run(e, &admitted, opts, || {})?;
        self.temps = Some(compiled);
        Ok(rows)
    }

    /// Run the items of `admitted` as one call of the transaction under `opts` and the
    /// transaction's own deadline and limit, once its grant is admitted. Returns the rows of each
    /// item that yields a result, in item order. Invoke `on_ready` once after checking the open
    /// engine, transaction and call options and taking the grant, while holding the engine open
    /// and before beginning execution.
    pub(super) fn run(
        &mut self,
        e: &Entered<'_, R>,
        admitted: &Admitted,
        opts: &TxnCallOptions,
        on_ready: impl FnOnce(),
    ) -> Result<Vec<DynRows>, Error> {
        self.expire(e)?;
        let tx = match &self.state {
            State::Open { tx, .. } => tx,
            State::Ended(err) => return Err(err.clone()),
            State::Closed => unreachable!("a transaction is closed only as it is consumed"),
        };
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
        stops.check(&e.rt)?;
        let bounds = stops.bounds(e, opts.fix_rounds);
        let expires = self.expiry.ends().map(|(at, limit)| exec::Deadline {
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
        let bounds = match e.granted(admitted, tx.xid(), bounds) {
            Ok(bounds) => bounds,
            Err(error) if expired(&error) => return Err(self.end(e, error)),
            Err(error) => return Err(error),
        };
        on_ready();
        let ran = e.statements(self.id, tx, admitted, &mut self.local, bounds);
        self.expiry.rest(e.rt.now());
        match ran {
            Ok(rows) => Ok(rows),
            Err(failed) if failed.ends || expired(&failed.error) => Err(self.end(e, failed.error)),
            Err(failed) => Err(failed.error),
        }
    }

    /// Commit the transaction. Returns its commit position.
    ///
    /// A database without replicas commits at `local` whatever level `_durability` names.
    pub fn commit(mut self, _durability: Option<Durability>) -> Result<Position, Error> {
        let e = &self.engine.call()?;
        self.expire(e)?;
        match std::mem::replace(&mut self.state, State::Closed) {
            State::Open { tx, .. } => {
                e.db.commit(*tx)
                    .map(Position::from)
                    .map_err(|err| e.write_error(self.id, err))
            }
            State::Ended(err) => Err(err),
            State::Closed => unreachable!("a transaction is closed only as it is consumed"),
        }
    }

    /// Roll the transaction back. A transaction of a closed database ended uncommitted when it
    /// closed, and one the engine aborted ended then: its rollback succeeds. One past its
    /// transaction or idle limit and still open is aborted as any other, and its rollback fails
    /// only as that abort fails.
    pub fn rollback(mut self) -> Result<(), Error> {
        let Ok(e) = self.engine.call() else {
            self.state = State::Closed;
            return Ok(());
        };
        match std::mem::replace(&mut self.state, State::Closed) {
            #[expect(
                clippy::disallowed_methods,
                reason = "permanent: a rollback ends the transaction with no failure"
            )]
            State::Open { tx, .. } => e.abort(self.id, *tx),
            State::Ended(_) | State::Closed => Ok(()),
        }
    }

    /// Returns the snapshot the transaction reads, `None` once it has ended.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn tested_snapshot(&self) -> Option<&crate::mvcc::Snapshot> {
        match &self.state {
            State::Open { tx, .. } => Some(tx.snapshot()),
            State::Ended(_) | State::Closed => None,
        }
    }

    /// Returns the write path's transaction, `None` once it has ended.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn tested_txn(&self) -> Option<&Txn> {
        match &self.state {
            State::Open { tx, .. } => Some(tx),
            State::Ended(_) | State::Closed => None,
        }
    }

    /// Returns whether the engine ended the transaction with a serialization failure.
    pub(super) fn serialization_failed(&self) -> bool {
        matches!(&self.state, State::Ended(e) if e.is_serialization())
    }

    /// Abandon the transaction after a call failed with `cause`, as
    /// [`crate::write::Database::abandon`] does, leaving every later call and the commit to fail
    /// with `cause`. Returns the failing call's reply.
    fn end(&mut self, e: &Entered<'_, R>, cause: Error) -> Error {
        match std::mem::replace(&mut self.state, State::Ended(cause.clone())) {
            State::Open { tx, .. } => crate::write::either(e.abandon(self.id, *tx, || cause)),
            State::Ended(_) | State::Closed => cause,
        }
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
        if let State::Open { tx, .. } = std::mem::replace(&mut self.state, State::Closed)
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

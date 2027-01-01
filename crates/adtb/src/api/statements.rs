use std::cell::{Cell, RefCell};
use std::sync::Arc;

use adtb_sys::worker::OwnThread;

use crate::exec;
use crate::runtime::Runtime;
use crate::write::{self, Bounds, Halt, Kept, Local, OnWait, Outcome, Place, Stopped, Text, Txn};

use super::admitted::Allowed;
use super::command::{Running, only_reads};
use super::server::may_show;
use super::text::{DynRows, Prepared};
use super::vacuuming::Asking;
use super::{Entered, Error, TxnId};

/// Why [`Engine::resumable`] stopped short.
pub(super) enum Halted {
    /// A statement must wait for `on` to end; a rerun passes `rerun`.
    Blocked {
        on: write::Awaited,
        rerun: write::Rerun,
    },
    Failed(Failure),
}

/// What a text keeps from one run of its items and commands to the next while its call waits in
/// between.
#[derive(Default)]
pub(super) struct Progress {
    /// The rows of each command that has run, the first ones of the text, with the item each comes
    /// before.
    ran: Vec<(usize, DynRows)>,
    /// The instant every `generate clock` of its items takes, from its first run on.
    clock: Option<i64>,
    kept: Arc<Kept>,
}

impl Progress {
    /// Returns whether a command has run.
    pub(super) fn commanded(&self) -> bool {
        !self.ran.is_empty()
    }
}

/// How a statement or commit of an attempt failed.
pub(super) struct Failure {
    /// The client error.
    pub(super) error: Error,
    /// Whether it ends the transaction.
    pub(super) ends: bool,
    /// Whether a command of the attempt has finished. A refused or failed one has not.
    ///
    /// Precondition on a command: one that fails with a serialization failure has taken no effect.
    pub(super) commanded: bool,
}

/// The failure of a command a call of text runs: the client error, and whether it ends the
/// transaction.
pub(super) struct Refusal {
    error: Error,
    ends: bool,
}

impl Refusal {
    /// Returns the command's own refusal `error`, which leaves the transaction open as a
    /// rejection does.
    pub(super) fn own(error: Error) -> Refusal {
        Refusal {
            error,
            ends: exec::Class::Reject.ends(),
        }
    }

    /// Returns the client error, for a caller that runs no transaction on after it.
    pub(super) fn into_error(self) -> Error {
        self.error
    }
}

/// A transaction a call begins for itself, with what it holds outside the file, kept together
/// until it ends.
pub(super) struct OwnTxn {
    pub(super) id: TxnId,
    pub(super) tx: Txn,
    local: Local,
}

impl OwnTxn {
    /// Returns `tx`, the transaction `id`, as it begins.
    pub(super) fn begun(id: TxnId, tx: Txn) -> OwnTxn {
        OwnTxn {
            id,
            tx,
            local: Local::default(),
        }
    }

    /// Returns the transaction as a call runs its items in it, reading at no safe snapshot.
    pub(super) fn lend<'a>(&'a mut self, asking: &'a Asking) -> CallTxn<'a> {
        CallTxn {
            id: self.id,
            tx: &self.tx,
            local: &mut self.local,
            safe: None,
            asking,
        }
    }
}

/// The transaction a call runs its items in, and what its commands that suspend go by.
pub(super) struct CallTxn<'a> {
    pub(super) id: TxnId,
    pub(super) tx: &'a Txn,
    /// What the transaction holds outside the file.
    pub(super) local: &'a mut Local,
    /// The transaction whose snapshot a `verify` that suspends reads at.
    pub(super) safe: Option<&'a Txn>,
    /// Holds the vacuum a `vacuum` waits for.
    pub(super) asking: &'a Asking,
}

impl<R: Runtime> Entered<'_, R> {
    /// Abandon `tx`, the transaction `id`, after its call failed, as
    /// [`crate::write::Database::abandon`] does: `Ok` with `cause()` once the abort is recorded,
    /// else `Err` with the record's failure.
    pub(super) fn abandon(
        &self,
        id: TxnId,
        tx: Txn,
        cause: impl FnOnce() -> Error,
    ) -> Result<Error, Error> {
        self.db.abandon(tx, cause, |e| self.write_error(id, e))
    }

    /// Returns the refusal of `e`, met in the call's transaction `id`, ending it as the class of
    /// `e` says.
    pub(super) fn met(&self, id: TxnId, e: write::Error) -> Refusal {
        Refusal {
            ends: e.class().ends(),
            error: self.write_error(id, e),
        }
    }

    /// Run the items of `allowed` as [`statements`](Engine::statements) does, except that a
    /// statement or command suspending on a wait halts with `Blocked`. A rerun with the same
    /// `progress` runs no command again that had run, and draws the values and the clock its items
    /// had drawn. Once every item and command has run, returns what `finish` makes of their rows;
    /// on its failure take their effects back and leave the transaction open.
    pub(super) fn resumable<T>(
        &self,
        txn: CallTxn<'_>,
        allowed: Allowed<'_>,
        progress: &mut Progress,
        bounds: Bounds,
        finish: &mut dyn FnMut(Vec<DynRows>) -> Result<T, Error>,
    ) -> Result<T, Halted> {
        let CallTxn {
            id,
            tx,
            local,
            safe,
            asking,
        } = txn;
        let p = allowed.admitted.prepared();
        let grant = (bounds.grant.as_ref()).expect("a call runs its items under its grant");
        let run = Running {
            tx,
            p,
            safe,
            grant,
            asking,
            leave: allowed.leave,
        };
        p.refill();
        let query = p.tally().and_then(|t| t.key().0);
        self.db.tag_query(tx, query);
        tx.count_in(p.tally().cloned());
        let schema = p.schema();
        let text = Text {
            clock: *progress.clock.get_or_insert_with(|| self.clock()),
            ..self.text(p)
        };
        let items = Bounds {
            kept: (!p.commands().is_empty()).then(|| progress.kept.clone()),
            ..bounds.clone()
        };
        let ran = RefCell::new(&mut progress.ran);
        let mut between = |at: usize, local: &mut Local| -> Result<(), Halt<Refusal>> {
            let ran = &mut **ran.borrow_mut();
            let commands = p.commands().iter().enumerate();
            for (nth, c) in commands.filter(|(_, c)| c.at == at) {
                if nth < ran.len() {
                    continue;
                }
                let own = Bounds {
                    command: Some(Place::item(at).command(nth)),
                    ..bounds.clone()
                };
                let done = (self.deployment_command(&c.command, p, grant, &own)?)
                    .map(Ok)
                    .or_else(|| self.file_command(id, run, &c.command, local, &bounds))
                    .or_else(|| self.compact_command(&c.command, p, bounds.confined));
                match done {
                    Some(Ok(rows)) => {
                        allowed.leave.spend();
                        ran.push((at, rows));
                    }
                    Some(Err(e)) => return Err(Halt::Refused(e)),
                    None => {
                        if !matches!(c.command, adtb_lang::check::Command::Verify(_)) {
                            self.db.admit_database()?;
                        }
                        if let adtb_lang::check::Command::PrintSchema = c.command {
                            let printed = self.printed_schema(p);
                            ran.push((at, printed.map_err(|e| Halt::Refused(Refusal::own(e)))?));
                            continue;
                        }
                        ran.push((at, self.command(run, &c.command, local, own)?));
                        if !only_reads(&c.command) {
                            allowed.leave.spend();
                        }
                    }
                }
            }
            Ok(())
        };
        let finished = Cell::new(None);
        let mut finish = |outcomes: Vec<Outcome>| {
            finished.set(Some(self.rt.now()));
            p.results(schema, outcomes, std::mem::take(&mut **ran.borrow_mut()))
                .and_then(&mut *finish)
                .map_err(|e| Halt::Refused(Refusal::own(e)))
        };
        let began = self.rt.now();
        let done = self.db.statements_with(
            allowed.leave,
            tx,
            text,
            local,
            items,
            &mut between,
            &mut finish,
        );
        if let Some(t) = p.tally() {
            let ended = finished.get().unwrap_or_else(|| self.rt.now());
            let micros = ended.saturating_since(began).as_micros();
            t.ran(&self.rt, u64::try_from(micros).unwrap_or(u64::MAX));
        }
        let commanded =
            progress.commanded() || (finished.get().is_some() && !p.commands().is_empty());
        done.map_err(|stopped| {
            let stopped = match stopped {
                Stopped::Failed(mut f) => {
                    f.error = p.told(f.error);
                    Stopped::Failed(f)
                }
                refused => refused,
            };
            self.halted(id, p, stopped, commanded)
        })
    }

    /// Returns why the statements of `p` in the transaction `id` that `stopped` did,
    /// `commanded` once a command of theirs had run.
    fn halted(
        &self,
        id: TxnId,
        p: &Prepared,
        stopped: Stopped<Refusal>,
        commanded: bool,
    ) -> Halted {
        match stopped {
            Stopped::Refused(r) => Halted::Failed(Failure {
                error: r.error,
                ends: r.ends,
                commanded,
            }),
            Stopped::Failed(write::Failed {
                error: write::Error::Blocked { on, rerun },
                ..
            }) => Halted::Blocked { on, rerun },
            Stopped::Failed(f) => {
                let ends = f.ends();
                let error = match f.error {
                    write::Error::Rejected(r) => {
                        Error::refused(p.schema(), r, |by| may_show(self, p, by))
                    }
                    e => Error::of_write(&self.db, p.schema(), id, self.mapping().fail(e)),
                };
                Halted::Failed(Failure {
                    error,
                    ends,
                    commanded,
                })
            }
        }
    }

    /// Run the items of `allowed` as statements of `tx`, the transaction `id`, over `local`. Returns
    /// the rows of each item that yields a result, or the failure.
    /// Park the thread `own` at a wait, whatever `bounds` say.
    pub(super) fn statements(
        &self,
        id: TxnId,
        tx: &Txn,
        allowed: Allowed<'_>,
        local: &mut Local,
        bounds: Bounds,
        own: OwnThread,
    ) -> Result<Vec<DynRows>, Failure> {
        let progress = &mut Progress::default();
        let mut bounds = Bounds {
            wait: OnWait::Park(own),
            ..bounds
        };
        loop {
            let txn = CallTxn {
                id,
                tx,
                local: &mut *local,
                safe: None,
                asking: &Asking::default(),
            };
            let finish = &mut Ok;
            match self.resumable(txn, allowed, progress, bounds.clone(), finish) {
                Err(Halted::Blocked { rerun, .. }) => {
                    bounds.rerun = Some(rerun);
                    let stop = write::Stop::of(&bounds, None, OnWait::Park(own));
                    let paused = self.db.pause(&stop, "what another call holds");
                    paused.map_err(|e| {
                        let Refusal { error, ends } = self.met(id, e);
                        Failure {
                            error,
                            ends,
                            commanded: progress.commanded(),
                        }
                    })?;
                }
                Err(Halted::Failed(failure)) => return Err(failure),
                Ok(rows) => return Ok(rows),
            }
        }
    }
}

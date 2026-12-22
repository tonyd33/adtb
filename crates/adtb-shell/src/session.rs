//! Run texts and backslash commands against an open database, printing their results.

use std::fmt::Display;
use std::io::{self, Write};

use adtb::{AdHocTransaction, CallOptions, Database, TxnCallOptions, TxnOptions};
use adtb_lang::textual::print;

const HELP: &str = "\\begin     open a transaction that the texts after it run in
\\commit    commit the open transaction
\\rollback  roll back the open transaction
\\help      print this list
\\q         quit

Any other line is ad hoc text: a query, a write, a `transact` block
or a migration. A text runs when it parses; a blank line runs what
has been typed so far.";

/// A line the shell acts on itself rather than passing to the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Help,
    Quit,
    Begin,
    Commit,
    Rollback,
}

impl Command {
    /// Returns the command `line` names, or `None` when it is ad hoc text.
    pub(crate) fn of(line: &str) -> Option<Command> {
        match line.trim() {
            "\\help" | "\\?" => Some(Command::Help),
            "\\q" => Some(Command::Quit),
            "\\begin" => Some(Command::Begin),
            "\\commit" => Some(Command::Commit),
            "\\rollback" => Some(Command::Rollback),
            _ => None,
        }
    }
}

/// Where texts run: a database opened in process, or a server through a connection.
pub(crate) trait Backend {
    /// Run `text` in the open transaction, or as a transaction of its own when none is open,
    /// handing each row of its results to `line` in the textual syntax. Returns the failure of
    /// the text, or of printing a row, as its message.
    fn run(
        &mut self,
        text: &str,
        line: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<Result<(), String>>;
    /// Returns whether a transaction is open.
    fn open(&self) -> bool;
    /// Open a transaction.
    ///
    /// Preconditions: none is open.
    fn begin(&mut self) -> Result<(), String>;
    /// Commit the open transaction, which is no longer open whatever the outcome.
    ///
    /// Preconditions: one is open.
    fn commit(&mut self) -> Result<(), String>;
    /// Roll back the open transaction, which is no longer open whatever the outcome.
    ///
    /// Preconditions: one is open.
    fn rollback(&mut self) -> Result<(), String>;
}

/// A database opened in process and the interactive transaction a `\begin` opened on it.
pub(crate) struct Local<'db> {
    db: &'db Database,
    txn: Option<AdHocTransaction<'db>>,
}

impl<'db> Local<'db> {
    pub(crate) fn new(db: &'db Database) -> Local<'db> {
        Local { db, txn: None }
    }
}

impl Backend for Local<'_> {
    fn run(
        &mut self,
        text: &str,
        line: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<Result<(), String>> {
        let ran = match &mut self.txn {
            Some(t) => t.query_text(text, &[], &TxnCallOptions::default()),
            None => (self.db.query_text(text, &[], &CallOptions::default())).map(|r| r.items),
        };
        let results = match ran {
            Ok(results) => results,
            Err(e) => return Ok(Err(e.to_string())),
        };
        for rows in results {
            let form = rows.form().clone();
            for row in rows {
                let printed = match row {
                    Ok(v) => print(&v, &form),
                    Err(e) => return Ok(Err(e.to_string())),
                };
                match printed {
                    Ok(printed) => line(&printed)?,
                    Err(e) => return Ok(Err(e.to_string())),
                }
            }
        }
        Ok(Ok(()))
    }

    fn open(&self) -> bool {
        self.txn.is_some()
    }

    fn begin(&mut self) -> Result<(), String> {
        let t = self.db.begin(&TxnOptions::default());
        self.txn = Some(t.map_err(|e| e.to_string())?);
        Ok(())
    }

    fn commit(&mut self) -> Result<(), String> {
        let t = self.txn.take().expect("a transaction is open to commit");
        t.commit(None).map(drop).map_err(|e| e.to_string())
    }

    fn rollback(&mut self) -> Result<(), String> {
        let t = self.txn.take().expect("a transaction is open to roll back");
        t.rollback().map_err(|e| e.to_string())
    }
}

/// Where texts run and where their results and errors go.
pub(crate) struct Session<B, O, E> {
    backend: B,
    out: O,
    err: E,
    failed: bool,
}

impl<B: Backend, O: Write, E: Write> Session<B, O, E> {
    pub(crate) fn new(backend: B, out: O, err: E) -> Session<B, O, E> {
        Session {
            backend,
            out,
            err,
            failed: false,
        }
    }

    /// Returns whether any text or command has failed.
    pub(crate) fn failed(&self) -> bool {
        self.failed
    }

    /// Returns where results go, to write a prompt there.
    pub(crate) fn out(&mut self) -> &mut O {
        &mut self.out
    }

    /// Returns where texts run.
    pub(crate) fn into_backend(self) -> B {
        self.backend
    }

    /// Run `text` in the open transaction, or as a transaction of its own when none is open,
    /// and print each row of its results on a line.
    pub(crate) fn run(&mut self, text: &str) -> io::Result<()> {
        let out = &mut self.out;
        if let Err(e) = self.backend.run(text, &mut |l| writeln!(out, "{l}"))? {
            return self.fail(e);
        }
        self.out.flush()
    }

    /// Act on `c`. Returns whether the shell reads on.
    pub(crate) fn command(&mut self, c: Command) -> io::Result<bool> {
        let open = self.backend.open();
        let done = match c {
            Command::Help => {
                writeln!(self.out, "{HELP}")?;
                return Ok(true);
            }
            Command::Quit => return Ok(false),
            Command::Begin if open => Err("a transaction is already open".to_owned()),
            Command::Commit | Command::Rollback if !open => {
                Err("no transaction is open".to_owned())
            }
            Command::Begin => self.backend.begin(),
            Command::Commit => self.backend.commit(),
            Command::Rollback => self.backend.rollback(),
        };
        if let Err(e) = done {
            self.fail(e)?;
        }
        Ok(true)
    }

    /// Roll back the open transaction, if any, saying so.
    pub(crate) fn finish(&mut self) -> io::Result<()> {
        if !self.backend.open() {
            return Ok(());
        }
        writeln!(self.err, "the open transaction is rolled back")?;
        match self.backend.rollback() {
            Ok(()) => Ok(()),
            Err(e) => self.fail(e),
        }
    }

    fn fail(&mut self, e: impl Display) -> io::Result<()> {
        self.failed = true;
        writeln!(self.err, "{e}")?;
        self.err.flush()
    }
}

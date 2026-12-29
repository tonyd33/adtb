//! The notes an in-process run takes, on the thread running the case, of the outcome of each
//! operation of a step with a wire form.

use std::cell::RefCell;

use adtb::runtime::Runtime;
use adtb::{AdHocTransaction, Database, DynRows, Error, Position, TextResults};

use super::wire::{failed, texted, texted_in};
use super::{Completion, Outcome, Pos, Run};

thread_local! {
    static NOTES: RefCell<Option<Notes>> = const { RefCell::new(None) };
}

struct Notes {
    run: Run,
    /// The line of the step whose operations are noted, none while a step with no wire form runs.
    line: Option<usize>,
}

/// Returns what `f` returns and the operations noted on this thread while it ran.
pub(crate) fn recorded<T>(f: impl FnOnce() -> T) -> (T, Run) {
    let notes = Notes {
        run: Run::default(),
        line: None,
    };
    NOTES.with(|n| *n.borrow_mut() = Some(notes));
    let out = f();
    let run = NOTES.with(|n| n.borrow_mut().take());
    (out, run.map(|n| n.run).unwrap_or_default())
}

/// Note the operations that follow as those of the step on `line`, or none when `None`.
pub(crate) fn at(line: Option<usize>) {
    NOTES.with(|n| {
        if let Some(n) = &mut *n.borrow_mut() {
            n.line = line;
        }
    });
}

/// Returns whether an operation made now is noted.
pub(crate) fn noting() -> bool {
    NOTES.with(|n| n.borrow().as_ref().is_some_and(|n| n.line.is_some()))
}

/// Note `outcome` as that of operation `op` of the step running, when one is noted.
pub(crate) fn note(op: &'static str, outcome: impl FnOnce() -> Outcome) {
    if !noting() {
        return;
    }
    let outcome = outcome();
    NOTES.with(|n| {
        if let Some(Notes {
            run,
            line: Some(line),
        }) = &mut *n.borrow_mut()
        {
            run.observe(*line, op, outcome);
        }
    });
}

/// Note ad hoc text run as a transaction of its own.
pub(crate) fn noted_text<R: Runtime>(db: &Database<R>, got: &Result<TextResults, Error>) {
    note("CallText", || texted(db, got));
}

/// Note ad hoc text run as one call of an interactive transaction.
pub(crate) fn noted_in<R: Runtime>(t: &AdHocTransaction<'_, R>, got: &Result<Vec<DynRows>, Error>) {
    note("CallText", || texted_in(t, got));
}

/// Note a Begin.
pub(crate) fn noted_begin<R: Runtime>(got: &Result<AdHocTransaction<'_, R>, Error>) {
    note("Begin", || match got {
        Ok(_) => Outcome::Opened,
        Err(e) => failed(e),
    });
}

/// Note a Commit.
pub(crate) fn noted_commit(got: &Result<Position, Error>) {
    note("Commit", || match got {
        Ok(p) => Outcome::Done {
            items: Vec::new(),
            completion: Some(Completion::Commit(Pos {
                epoch: p.epoch,
                lsn: p.lsn,
                history: p.history,
            })),
            attempts: None,
        },
        Err(e) => failed(e),
    });
}

/// Note a Rollback, or another end `op` that states no completion.
pub(crate) fn noted_end(op: &'static str, got: &Result<(), Error>) {
    note(op, || match got {
        Ok(()) => Outcome::Done {
            items: Vec::new(),
            completion: None,
            attempts: None,
        },
        Err(e) => failed(e),
    });
}

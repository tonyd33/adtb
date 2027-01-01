use adtb_lang::capability::RootKind;
use adtb_lang::kernel::{Build, Terms};
use adtb_lang::types::{RelId, Ty};

use std::sync::Arc;

use crate::exec::{Grant, Val};
use crate::runtime::Runtime;
use crate::write::{
    self, Bounds, Holding, Items, Leave, Local, Recorded, Replan, Text, Txn, Waited, either,
};

use super::super::{Engine, Entered, Error, Position, TxnId};
use super::adhoc::role_shown;
use super::tables::Stated;

/// A row to insert, or to delete.
#[derive(Clone, Debug)]
struct Change {
    rel: RelId,
    insert: bool,
    row: Val,
}

#[derive(Default)]
pub(super) struct Changes {
    rows: Vec<Change>,
    /// Whom and what the last audit event among the rows states.
    pub(super) by: Option<Stated>,
}

impl Changes {
    /// Returns the client error of `error`, met applying these in transaction `id`, showing the
    /// values of rows that the role making them may read.
    pub(super) fn refused<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        id: TxnId,
        error: write::Error,
    ) -> Error {
        match (error, &self.by) {
            (write::Error::Rejected(r), Some(by)) => {
                Error::refused(e.schema(), r, |reads| role_shown(e, &by.role, reads))
            }
            (error, _) => e.write_error(id, error),
        }
    }

    pub(super) fn insert(&mut self, relation: RelId, row: Val) {
        self.rows.push(Change {
            rel: relation,
            insert: true,
            row,
        });
    }

    pub(super) fn delete(&mut self, relation: RelId, row: Val) {
        self.rows.push(Change {
            rel: relation,
            insert: false,
            row,
        });
    }

    /// Apply the rows in `tx`, for a call that has waited `waited`, charging the statement to
    /// `grant`, or when `None` to one of the per-query bound outside the query memory budget. On a
    /// worker, fail with `Blocked` at a wait.
    pub(super) fn apply<R: Runtime>(
        &self,
        e: &Engine<R>,
        tx: &Txn,
        grant: Option<&Arc<Grant>>,
        waited: Waited,
    ) -> Result<(), write::Error> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let mut terms = Terms::default();
        let mut params = Vec::new();
        let mut changes = Vec::new();
        for Change { rel, insert, row } in &self.rows {
            let ty = Ty::Set(Box::new(Ty::Data {
                def: e.schema().relation(*rel).elem_def,
                args: Vec::new(),
                ctors: None,
            }));
            let var = terms.var("row·", ty.clone());
            params.push((var, Val::set([row.clone()].into())));
            let mut b = Build::new(e.schema(), &mut terms);
            let rows = b.var(var);
            changes.push(if *insert {
                b.insert(*rel, rows)
            } else {
                b.delete(*rel, rows)
            });
        }
        let change = Build::new(e.schema(), &mut terms).par(changes);
        let text = Text {
            schema: e.schema(),
            terms: &Arc::new(terms),
            items: Items::new(std::slice::from_ref(&change), RootKind::Adhoc),
            params: &params,
            clock: e.clock(),
            caller: None,
        };
        let bounds = Bounds {
            waited,
            ..Bounds::here(grant.cloned().unwrap_or_else(|| e.db.engine_grant()))
        };
        e.db.statements(Leave::system(), tx, text, &mut Local::default(), bounds)
            .map(|_| ())
            .map_err(|failure| failure.error)
    }
}

pub(super) fn run<R: Runtime, T>(
    e: &Entered<'_, R>,
    write: bool,
    body: &mut impl FnMut(&Entered<'_, R>, &Txn, TxnId, &mut Changes) -> Result<T, Error>,
) -> Result<T, Error> {
    run_under(e, write, None, body)
}

/// Run `body` as [`run`] does, its changes charged to `grant`.
pub(super) fn run_under<R: Runtime, T>(
    e: &Entered<'_, R>,
    write: bool,
    grant: Option<&Arc<Grant>>,
    body: &mut impl FnMut(&Entered<'_, R>, &Txn, TxnId, &mut Changes) -> Result<T, Error>,
) -> Result<T, Error> {
    let begin = &mut |e: &Entered<'_, R>, id| {
        let tx = if write {
            e.begin(id)?
        } else {
            e.begin_read(id)?
        };
        Ok((tx, ()))
    };
    run_committing(e, grant, body, begin, &mut |e, (tx, ()), _, recorded| {
        e.db.commit(tx, recorded).map(drop)
    })
}

/// What a run in a write transaction returns once it commits.
pub(super) struct RunCommitted<T> {
    pub(super) value: T,
    /// The commit's.
    pub(super) at: Position,
    /// The attempts made.
    pub(super) attempts: u32,
}

/// Run `body` as [`run`] does in a write transaction. Returns its value, the commit's position
/// and the attempts made.
pub(super) fn run_committed<R: Runtime, T>(
    e: &Entered<'_, R>,
    body: &mut impl FnMut(&Entered<'_, R>, &Txn, TxnId, &mut Changes) -> Result<T, Error>,
) -> Result<RunCommitted<T>, Error> {
    let mut attempts = 0;
    let begin = &mut |e: &Entered<'_, R>, id| {
        attempts += 1;
        Ok((e.begin(id)?, ()))
    };
    let mut at = None;
    let value = run_committing(e, None, body, begin, &mut |e, (tx, ()), _, recorded| {
        at = Some(e.db.commit(tx, recorded)?);
        Ok(())
    })?;
    let at = at.expect("a run that returns has committed");
    Ok(RunCommitted {
        value,
        at: Position::from(at),
        attempts,
    })
}

/// Run `body` as [`run`] does in a write transaction begun in the order of replans, committing
/// it with the hold on what registered calls run held, and passing its value, that hold and the
/// commit's place in that order to `install` once it commits, its changes charged as
/// [`Changes::apply`] charges them to `grant`.
pub(super) fn run_holding<R: Runtime, T>(
    e: &Entered<'_, R>,
    grant: Option<&Arc<Grant>>,
    body: &mut impl FnMut(&Entered<'_, R>, &Txn, TxnId, &mut Changes) -> Result<T, Error>,
    install: &mut impl FnMut(&T, &Holding<'_, R>, Replan),
) -> Result<T, Error> {
    let begin = &mut |e: &Entered<'_, R>, id| e.db.begin_ordered(|| e.begin(id));
    run_committing(e, grant, body, begin, &mut |e, (tx, since), value, by| {
        (e.db).commit_holding(tx, since, by, |h, at| install(value, h, at))
    })
}

/// Run `body` as [`run_under`] does in a transaction `begin` begins, committing with `commit`,
/// which it passes how to record the commit.
fn run_committing<R: Runtime, T, B, C>(
    e: &Entered<'_, R>,
    grant: Option<&Arc<Grant>>,
    body: &mut impl FnMut(&Entered<'_, R>, &Txn, TxnId, &mut Changes) -> Result<T, Error>,
    begin: &mut impl FnMut(&Entered<'_, R>, TxnId) -> Result<(Txn, B), Error>,
    commit: &mut C,
) -> Result<T, Error>
where
    C: FnMut(&Entered<'_, R>, (Txn, B), &T, Recorded<'_>) -> Result<(), write::Error>,
{
    let retries = e.settings.lock(&e.rt).retries;
    let mut attempt = 0;
    loop {
        let id = e.txn_id();
        let (tx, begun) = begin(e, id)?;
        let mut changes = Changes::default();
        let result = body(e, &tx, id, &mut changes).and_then(|value| {
            changes
                .apply(e, &tx, grant, e.waited())
                .map_err(|error| changes.refused(e, id, error))?;
            Ok(value)
        });
        let result = match result {
            Ok(value) => {
                let mut insert = e.commit_insert(id, changes.by.take(), grant, e.waited());
                commit(e, (tx, begun), &value, Recorded::By(&mut insert))
                    .map(|()| value)
                    .map_err(|error| e.write_error(id, error))
            }
            Err(error) => Err(either(e.abandon(id, tx, || error))),
        };
        match result {
            Err(error) if error.is_serialization() && attempt < retries => attempt += 1,
            done => return done,
        }
    }
}

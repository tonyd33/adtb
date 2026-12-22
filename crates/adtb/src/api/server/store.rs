use adtb_lang::capability::RootKind;
use adtb_lang::kernel::{Build, Terms};
use adtb_lang::types::{RelId, Ty};

use std::sync::Arc;

use crate::exec::{Grant, Val};
use crate::runtime::Runtime;
use crate::write::{Bounds, Holding, Items, Leave, Local, Recorded, Replan, Text, Txn, either};

use super::super::{Entered, Error, Position, TxnId};
use super::tables::CommitBy;

#[derive(Default)]
pub(super) struct Changes {
    rows: Vec<(RelId, bool, Val)>,
}

impl Changes {
    pub(super) fn insert(&mut self, relation: RelId, row: Val) {
        self.rows.push((relation, true, row));
    }

    pub(super) fn delete(&mut self, relation: RelId, row: Val) {
        self.rows.push((relation, false, row));
    }

    /// Apply the rows in `tx`, charging the statement to `grant`, or to a grant of its own when
    /// `None`.
    pub(super) fn apply<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
        grant: Option<&Arc<Grant>>,
    ) -> Result<(), crate::write::Error> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let mut terms = Terms::default();
        let mut params = Vec::new();
        let mut changes = Vec::new();
        for (rel, insert, row) in &self.rows {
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
            grant: grant.cloned(),
            ..Bounds::default()
        };
        e.db.statements(Leave::system(), tx, text, &mut Local::default(), bounds)
            .map(|_| ())
            .map_err(|failure| failure.error)
    }
}

pub(super) fn run<R: Runtime, T>(
    e: &Entered<'_, R>,
    (write, by): (bool, Option<&CommitBy<'_>>),
    body: &mut impl FnMut(&Entered<'_, R>, &Txn, TxnId, &mut Changes) -> Result<T, Error>,
) -> Result<T, Error> {
    run_under(e, (write, by), None, body)
}

/// Run `body` as [`run`] does, its changes charged to `grant`.
pub(super) fn run_under<R: Runtime, T>(
    e: &Entered<'_, R>,
    (write, by): (bool, Option<&CommitBy<'_>>),
    grant: Option<&Arc<Grant>>,
    body: &mut impl FnMut(&Entered<'_, R>, &Txn, TxnId, &mut Changes) -> Result<T, Error>,
) -> Result<T, Error> {
    let begin = &mut |e: &Entered<'_, R>, id| {
        let tx = if write {
            e.begin(id)?
        } else {
            e.begin_read(id, false)?
        };
        Ok((tx, ()))
    };
    run_committing(e, grant, body, begin, &mut |e, id, (tx, ()), _| {
        e.commit_as((id, tx), by, grant).map(drop)
    })
}

/// Run `body` as [`run`] does in a write transaction. Returns its value, the commit's position
/// and the attempts made.
pub(super) fn run_committed<R: Runtime, T>(
    e: &Entered<'_, R>,
    by: &CommitBy<'_>,
    body: &mut impl FnMut(&Entered<'_, R>, &Txn, TxnId, &mut Changes) -> Result<T, Error>,
) -> Result<(T, Position, u32), Error> {
    let mut attempts = 0;
    let begin = &mut |e: &Entered<'_, R>, id| {
        attempts += 1;
        Ok((e.begin(id)?, ()))
    };
    let mut at = None;
    let value = run_committing(e, None, body, begin, &mut |e, id, (tx, ()), _| {
        at = Some(e.commit_as((id, tx), Some(by), None)?);
        Ok(())
    })?;
    let at = at.expect("a run that returns has committed");
    Ok((value, Position::from(at), attempts))
}

/// Run `body` as [`run`] does in a write transaction begun in the order of replans, committing
/// it with the hold on what registered calls run held, and passing its value, that hold and the
/// commit's place in that order to `install` once it commits.
pub(super) fn run_holding<R: Runtime, T>(
    e: &Entered<'_, R>,
    by: &CommitBy<'_>,
    body: &mut impl FnMut(&Entered<'_, R>, &Txn, TxnId, &mut Changes) -> Result<T, Error>,
    install: &mut impl FnMut(&T, &Holding<'_, R>, Replan),
) -> Result<T, Error> {
    let begin = &mut |e: &Entered<'_, R>, id| e.db.begin_ordered(|| e.begin(id));
    run_committing(e, None, body, begin, &mut |e, id, (tx, since), value| {
        let mut insert = match e.commit_insert(id, by, None) {
            Ok(insert) => insert,
            Err(err) => return Err(either(e.abandon(id, tx, || err))),
        };
        let recorded = Recorded::By(&mut insert);
        (e.db
            .commit_holding((tx, since), recorded, |h, at| install(value, h, at)))
        .map_err(|err| e.write_error(id, err))
    })
}

/// Run `body` as [`run_under`] does in a transaction `begin` begins, committing with `commit`.
fn run_committing<R: Runtime, T, B, C>(
    e: &Entered<'_, R>,
    grant: Option<&Arc<Grant>>,
    body: &mut impl FnMut(&Entered<'_, R>, &Txn, TxnId, &mut Changes) -> Result<T, Error>,
    begin: &mut impl FnMut(&Entered<'_, R>, TxnId) -> Result<(Txn, B), Error>,
    commit: &mut C,
) -> Result<T, Error>
where
    C: FnMut(&Entered<'_, R>, TxnId, (Txn, B), &T) -> Result<(), Error>,
{
    let retries = e.settings.lock(&e.rt).retries;
    let mut attempt = 0;
    loop {
        let id = e.txn_id();
        let (tx, begun) = begin(e, id)?;
        let mut changes = Changes::default();
        let result = body(e, &tx, id, &mut changes).and_then(|value| {
            changes
                .apply(e, &tx, grant)
                .map_err(|error| e.write_error(id, error))?;
            Ok(value)
        });
        let result = match result {
            Ok(value) => commit(e, id, (tx, begun), &value).map(|()| value),
            Err(error) => Err(either(e.abandon(id, tx, || error))),
        };
        match result {
            Err(error) if error.is_serialization() && attempt < retries => attempt += 1,
            done => return done,
        }
    }
}

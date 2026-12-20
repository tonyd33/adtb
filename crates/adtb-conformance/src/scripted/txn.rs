//! Named interactive transactions and asserted principals.

use std::collections::BTreeMap;

use adtb::{
    AdHocTransaction, CallOptions, CancelToken, Database, Error, InTxn, TxnCallOptions, TxnOptions,
    Value,
};
use adtb_lang::textual::{self, Form};
use adtb_lang::types::Ty;
use adtb_sim::SimRuntime;

use crate::parity;

use super::role::{Sent, Typed, typed};
use super::session::{Differs, refused, settled};
use super::{Head, Step};

/// The transactions a script holds open, by name.
pub(super) type Txns<'a> = BTreeMap<String, AdHocTransaction<'a, SimRuntime>>;

/// Returns the principal the step's `assert` prefix states, a value of the schema's `Principal`.
pub(super) fn asserted(db: &Database<SimRuntime>, step: &Step) -> Result<Option<Value>, Differs> {
    let Some(printed) = &step.assert else {
        return Ok(None);
    };
    let schema = db.schema();
    let ty = Ty::Data {
        def: schema.principal,
        args: Vec::new(),
        ctors: None,
    };
    textual::parse(printed, &Form::of(&schema, &ty))
        .map(Some)
        .map_err(|e| Differs::at(step, format!("`{printed}` is no principal: {e}")))
}

/// Returns the transaction the step's `in` prefix names.
pub(super) fn named<'t, 'a>(
    txns: &'t mut Txns<'a>,
    step: &Step,
) -> Result<Option<&'t mut AdHocTransaction<'a, SimRuntime>>, Differs> {
    match &step.txn {
        None => Ok(None),
        Some(name) => txns
            .get_mut(name)
            .map(Some)
            .ok_or_else(|| Differs::at(step, format!("no transaction `{name}` is open"))),
    }
}

/// Returns the options of the step's call of a transaction, its cancel token already cancelled
/// when the step states `cancelled`.
pub(super) fn call_options(step: &Step) -> TxnCallOptions {
    let cancel = step.cancelled.then(|| {
        let token = CancelToken::new();
        token.cancel();
        token
    });
    TxnCallOptions {
        cancel,
        ..TxnCallOptions::default()
    }
}

/// Returns how the step's body ended, sent as one call in process for the asserted principal
/// or as one call of the transaction the step names.
pub(super) fn texted(
    db: &Database<SimRuntime>,
    txns: &mut Txns<'_>,
    step: &Step,
) -> Result<Sent, Differs> {
    let got = match named(txns, step)? {
        Some(t) => {
            let got = t.query_text(&step.body, &[], &call_options(step));
            parity::noted_in(t, &got);
            got
        }
        None => {
            let opts = CallOptions {
                assert: asserted(db, step)?,
                ..CallOptions::default()
            };
            let got = db.query_text(&step.body, &[], &opts);
            parity::noted_text(db, &got);
            got.map(|r| r.items)
        }
    };
    Ok(match got {
        Err(e) => Sent::Refused(e),
        Ok(results) => match results.into_iter().map(typed).collect() {
            Err(e) => Sent::Failed(e),
            Ok(results) => Sent::Done(results),
        },
    })
}

/// Run a `begin`, `commit` or `rollback` step.
pub(super) fn ended<'a>(
    db: &'a Database<SimRuntime>,
    txns: &mut Txns<'a>,
    step: &Step,
    positions: &mut BTreeMap<String, String>,
) -> Result<(), Differs> {
    let (got, want): (Result<(), Error>, _) = match &step.head {
        Head::Begin {
            name,
            read_only,
            deferrable,
            id,
            error,
        } => {
            if txns.contains_key(name) {
                return Err(Differs::at(step, format!("transaction `{name}` is open")));
            }
            bindable(step, positions, id.as_ref())?;
            let opts = TxnOptions {
                read_only: *read_only,
                deferrable: *deferrable,
                assert: asserted(db, step)?,
                ..TxnOptions::default()
            };
            let got = db.begin(&opts);
            parity::noted_begin(&got);
            let got = got.map(|t| {
                if let Some(id) = id {
                    positions.insert(id.clone(), format!("TxnId({})", t.id().get()));
                }
                txns.insert(name.clone(), t);
            });
            (got, error)
        }
        Head::Commit {
            name,
            position,
            error,
            ..
        } => {
            bindable(step, positions, position.as_ref())?;
            let got = taken(txns, step, name)?.commit(None);
            parity::noted_commit(&got);
            let got = got.map(|p| {
                if let Some(at) = position {
                    let shown = format!("Position {{ epoch: {}, lsn: {} }}", p.epoch, p.lsn);
                    positions.insert(at.clone(), shown);
                }
            });
            (got, error)
        }
        Head::Rollback { name, error } => {
            let got = taken(txns, step, name)?.rollback();
            parity::noted_end("Rollback", &got);
            (got, error)
        }
        _ => unreachable!("only begin, commit and rollback end"),
    };
    let got = got.map(|()| Vec::new()).map_err(|e| refused(&e));
    settled(step, want.clone(), got, "the outcome differs")
}

fn bindable(
    step: &Step,
    positions: &BTreeMap<String, String>,
    name: Option<&String>,
) -> Result<(), Differs> {
    match name.filter(|n| positions.contains_key(*n)) {
        Some(n) => Err(Differs::at(step, format!("`${n}` is bound already"))),
        None => Ok(()),
    }
}

fn taken<'a>(
    txns: &mut Txns<'a>,
    step: &Step,
    name: &str,
) -> Result<AdHocTransaction<'a, SimRuntime>, Differs> {
    txns.remove(name)
        .ok_or_else(|| Differs::at(step, format!("no transaction `{name}` is open")))
}

/// Returns the type of the elements, form and elements of the rows a call in a transaction
/// returned, and whether they are the value of a registered transaction committing with it.
pub(super) fn pending(got: InTxn) -> Result<(bool, Typed), Error> {
    match got {
        InTxn::Rows(rows) => typed(rows.value).map(|r| (false, r)),
        InTxn::Pending(rows) => typed(rows).map(|r| (true, r)),
    }
}

//! A bundle's budget clause: the share of the query memory budget and the workers its running
//! calls may hold.

use adtb_lang::ast::{Expr, ExprKind, Lit, RecordExpr};
use adtb_lang::textual::read_float;
use adtb_lang::types::Base;

use crate::write::Share;

use super::Error;

/// Returns the share the budget clause `r` states: `memory`, a fraction of the query memory
/// budget above 0 and at most 1, and `workers`, a whole number of worker threads from 1, each at
/// most once and either may be left out.
///
/// Refuse with `Invalid` naming the field: a field of another name, a field stated twice, and a
/// value out of its range or no literal.
pub(super) fn share(r: &RecordExpr) -> Result<Share, Error> {
    let RecordExpr::Fields(fields, _) = r else {
        return Err(Error::invalid(
            "a bundle's budget is a record of `memory` and `workers`",
        ));
    };
    let (mut memory, mut workers) = (None, None);
    for (name, value) in fields {
        let twice = || Error::invalid(format!("a bundle's budget states `{}` twice", name.text));
        match name.text.as_str() {
            "memory" if memory.is_none() => memory = Some(fraction(value)?),
            "workers" if workers.is_none() => workers = Some(count(value)?),
            "memory" | "workers" => return Err(twice()),
            other => {
                return Err(Error::invalid(format!(
                    "a bundle's budget has no field `{other}`: it states `memory` and `workers`"
                )));
            }
        }
    }
    Ok(Share::new(memory, workers))
}

fn fraction(e: &Expr) -> Result<f64, Error> {
    let text = match &e.kind {
        ExprKind::Lit(Lit::Decimal(t) | Lit::Float(t) | Lit::Int(t)) => Some(t),
        _ => None,
    };
    text.and_then(|t| read_float(false, t, Base::F64))
        .filter(|m| *m > 0.0 && *m <= 1.0)
        .ok_or_else(|| {
            Error::invalid("a bundle's budget `memory` is a fraction above 0 and at most 1")
        })
}

fn count(e: &Expr) -> Result<usize, Error> {
    let text = match &e.kind {
        ExprKind::Lit(Lit::Int(t)) => Some(t),
        _ => None,
    };
    text.and_then(|t| t.parse::<usize>().ok())
        .filter(|w| *w >= 1 && i32::try_from(*w).is_ok())
        .ok_or_else(|| {
            Error::invalid("a bundle's budget `workers` is a whole number from 1 below 2^31")
        })
}

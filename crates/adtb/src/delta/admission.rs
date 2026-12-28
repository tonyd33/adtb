use adtb_lang::capability::RootKind;
use adtb_lang::kernel::{Tm, Var};
use adtb_lang::limit::Spent;
use adtb_lang::norm::NormalProgram;
use adtb_lang::schema::Committed;

use crate::exec;
use crate::plan::{self, Catalog};

use super::{Broken, Refusal};

/// Returns each constraint and check of `schema` without an index-bounded incremental check
/// over the indexes `catalog` describes, or with an incremental check or a query that validates
/// it over the empty change that the executor cannot compile, by qualified name, with why; empty
/// when the schema admits every one.
///
/// Errors:
/// - [`AdmissionError::Broken`] with the guarantee of the checker that planning a check breaks.
/// - [`AdmissionError::Exec`] with the constraint and the executor's failure to compile one of its
///   queries for another reason than a form it does not run.
/// - [`AdmissionError::Spent`] when building the incremental checks spends past the allowance of the
///   text this thread compiles.
pub(crate) fn refusals(
    schema: &Committed,
    normal: &NormalProgram,
    catalog: &Catalog,
) -> Result<Vec<Refusal>, AdmissionError> {
    let mut terms = normal.terms().clone();
    let checks = match super::compile(schema, normal, &mut terms, catalog) {
        Ok(checks) => checks,
        Err(super::Unadmitted::Refused(why)) => {
            return Ok(why);
        }
        Err(super::Unadmitted::Internal(b)) => return Err(AdmissionError::Broken(b)),
        Err(super::Unadmitted::Spent(s)) => return Err(AdmissionError::Spent(s)),
    };
    let mut out = Vec::new();
    for c in &checks {
        for d in &c.deltas {
            let why = uncompiled(&c.name, exec::compile(schema, catalog, &d.plan, &|| Ok(())))?;
            out.extend(why.map(|detail| Refusal {
                constraint: c.name.clone(),
                detail,
            }));
        }
    }
    let roots: Vec<(Tm, Vec<Var>)> = checks.iter().map(|c| (c.whole(), Vec::new())).collect();
    let terms = adtb_lang::kernel::ValidTerms::new(schema, terms, &roots)
        .map_err(|e| AdmissionError::Broken(Broken::IllTyped(e)))?;
    for c in &checks {
        let options = plan::Options::default();
        let planned = plan::plan(
            schema,
            normal,
            catalog,
            terms.valid(),
            c.whole(),
            RootKind::Constraint,
            options,
        );
        let whole = match planned.map_err(plan::Error::broken) {
            Ok(whole) => whole,
            Err(Ok(b)) => return Err(AdmissionError::Broken(Broken::WholePlan(b))),
            Err(Err(plan::Error::Spent(spent))) => return Err(AdmissionError::Spent(spent)),
            Err(Err(e)) => {
                out.push(Refusal {
                    constraint: c.name.clone(),
                    detail: e.to_string(),
                });
                continue;
            }
        };
        let why = uncompiled(&c.name, exec::compile(schema, catalog, &whole, &|| Ok(())))?;
        out.extend(why.map(|detail| Refusal {
            constraint: c.name.clone(),
            detail,
        }));
    }
    out.dedup();
    Ok(out)
}

/// Why the admission of a schema's constraints did not finish.
#[derive(Debug)]
pub(crate) enum AdmissionError {
    Broken(Broken),
    /// Compiling a query of this constraint fails in this class.
    Exec(String, exec::Error),
    /// The text this thread compiles spent past its allowance.
    Spent(Spent),
}

/// Returns the form the executor does not run that a program of `constraint` uses, or `None`
/// when it compiled.
fn uncompiled<T>(
    constraint: &str,
    compiled: Result<T, exec::Error>,
) -> Result<Option<String>, AdmissionError> {
    match compiled {
        Ok(_) => Ok(None),
        Err(exec::Error::Unsupported(why)) => Ok(Some(why)),
        Err(exec::Error::Spent(spent)) => Err(AdmissionError::Spent(spent)),
        Err(e) => Err(AdmissionError::Exec(constraint.to_owned(), e)),
    }
}

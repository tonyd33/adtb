//! The programs registered queries and transactions run: those of each one's `Current` row of
//! `catalog::plans`, held from when the row is written, and built again at open.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::kernel::Tm;
use adtb_lang::schema::Committed;

use crate::exec;
use crate::plan::IndexId;
use crate::plan::explain::Node;
use crate::runtime::Runtime;

use super::{Bounds, Broken, Database, Error, Text, Txn};

/// The plan and program of one term of a statement.
#[derive(Debug)]
pub(crate) struct HeldTerm {
    plan: crate::plan::Plan,
    program: Arc<exec::Program>,
}

impl HeldTerm {
    pub(super) fn plan(&self) -> &crate::plan::Plan {
        &self.plan
    }

    pub(super) fn program(&self) -> &Arc<exec::Program> {
        &self.program
    }
}

/// The plan and program of each term of a statement of one registered query or transaction, or
/// the error planning it fails with.
pub(crate) type HeldTerms = BTreeMap<Tm, Result<HeldTerm, Error>>;

/// The programs of the `Current` row of one registered query or transaction.
#[derive(Debug)]
pub(crate) struct HeldPlan {
    plan: i64,
    /// The query or transaction, as `bundle::name`.
    call: String,
    terms: HeldTerms,
    /// The indexes quarantined when it was planned, which it reads none of.
    quarantined: BTreeSet<IndexId>,
}

impl HeldPlan {
    /// Returns the id of its row of `catalog::plans`.
    pub(crate) fn plan(&self) -> i64 {
        self.plan
    }

    /// Returns the plan and program of term `t`.
    ///
    /// Fail with the error planning `t` failed with, and with `Broken::Unheld` when it holds
    /// nothing for `t`.
    pub(super) fn term(&self, t: Tm) -> Result<&HeldTerm, Error> {
        match self.terms.get(&t) {
            Some(held) => held.as_ref().map_err(Error::clone),
            None => Err(Broken::Unheld {
                call: self.call.clone(),
                term: t,
            }
            .into()),
        }
    }
}

/// What a call of a registered query or transaction runs.
#[derive(Clone, Debug)]
pub(crate) enum Runs {
    Held(Arc<HeldPlan>),
    /// It has no plan: planning it failed with this error.
    Unplanned(exec::Error),
}

/// What the engine holds for one registered query or transaction.
#[derive(Clone, Debug)]
pub(crate) enum HeldCall {
    Runs(Runs),
    /// Its `Current` row is not the plan the engine makes of it now, and the open writes
    /// nothing to replace it.
    Stale,
}

/// How a statement comes by the program of a term of its own.
pub(super) enum Planning<'a> {
    /// It plans the term.
    Fresh,
    /// It plans the term and keeps its plan and program.
    Holding(RefCell<HeldTerms>),
    /// It runs what a registered call holds and plans nothing.
    Held(&'a Runs),
}

impl<R: Runtime> Database<R> {
    /// Returns the operators of term `t` of `text` as a statement of `tx` would run it, and the
    /// plan and program of each term of the statement, or the error planning it fails with.
    pub(crate) fn hold(&self, tx: &Txn, text: Text<'_>, t: Tm) -> Result<(Node, HeldTerms), Error> {
        let mut s = self.stmt(tx, text, t, 0, (&Bounds::default(), None), self.rt.now())?;
        s.hold_plans();
        let node = tx.noted(s.explain())?;
        let mut terms: Vec<Tm> = s.sources().collect();
        let mut seen = BTreeSet::new();
        while let Some(t) = terms.pop() {
            if seen.insert(t) {
                terms.extend(s.terms().children(t));
                s.hold_term(t);
            }
        }
        Ok((node, s.take_held().ok_or(Broken::Unreachable)?))
    }

    /// Returns the plan and program of `plan`, compiled over `schema`.
    pub(super) fn held_term(
        &self,
        schema: &Committed,
        plan: crate::plan::Plan,
    ) -> Result<HeldTerm, Error> {
        let program = self.compiled(schema, &plan)?;
        Ok(HeldTerm {
            plan,
            program: Arc::new(program),
        })
    }

    /// Returns `terms`, the programs of row `plan` of `catalog::plans` of `call`, as
    /// `bundle::name`, planned with the indexes quarantined now left out.
    pub(crate) fn held_plan(&self, plan: i64, call: String, terms: HeldTerms) -> HeldPlan {
        HeldPlan {
            plan,
            call,
            terms,
            quarantined: self.quarantined_indexes(),
        }
    }

    /// Returns whether the indexes quarantined now are not those `held` was planned without.
    pub(crate) fn quarantine_moved(&self, held: &HeldPlan) -> bool {
        held.quarantined != self.quarantined_indexes()
    }

    /// Hold `held`, by row of `catalog::registered`, as what later calls of each run.
    pub(crate) fn hold_plans(&self, held: BTreeMap<i64, HeldCall>) {
        self.stats.queries().held(&self.rt).extend(held);
    }

    /// Returns what the engine holds for registered call `call`, by its row of
    /// `catalog::registered`, `None` when it holds nothing.
    pub(crate) fn held(&self, call: i64) -> Option<HeldCall> {
        self.stats.queries().held(&self.rt).get(&call).cloned()
    }
}

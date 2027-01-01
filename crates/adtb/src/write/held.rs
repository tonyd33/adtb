//! The programs registered queries, transactions and imported functions run: those of each
//! one's `Current` row of `catalog::plans`, held from when the row is written, and built again at
//! open.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::ids::engine_rel;
use adtb_lang::kernel::Tm;
use adtb_lang::limit::Purse;
use adtb_lang::schema::Committed;
use adtb_lang::types::{RelId, Ty};
use adtb_sys::lock::{Lock, LockGuard};

use crate::exec::{self, Val};
use crate::mvcc::{Conflict, On, Xid};
use crate::plan::{HeapId, IndexId, Node};
use crate::runtime::Runtime;

use super::{Bounds, Broken, Database, Error, Recorded, Text, Txn, either};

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

    pub(super) fn into_program(self) -> Arc<exec::Program> {
        self.program
    }
}

/// The plan and program of each term of a statement of one registered query, transaction or
/// imported function, or the error planning it fails with.
pub(crate) type HeldTerms = BTreeMap<Tm, Result<HeldTerm, Error>>;

/// The indexes quarantined at one moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Quarantined(BTreeSet<IndexId>);

/// Returns the name of the relation given and the text of the row of it given, of the type given, as
/// the version a bundle pins has both.
pub(crate) struct Told(pub(crate) Box<Tells>);

type Tells = dyn Fn(RelId, &Ty, &Val) -> Option<(String, String)> + Send + Sync;

adtb_sys::debug_name!(Told);

/// The programs of one registered query, transaction or imported function.
#[derive(Debug)]
pub(crate) struct HeldPlan {
    /// Its `Current` row of `catalog::plans`, `None` for one that has no row.
    plan: Option<i64>,
    /// The query, transaction or function, as `registration::name`.
    call: String,
    terms: HeldTerms,
    /// The indexes quarantined before it was planned, which it reads none of.
    quarantined: Quarantined,
    /// How its bundle sees a row it rejects, when the bundle pins a version before the current one.
    pub(super) told: Option<Told>,
}

impl HeldPlan {
    /// Returns the id of its row of `catalog::plans`, `None` when it has none.
    pub(crate) fn plan(&self) -> Option<i64> {
        self.plan
    }

    /// Returns whether one of its programs reads a heap of `heaps`: its plan's estimates are of the
    /// statistics of the heaps they read.
    fn reads_any(&self, heaps: &BTreeMap<HeapId, u64>) -> bool {
        let planned = self.terms.values().filter_map(|t| t.as_ref().ok());
        (planned.flat_map(|t| &t.program.reads().heaps)).any(|h| heaps.contains_key(h))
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

/// What a call of a registered query, transaction or imported function runs.
#[derive(Clone, Debug)]
pub(crate) enum Runs {
    Held(Arc<HeldPlan>),
    /// It has no plan: planning it failed with this error.
    Unplanned(Error),
}

impl Runs {
    /// Returns the id of the row of `catalog::plans` whose programs it runs, `None` when it
    /// runs none.
    pub(crate) fn plan(&self) -> Option<i64> {
        match self {
            Runs::Held(held) => held.plan(),
            Runs::Unplanned(_) => None,
        }
    }
}

/// What a text's statements run.
#[derive(Debug)]
pub(crate) enum Origin {
    /// Ad hoc text, which plans each statement, paying from what checking it left, or a
    /// statement of the engine's own, which pays from the purse of no text.
    AdHoc(Purse),
    /// A registered call, which runs what its callable holds and plans nothing.
    Registered(Runs),
}

impl Origin {
    /// Returns the id of the row of `catalog::plans` whose programs it runs, `None` when it
    /// runs none.
    pub(crate) fn plan(&self) -> Option<i64> {
        match self {
            Origin::AdHoc(_) => None,
            Origin::Registered(runs) => runs.plan(),
        }
    }
}

/// A place in the order of one open's snapshots that replans plan in and commits of what they
/// plan, each taken under the hold on what calls run: a snapshot sees every commit of a lower
/// place and none of a higher one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Replan(u64);

/// The places taken so far in the order of replans, and the last commit of what one planned.
#[derive(Debug, Default)]
pub(super) struct Order {
    next: u64,
    /// The place and transaction of the last commit through [`Database::commit_holding`].
    committed: Option<(Replan, Xid)>,
    /// How many commits through [`Database::commit_holding`] another snapshot was taken beside.
    #[cfg(any(test, feature = "testing"))]
    beside: u64,
}

impl Order {
    fn take(&mut self) -> Replan {
        let at = Replan(self.next);
        self.next += 1;
        at
    }
}

/// What the calls of each callable of one registration run, by its position, with the place in
/// the order of replans it is current as of.
#[derive(Debug, Default)]
pub(crate) struct HeldSlots(Lock<BTreeMap<usize, (Replan, Runs)>>);

/// The hold on what every registration's calls run. A replan or registration holds it across
/// the begin of its snapshot, and across the commit of its rows of `catalog::plans` and the
/// install of their programs; an admission holds it across reading what its call runs.
pub(crate) struct Holding<'d, R: Runtime> {
    order: LockGuard<'d, Order>,
    rt: &'d R,
}

impl HeldSlots {
    /// Returns what the calls of callable `at` run, `None` when nothing is held for it.
    pub(crate) fn runs<R: Runtime>(&self, h: &Holding<'_, R>, at: usize) -> Option<Runs> {
        self.0.lock(h.rt).get(&at).map(|(_, runs)| runs.clone())
    }

    /// Returns whether a gather of a heap of `heaps` may move the estimates of the plan of callable
    /// `at`: not when its programs read none of them.
    pub(crate) fn estimates_from<R: Runtime>(
        &self,
        h: &Holding<'_, R>,
        at: usize,
        heaps: &BTreeMap<HeapId, u64>,
    ) -> bool {
        match self.0.lock(h.rt).get(&at) {
            Some((_, Runs::Held(held))) => held.reads_any(heaps),
            Some((_, Runs::Unplanned(_))) | None => true,
        }
    }

    /// Hold `runs`, current as of place `replan` in the order of replans, for the calls of
    /// callable `at`, unless it holds what is current as of a later place already, or `runs` is
    /// the refusal of a plan past the allowance of its text and it holds anything.
    pub(crate) fn hold<R: Runtime>(
        &self,
        h: &Holding<'_, R>,
        at: usize,
        replan: Replan,
        runs: Runs,
    ) {
        let mut slots = self.0.lock(h.rt);
        let spent = matches!(runs, Runs::Unplanned(Error::Spent(_)));
        if !(slots.get(&at)).is_some_and(|(held, _)| spent || *held > replan) {
            slots.insert(at, (replan, runs));
        }
    }
}

/// Returns the failure of a call that finds nothing held for its callable: `call`, as
/// `registration::name`, with body `body`, or none.
pub(crate) fn unheld(call: Option<(String, Tm)>) -> Error {
    match call {
        Some((call, term)) => Broken::Unheld { call, term }.into(),
        None => Broken::Unreachable.into(),
    }
}

/// Returns the failure of a call of `call` of registration `registration`, which no engine
/// serves now.
pub(crate) fn unserved(registration: &str, call: &str) -> Error {
    Broken::Unserved(format!("{registration}::{call}")).into()
}

/// The most bytes of the operators of a plan the engine stores, a part of a call's memory: beside
/// them it makes the two texts of its row and reads those of the row before.
const SHOWN: usize = 8 << 20;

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
    /// Returns the operators of term `t` of `text` as a statement of `tx` would run it, one that
    /// says so in place of those that take more than [`SHOWN`], and the plan and program of each
    /// term of the statement, or the error planning it fails with.
    pub(crate) fn hold(&self, tx: &Txn, text: Text<'_>, t: Tm) -> Result<(Node, HeldTerms), Error> {
        let mut s = self.stmt(
            tx,
            text,
            t,
            0,
            &Bounds::suspending(super::grant::unbounded()),
            None,
            self.rt.now(),
        )?;
        s.hold_plans();
        let shown = exec::Budget::new(SHOWN)
            .admit(SHOWN)
            .ok_or(Broken::Unreachable)?;
        let node = tx.noted(s.explain(&shown)).or_else(|e| match e {
            Error::Exec(exec::Error::StatementLimit(_)) => Ok(Node::new(
                "Unshown",
                "past the memory of a stored plan",
                Vec::new(),
            )),
            e => Err(e),
        })?;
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

    /// Returns the plan and program of `plan`, compiled over `schema` until `stop` stops it.
    pub(super) fn held_term(
        &self,
        schema: &Committed,
        plan: crate::plan::Plan,
        stop: &super::Stop,
    ) -> Result<HeldTerm, Error> {
        let program = self.compiled(schema, &plan, stop)?;
        Ok(HeldTerm {
            plan,
            program: Arc::new(program),
        })
    }

    /// Begin a transaction with `begin` under the hold on what calls run. Returns it with the
    /// place of its snapshot in the order of replans.
    pub(crate) fn begin_ordered<E>(
        &self,
        begin: impl FnOnce() -> Result<Txn, E>,
    ) -> Result<(Txn, Replan), E> {
        let mut h = self.calls_held();
        let tx = begin()?;
        Ok((tx, h.order.take()))
    }

    /// Returns how many commits through [`Database::commit_holding`] a transaction began beside,
    /// through [`Database::begin_ordered`] after the committing one began and before it committed.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn replans_beside(&self) -> u64 {
        self.calls_held().order.beside
    }

    /// Returns the indexes quarantined now.
    pub(crate) fn quarantined(&self) -> Quarantined {
        Quarantined(self.quarantined_indexes())
    }

    /// Returns `terms`, the programs of `call`, as `registration::name`, whose row of
    /// `catalog::plans` is `plan`, `None` for a callable with no row, planned after
    /// `quarantined` was taken.
    pub(crate) fn held_plan(
        &self,
        plan: Option<i64>,
        call: String,
        terms: HeldTerms,
        quarantined: Quarantined,
        told: Option<Told>,
    ) -> HeldPlan {
        HeldPlan {
            plan,
            call,
            terms,
            quarantined,
            told,
        }
    }

    /// Returns whether the indexes quarantined now are not those `held` was planned without.
    pub(crate) fn quarantine_moved(&self, held: &HeldPlan) -> bool {
        held.quarantined != self.quarantined()
    }

    /// Returns the hold on what every registration's calls run, waiting for it.
    pub(crate) fn calls_held(&self) -> Holding<'_, R> {
        Holding {
            order: self.stats.queries().holding(&self.rt),
            rt: &self.rt,
        }
    }

    /// Commit `tx`, begun at place `since` by [`Database::begin_ordered`], recorded as `recorded`
    /// says, and once it commits pass `install` the hold on what calls run and the commit's
    /// place, held across both.
    ///
    /// Fail with a serialization failure on `catalog::plans`, abandoning `tx`, when another
    /// commit through this method came after `since`.
    pub(crate) fn commit_holding(
        &self,
        tx: Txn,
        since: Replan,
        recorded: Recorded<'_>,
        install: impl FnOnce(&Holding<'_, R>, Replan),
    ) -> Result<(), Error> {
        let (placed, described) = match self.recorded_rows(&tx, recorded) {
            Ok(rows) => rows,
            Err(e) => return Err(self.abandoned(tx, e)),
        };
        let mut h = self.calls_held();
        if let Some((at, by)) = h.order.committed
            && at > since
        {
            let plans =
                i64::try_from(engine_rel::PLANS.id().raw()).expect("a catalog id fits 63 bits");
            let conflict = Conflict::later_commit(On::Kept(plans), by);
            return Err(self.abandoned(tx, conflict.into()));
        }
        let by = tx.xid();
        self.commit_placed(tx, placed, described).map_err(either)?;
        let at = h.order.take();
        #[cfg(any(test, feature = "testing"))]
        if at.0 > since.0 + 1 {
            h.order.beside += 1;
        }
        if let Some(by) = by {
            h.order.committed = Some((at, by));
        }
        install(&h, at);
        Ok(())
    }
}

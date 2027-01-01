//! The stored plans of registered queries and transactions, the rows of `catalog::plans`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::ids::{CatFieldId, engine_ctor as k, engine_field as f, engine_rel};
use adtb_lang::limit;
use adtb_lang::schema::Schema;
use adtb_lang::types::RelId;
use adtb_sys::worker::OwnThread;

use crate::catalog::engine_relation;
use crate::exec::{self, Val};
use crate::runtime::Runtime;
use crate::write::{self, Charge, EngineRow, Holding, Runs};

use super::super::bundle::Header;
use super::super::command::Old;
use super::super::server::service;
use super::super::stop::Stops;
use super::super::text::Payer;
use super::super::{Engine, Error, OWNER_ROLE, OpenError, TxnId, pinned};
use super::{Callable, Checked, Entry, prepared};
use crate::plan::{HeapId, Node, json_text};

/// The fields of a row of `catalog::plans`, in the order [`Engine::replan_in`] gives them.
const PLAN: [CatFieldId; 8] = [
    f::PLANS_ID,
    f::PLANS_QUERY,
    f::PLANS_RELEASE,
    f::PLANS_CREATED,
    f::PLANS_STATE,
    f::PLANS_MEMORY_GRANT,
    f::PLANS_TEXT,
    f::PLANS_DOCUMENT,
];

/// Which queries and transactions a replan plans, and when it writes a row for one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum Owed<'g> {
    /// Each one, writing a row where it has no `Current` row, or one whose grant or release is
    /// not the engine's, or whose plan, its figures hidden, differs.
    Shape,
    /// Those with a `Current` row whose plan reads a heap of these, gathered again, writing a row
    /// where its plan differs.
    Gathered(&'g BTreeMap<HeapId, u64>),
    /// Each one, writing a row where it has no `Current` row or its plan differs.
    Both,
}

/// Why a replan writes a row of `catalog::plans` as a callable's `Current` row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Replanned {
    /// It had no `Current` row.
    First,
    /// Its calls take another memory grant.
    Grant,
    /// Another engine release made its row.
    Release,
    /// Its row holds a document this release does not read.
    Unread,
    /// Its plan, estimates and actual counts hidden, differs.
    Plan,
    /// Only its estimates differ.
    Statistics,
}

impl Replanned {
    /// Returns the value of the `"replanned"` member of the row's document, `None` where it has
    /// none.
    fn named(self) -> Option<&'static str> {
        match self {
            Replanned::First | Replanned::Statistics => None,
            Replanned::Grant => Some("grant"),
            Replanned::Release => Some("release"),
            Replanned::Unread => Some("unread"),
            Replanned::Plan => Some("plan"),
        }
    }
}

/// What a planned callable runs.
#[derive(Debug)]
struct PlannedRun {
    /// The position of its registration among those planned.
    registration: usize,
    /// Its own position in that registration.
    callable: usize,
    runs: Runs,
}

/// What a replan planned.
#[derive(Debug)]
pub(in super::super) struct Planned {
    /// What each callable planned runs.
    held: Vec<PlannedRun>,
    /// Whether it wrote a row.
    wrote: bool,
}

impl Planned {
    /// Hold what each callable of `served`, the registrations planned, runs, under `h`, as
    /// current at place `replan` in the order of replans.
    pub(in super::super) fn install<R: Runtime>(
        &self,
        served: &[&Checked],
        h: &Holding<'_, R>,
        replan: write::Replan,
    ) {
        for PlannedRun {
            registration: c,
            callable: at,
            runs,
        } in &self.held
        {
            served[*c].held.hold(h, *at, replan, runs.clone());
        }
    }
}

impl Checked {
    /// Returns what pays for its plans when it is a bundle the file did not hold before this open.
    fn unaccepted(&self) -> Option<&Payer> {
        (self.header.is_some() && self.payer.is_new()).then_some(&self.payer)
    }

    /// Returns the failure of a call of callable `at` that finds nothing held for it.
    fn unheld(&self, at: usize) -> write::Error {
        let e = self.entries.get(at);
        write::unheld(e.map(|e| (format!("{}::{}", self.name, e.name), e.body)))
    }

    /// Returns the position of query or transaction `query`.
    pub(in super::super) fn declared_at(&self, query: &str) -> Option<usize> {
        (self.entries.iter()).position(|e| e.kind != Callable::Fn && e.name == query)
    }
}

/// The `Current` row of `catalog::plans` of one registered query or transaction.
#[derive(Clone, Debug)]
pub(in super::super) struct Stored {
    id: i64,
    text: String,
    document: String,
    row: Val,
}

/// A plan as text.
pub(in super::super) struct ShownPlan<'p> {
    pub(in super::super) document: &'p str,
    pub(in super::super) text: &'p str,
}

impl Stored {
    /// Returns the plan's `document` and `text`.
    pub(in super::super) fn shown(&self) -> ShownPlan<'_> {
        ShownPlan {
            document: &self.document,
            text: &self.text,
        }
    }

    /// Returns why a replan that planned `node`, whose calls take `grant`, writes a row in
    /// place of this one under `owed`, `None` when it keeps this one.
    fn replaced(
        &self,
        layout: &EngineRow<8>,
        node: &Node,
        grant: &Val,
        owed: Owed<'_>,
    ) -> Option<Replanned> {
        if layout.get(&self.row, 5) != Some(grant) {
            return Some(Replanned::Grant);
        }
        if layout.get(&self.row, 2) != Some(&Val::text(RELEASE)) {
            return Some(Replanned::Release);
        }
        match node.written(&self.document, true) {
            None => Some(Replanned::Unread),
            Some(false) => Some(Replanned::Plan),
            Some(true) => (owed != Owed::Shape
                && node.written(&self.document, false) != Some(true))
            .then_some(Replanned::Statistics),
        }
    }
}

/// The engine release a plan this engine makes records.
const RELEASE: &str = env!("CARGO_PKG_VERSION");

/// Returns the value of constructor `ctor` of `catalog::PlanState`.
fn state(schema: &Schema, ctor: adtb_lang::ids::CatCtorId) -> Result<Val, write::Error> {
    let c = (schema.ids().ctor_of(ctor)).ok_or(write::Broken::EngineCtor {
        ctor,
        detail: "is not declared".into(),
    })?;
    Ok(Val::ctor(c.index(), Vec::new()))
}

impl<R: Runtime> Engine<R> {
    /// Returns the `Current` row of `catalog::plans` of each registered query and transaction,
    /// by its row of `catalog::registered`, as `tx` reads them.
    pub(in super::super) fn stored_plans(
        &self,
        tx: &write::Txn,
    ) -> Result<(BTreeMap<i64, Stored>, i64), write::Error> {
        let schema = self.schema();
        let layout = EngineRow::new(schema, k::PLAN, PLAN)?;
        let current = state(schema, k::PLAN_CURRENT)?;
        let rel = engine_relation(schema, engine_rel::PLANS);
        let mut out = BTreeMap::new();
        let mut next = 1;
        for row in self.db.relation_rows(tx, rel, None)? {
            let field = |i: usize| layout.get(&row, i).ok_or(write::Broken::PlanRow);
            let (Val::Int(id), Val::Int(query)) = (field(0)?, field(1)?) else {
                return Err(write::Broken::PlanRow.into());
            };
            next = next.max(id + 1);
            let (Val::Text(text), Val::Text(document)) = (field(6)?, field(7)?) else {
                return Err(write::Broken::PlanRow.into());
            };
            if *field(4)? == current {
                let stored = Stored {
                    id: *id,
                    text: text.to_string(),
                    document: document.to_string(),
                    row: row.clone(),
                };
                out.insert(*query, stored);
            }
        }
        Ok((out, next))
    }

    /// Returns the `Current` row of `catalog::plans` of call `query` of bundle `bundle`, as `tx`
    /// reads it, `None` when it has none.
    pub(in super::super) fn stored_plan(
        &self,
        tx: &write::Txn,
        bundle: &str,
        query: &str,
    ) -> Result<Option<Stored>, write::Error> {
        let Some(call) = self.deployed.read(&self.rt).call_id(bundle, query) else {
            return Ok(None);
        };
        Ok(self.stored_plans(tx)?.0.remove(&call))
    }

    /// Plan in `tx` each callable of `served` that `owed` covers. For each query and transaction
    /// whose `Current` row of `catalog::plans` `owed` replaces, or that has none, pass to `write`
    /// that row's deletion, the row marked `Superseded` and its plan as its new `Current` row, recording in its
    /// document why it replaced the row. Returns what each runs, as `tx` commits them, and
    /// whether it wrote a row.
    ///
    /// An imported function and a callable of a registration with no header have no row.
    ///
    /// A callable the engine cannot plan yet, or not within the allowance of an accepted text, has
    /// no `Current` row, and runs its refusal; one past it that runs a plan already keeps both. A
    /// registration the file did not hold pays for its plans
    /// from `new`: fail with `Spent` when it cannot.
    pub(in super::super) fn replan_in(
        &self,
        tx: &write::Txn,
        served: &[&Checked],
        owed: Owed<'_>,
        new: Option<&Payer>,
        call_id: &dyn Fn(&Checked, &str) -> Option<i64>,
        write: &mut dyn FnMut(RelId, bool, Val),
    ) -> Result<Planned, write::Error> {
        let quarantined = self.db.quarantined();
        let schema = self.schema();
        let rel = engine_relation(schema, engine_rel::PLANS);
        let layout = EngineRow::new(schema, k::PLAN, PLAN)?;
        let superseded = state(schema, k::PLAN_SUPERSEDED)?;
        let current = state(schema, k::PLAN_CURRENT)?;
        let (stored, mut next) = self.stored_plans(tx)?;
        let mut out = Planned {
            held: Vec::new(),
            wrote: false,
        };
        let created = Val::Instant(self.clock());
        for (ci, c) in served.iter().enumerate() {
            let grant = self.db.call_grant(c.header.as_ref().map(Header::share));
            let grant = Val::Int(i64::try_from(grant).unwrap_or(i64::MAX));
            let payer = new.map(Payer::for_a_run);
            let covers = |at: usize, e: &Entry| {
                let row = (e.kind != Callable::Fn)
                    .then(|| call_id(c, &e.name))
                    .flatten();
                let covered = match owed {
                    Owed::Shape | Owed::Both => true,
                    Owed::Gathered(heaps) => {
                        row.is_some_and(|r| stored.contains_key(&r))
                            && c.held.estimates_from(&self.db.calls_held(), at, heaps)
                    }
                };
                covered.then_some(row)
            };
            for PlannedCall {
                at,
                row,
                name,
                plan: planned,
            } in Self::planned(&self.db, self.clock(), tx, c, payer.as_ref(), covers)?
            {
                let mut supersede = |s: &Stored| {
                    write(rel, false, s.row.clone());
                    write(rel, true, layout.with(&s.row, 4, superseded.clone()));
                };
                let had = row.and_then(|r| stored.get(&r));
                let (node, terms) = match planned {
                    Ok(planned) => planned,
                    Err(e) => {
                        let runs_on = matches!(e, write::Error::Spent(_))
                            && c.held.runs(&self.db.calls_held(), at).is_some();
                        if let Some(s) = had.filter(|_| !runs_on) {
                            supersede(s);
                            out.wrote = true;
                        }
                        out.held.push(PlannedRun {
                            registration: ci,
                            callable: at,
                            runs: Runs::Unplanned(e),
                        });
                        continue;
                    }
                };
                let held = |plan, terms| {
                    let served = c.entries[at].served.as_ref();
                    let told = served.map(|_| pinned::told(c.compiled.shared_schema(), schema));
                    let held = (self.db).held_plan(plan, name, terms, quarantined.clone(), told);
                    PlannedRun {
                        registration: ci,
                        callable: at,
                        runs: Runs::Held(Arc::new(held)),
                    }
                };
                let Some(call) = row else {
                    out.held.push(held(None, terms));
                    continue;
                };
                let why = match had {
                    None => Replanned::First,
                    Some(s) => match s.replaced(&layout, &node, &grant, owed) {
                        None => {
                            out.held.push(held(Some(s.id), terms));
                            continue;
                        }
                        Some(why) => {
                            supersede(s);
                            why
                        }
                    },
                };
                let document = match why.named() {
                    None => node.document(&[]),
                    Some(why) => node.document(&[("replanned", json_text(why))]),
                };
                write(
                    rel,
                    true,
                    layout.row([
                        Val::Int(next),
                        Val::Int(call),
                        Val::text(RELEASE),
                        created.clone(),
                        current.clone(),
                        grant.clone(),
                        Val::text(&node.text()),
                        Val::text(&document),
                    ]),
                );
                out.held.push(held(Some(next), terms));
                out.wrote = true;
                next += 1;
            }
        }
        Ok(out)
    }

    /// Replan, as [`Engine::replanned`] does, each stored plan of a served bundle that reads a
    /// heap gathered since the plans that read it were last replanned. One that fails leaves those
    /// heaps to the next.
    pub(in super::super) fn replan(
        &self,
        charge: Charge<'_>,
        stop: &write::Stop,
    ) -> Result<(), write::Error> {
        let gathers = self.db.unplanned_gathers();
        if gathers.is_empty() {
            return Ok(());
        }
        let served: Vec<_> = self.registered.lock(&self.rt).clone();
        let moved = |c: &Checked| {
            let held = self.db.calls_held();
            (0..c.entries.len()).any(|at| c.held.estimates_from(&held, at, &gathers))
        };
        let served: Vec<&Checked> = served.iter().map(|c| &**c).filter(|c| moved(c)).collect();
        self.replanned(&served, Owed::Gathered(&gathers), None, charge, stop)?;
        self.db.replanned_after(&gathers);
        Ok(())
    }

    /// Record `release` in place of the engine's in each `Current` row of `catalog::plans`, as
    /// one committed transaction.
    #[cfg(any(test, feature = "testing"))]
    pub(in super::super) fn restamp_plans(&self, release: &str) -> Result<(), write::Error> {
        let schema = self.schema();
        let rel = engine_relation(schema, engine_rel::PLANS);
        let layout = EngineRow::new(schema, k::PLAN, PLAN)?;
        let tx = self.db.begin()?;
        let grant = self.db.engine_grant();
        let done = self.stored_plans(&tx).and_then(|(stored, _)| {
            let old = stored.values().map(|s| s.row.clone()).collect();
            let new = (stored.values())
                .map(|s| layout.with(&s.row, 2, Val::text(release)))
                .collect();
            self.swap_rows_in(&tx, &grant, schema, rel, Old::Rows(old), new)
        });
        match done {
            Ok(()) => {
                let waited = write::Waited::here();
                let mut insert = self.commit_insert(TxnId::NONE, None, Some(&grant), waited);
                (self.db.commit(tx, write::Recorded::By(&mut insert))).map(drop)
            }
            Err(e) => Err(self.db.abandoned(tx, e)),
        }
    }

    /// Plan each callable of every served registration, as [`Engine::replanned`] does under
    /// [`Owed::Shape`], each registration on its own.
    ///
    /// Fail with `RegistrationRefused` naming the registration whose planning failed.
    pub(in super::super) fn plan_served(&self) -> Result<(), OpenError> {
        let served: Vec<_> = self.registered.lock(&self.rt).clone();
        let stop = write::Stop::parking(OwnThread::current());
        for c in &served {
            let refused = |reason| OpenError::RegistrationRefused {
                bundle: c.name.clone(),
                reason,
            };
            let e = self.enter().map_err(refused)?;
            e.replanned(&[&**c], Owed::Shape, c.unaccepted(), Charge::Own, &stop)
                .map_err(|err| refused(e.write_error(TxnId::NONE, err)))?;
        }
        Ok(())
    }

    /// Plan `served` as [`Engine::replan_in`] does, first in an untracked read, and write the
    /// rows in a transaction of its own only when a row is owed. Hold what each callable runs,
    /// as one step with the commit of its rows, as current at the place of the read or the
    /// commit in the order of replans. Plan again, up to the engine's retries, while the
    /// transaction fails with a serialization failure. Write the rows under the grant
    /// `charge` names, waiting for it and for another writer as `stop` says.
    ///
    /// Postconditions: when no row is owed, no transaction began, so no id was taken and nothing
    /// was logged, unless `new` pays, whose registration has no row yet.
    fn replanned(
        &self,
        served: &[&Checked],
        owed: Owed<'_>,
        new: Option<&Payer>,
        charge: Charge<'_>,
        stop: &write::Stop,
    ) -> Result<(), write::Error> {
        if served.is_empty() {
            return Ok(());
        }
        let retries = self.settings.lock(&self.rt).retries;
        let mut attempt = 0;
        loop {
            match self.replanned_once(served, owed, new, charge, stop) {
                Err(
                    write::Error::Serialization { .. }
                    | write::Error::Exec(exec::Error::Serialization(_)),
                ) if attempt < retries => {
                    attempt += 1;
                }
                done => return done,
            }
        }
    }

    /// Plan `served` once, as [`Engine::replanned`] does.
    ///
    /// Fail with a serialization failure when another replan or registration committed after
    /// the transaction began.
    fn replanned_once(
        &self,
        served: &[&Checked],
        owed: Owed<'_>,
        new: Option<&Payer>,
        charge: Charge<'_>,
        stop: &write::Stop,
    ) -> Result<(), write::Error> {
        let deployed = self.deployed.read(&self.rt);
        let call_id = |c: &Checked, name: &str| deployed.call_id(&c.name, name);
        if new.is_none() {
            let (look, at) = self.db.begin_ordered(|| self.db.begin_untracked())?;
            let looked = self.replan_in(&look, served, owed, new, &call_id, &mut |_, _, _| {});
            self.db.end_untracked(look);
            let looked = looked?;
            if !looked.wrote {
                drop(deployed);
                looked.install(served, &self.db.calls_held(), at);
                return Ok(());
            }
        }
        let grant = self.db.charge(charge, stop)?;
        let _writer = self.bundle_writer(stop, &grant)?;
        let (tx, since) = self.db.begin_ordered(|| self.db.begin())?;
        let (mut old, mut new_rows) = (BTreeSet::new(), BTreeSet::new());
        let planned = self.replan_in(&tx, served, owed, new, &call_id, &mut |_, insert, row| {
            if insert {
                new_rows.insert(row)
            } else {
                old.insert(row)
            };
        });
        drop(deployed);
        let rel = engine_relation(self.schema(), engine_rel::PLANS);
        let done = planned.and_then(|planned| {
            if !new_rows.is_empty() {
                self.swap_rows_in(&tx, &grant, self.schema(), rel, Old::Rows(old), new_rows)?;
            }
            Ok(planned)
        });
        match done {
            Ok(planned) => {
                let waited = write::Waited::here();
                let mut insert = self.commit_insert(TxnId::NONE, None, Some(&grant), waited);
                let recorded = write::Recorded::By(&mut insert);
                (self.db).commit_holding(tx, since, recorded, |h, at| {
                    planned.install(served, h, at);
                })
            }
            Err(e) => Err(self.db.abandoned(tx, e)),
        }
    }

    /// Returns the registration served now as `checked` is, of its name and with its calls, for
    /// a call of `call`. A handle taken before its bundle registered again calls through it.
    ///
    /// Fail with `Broken::Unserved` when none is served.
    pub(in super::super) fn served_as(
        &self,
        checked: &Checked,
        call: &str,
    ) -> Result<Arc<Checked>, write::Error> {
        let served = self.registered.lock(&self.rt);
        let named = served.iter().find(|c| c.name == checked.name);
        if let Some(spent) = named.and_then(|c| c.refused) {
            return Err(write::Error::Spent(spent));
        }
        let rows = checked.entries.iter().map(|e| &e.row);
        let same = |c: &&Arc<Checked>| {
            c.name == checked.name && c.entries.iter().map(|e| &e.row).eq(rows.clone())
        };
        let found = served.iter().find(same).cloned();
        found.ok_or_else(|| write::unserved(&checked.name, call))
    }

    /// Returns what a call of callable `at` of `checked` runs: the programs of its `Current`
    /// plan, its refusal when it has no plan. When `replan` gives the stops of a call that may
    /// replan and the indexes quarantined now are not those it was planned without, replan every
    /// served registration under [`Owed::Shape`] first; a replan that fails leaves the programs
    /// held, whose probes of a quarantined index the store answers from the heaps.
    ///
    /// Fail as the database refuses every call when it does, and when nothing is held for it, as
    /// the store refuses a transaction, else with `Broken::Unheld`.
    pub(in super::super) fn runs_of(
        &self,
        checked: &Checked,
        at: usize,
        replan: Option<&Stops<'_>>,
    ) -> Result<Runs, write::Error> {
        self.db.admit_database()?;
        let held = || checked.held.runs(&self.db.calls_held(), at);
        let Some(runs) = held() else {
            self.db.txns().admits()?;
            return Err(checked.unheld(at));
        };
        if let Runs::Held(h) = &runs
            && let Some(stops) = replan
            && self.db.quarantine_moved(h.as_ref())
        {
            let served: Vec<_> = self.registered.lock(&self.rt).clone();
            let served: Vec<&Checked> = served.iter().map(|c| &**c).collect();
            if self
                .replanned(
                    &served,
                    Owed::Shape,
                    None,
                    Charge::Call(&self.db.engine_grant()),
                    &stops.waiting(&self.rt),
                )
                .is_ok()
            {
                return held().ok_or_else(|| checked.unheld(at));
            }
        }
        Ok(runs)
    }

    /// Fail with `RegistrationRefused` naming the first of `served`, before the open that
    /// registers them commits a row of it, that is a bundle the file did not hold and whose plans
    /// are past its allowance.
    pub(in super::super) fn plan_new(
        db: &write::Database<R>,
        served: &[Checked],
        clock: i64,
    ) -> Result<(), OpenError> {
        for c in served {
            let Some(payer) = c.unaccepted().map(Payer::for_a_run) else {
                continue;
            };
            let planned = db.begin_untracked().and_then(|tx| {
                let planned = Self::planned(db, clock, &tx, c, Some(&payer), |_, _| Some(None));
                db.end_untracked(tx);
                planned
            });
            // Planning it again once its rows are committed meets any other failure.
            if let Err(write::Error::Spent(spent)) = planned {
                return Err(OpenError::RegistrationRefused {
                    bundle: c.name.clone(),
                    reason: Error::invalid(spent.to_string()),
                });
            }
        }
        Ok(())
    }

    /// Returns the plan of each callable of `c` that `covers` gives a row of
    /// `catalog::registered` for, `None` where it has none, served at the version it pins and
    /// unbound to arguments, with its position, that row and its name as `registration::name`:
    /// its operators and the programs of its terms, or the error planning it failed with where
    /// the engine cannot plan it yet. A new registration pays from `payer`, and fails with `Spent`
    /// past it; an accepted one, with none, has that error for each callable past the whole
    /// allowance of its text.
    fn planned(
        db: &write::Database<R>,
        clock: i64,
        tx: &write::Txn,
        c: &Checked,
        payer: Option<&Payer>,
        covers: impl Fn(usize, &Entry) -> Option<Option<i64>>,
    ) -> Result<Vec<PlannedCall>, write::Error> {
        let caller = service(db.schema(), OWNER_ROLE);
        let mut whole = None;
        let mut out = Vec::new();
        for (at, e) in c.entries.iter().enumerate() {
            let Some(row) = covers(at, e) else {
                continue;
            };
            let (mut p, t) = prepared(c, e, &[], caller.clone());
            let vars = e.served.as_ref().map_or(&e.params, |s| &s.params);
            // A plan reads no parameter's value.
            p.params
                .extend(vars.iter().flatten().map(|x| (*x, Val::record(Vec::new()))));
            let name = format!("{}::{}", c.name, e.name);
            let hold = || db.hold(tx, p.text(clock), t);
            let held = match payer {
                Some(payer) => payer.pay(c, |_| hold()),
                None => {
                    let whole = whole.get_or_insert_with(|| Payer::again(&c.text));
                    whole.for_a_run().pay(c, |_| hold())
                }
            };
            let held = held.and_then(|(node, terms)| match spent_in(&terms) {
                Some(spent) => Err(write::Error::Spent(spent)),
                None => Ok((node, terms)),
            });
            let refused = match &held {
                Err(write::Error::Spent(_)) => payer.is_none(),
                Err(write::Error::Exec(exec::Error::Unsupported(_))) => true,
                _ => false,
            };
            let plan = match held {
                Err(e) if !refused => return Err(e),
                held => held,
            };
            out.push(PlannedCall {
                at,
                row,
                name,
                plan,
            });
        }
        Ok(out)
    }
}

/// Returns the refusal of the first of `terms` whose plan spent past the allowance of the text.
fn spent_in(terms: &write::HeldTerms) -> Option<limit::Spent> {
    terms.values().find_map(|held| match held {
        Err(write::Error::Spent(spent)) => Some(*spent),
        _ => None,
    })
}

/// The operators of a planned query or transaction and the programs of its terms, or the error
/// planning it failed with.
type PlanOf = Result<(Node, write::HeldTerms), write::Error>;

/// A callable planned.
struct PlannedCall {
    /// Its position.
    at: usize,
    /// Its row of `catalog::registered`, where it has a row of `catalog::plans`.
    row: Option<i64>,
    /// Its name as `registration::name`.
    name: String,
    plan: PlanOf,
}

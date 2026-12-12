//! The stored plans of registered queries and transactions, the rows of `catalog::plans`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::ids::{CatFieldId, engine_ctor as k, engine_field as f, engine_rel};
use adtb_lang::schema::Schema;
use adtb_lang::types::RelId;

use crate::catalog::engine_relation;
use crate::exec::{self, Val};
use crate::runtime::Runtime;
use crate::write::{self, EngineRow, HeldCall, Runs};

use super::super::bundle::Header;
use super::super::command::Old;
use super::super::{Engine, OpenError, TxnId};
use super::{Callable, Checked, prepared};
use crate::plan::explain::{Node, json_text};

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
pub(in super::super) enum Owed {
    /// Each one, writing a row where it has no `Current` row, or one whose grant or release is
    /// not the engine's, or whose plan, its figures hidden, differs.
    Shape,
    /// Those with a `Current` row, writing a row where its plan differs.
    Changed,
    /// Each one, writing a row where it has no `Current` row or its plan differs.
    Both,
}

/// What a replan planned.
#[derive(Debug, Default)]
pub(in super::super) struct Planned {
    /// What each query and transaction planned runs, by its row of `catalog::registered`.
    held: BTreeMap<i64, HeldCall>,
    /// Those it wrote a row for, with why: empty where none was `Current`.
    written: BTreeMap<i64, &'static str>,
}

impl Planned {
    /// Returns what each query and transaction planned runs, by its row of
    /// `catalog::registered`.
    pub(in super::super) fn held(self) -> BTreeMap<i64, HeldCall> {
        self.held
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

impl Stored {
    /// Returns the plan's `document` and `text`.
    pub(in super::super) fn shown(&self) -> (&str, &str) {
        (&self.document, &self.text)
    }

    /// Returns why a replan that planned `node`, whose calls take `grant`, writes a row in
    /// place of this one under `owed`, `None` when it keeps this one. A document this release
    /// does not read is replaced.
    fn replaced(
        &self,
        layout: &EngineRow<8>,
        (node, grant): (&Node, &Val),
        owed: Owed,
    ) -> Option<&'static str> {
        if layout.get(&self.row, 5) != Some(grant) {
            return Some("grant");
        }
        if layout.get(&self.row, 2) != Some(&Val::text(RELEASE)) {
            return Some("release");
        }
        match node.written(&self.document, true) {
            None => Some("unread"),
            Some(false) => Some("plan"),
            Some(true) => (owed != Owed::Shape
                && node.written(&self.document, false) != Some(true))
            .then_some("statistics"),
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

    /// Plan in `tx` each query and transaction of `served` whose id `call_id` gives and that
    /// `owed` covers. For each whose `Current` row of `catalog::plans` `owed` replaces, pass to
    /// `write` that row's deletion, the row marked `Superseded` and its plan as its new `Current`
    /// row, recording in its document why it replaced the row. Returns what each runs, as `tx`
    /// commits them, and those it wrote a row for.
    ///
    /// A query or transaction the engine cannot plan yet has no row, and runs its refusal.
    pub(in super::super) fn replan_in(
        &self,
        tx: &write::Txn,
        (served, owed): (&[&Checked], Owed),
        call_id: &dyn Fn(&Checked, &str) -> Option<i64>,
        write: &mut dyn FnMut(RelId, bool, Val),
    ) -> Result<Planned, write::Error> {
        let schema = self.schema();
        let rel = engine_relation(schema, engine_rel::PLANS);
        let layout = EngineRow::new(schema, k::PLAN, PLAN)?;
        let superseded = state(schema, k::PLAN_SUPERSEDED)?;
        let current = state(schema, k::PLAN_CURRENT)?;
        let (stored, mut next) = self.stored_plans(tx)?;
        let mut out = Planned::default();
        let created = Val::Instant(self.clock());
        let wants = |call: i64| owed != Owed::Changed || stored.contains_key(&call);
        for c in served {
            let grant = self.db.call_grant(c.header.as_ref().map(Header::share));
            let grant = Val::Int(i64::try_from(grant).unwrap_or(i64::MAX));
            for (call, name, planned) in
                self.planned(tx, c, |name| call_id(c, name).filter(|i| wants(*i)))?
            {
                let (node, terms) = match planned {
                    Ok(planned) => planned,
                    Err(e) => {
                        out.held.insert(call, HeldCall::Runs(Runs::Unplanned(e)));
                        continue;
                    }
                };
                let was = stored.get(&call);
                let why = was.map_or(Some(""), |s| s.replaced(&layout, (&node, &grant), owed));
                let Some(why) = why else {
                    let s = was.expect("a row is kept only where there is one");
                    let held = self.db.held_plan(s.id, name, terms);
                    out.held
                        .insert(call, HeldCall::Runs(Runs::Held(Arc::new(held))));
                    continue;
                };
                if let Some(s) = was {
                    write(rel, false, s.row.clone());
                    write(rel, true, layout.with(&s.row, 4, superseded.clone()));
                }
                let document = match why {
                    "" | "statistics" => node.document(&[]),
                    why => node.document(&[("replanned", json_text(why))]),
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
                let held = self.db.held_plan(next, name, terms);
                out.held
                    .insert(call, HeldCall::Runs(Runs::Held(Arc::new(held))));
                out.written.insert(call, why);
                next += 1;
            }
        }
        Ok(out)
    }

    /// Replan each stored plan of a served bundle whose plan changed, as
    /// [`Engine::replanned`] does.
    pub(in super::super) fn replan(&self) -> Result<(), write::Error> {
        let served: Vec<_> = self.registered.lock(&self.rt).clone();
        let served: Vec<&Checked> = served.iter().map(|c| &**c).collect();
        self.replanned(&served, Owed::Changed)
    }

    /// Record `release` in place of the engine's in each `Current` row of `catalog::plans`, as
    /// one committed transaction.
    #[cfg(any(test, feature = "testing"))]
    pub(in super::super) fn restamp_plans(&self, release: &str) -> Result<(), write::Error> {
        let schema = self.schema();
        let rel = engine_relation(schema, engine_rel::PLANS);
        let layout = EngineRow::new(schema, k::PLAN, PLAN)?;
        let tx = self.db.begin()?;
        let done = self.stored_plans(&tx).and_then(|(stored, _)| {
            let old = stored.values().map(|s| s.row.clone()).collect();
            let new = (stored.values())
                .map(|s| layout.with(&s.row, 2, Val::text(release)))
                .collect();
            self.swap_rows_in(&tx, schema, rel, Old::Rows(old), new)
        });
        match done {
            Ok(()) => self.db.commit(tx).map(drop),
            Err(e) => Err(self.db.abandoned(tx, e)),
        }
    }

    /// Plan each query and transaction of every served bundle, as [`Engine::replanned`] does
    /// under [`Owed::Shape`], each bundle on its own.
    ///
    /// Fail with `RegistrationRefused` naming the bundle whose planning failed, except on an open
    /// that writes nothing, which holds nothing for it.
    pub(in super::super) fn plan_served(&self) -> Result<(), OpenError> {
        let served: Vec<_> = self.registered.lock(&self.rt).clone();
        for c in &served {
            let refused = |reason| OpenError::RegistrationRefused {
                bundle: c.name.clone(),
                reason,
            };
            let e = self.enter().map_err(refused)?;
            match e.replanned(&[&**c], Owed::Shape) {
                Err(_) if self.pager.opens_unwritten() => {}
                done => done.map_err(|err| refused(e.write_error(TxnId(0), err)))?,
            }
        }
        Ok(())
    }

    /// Plan `served` as [`Engine::replan_in`] does, first in an untracked read, and write the
    /// rows in a transaction of its own only when a row is owed. On an open that writes nothing,
    /// write none, and hold as stale each whose row is owed because it has none, or its release
    /// or plan, its figures hidden, differs.
    ///
    /// Postconditions: when no row is owed, no transaction began, so no id was taken and nothing
    /// was logged.
    fn replanned(&self, served: &[&Checked], owed: Owed) -> Result<(), write::Error> {
        if served.is_empty() {
            return Ok(());
        }
        let deployed = self.deployed.read(&self.rt);
        let call_id = |c: &Checked, name: &str| deployed.call_id(&c.name, name);
        let look = self.db.begin_untracked()?;
        let looked = self.replan_in(&look, (served, owed), &call_id, &mut |_, _, _| {});
        self.db.end_untracked(look);
        let mut looked = looked?;
        if looked.written.is_empty() {
            self.db.hold_plans(looked.held);
            return Ok(());
        }
        if self.pager.opens_unwritten() {
            for (call, why) in &looked.written {
                if !matches!(*why, "grant" | "statistics") {
                    looked.held.insert(*call, HeldCall::Stale);
                }
            }
            self.db.hold_plans(looked.held);
            return Ok(());
        }
        let tx = self.db.begin()?;
        let (mut old, mut new_rows) = (BTreeSet::new(), BTreeSet::new());
        let planned = self.replan_in(&tx, (served, owed), &call_id, &mut |_, insert, row| {
            if insert {
                new_rows.insert(row)
            } else {
                old.insert(row)
            };
        });
        let rel = engine_relation(self.schema(), engine_rel::PLANS);
        let done = planned.and_then(|planned| {
            if !new_rows.is_empty() {
                self.swap_rows_in(&tx, self.schema(), rel, Old::Rows(old), new_rows)?;
            }
            Ok(planned)
        });
        let planned = match done {
            Ok(planned) => self.db.commit(tx).map(|_| planned)?,
            Err(e) => return Err(self.db.abandoned(tx, e)),
        };
        self.db.hold_plans(planned.held);
        Ok(())
    }

    /// Returns what a call of `query` of bundle `bundle`, of row `call` of
    /// `catalog::registered`, runs: the programs of its `Current` plan, its refusal when it has
    /// no plan. When the indexes quarantined now are not those it was planned without, replan
    /// every served bundle under [`Owed::Shape`] first.
    ///
    /// Fail as the database refuses every call when it does; then with `Invalid` naming it when
    /// the engine holds nothing for it, and when its stored plan is stale.
    pub(in super::super) fn runs_of(
        &self,
        bundle: &str,
        query: &str,
        call: i64,
    ) -> Result<Runs, write::Error> {
        self.db.admit_database()?;
        let named = format!("`{bundle}::{query}`");
        let mut hold = self.db.held(call);
        if let Some(HeldCall::Runs(Runs::Held(h))) = &hold
            && self.db.quarantine_moved(h)
        {
            let served: Vec<_> = self.registered.lock(&self.rt).clone();
            let served: Vec<&Checked> = served.iter().map(|c| &**c).collect();
            self.replanned(&served, Owed::Shape)?;
            hold = self.db.held(call);
        }
        match hold {
            Some(HeldCall::Runs(runs)) => Ok(runs),
            Some(HeldCall::Stale) => Err(invalid(format!(
                "{named}: its stored plan is stale until an open that writes replans it"
            ))),
            None => Err(invalid(format!("{named} has no stored plan"))),
        }
    }

    /// Returns the plan of each query and transaction of `c` served at the version it pins,
    /// unbound to arguments, with the id `call_id` gives its row of `catalog::registered` and
    /// its name as `bundle::name`: its operators and the programs of its terms, or the error
    /// planning it failed with where the engine cannot plan it yet.
    fn planned(
        &self,
        tx: &write::Txn,
        c: &Checked,
        call_id: impl Fn(&str) -> Option<i64>,
    ) -> Result<Vec<(i64, String, PlanOf)>, write::Error> {
        let caller = self.owner_principal();
        let mut out = Vec::new();
        let planned = |e: &&super::Entry| e.kind != Callable::Fn;
        for e in c.entries.iter().filter(planned) {
            let Some(call) = call_id(&e.name) else {
                continue;
            };
            let (mut p, t) = prepared(c, e, &[], caller.clone());
            let vars = e.served.as_ref().map_or(&e.params, |s| &s.params);
            // A plan reads no parameter's value.
            p.params
                .extend(vars.iter().flatten().map(|x| (*x, Val::record(Vec::new()))));
            let name = format!("{}::{}", c.name, e.name);
            match self.db.hold(tx, self.text_of(&p, &[t]), t) {
                Ok(held) => out.push((call, name, Ok(held))),
                Err(write::Error::Exec(e @ exec::Error::Unsupported(_))) => {
                    out.push((call, name, Err(e)));
                }
                Err(err) => return Err(err),
            }
        }
        Ok(out)
    }
}

fn invalid(detail: String) -> write::Error {
    write::Error::Rejected(write::Rejection::Invalid { detail })
}

/// The operators of a planned query or transaction and the programs of its terms, or the error
/// planning it failed with.
type PlanOf = Result<(Node, write::HeldTerms), exec::Error>;

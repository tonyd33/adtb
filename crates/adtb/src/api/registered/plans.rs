//! The stored plans of registered queries and transactions, the rows of `catalog::plans`.

use std::collections::{BTreeMap, BTreeSet};

use adtb_lang::ids::{CatFieldId, engine_ctor as k, engine_field as f, engine_rel};
use adtb_lang::schema::Schema;
use adtb_lang::types::RelId;

use crate::catalog::engine_relation;
use crate::exec::{self, Val};
use crate::runtime::Runtime;
use crate::write::{self, EngineRow};

use super::super::bundle::Header;
use super::super::command::Old;
use super::super::{Engine, OpenError, TxnId};
use super::{Callable, Checked, prepared};
use crate::plan::explain::Node;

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

/// Which queries and transactions a replan writes rows for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum Owed {
    /// Those with no `Current` row, or one whose grant is not the one their calls take.
    Missing,
    /// Those with a `Current` row whose plan changed.
    Changed,
    /// Both.
    Both,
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
}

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
    /// `owed` covers. For each that has no `Current` row of `catalog::plans`, or whose plan or
    /// grant differs from its row's, pass to `write` that row's deletion, the row marked
    /// `Superseded` and its plan as its new `Current` row. Returns the `Current` plan of each, as
    /// `tx` commits them.
    ///
    /// A query or transaction the engine cannot plan yet has no row.
    pub(in super::super) fn replan_in(
        &self,
        tx: &write::Txn,
        (served, owed): (&[&Checked], Owed),
        call_id: &dyn Fn(&Checked, &str) -> Option<i64>,
        write: &mut dyn FnMut(RelId, bool, Val),
    ) -> Result<BTreeMap<i64, i64>, write::Error> {
        let schema = self.schema();
        let rel = engine_relation(schema, engine_rel::PLANS);
        let layout = EngineRow::new(schema, k::PLAN, PLAN)?;
        let superseded = state(schema, k::PLAN_SUPERSEDED)?;
        let current = state(schema, k::PLAN_CURRENT)?;
        let (stored, mut next) = self.stored_plans(tx)?;
        let mut plan_of = BTreeMap::new();
        if owed == Owed::Missing {
            plan_of.extend(stored.iter().map(|(call, s)| (*call, s.id)));
        }
        let created = Val::Instant(self.clock());
        let wants = |call: i64, grant: &Val| match owed {
            Owed::Missing => stored
                .get(&call)
                .is_none_or(|s| layout.get(&s.row, 5) != Some(grant)),
            Owed::Changed => stored.contains_key(&call),
            Owed::Both => true,
        };
        for c in served {
            let grant = self.db.call_grant(c.header.as_ref().map(Header::share));
            let grant = Val::Int(i64::try_from(grant).unwrap_or(i64::MAX));
            for (call, node) in
                self.planned(tx, c, |name| call_id(c, name).filter(|i| wants(*i, &grant)))?
            {
                let (text, document) = (node.text(), node.document(&[]));
                let was = stored.get(&call);
                let same = |s: &&Stored| {
                    s.text == text
                        && s.document == document
                        && layout.get(&s.row, 5) == Some(&grant)
                };
                if let Some(s) = was.filter(same) {
                    plan_of.insert(call, s.id);
                    continue;
                }
                if let Some(s) = was {
                    write(rel, false, s.row.clone());
                    write(rel, true, layout.with(&s.row, 4, superseded.clone()));
                }
                write(
                    rel,
                    true,
                    layout.row([
                        Val::Int(next),
                        Val::Int(call),
                        Val::text(env!("CARGO_PKG_VERSION")),
                        created.clone(),
                        current.clone(),
                        grant.clone(),
                        Val::text(&text),
                        Val::text(&document),
                    ]),
                );
                plan_of.insert(call, next);
                next += 1;
            }
        }
        Ok(plan_of)
    }

    /// Replan each stored plan of a served bundle whose plan changed, as
    /// [`Engine::replanned`] does.
    pub(in super::super) fn replan(&self) -> Result<(), write::Error> {
        let served: Vec<_> = self.registered.lock(&self.rt).clone();
        let served: Vec<&Checked> = served.iter().map(|c| &**c).collect();
        self.replanned(&served, Owed::Changed)
    }

    /// Plan each query and transaction of every served bundle that has no `Current` row, as
    /// [`Engine::replanned`] does, each bundle on its own.
    ///
    /// Fail with `RegistrationRefused` naming the bundle whose planning failed.
    pub(in super::super) fn plan_served(&self) -> Result<(), OpenError> {
        let served: Vec<_> = self.registered.lock(&self.rt).clone();
        for c in &served {
            let refused = |reason| OpenError::RegistrationRefused {
                bundle: c.name.clone(),
                reason,
            };
            let e = self.enter().map_err(refused)?;
            e.replanned(&[&**c], Owed::Missing)
                .map_err(|err| refused(e.write_error(TxnId(0), err)))?;
        }
        Ok(())
    }

    /// Plan `served` as [`Engine::replan_in`] does, first in an untracked read, and write the
    /// rows in a transaction of its own only when a row is owed.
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
        let mut writes = false;
        let looked = self.replan_in(&look, (served, owed), &call_id, &mut |_, _, _| {
            writes = true;
        });
        self.db.end_untracked(look);
        let looked = looked?;
        if !writes {
            self.db.current_plans(looked);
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
        let done = planned.and_then(|plans| {
            if !new_rows.is_empty() {
                self.swap_rows_in(&tx, self.schema(), rel, Old::Rows(old), new_rows)?;
            }
            Ok(plans)
        });
        let plans = match done {
            Ok(plans) => self.db.commit(tx).map(|_| plans)?,
            Err(e) => return Err(self.db.abandoned(tx, e)),
        };
        self.db.current_plans(plans);
        Ok(())
    }

    /// Returns the plan of each query and transaction of `c` served at the version it pins,
    /// unbound to arguments, with the id `call_id` gives its row of `catalog::registered`.
    fn planned(
        &self,
        tx: &write::Txn,
        c: &Checked,
        call_id: impl Fn(&str) -> Option<i64>,
    ) -> Result<Vec<(i64, Node)>, write::Error> {
        let caller = self.principal(None).map_err(|_| write::Broken::PlanRow)?;
        let mut out = Vec::new();
        let planned = |e: &&super::Entry| e.kind != Callable::Fn;
        for e in c.entries.iter().filter(planned) {
            let Some(call) = call_id(&e.name) else {
                continue;
            };
            let mut p = prepared(c, e, &[], caller.clone());
            let vars = e.served.as_ref().map_or(&e.params, |s| &s.params);
            // A plan reads no parameter's value.
            p.params
                .extend(vars.iter().flatten().map(|x| (*x, Val::record(Vec::new()))));
            let roots = p.roots();
            let t = *roots.first().ok_or(write::Broken::PlanRow)?;
            match self.db.explain(tx, self.text_of(&p, &roots), t) {
                Ok(node) => out.push((call, node)),
                Err(write::Error::Exec(exec::Error::Unsupported(_))) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(out)
    }
}

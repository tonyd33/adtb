//! What ad hoc text of a role reads and writes against what the role holds.

use std::collections::BTreeSet;

use adtb_lang::check::Command;
use adtb_lang::evolve::{DeployedGrant, Granted, Privilege, RowTarget};
use adtb_lang::ids::{
    CatFieldId, CatFunctionId, EngineRel, Rule, Stored, engine_field, engine_rel,
};
use adtb_lang::permission::{self, EffectiveGrants, Mode, Nameable, Requirement, Requirements};
use adtb_lang::reads;
use adtb_lang::schema::Schema;
use adtb_lang::types::{DenialIdx, FnId, RelId};

use crate::catalog::{GrantKind, engine_relation, saturated};
use crate::runtime::Runtime;
use crate::write;

use super::super::cause::Broken;
use super::super::dump::read_by_dump;
use super::super::text::Prepared;
use super::super::{Engine, Error, RejectReason};
use super::session::RoleSession;
use super::tables::{Grant, Tables, deployed};
use super::{Capability, RoleAuthority, denied};

/// The catalog relations the printed schema states.
const SCHEMA_RELATIONS: [EngineRel; 15] = [
    engine_rel::TYPES,
    engine_rel::CONSTRUCTORS,
    engine_rel::CTOR_STATES,
    engine_rel::VALUE_STATES,
    engine_rel::FIELDS,
    engine_rel::RELATIONS,
    engine_rel::NAMED_SETS,
    engine_rel::SET_MEMBERS,
    engine_rel::INDEXES,
    engine_rel::INDEX_CTORS,
    engine_rel::CONSTRAINTS,
    engine_rel::FUNCTIONS,
    engine_rel::DEFAULTS,
    engine_rel::COMPUTED,
    engine_rel::GRANTS,
];

/// The columns whose values reveal rows of constructor relations.
const REVEALING: [CatFieldId; 6] = [
    engine_field::FIELD_VALUES_VALUE,
    engine_field::CONFLICTS_KEYS,
    engine_field::VERIFY_FINDINGS_WITNESS,
    engine_field::PLANS_TEXT,
    engine_field::PLANS_DOCUMENT,
    engine_field::AUDIT_CHANGES,
];

/// What a role held when its text was last checked.
#[derive(Clone, Debug)]
pub(in super::super) struct Holds {
    grants: EffectiveGrants,
    pub(in super::super) monitor: bool,
    pub(in super::super) cancel: bool,
    pub(in super::super) schema_capability: bool,
    /// Whether the role may read every catalog relation the printed schema states.
    pub(in super::super) schema: bool,
    /// Whether the role may read every field of every relation outside the engine's modules.
    data: bool,
    /// The functions the role holds `call fn` on.
    calls: BTreeSet<FnId>,
    pub(super) names: Nameable,
}

pub(super) fn schema_relations(schema: &Schema) -> Vec<RelId> {
    SCHEMA_RELATIONS
        .iter()
        .map(|&id| engine_relation(schema, id))
        .collect()
}

/// The one answer to text a role may not run, whatever the text names.
pub(super) fn refused_text(role: &str) -> Error {
    denied(not_run(role))
}

/// Returns the detail of [`refused_text`].
pub(in super::super) fn not_run(role: &str) -> String {
    format!("role `{role}` may not run this text")
}

impl Holds {
    pub(super) fn may_call(&self, f: FnId) -> bool {
        self.calls.contains(&f)
    }

    fn of<R: Runtime>(e: &Engine<R>, name: &str, grants: &[Grant]) -> Holds {
        let deployed = deployed(grants);
        let held = EffectiveGrants::of(e.schema(), &e.source.grants, &deployed, name);
        let has = |c| grants.iter().any(|g| g.capability(c, name));
        Holds::held(e, held, has, granted_calls(e, name, grants))
    }

    /// Returns what a role holds with relation grants `held`, the capabilities `has` names and
    /// `call fn` on `calls`.
    fn held<R: Runtime>(
        e: &Engine<R>,
        held: EffectiveGrants,
        has: impl Fn(Capability) -> bool,
        calls: BTreeSet<FnId>,
    ) -> Holds {
        let covers = |relations: Vec<RelId>| {
            Requirements::whole(e.schema(), relations)
                .missing(&held, Mode::Ordinary)
                .is_empty()
        };
        let catalog = schema_relations(e.schema());
        let user = (0..e.schema().relations.len() as u32)
            .map(RelId)
            .filter(|r| !e.schema().is_engine(*r))
            .collect();
        let schema = covers(catalog);
        let data = covers(user);
        let names = Nameable::of(e.schema(), &held, calls.clone());
        Holds {
            monitor: has(Capability::Monitor),
            cancel: has(Capability::Cancel),
            schema_capability: has(Capability::Schema),
            schema,
            data,
            calls,
            names,
            grants: held,
        }
    }

    /// Returns what `needs`, of text over `schema`, asks beyond what the role holds. `monitor`
    /// stands for a read of a `sys::` relation or `catalog::plans`, and a column revealing rows
    /// needs a read of every row.
    pub(super) fn lacking(&self, schema: &Schema, needs: &Requirements) -> Vec<Requirement> {
        let mut out: Vec<_> = needs
            .missing(&self.grants, Mode::Ordinary)
            .into_iter()
            .filter(|r| !(self.monitor && monitored(schema, r)))
            .collect();
        if !self.data {
            out.extend(
                needs
                    .iter()
                    .filter(|r| matches!(r, Requirement::ReadField(_, f) | Requirement::ReadRejected(_, f) if REVEALING.contains(f)))
                    .cloned(),
            );
        }
        out
    }

    /// Returns what text `p` reads, writes and dumps beyond what the role holds.
    ///
    /// Fail when the writes of `p` cannot be analysed.
    pub(super) fn lacked_by(&self, p: &Prepared) -> Result<Vec<Requirement>, permission::Error> {
        let needs = p.needs()?;
        let mut lacking = self.lacking(p.schema(), &needs);
        if p.commands()
            .iter()
            .any(|c| matches!(c.command, Command::Dump { .. }))
        {
            let mut read = read_by_dump(p.schema());
            read.extend(schema_relations(p.schema()));
            let dumped = Requirements::whole(p.schema(), read);
            lacking.extend(self.lacking(p.schema(), &dumped));
        }
        Ok(lacking)
    }

    /// Returns whether the role may read every row of the relation variable whose rows violate
    /// generated constraint `rule`; never for a domain, whose rows may be of any relation variable.
    pub(in super::super) fn reads_rule<R: Runtime>(&self, e: &Engine<R>, rule: Rule) -> bool {
        let rel = match rule {
            Rule::Key(r) | Rule::Unique(r, _) | Rule::Reference(r, _) => r,
            Rule::Domain(_) => return false,
        };
        let schema = e.compiled.committed();
        self.lacking(schema, &Requirements::whole(schema, [rel]))
            .is_empty()
    }

    /// Returns whether the role may read what constraint or check `d` reads; not when the read set
    /// of `d` passes its limit.
    ///
    /// Fail with [`write::Broken::NoDenial`] when the engine's program holds no checked term of
    /// `d`.
    pub(in super::super) fn reads_denial<R: Runtime>(
        &self,
        e: &Engine<R>,
        d: DenialIdx,
    ) -> Result<bool, write::Broken> {
        let program = e.compiled.program();
        let (src, module, name) = match d {
            DenialIdx::Constraint(c) => {
                let def = e.schema().constraint(c);
                (program.constraint_source(c), def.module, &def.name)
            }
            DenialIdx::Check(c) => {
                let def = e.schema().check(c);
                (program.check_source(c), def.module, &def.name)
            }
        };
        let Some(src) = src else {
            return Err(write::Broken::NoDenial(format!(
                "{}::{name}",
                e.schema().module(module).name
            )));
        };
        let Ok(read) = reads::of(&e.compiled, src) else {
            return Ok(false);
        };
        let needs = permission::reads(e.schema(), &read);
        Ok(self.lacking(e.schema(), needs.requirements()).is_empty())
    }

    /// Returns `err` with what the role may not read taken out of a violation's report, the
    /// statement refused having violated `violated`.
    pub(super) fn redact<R: Runtime>(
        &self,
        e: &Engine<R>,
        err: Error,
        violated: Option<write::Violated>,
    ) -> Error {
        let Error::Rejected { reason } = err else {
            return err;
        };
        let reason = match reason {
            RejectReason::Violated {
                constraint,
                report,
                redacted,
            } => {
                let visible = match violated {
                    Some(write::Violated::Other(write::Violator::Denial(d))) => {
                        match self.reads_denial(e, d) {
                            Ok(visible) => visible,
                            Err(b) => return Error::internal(Broken::Write(b)),
                        }
                    }
                    _ => false,
                };
                if visible {
                    RejectReason::Violated {
                        constraint,
                        report,
                        redacted,
                    }
                } else {
                    let left = saturated(report.rows().len());
                    RejectReason::Violated {
                        constraint,
                        report: report.withheld(),
                        redacted: redacted.saturating_add(left),
                    }
                }
            }
            RejectReason::KeyViolation { relation, key } => {
                let held = match violated {
                    Some(write::Violated::Key(r)) => self
                        .lacking(e.schema(), &Requirements::whole(e.schema(), [r]))
                        .is_empty(),
                    _ => false,
                };
                RejectReason::KeyViolation {
                    relation,
                    key: if held { key } else { String::new() },
                }
            }
            other => other,
        };
        Error::Rejected { reason }
    }
}

/// Returns the functions `name` holds a grant to call directly.
fn granted_calls<R: Runtime>(e: &Engine<R>, name: &str, grants: &[Grant]) -> BTreeSet<FnId> {
    grants
        .iter()
        .filter(|g| {
            g.grantee == name
                && g.privilege == Privilege::Call
                && !g.dormant
                && g.kind == GrantKind::Log
        })
        .filter_map(|g| match &g.target {
            Some(RowTarget::Granted(Granted::CallFn(id))) => e
                .schema()
                .ids()
                .function_of(Stored::<CatFunctionId>::new(*id).id()),
            _ => None,
        })
        .collect()
}

pub(super) fn unanalysed(e: permission::Error) -> Error {
    Error::internal(Broken::AdhocNoRequirements(e))
}

/// Returns what a role holding exactly `grants`, no capability and no `call fn`, lacks of what ad
/// hoc `text` reads, writes and dumps, by the step of the gate that judges those.
#[cfg(any(test, feature = "testing"))]
pub(in super::super) fn granted_lacking<R: Runtime>(
    e: &Engine<R>,
    text: &str,
    grants: EffectiveGrants,
) -> Result<Vec<Requirement>, Error> {
    let caller = e.principal(None)?;
    let items = Prepared::parsed(text)?;
    let p = Prepared::of_items(&e.over(&e.compiled), &e.explained(), &items, &[], caller)?;
    let holds = Holds::held(e, grants, |_| false, BTreeSet::new());
    holds.lacked_by(&p).map_err(unanalysed)
}

/// Returns whether `deployed` gives `role` the `monitor` capability.
pub(in super::super) fn holds_monitor(deployed: &[DeployedGrant], role: &str) -> bool {
    deployed.iter().any(|g| {
        g.grantee == role
            && g.privilege == Privilege::Capability(Capability::Monitor)
            && g.target.is_none()
            && !g.dormant
    })
}

/// Returns whether `r` reads a `sys::` relation or `catalog::plans`.
pub(in super::super) fn monitored(schema: &Schema, r: &Requirement) -> bool {
    if !matches!(
        r,
        Requirement::ReadConstructor(_)
            | Requirement::ReadField(..)
            | Requirement::ReadRejected(..)
    ) {
        return false;
    }
    let Some(rel) = r.relation().and_then(|id| schema.ids().relation_of(id)) else {
        return false;
    };
    rel == engine_relation(schema, engine_rel::PLANS)
        || schema
            .relation(engine_relation(schema, engine_rel::SESSIONS))
            .module
            == schema.relation(rel).module
}

impl<R: Runtime> RoleAuthority<R> {
    /// Returns what `session`'s role holds now.
    pub(super) fn holds(&self, session: &RoleSession<R>) -> Result<Holds, Error> {
        self.access(false, |e, tx, id, _| {
            let t = Tables::new(e.schema(), id, None);
            self.checked(session, &t, e, tx)?;
            Ok(Holds::of(e, &session.name, &t.grants(e, tx)?))
        })
    }
}

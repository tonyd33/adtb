use std::collections::BTreeSet;
use std::sync::Arc;

use adtb_lang::capability::RootKind;
use adtb_lang::kernel::{Terms, Var};
use adtb_lang::norm::NormalProgram;
use adtb_lang::schema::{Committed, Schema, TypeDefKind};
use adtb_lang::types::{DenialIdx, RelId, Ty, TypeId};

use crate::delta::{self, Delta, Input, Part};
use crate::exec::ctors;
use crate::exec::{self, Held, Shared, Val};
use crate::plan::Catalog;
use crate::runtime::Runtime;

use super::change::ChangeSet;
use super::eval::{Arena, Env, Stmt};
use super::keyed::KeyRow;
use super::schema::RefField;
use super::violation::{Reads, Violations, Violator, denial_row, violate};
use super::{Broken, Error};

/// A constraint or check of the schema, as its incremental checks ready to run.
pub(super) struct Denial {
    of: DenialIdx,
    pub name: String,
    /// The type of the rows its query returns.
    row: Ty,
    /// The relation variables the query reads.
    pub reads: BTreeSet<RelId>,
    pub deltas: Vec<(Delta, Arc<exec::Program>)>,
}

impl Denial {
    /// Returns the constraint or check this is the denial of.
    pub(super) fn of(&self) -> DenialIdx {
        self.of
    }
}

/// Returns the incremental checks of every constraint and check of `schema`, their terms added
/// to `terms`, a copy of `normal`'s arena.
///
/// Errors:
/// - [`Error::Refused`] when a constraint has no index-bounded incremental check.
/// - [`Broken::ChecksSpent`] when building them spends past the allowance of a text.
pub(super) fn denials(
    schema: &Committed,
    normal: &NormalProgram,
    catalog: &Catalog,
    terms: &mut Terms,
) -> Result<Vec<Denial>, Error> {
    let checks = delta::compile(schema, normal, terms, catalog).map_err(|e| match e {
        delta::Unadmitted::Refused(why) => {
            Error::Refused(why.into_iter().map(|r| (r.constraint, r.detail)).collect())
        }
        delta::Unadmitted::Internal(b) => b.into(),
        delta::Unadmitted::Spent(_) => Broken::ChecksSpent.into(),
    })?;
    let mut out = Vec::new();
    for c in checks {
        let of = c.of();
        let mut deltas = Vec::new();
        for d in c.deltas {
            let program = Arc::new(exec::compile(schema, catalog, &d.plan, &|| Ok(()))?);
            deltas.push((d, program));
        }
        let row = denial_row(normal, of).ok_or_else(|| Broken::NoDenial(c.name.clone()))?;
        out.push(Denial {
            of,
            row,
            name: c.name,
            reads: c.reads,
            deltas,
        });
    }
    Ok(out)
}

impl<R: Runtime> Stmt<'_, R> {
    fn field_name(&self, rel: RelId, c: u32, f: &RefField) -> String {
        let r = self.rel(rel);
        if f.header {
            format!("{}.{}", r.qualified, f.name)
        } else {
            format!("{}.{}.{}", r.qualified, r.ctors[c as usize].name, f.name)
        }
    }

    /// Returns whether the statement's reads see a row of `f`'s target, in its constructor set,
    /// with key `k`.
    fn reaches(&self, f: &RefField, k: &Val) -> Result<bool, Error> {
        Ok(self
            .all_by_key(f.target, k)?
            .iter()
            .any(|KeyRow { ctor: c, .. }| f.ctors.as_ref().is_none_or(|s| s.contains(c))))
    }

    /// Check, after the change set is applied, every constraint it can violate: references,
    /// newtype domains, and, but for rows another database committed, the schema's constraints and
    /// checks.
    pub(super) fn check(&self, set: &ChangeSet, viol: &mut Violations) -> Result<(), Error> {
        let schema = &self.db.schema;
        let engine = |r: RelId| schema.module(schema.relation(r).module).engine;
        if !self.db.unadmitted.is_empty()
            && (set.plus().iter().chain(set.minus())).any(|((r, _), _)| !engine(*r))
        {
            return Err(Error::Refused(self.db.unadmitted.clone()));
        }
        self.check_rows(set, viol)?;
        let mut moved: Held<BTreeSet<(RelId, Val)>> = self.rows_in().held();
        for ((r, c), v) in set.minus() {
            let k = self.key_of(*r, v)?;
            if !self
                .all_by_key(*r, &k)?
                .iter()
                .any(|KeyRow { ctor: d, .. }| d == c)
            {
                moved.insert((*r, k))?;
            }
        }
        let targets: BTreeSet<RelId> = moved.iter().map(|(r, _)| *r).collect();
        for (r, fields) in self.referrers(&targets) {
            for (_, (c, u)) in self.referring(r, &fields, &moved)? {
                for f in &fields[c as usize] {
                    if let Some(k) = f.names(&u)?
                        && moved.contains(&(f.target, k.clone()))
                        && !self.reaches(f, &k)?
                    {
                        let row = &self.rel(r).elem;
                        let name = self.field_name(r, c, f);
                        violate(
                            viol,
                            reference(r, c, f),
                            &name,
                            row,
                            [(Reads::Row(r, c), u.clone())],
                        )?;
                    }
                }
            }
        }
        let touched: BTreeSet<RelId> = (set.plus().iter().chain(set.minus()))
            .map(|((r, _), _)| *r)
            .collect();
        for d in self
            .db
            .denials
            .iter()
            .filter(|_| self.leave.is_none_or(super::Leave::judged))
        {
            if d.reads.is_disjoint(&touched) {
                continue;
            }
            for (delta, program) in &d.deltas {
                let params: Vec<(Var, Shared)> = delta
                    .inputs
                    .iter()
                    .map(|i| Ok((i.var, self.input_rows(i, set)?)))
                    .collect::<Result<_, Error>>()?;
                let idle = delta.trigger.is_some_and(|t| {
                    params
                        .iter()
                        .any(|(v, rows)| *v == t && matches!(&**rows, Val::Set(s) if s.is_empty()))
                });
                if idle {
                    continue;
                }
                let report = self.report(program, &params)?;
                let of = Violator::Denial(d.of());
                let rows = report.iter().map(|v| (Reads::Denial(d.of()), v.clone()));
                violate(viol, of, &d.name, &d.row, rows)?;
            }
        }
        Ok(())
    }

    /// Returns the rows the incremental check compiled to `program` reports with its inputs bound
    /// as `params`.
    pub(super) fn report(
        &self,
        program: &Arc<exec::Program>,
        params: &[(Var, Shared)],
    ) -> Result<Arc<BTreeSet<Val>>, Error> {
        let call = self
            .db
            .call(&self.store, self.options, &self.stop, self.grant())?;
        let bound = program.clone().bind(None, |v| {
            params
                .iter()
                .find(|(p, _)| *p == v)
                .map(|(_, rows)| Val::clone(rows))
        })?;
        match exec::execute(self.db.rt.clone(), bound, call)?.into_inner() {
            Val::Set(report) => Ok(report),
            other => Err(Broken::DenialNotSet(other).into()),
        }
    }

    /// Returns the rows of change set `set` that `input` names, sharing the change set's charge.
    fn input_rows(&self, input: &Input, set: &ChangeSet) -> Result<Shared, Error> {
        let plus = (input.part != Part::Deleted).then_some(set.plus());
        let minus = (input.part != Part::Inserted).then_some(set.minus());
        let rows = input.ctors.iter().flat_map(|c| {
            (plus.into_iter().chain(minus)).flat_map(move |r| ChangeSet::of(r, input.rel, *c))
        });
        Ok(self.rows_in().share(rows.cloned())?)
    }

    /// Check the references and newtype domains of every row `set` inserts.
    pub(super) fn check_rows(&self, set: &ChangeSet, viol: &mut Violations) -> Result<(), Error> {
        for ((r, c), n) in set.plus() {
            for f in &self.rel(*r).ctors[*c as usize].refs {
                if let Some(k) = f.names(n)?
                    && !self.reaches(f, &k)?
                {
                    let name = self.field_name(*r, *c, f);
                    let row = &self.rel(*r).elem;
                    violate(
                        viol,
                        reference(*r, *c, f),
                        &name,
                        row,
                        [(Reads::Row(*r, *c), n.clone())],
                    )?;
                }
            }
        }
        for ((r, c), v) in set.plus() {
            let elem = self.rel(*r).elem.clone();
            self.check_domains(v, &elem, Reads::Row(*r, *c), viol)?;
        }
        Ok(())
    }

    /// Check every value of a newtype with a domain inside `v`, of type `ty`, which `by` reads,
    /// reporting each value that fails its domain.
    fn check_domains(
        &self,
        v: &Val,
        ty: &Ty,
        by: Reads,
        viol: &mut Violations,
    ) -> Result<(), Error> {
        let schema = &self.db.schema;
        match ty {
            Ty::Data { def, args, .. } => match &schema.ty(*def).kind {
                TypeDefKind::Newtype { base, .. } => {
                    if let Some((var, body)) = self.db.normal.domains().get(def) {
                        let env: Env = [(*var, v.clone())].into();
                        if !self
                            .eval(Arena::Program(RootKind::Domain), *body, &env)?
                            .truth()?
                        {
                            let name = domain_name(schema, *def);
                            violate(viol, Violator::Domain(*def), &name, ty, [(by, v.clone())])?;
                        }
                    }
                    self.check_domains(v, &base.subst(args), by, viol)
                }
                TypeDefKind::Sum { .. } => {
                    let c = v.ctor_of()?;
                    let fields = ctors(schema, ty).expect("a sum")[c as usize].clone();
                    for (at, ((_, t), x)) in fields.iter().zip(v.fields()?).enumerate() {
                        self.check_domains(x, t, by.field(at), viol)?;
                    }
                    Ok(())
                }
            },
            Ty::Record(fs) => {
                for ((_, t), x) in fs.iter().zip(v.fields()?) {
                    self.check_domains(x, t, by, viol)?;
                }
                Ok(())
            }
            Ty::Sum { ctors: cs, .. } => {
                for ((_, t), x) in cs[v.ctor_of()? as usize].1.iter().zip(v.fields()?) {
                    self.check_domains(x, t, by, viol)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// Returns what a violation of reference field `f` of constructor `c` of `r` violates.
fn reference(r: RelId, c: u32, f: &RefField) -> Violator {
    Violator::Reference(r, (!f.header).then_some(c), f.at)
}

fn domain_name(schema: &Schema, t: TypeId) -> String {
    let d = schema.ty(t);
    format!("{}::{}.domain", schema.module(d.module).name, d.name)
}

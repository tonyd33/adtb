use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use adtb_lang::capability::RootKind;
use adtb_lang::ids::Rule;
use adtb_lang::kernel::{self, Build, Terms, Tm, Valid, Var};
use adtb_lang::norm::{self, NormalProgram, Root};
use adtb_lang::schema::{Schema, TypeDefKind};
use adtb_lang::types::{DenialIdx, RelId, RelRef, Ty, TypeId};

use crate::delta::{self, NamedDenial};
use crate::exec::ctors;
use crate::exec::{self, Budget, Call, Store, Val, from_stored_row};
use crate::key::Value;
use crate::plan;
use crate::runtime::Runtime;
use adtb_store::storage::PageError;

use super::hosts::{self, classify};
use super::ids::{CatConstraintId, CatRelId};
use super::migration::key_fields;
use super::moved::row_convs;
use super::read::Judged;
use super::values;
use super::{Broken, Catalog, Error, Migrating, Rot, Snapshot, not_normal};

impl Catalog {
    /// Returns, for each constraint and check of this catalog that `old` lacks, whose root is in
    /// `roots`, the roots [`adtb_lang::depends::changed`] finds changed from `old` to this
    /// catalog, or that reads a relation whose catalog id is in `written`, why the rows
    /// transaction `m.x` sees at the snapshot of `m.hold` violate it, with its catalog id; then
    /// why they violate each domain of `roots`, and why the rows of a user relation of `written`
    /// violate any. `normal` is the normal program of this catalog.
    ///
    /// A constraint that reads a transition is validated over the empty change.
    ///
    /// Fail with [`Broken::ConstraintId`] when a constraint or check has no catalog id, and with
    /// [`Broken::Admission`] when it has no normal form.
    pub(super) fn violations<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        old: &Schema,
        written: &BTreeSet<CatRelId>,
        roots: &BTreeSet<Root>,
        normal: &NormalProgram,
    ) -> Result<Vec<(CatConstraintId, String)>, Error> {
        let schema = self.checking().committed();
        let ids = schema.ids();
        let changed: BTreeSet<CatConstraintId> = roots
            .iter()
            .filter_map(|root| match *root {
                Root::Constraint(c) => ids.constraint_id(c),
                Root::Check(c) => ids.check_id(c),
                _ => None,
            })
            .collect();
        let domains: BTreeSet<TypeId> = roots
            .iter()
            .filter_map(|root| match *root {
                Root::Domain(t) => Some(t),
                _ => None,
            })
            .collect();
        let existed: BTreeSet<CatConstraintId> = old
            .ids()
            .constraint_ids()
            .map(|(_, id)| id)
            .chain(old.ids().check_ids().map(|(_, id)| id))
            .collect();
        let wrote = |r: &RelId| ids.relation_id(*r).is_some_and(|r| written.contains(&r));
        let keep = |of: &Denier, reads: &BTreeSet<RelId>| match of {
            Denier::Denial { id, .. } => {
                !existed.contains(id) || changed.contains(id) || reads.iter().any(wrote)
            }
            Denier::Domain { of, .. } => {
                domains.contains(of) || reads.iter().any(|r| !schema.is_engine(*r) && wrote(r))
            }
        };
        let store = || self.store(&Snapshot::writing(m));
        let mut why: Vec<(CatConstraintId, String)> = Vec::new();
        let mut listing = None;
        self.deny(store, normal, &Within::QueryMemory, keep, |d| {
            let (of, found, rows) = match d.verdict(schema)? {
                Verdict::Violated { of, why, rows } => (of, why.join(", "), rows),
                Verdict::Unrun { of, why } => (of, why, false),
                Verdict::Rotten { rot, .. } => return Err(Rot::Exec(rot).into()),
                Verdict::Orphaned { index, .. } => return Err(Rot::Orphaned(index).into()),
                Verdict::Damaged(e) => return Err(Error::Page(e)),
            };
            match why.last_mut() {
                Some((_, last)) if rows && listing == Some(of.id()) => {
                    last.push_str(", ");
                    last.push_str(&found);
                }
                _ => why.push((
                    of.id(),
                    format!("constraint {} is violated by {found}", of.name()),
                )),
            }
            listing = rows.then_some(of.id());
            Ok(())
        })?;
        Ok(why)
    }

    /// Returns why the rows `m.x` sees violate the reference of each field of a user relation, with its
    /// id: by a row of a relation of `rewritten` that references none, or by one of another that
    /// references a row of an engine relation `m.x` deleted.
    pub(super) fn dangling<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        rewritten: &BTreeSet<CatRelId>,
    ) -> Result<Vec<(CatConstraintId, String)>, Error> {
        let schema = self.schema();
        let now = Snapshot::writing(m);
        let mut why = Vec::new();
        for (r, rid) in schema.ids().relation_ids() {
            let written = rewritten.contains(&rid);
            for f in schema.reference_fields(r) {
                let target = schema.declared(f.target);
                if schema.is_engine(r) || !written && !schema.is_engine(target) {
                    continue;
                }
                let mut rows = self.rows(&now, r)?;
                rows.retain(|(c, row)| {
                    f.ctors.contains(c) && !(f.optional && row[f.at] == values::none())
                });
                if rows.is_empty() {
                    continue;
                }
                let named = |at| -> Result<HashSet<Value>, Error> {
                    let mut rows = self.rows(at, target)?;
                    rows.retain(|(c, _)| f.target_ctors.as_ref().is_none_or(|s| s.contains(c)));
                    let key = |(c, row): (u32, Vec<Value>)| {
                        let of = key_fields(schema, target, c);
                        let key = match of[..] {
                            [k] => row[k].clone(),
                            _ => Value::Record(of.iter().map(|&k| row[k].clone()).collect()),
                        };
                        match f.optional {
                            true => values::some(key),
                            false => key,
                        }
                    };
                    Ok(rows.into_iter().map(key).collect())
                };
                let kept = named(&now)?;
                rows.retain(|(_, row)| !kept.contains(&row[f.at]));
                if !written {
                    let held = named(&Snapshot::of(m))?;
                    rows.retain(|(_, row)| held.contains(&row[f.at]));
                }
                if rows.is_empty() {
                    continue;
                }
                let rule = Rule::Reference(r, f.field_ref());
                let id = schema.ids().rule_id(rule).ok_or_else(|| {
                    Error::from(Broken::ConstraintId(schema.rule_name(rule).name))
                })?;
                let name = schema.rule_name(rule);
                let object = format!("constraint {}::{}", name.module, name.name);
                let shown = |(c, row): &(u32, Vec<Value>)| {
                    let row = from_stored_row(&row_convs(schema, r, *c), row)?;
                    exec::print(schema, &schema.relation(r).elem, &Val::ctor(*c, row))
                };
                let shown = rows.iter().map(shown).collect::<Result<Vec<_>, _>>();
                let shown = shown.map_err(|e| failed(&object, e))?.join(", ");
                why.push((id, format!("{object} is violated by {shown}")));
            }
        }
        Ok(why)
    }
}

impl Catalog {
    pub(crate) fn normal(&self) -> Result<NormalProgram, Error> {
        let compiled = self.checking();
        norm::program(compiled).map_err(|e| {
            not_normal(compiled.committed(), e, |e| {
                Error::from(Broken::NotNormal(e))
            })
        })
    }

    /// Run the denial query of each constraint and check of this catalog over `store`, over the
    /// empty change, then a scan for domains of each relation, each within `within`, and pass
    /// `found` what each found. `normal` is the normal program of this catalog.
    ///
    /// Run only what `keep` accepts by the relations it reads, a scan for a domain reading one
    /// relation. Pass the failures of the scans for domains, in scan order, before the rows they
    /// found; once a scan reads a damaged page, pass only that damage of them.
    ///
    /// Fail with the first failure of `found`, running nothing after it.
    pub(crate) fn denied<R: Runtime, E: From<Error>>(
        &self,
        store: &Arc<Store<R>>,
        normal: &NormalProgram,
        within: &Within,
        keep: impl Fn(&Denier, &BTreeSet<RelId>) -> bool,
        found: impl FnMut(Denial) -> Result<(), E>,
    ) -> Result<(), E> {
        let store = || Judged::verifying(store.clone());
        self.deny(store, normal, within, keep, found)
    }

    fn deny<R: Runtime, E: From<Error>>(
        &self,
        store: impl FnOnce() -> Judged<R>,
        normal: &NormalProgram,
        within: &Within,
        keep: impl Fn(&Denier, &BTreeSet<RelId>) -> bool,
        mut found: impl FnMut(Denial) -> Result<(), E>,
    ) -> Result<(), E> {
        let schema = self.checking().committed();
        let (terms, mut held) = unchanged(schema, normal)?;
        held.retain(|Held { of, t }| {
            let mut reads = BTreeSet::new();
            relations(terms.valid().terms(), *t, &mut reads);
            keep(of, &reads)
        });
        let domains = kept_domains(schema, normal, &keep);
        if held.is_empty() && domains.is_empty() {
            return Ok(());
        }
        let (store, catalog) = (&store(), self.plan());
        let budget = Budget::new(self.query_memory);
        let q = Query {
            schema,
            catalog: &catalog,
            normal,
            terms: terms.valid(),
            store,
            within: (within, &budget),
            hosts: &self.hosts,
        };
        for Held { of, t } in held {
            match q.run(t, &format!("constraint {}", of.name()))? {
                Ok((rows, _)) if rows.is_empty() => {}
                Ok((rows, ty)) => found(Denial::Violated { of, rows, ty })?,
                Err(error) => found(Denial::Failed { of, error })?,
            }
        }
        denied_domains(&q, domains, &keep, &mut found)
    }
}

/// Returns each domain of `schema` that `keep` accepts for some relation, with what names it.
fn kept_domains(
    schema: &Schema,
    normal: &NormalProgram,
    keep: &impl Fn(&Denier, &BTreeSet<RelId>) -> bool,
) -> Vec<(TypeId, Denier)> {
    let ids = schema.ids();
    let mut kept = Vec::new();
    for (rule, id) in ids.rule_ids() {
        let Rule::Domain(t) = rule else {
            continue;
        };
        if !normal.domains().contains_key(&t) {
            continue;
        }
        let def = schema.ty(t);
        let name = format!("{}::{}.domain", schema.module(def.module).name, def.name);
        let of = Denier::Domain { of: t, id, name };
        if (ids.relation_ids()).any(|(r, _)| keep(&of, &BTreeSet::from([r]))) {
            kept.push((t, of));
        }
    }
    kept
}

/// Run a scan for the domains `keep` accepts of each relation of the schema of `q` whose rows
/// can hold them, and pass `found` what they found.
fn denied_domains<R: Runtime, E: From<Error>>(
    q: &Query<'_, R>,
    domains: Vec<(TypeId, Denier)>,
    keep: &impl Fn(&Denier, &BTreeSet<RelId>) -> bool,
    found: &mut impl FnMut(Denial) -> Result<(), E>,
) -> Result<(), E> {
    if domains.is_empty() {
        return Ok(());
    }
    let schema = q.schema;
    let ids = schema.ids();
    let mut terms = q.normal.terms().clone();
    let rels: Vec<(RelId, Tm)> = ids
        .relation_ids()
        .map(|(r, _)| (r, Build::new(schema, &mut terms).rel(r, None)))
        .collect();
    let mut checks = BTreeMap::new();
    for (t, of) in domains {
        let (v, body) = q.normal.domains()[&t];
        let object = format!("constraint {}", of.name());
        let valid = q.normal.valid();
        let scalar = hosts::scalar(&object, schema, valid, v, body, q.hosts, Broken::Validation)?;
        checks.insert(t, (of, scalar));
    }
    let roots: Vec<(Tm, Vec<Var>)> = rels.iter().map(|(_, t)| (*t, Vec::new())).collect();
    let terms = kernel::ValidTerms::new(schema, terms, &roots)
        .map_err(|e| Error::from(Broken::IllTyped(e)))?;
    let q = Query {
        terms: terms.valid(),
        ..*q
    };
    let mut faults = Vec::new();
    let mut violated: BTreeMap<TypeId, Vec<(Vec<Val>, Ty)>> = BTreeMap::new();
    for (r, t) in rels {
        let Ty::Set(e) = q.terms.terms().ty(t) else {
            continue;
        };
        let held: BTreeMap<TypeId, &exec::Scalar> = (checks.iter())
            .filter(|(d, (of, _))| {
                keep(of, &BTreeSet::from([r])) && holds(schema, e, **d, &mut BTreeSet::new())
            })
            .map(|(d, (_, scalar))| (*d, scalar))
            .collect();
        if held.is_empty() {
            continue;
        }
        let names: Vec<&str> = held.keys().map(|d| checks[d].0.name()).collect();
        let object = format!("constraint {}", names.join(", "));
        let (rows, elem) = match q.run(t, &object)? {
            Ok(found) => found,
            Err(error) => {
                for d in held.keys() {
                    let of = checks[d].0.clone();
                    match judged(&object, of.clone(), error.clone())? {
                        Verdict::Violated { .. } | Verdict::Unrun { .. } => {
                            faults.push(Denial::Failed {
                                of,
                                error: error.clone(),
                            });
                        }
                        Verdict::Rotten { rot, .. } => {
                            return Err(Error::from(Rot::Exec(rot)).into());
                        }
                        Verdict::Orphaned { index, .. } => {
                            return Err(Error::from(Rot::Orphaned(index)).into());
                        }
                        Verdict::Damaged(e) => return found(Denial::Damaged(e)),
                    }
                }
                continue;
            }
        };
        let mut broken_rows: BTreeMap<TypeId, Vec<Val>> = BTreeMap::new();
        for row in rows {
            let mut broken = BTreeSet::new();
            breaks(schema, &held, &row, &elem, &mut broken).map_err(|e| failed(&object, e))?;
            for d in broken {
                broken_rows.entry(d).or_default().push(row.clone());
            }
        }
        for (d, rows) in broken_rows {
            violated.entry(d).or_default().push((rows, elem.clone()));
        }
    }
    for f in faults {
        found(f)?;
    }
    for (d, scans) in violated {
        for (rows, ty) in scans {
            let of = checks[&d].0.clone();
            found(Denial::Violated { of, rows, ty })?;
        }
    }
    Ok(())
}

/// A constraint, check or domain a check of a whole database runs, with its catalog id and its
/// qualified name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Denier {
    Denial {
        of: DenialIdx,
        id: CatConstraintId,
        name: String,
    },
    Domain {
        of: TypeId,
        id: CatConstraintId,
        name: String,
    },
}

impl Denier {
    pub(crate) fn id(&self) -> CatConstraintId {
        match self {
            Denier::Denial { id, .. } | Denier::Domain { id, .. } => *id,
        }
    }

    pub(crate) fn name(&self) -> &str {
        match self {
            Denier::Denial { name, .. } | Denier::Domain { name, .. } => name,
        }
    }
}

/// The memory each query of a check of a whole database runs in.
#[derive(Debug)]
pub(crate) enum Within {
    /// A grant of the catalog's query memory, one query at a time.
    QueryMemory,
    /// This grant, under these options.
    Grant(Arc<exec::Grant>, exec::Options),
}

/// What a check of a whole database found of one constraint, check or domain.
#[derive(Debug)]
pub(crate) enum Denial {
    /// `rows`, each of type `ty`, violate `of`: for a domain, the rows of one relation.
    Violated { of: Denier, rows: Vec<Val>, ty: Ty },
    /// The query of `of` failed with `error`.
    Failed { of: Denier, error: exec::Error },
    /// A scan for domains read a damaged page.
    Damaged(PageError),
}

/// What a caller reporting text makes of what a check of a whole database found.
pub(crate) enum Verdict {
    /// `of` is violated by each of `why`: its rows printed, or why its query could not run.
    /// `rows` says which.
    Violated {
        of: Denier,
        why: Vec<String>,
        rows: bool,
    },
    /// The query of constraint or check `of` needs more than its memory, for `why`.
    Unrun { of: Denier, why: String },
    /// The query of `of` read a stored structure that does not decode.
    Rotten { of: Denier, rot: exec::Rot },
    /// The query of `of` met an entry of the index this owner number owns that names no version.
    Orphaned { of: Denier, index: u32 },
    /// A query read a damaged page.
    Damaged(PageError),
}

impl Denial {
    /// Returns what a caller reporting text makes of this.
    pub(crate) fn verdict(self, schema: &Schema) -> Result<Verdict, Error> {
        let (of, error) = match self {
            Denial::Violated { of, rows, ty } => {
                let object = format!("constraint {}", of.name());
                let why = (rows.iter())
                    .map(|row| exec::print(schema, &ty, row).map_err(|e| failed(&object, e)))
                    .collect::<Result<_, _>>()?;
                return Ok(Verdict::Violated {
                    of,
                    why,
                    rows: true,
                });
            }
            Denial::Damaged(e) => return Ok(Verdict::Damaged(e)),
            Denial::Failed { of, error } => (of, error),
        };
        judged(&format!("constraint {}", of.name()), of, error)
    }
}

/// A constraint or check of a schema and its normal form.
struct Held {
    of: Denier,
    t: Tm,
}

/// Returns every constraint, then every check, of `schema`, in declaration order.
///
/// Fail with [`Broken::Admission`] when `normal` holds no normal form of one, and with
/// [`Broken::ConstraintId`] when one has no catalog id.
fn held(schema: &Schema, normal: &NormalProgram) -> Result<Vec<Held>, Error> {
    let ids = schema.ids();
    let denials = delta::denials(schema, normal).map_err(Broken::Admission)?;
    denials
        .into_iter()
        .map(|NamedDenial { of, name, body: t }| {
            let id = match of {
                DenialIdx::Constraint(c) => ids.constraint_id(c),
                DenialIdx::Check(c) => ids.check_id(c),
            };
            match id {
                Some(id) => Ok(Held {
                    of: Denier::Denial { of, id, name },
                    t,
                }),
                None => Err(Error::from(Broken::ConstraintId(name))),
            }
        })
        .collect()
}

/// Returns every constraint, then every check, of `schema`, each over the empty change, in an
/// arena of `normal`'s terms.
fn unchanged(
    schema: &Schema,
    normal: &NormalProgram,
) -> Result<(kernel::ValidTerms, Vec<Held>), Error> {
    let mut terms = normal.terms().clone();
    let mut held = held(schema, normal)?;
    for h in &mut held {
        h.t = delta::unchanged(schema, &mut terms, h.t);
    }
    let roots: Vec<(Tm, Vec<Var>)> = held.iter().map(|h| (h.t, Vec::new())).collect();
    let terms = kernel::ValidTerms::new(schema, terms, &roots)
        .map_err(|e| Error::from(Broken::IllTyped(e)))?;
    Ok((terms, held))
}

/// Add the relations `t` reads to `reads`.
fn relations(terms: &Terms, t: Tm, reads: &mut BTreeSet<RelId>) {
    let mut stack = vec![t];
    let mut seen = BTreeSet::new();
    while let Some(t) = stack.pop() {
        if !seen.insert(t) {
            continue;
        }
        let kind = terms.kind(t);
        reads.extend(kind.as_rel().map(|(r, _)| r));
        if let Some(key) = kind.deref_key()
            && let Ty::Key {
                rel: RelRef::Declared(rel),
                ..
            } = terms.ty(key)
        {
            reads.insert(*rel);
        }
        stack.extend(terms.children(t));
    }
}

/// Returns what the query of `of` failing with `e` means to a caller that reports it, or the
/// failure as the catalog's error naming `object`, what the query checks. Of a domain, a query
/// needing more than its memory is a violation.
fn judged(object: &str, of: Denier, e: exec::Error) -> Result<Verdict, Error> {
    let why = match e {
        exec::Error::Fault(f) => format!("its query faults with {}", f.name()),
        exec::Error::Rejected { detail, .. } => format!("its query rejects: {detail}"),
        exec::Error::StatementLimit(
            exec::Exceeded::Memory { limit } | exec::Exceeded::Spill { grant: limit, .. },
        ) => {
            let why = format!("its validation needs more than the query memory of {limit} bytes");
            if matches!(of, Denier::Denial { .. }) {
                return Ok(Verdict::Unrun { of, why });
            }
            why
        }
        exec::Error::Corrupt(rot) => return Ok(Verdict::Rotten { of, rot }),
        exec::Error::OrphanEntry(index) => return Ok(Verdict::Orphaned { of, index }),
        exec::Error::Page(e) => return Ok(Verdict::Damaged(e)),
        other => return Err(failed(object, other)),
    };
    Ok(Verdict::Violated {
        of,
        why: vec![why],
        rows: false,
    })
}

/// What a set query runs over during a check of a whole database.
struct Query<'a, R: Runtime> {
    schema: &'a Schema,
    catalog: &'a plan::Catalog,
    normal: &'a NormalProgram,
    terms: Valid<'a>,
    store: &'a Judged<R>,
    /// The memory a query runs in, and the budget of the query memory.
    within: (&'a Within, &'a Arc<Budget>),
    hosts: &'a Arc<exec::Hosts>,
}

impl<R: Runtime> Query<'_, R> {
    /// Returns each row set query `t` of `self.terms` returns over the store, with the type of
    /// a row, or what its execution failed with; a failure to plan or compile it names `object`,
    /// what the query checks.
    fn run(&self, t: Tm, object: &str) -> Result<Result<(Vec<Val>, Ty), exec::Error>, Error> {
        let (schema, catalog, normal, terms) = (self.schema, self.catalog, self.normal, self.terms);
        let options = plan::Options::default();
        let p = plan::plan(
            schema,
            normal,
            catalog,
            terms,
            t,
            RootKind::Constraint,
            options,
        )
        .map_err(|e| match e.broken() {
            Ok(b) => Error::from(Broken::Plan(b)),
            Err(e) => Error::Refused(vec![format!("{object} is not admitted: {e}")]),
        })?;
        let program = hosts::program(object, schema, catalog, &p, self.hosts, Broken::Validation)?;
        self.store.admit(program.reads())?;
        let store = self.store.store();
        let program = Arc::new(program);
        let (grant, options) = match self.within {
            (Within::QueryMemory, budget) => (
                budget
                    .admit(budget.limit())
                    .expect("one validation runs at a time"),
                exec::Options::default(),
            ),
            (Within::Grant(grant, options), _) => (grant.clone(), *options),
        };
        let call = Call::new(store.clone(), grant, options, Arc::default(), None);
        let run = program
            .bind(None, |_| None)
            .and_then(|bound| exec::execute(store.pager().rt().clone(), bound, call))
            .map(exec::Held::into_inner);
        let v = match run {
            Ok(v) => v,
            Err(e) => return Ok(Err(e)),
        };
        let Val::Set(rows) = &v else {
            return Err(Error::from(Broken::NotASet(v)));
        };
        let elem = match terms.terms().ty(t) {
            Ty::Set(e) => e.as_ref().clone(),
            other => {
                return Err(Error::from(Broken::NotSetTyped(other.clone())));
            }
        };
        Ok(Ok((rows.iter().cloned().collect(), elem)))
    }
}

/// Returns whether a value of type `ty` can hold a value of newtype `domain`.
pub(super) fn holds(schema: &Schema, ty: &Ty, domain: TypeId, seen: &mut BTreeSet<TypeId>) -> bool {
    match ty {
        Ty::Data { def, args, .. } => {
            if *def == domain {
                return true;
            }
            if args.iter().any(|a| holds(schema, a, domain, seen)) {
                return true;
            }
            if !seen.insert(*def) {
                return false;
            }
            match &schema.ty(*def).kind {
                TypeDefKind::Newtype { base, .. } => holds(schema, &base.subst(args), domain, seen),
                TypeDefKind::Sum { .. } => ctors(schema, ty)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .any(|(_, t)| holds(schema, &t, domain, seen)),
            }
        }
        Ty::Record(fs) => fs.iter().any(|(_, t)| holds(schema, t, domain, seen)),
        Ty::Sum { ctors: cs, .. } => cs
            .iter()
            .flat_map(|(_, fs)| fs)
            .any(|(_, t)| holds(schema, t, domain, seen)),
        _ => false,
    }
}

/// Add to `broken` each newtype of `domains` whose domain a value inside `v`, of type `ty`,
/// violates.
fn breaks(
    schema: &Schema,
    domains: &BTreeMap<TypeId, &exec::Scalar>,
    v: &Val,
    ty: &Ty,
    broken: &mut BTreeSet<TypeId>,
) -> Result<(), exec::Error> {
    let fields = |fs: &[(String, Ty)], vs: &[Val], broken: &mut BTreeSet<TypeId>| {
        fs.iter()
            .zip(vs)
            .try_for_each(|((_, t), x)| breaks(schema, domains, x, t, broken))
    };
    match ty {
        Ty::Data { def, args, .. } => match &schema.ty(*def).kind {
            TypeDefKind::Newtype { base, .. } => {
                if let Some(check) = domains.get(def)
                    && !check.eval(v.clone())?.truth()?
                {
                    broken.insert(*def);
                }
                breaks(schema, domains, v, &base.subst(args), broken)
            }
            TypeDefKind::Sum { .. } => {
                let cs = ctors(schema, ty).expect("a declared sum's type has constructors");
                let c = v.ctor_of()? as usize;
                fields(&cs[c], v.fields()?, broken)
            }
        },
        Ty::Record(fs) => fields(fs, v.fields()?, broken),
        Ty::Sum { ctors: cs, .. } => fields(&cs[v.ctor_of()? as usize].1, v.fields()?, broken),
        _ => Ok(()),
    }
}

fn failed(object: &str, e: exec::Error) -> Error {
    classify(object, e, Broken::Validation)
}

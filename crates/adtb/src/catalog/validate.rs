use std::cell::LazyCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use adtb_lang::capability::RootKind;
use adtb_lang::ids::Rule;
use adtb_lang::kernel::{self, Terms, Tm, Valid, Var};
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
use super::read::{Judged, MORSEL};
use super::values;
use super::{Broken, Catalog, Error, Migrating, Rot, Snapshot, not_normal};

/// The rows a refusal lists of those that break one constraint.
const LISTED: usize = 10;

/// The rows a validation counts of those that break one constraint or check, before it stops.
const COUNTED: usize = 10_000;

/// Returns the first [`LISTED`] of `shown`, the first of `count` rows or keys, and how many more
/// there are, up to [`COUNTED`].
pub(super) fn listed(shown: &[String], count: usize) -> String {
    let first = shown[..shown.len().min(LISTED)].join(", ");
    let over = if count > COUNTED { "over " } else { "" };
    match count.min(COUNTED).saturating_sub(LISTED) {
        0 => first,
        more => format!("{first} and {over}{more} more"),
    }
}

/// Returns the qualified name of the generated constraint `rule` of `schema`.
pub(super) fn rule_named(schema: &Schema, rule: Rule) -> String {
    let name = schema.rule_name(rule);
    format!("{}::{}", name.module, name.name)
}

/// Returns a grant of no limit.
pub(super) fn unbounded() -> Arc<exec::Grant> {
    Budget::new(usize::MAX)
        .admit(usize::MAX)
        .expect("a budget admits its whole limit")
}

impl Catalog {
    /// Returns, for each constraint and check of this catalog that `old` lacks, whose root is in
    /// `roots`, the roots [`adtb_lang::depends::changed`] finds changed from `old` to this
    /// catalog, or that reads a relation whose catalog id is in `written`, why the rows
    /// transaction `m.x` sees at the snapshot of `m.hold` violate it, with its catalog id; then
    /// why they violate each domain of `roots`, and why the rows of a user relation of `written`
    /// violate any. `normal` is the normal program of this catalog.
    ///
    /// A constraint that reads a transition is validated over the empty change. One that needs more
    /// than the query memory is not judged, and told as that.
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
                Verdict::Violated {
                    of,
                    why,
                    count,
                    rows,
                } => (of, listed(&why, count), rows),
                Verdict::Unrun { of, why: unrun } => {
                    let told = format!("constraint {} is {unrun}", of.name());
                    why.push((of.id(), told));
                    return Ok(());
                }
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
        let before = LazyCell::new(|| self.store(&Snapshot::of(m)));
        let now = LazyCell::new(|| self.store(&Snapshot::writing(m)));
        let mut why = Vec::new();
        for (r, rid) in schema.ids().relation_ids() {
            let written = rewritten.contains(&rid);
            for f in schema.reference_fields(r) {
                let target = schema.declared(f.target);
                if schema.is_engine(r) || !written && !schema.is_engine(target) {
                    continue;
                }
                let rule = Rule::Reference(r, f.field_ref());
                let object = format!("constraint {}", rule_named(schema, rule));
                let named = |at: &Judged<R>| -> Result<HashSet<Value>, Error> {
                    let mut keys = HashSet::new();
                    self.each_row(at, target, &object, |c, row| {
                        if f.target_ctors.as_ref().is_none_or(|s| s.contains(&c)) {
                            let of = key_fields(schema, target, c);
                            let key = match of[..] {
                                [k] => row[k].clone(),
                                _ => Value::Record(of.iter().map(|&k| row[k].clone()).collect()),
                            };
                            keys.insert(match f.optional {
                                true => values::some(key),
                                false => key,
                            });
                        }
                        Ok(())
                    })?;
                    Ok(keys)
                };
                let mut keys = None;
                let mut found = Found::none(&schema.relation(r).elem);
                self.each_row(&now, r, &object, |c, row| {
                    let referring = f.ctors.contains(&c);
                    if !referring || f.optional && row[f.at] == values::none() {
                        return Ok(());
                    }
                    if keys.is_none() {
                        let held = if written { None } else { Some(named(&before)?) };
                        keys = Some((named(&now)?, held));
                    }
                    let (kept, held) = keys.as_ref().expect("the keys are read");
                    let key = &row[f.at];
                    if !kept.contains(key) && held.as_ref().is_none_or(|h| h.contains(key)) {
                        found.add(&loaded(schema, r, c, &row, &object)?);
                    }
                    Ok(())
                })?;
                if found.count > 0 {
                    let id = schema.ids().rule_id(rule);
                    let id = id.ok_or_else(|| {
                        Error::from(Broken::ConstraintId(rule_named(schema, rule)))
                    })?;
                    let found = listed(&found.shown(schema, &object)?, found.count);
                    why.push((id, format!("{object} is violated by {found}")));
                }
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
    /// relation outside the query memory. Once a scan reads a damaged page, pass only that damage of
    /// them.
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
        held.retain_mut(|h| {
            let mut reads = BTreeSet::new();
            h.reads = relations(terms.valid().terms(), h.t, &mut reads);
            keep(&h.of, &reads)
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
        for Held { of, t, reads } in held {
            // One relation ranged over once, as a check over its row alone does.
            let check = matches!(
                of,
                Denier::Denial {
                    of: DenialIdx::Check(_),
                    ..
                }
            );
            let alone = check && reads == 1;
            match q.run(t, &format!("constraint {}", of.name()), alone)? {
                Ok(Found { count: 0, .. }) => {}
                Ok(rows) => found(Denial::Violated { of, rows })?,
                Err(error) => found(Denial::Failed { of, error })?,
            }
        }
        self.denied_domains(&q, domains, &keep, &mut found)
    }

    /// Scan each relation whose rows can hold a domain of `domains` that `keep` accepts for it, and
    /// pass `found` the rows that break each.
    fn denied_domains<R: Runtime, E: From<Error>>(
        &self,
        q: &Query<'_, R>,
        domains: Vec<(TypeId, Denier)>,
        keep: &impl Fn(&Denier, &BTreeSet<RelId>) -> bool,
        found: &mut impl FnMut(Denial) -> Result<(), E>,
    ) -> Result<(), E> {
        let schema = q.schema;
        let mut checks = BTreeMap::new();
        for (t, of) in domains {
            let (v, body) = q.normal.domains()[&t];
            let object = format!("constraint {}", of.name());
            let valid = q.normal.valid();
            let scalar =
                hosts::scalar(&object, schema, valid, v, body, q.hosts, Broken::Validation)?;
            checks.insert(t, (of, scalar));
        }
        let mut violated: BTreeMap<TypeId, Vec<Found>> = BTreeMap::new();
        for (r, _) in schema.ids().relation_ids() {
            let e = &schema.relation(r).elem;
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
            let mut rows: BTreeMap<TypeId, Found> = BTreeMap::new();
            let scanned = self.each_row(q.store, r, &object, |c, row| {
                let mut broken = BTreeSet::new();
                let row = loaded(schema, r, c, &row, &object)?;
                breaks(schema, &held, &row, e, &mut broken).map_err(|e| failed(&object, e))?;
                for d in broken {
                    rows.entry(d).or_insert_with(|| Found::none(e)).add(&row);
                }
                Ok(())
            });
            match scanned {
                Ok(()) => {}
                Err(Error::Page(e)) => return found(Denial::Damaged(e)),
                Err(e) => return Err(e.into()),
            }
            for (d, rows) in rows {
                violated.entry(d).or_default().push(rows);
            }
        }
        for (d, scans) in violated {
            for rows in scans {
                let of = checks[&d].0.clone();
                found(Denial::Violated { of, rows })?;
            }
        }
        Ok(())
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
    /// This grant, under these options, for every row found.
    Grant(Arc<exec::Grant>, exec::Options),
}

/// The rows found to violate a constraint, check or domain.
#[derive(Debug)]
pub(crate) struct Found {
    /// The first of them, or each of a check within a grant.
    pub(crate) rows: Vec<Val>,
    /// How many there are, the count ending past [`COUNTED`] where a query finds them.
    count: usize,
    /// The type of each.
    pub(crate) ty: Ty,
}

impl Found {
    fn none(ty: &Ty) -> Found {
        Found {
            rows: Vec::new(),
            count: 0,
            ty: ty.clone(),
        }
    }

    fn add(&mut self, row: &Val) {
        self.count += 1;
        if self.count <= LISTED {
            self.rows.push(row.clone());
        }
    }

    /// Returns the first [`LISTED`] rows printed.
    fn shown(&self, schema: &Schema, object: &str) -> Result<Vec<String>, Error> {
        let print = |row| exec::print(schema, &self.ty, row).map_err(|e| failed(object, e));
        self.rows.iter().take(LISTED).map(print).collect()
    }
}

/// Returns the stored `row` of constructor `c` of relation `r`, read for `object`.
fn loaded(schema: &Schema, r: RelId, c: u32, row: &[Value], object: &str) -> Result<Val, Error> {
    let row = from_stored_row(&row_convs(schema, r, c), row);
    row.map(|row| Val::ctor(c, row))
        .map_err(|e| failed(object, e))
}

/// What a check of a whole database found of one constraint, check or domain.
#[derive(Debug)]
pub(crate) enum Denial {
    /// `rows` violate `of`: for a domain, those of one relation.
    Violated { of: Denier, rows: Found },
    /// The query of `of` failed with `error`.
    Failed { of: Denier, error: exec::Error },
    /// A scan for domains read a damaged page.
    Damaged(PageError),
}

/// What a caller reporting text makes of what a check of a whole database found.
pub(crate) enum Verdict {
    /// `of` is violated by each of `why`, the first of `count`: its rows
    /// printed, or why its query could not run. `rows` says which.
    Violated {
        of: Denier,
        why: Vec<String>,
        count: usize,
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
            Denial::Violated { of, rows } => {
                let object = format!("constraint {}", of.name());
                return Ok(Verdict::Violated {
                    of,
                    why: rows.shown(schema, &object)?,
                    count: rows.count,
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
    /// How often its query ranges over a relation or follows a key.
    reads: usize,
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
                    reads: 0,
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

/// Add the relations `t` reads to `reads`. Returns how often `t` ranges over one or follows a key.
fn relations(terms: &Terms, t: Tm, reads: &mut BTreeSet<RelId>) -> usize {
    let (mut stack, mut times) = (vec![t], 0);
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
            times += 1;
        }
        for child in terms.children(t) {
            times += usize::from(terms.kind(child).as_rel().is_some());
            stack.push(child);
        }
    }
    times
}

/// Returns what the query of `of` failing with `e` means to a caller that reports it, or the
/// failure as the catalog's error naming `object`, what the query checks.
fn judged(object: &str, of: Denier, e: exec::Error) -> Result<Verdict, Error> {
    let why = match e {
        exec::Error::Fault(f) => format!("its query faults with {}", f.name()),
        exec::Error::Rejected { detail, .. } => format!("its query rejects: {detail}"),
        exec::Error::StatementLimit(
            exec::Exceeded::Memory { limit } | exec::Exceeded::Spill { grant: limit, .. },
        ) => {
            let why = format!(
                "not judged for want of memory: its query needs more than the query memory of \
                 {limit} bytes, which the open setting `query_memory_bytes` raises"
            );
            return Ok(Verdict::Unrun { of, why });
        }
        exec::Error::Corrupt(rot) => return Ok(Verdict::Rotten { of, rot }),
        exec::Error::OrphanEntry(index) => return Ok(Verdict::Orphaned { of, index }),
        exec::Error::Page(e) => return Ok(Verdict::Damaged(e)),
        other => return Err(failed(object, other)),
    };
    Ok(Verdict::Violated {
        of,
        why: vec![why],
        count: 1,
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
    /// Returns the rows set query `t` of `self.terms` returns over the store, or what its execution
    /// failed with; a failure to plan or compile it names `object`, what the query checks. One that
    /// reads each row `alone` takes a few at a time, outside the query memory.
    fn run(&self, t: Tm, object: &str, alone: bool) -> Result<Result<Found, exec::Error>, Error> {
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
        let plain = exec::Options::default();
        let alone = alone && matches!(self.within.0, Within::QueryMemory);
        let (grant, options, most) = match self.within {
            (Within::Grant(grant, options), _) => (grant.clone(), *options, usize::MAX),
            (Within::QueryMemory, _) if alone => {
                let morsel_rows = MORSEL;
                let options = exec::Options {
                    morsel_rows,
                    ..plain
                };
                (unbounded(), options, COUNTED)
            }
            (Within::QueryMemory, budget) => {
                let grant = budget.admit(budget.limit());
                (
                    grant.expect("one validation runs at a time"),
                    plain,
                    COUNTED,
                )
            }
        };
        let call = Call::new(store.clone(), grant, options, Arc::default(), None);
        let ty = match terms.terms().ty(t) {
            Ty::Set(e) => e.as_ref(),
            other => {
                return Err(Error::from(Broken::NotSetTyped(other.clone())));
            }
        };
        let run = || {
            let bound = Arc::new(program).bind(None, |_| None)?;
            let (mut rows, mut found) = (BTreeSet::new(), Found::none(ty));
            match exec::produce(store.pager().rt().clone(), bound, call)? {
                exec::Produced::Stream(mut units) => {
                    let (mut more, mut made) = (true, Vec::new());
                    while more && rows.len().max(found.count) <= most {
                        more = units.next(None, &mut made)?;
                        match alone {
                            true => made.drain(..).for_each(|row| found.add(&row)),
                            false => rows.extend(made.drain(..)),
                        }
                    }
                }
                exec::Produced::Whole(v) => rows.extend(v.as_set()?.iter().cloned()),
            }
            found.count += rows.len();
            found.rows.extend(rows);
            Ok(found)
        };
        Ok(run())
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
/// violates, or whose predicate faults over it.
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
                let holds = |check: &&exec::Scalar| check.eval(v.clone())?.truth();
                match domains.get(def).map(holds) {
                    Some(Ok(false) | Err(exec::Error::Fault(_))) => drop(broken.insert(*def)),
                    None | Some(Ok(true)) => {}
                    Some(Err(e)) => return Err(e),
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

use std::collections::{BTreeMap, BTreeSet, HashMap};

use adtb_lang::analysis::Totality;
use adtb_lang::capability::RootKind;
use adtb_lang::kernel::{Agg, Build, CaseArm, Form, Kind, Prim, Terms, Tm, Transition, Var};
use adtb_lang::limit::{Pass, Spent};
use adtb_lang::norm::{NormalProgram, Written};
use adtb_lang::schema::{Committed, IndexDef, Schema};
use adtb_lang::types::{CtorSet, DenialIdx, RelId, RelRef, Ty};

use crate::exec::{self, Describe};
use crate::plan::{self, Catalog, Facts, IndexId, Plan};
use crate::plan::{Node, Unnamed};

mod admission;
mod arms;
mod broken;
mod polarity;
mod reads;
#[cfg(test)]
mod tests;
mod unchanged;

pub(crate) use admission::{AdmissionError, refusals};
pub(crate) use broken::Broken;
use unchanged::open_priors;
pub(crate) use unchanged::unchanged;

/// The rows of a constructor set that a delta query reads from the change set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Part {
    Inserted,
    Deleted,
    /// The inserted rows and the deleted ones.
    Changed,
}

impl Part {
    fn name(self) -> &'static str {
        match self {
            Part::Inserted => "Inserted",
            Part::Deleted => "Deleted",
            Part::Changed => "Changed",
        }
    }
}

/// A set parameter of a delta query: the rows of `part` of the change set in `ctors` of `rel`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Input {
    pub var: Var,
    pub rel: RelId,
    pub ctors: CtorSet,
    pub part: Part,
}

/// One incremental check of a constraint.
#[derive(Debug)]
pub(super) struct Delta {
    pub inputs: Vec<Input>,
    /// The input every violation the term returns involves a row of, so the term returns nothing
    /// when it is empty; `None` when the term is the whole query.
    pub trigger: Option<Var>,
    term: Tm,
    pub plan: Plan,
}

/// The incremental checks of one constraint or check.
///
/// Invariant: when every constraint held before a change set, the union of what `deltas` return
/// after it is what the constraint's query returns after it.
#[derive(Debug)]
pub(super) struct Checks {
    of: DenialIdx,
    pub name: String,
    /// The relation variables the query reads.
    pub reads: BTreeSet<RelId>,
    pub deltas: Vec<Delta>,
    whole: Tm,
}

impl Checks {
    /// Returns the constraint or check these are the incremental checks of.
    pub(super) fn of(&self) -> DenialIdx {
        self.of
    }

    /// Returns the query that validates the constraint or check over the empty change, in the
    /// normal program's arena with the terms admission added.
    pub(super) fn whole(&self) -> Tm {
        self.whole
    }
}

/// One incremental check as `explain` shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckPlan {
    /// The constructor relation, by qualified name, and the part of the change set whose rows
    /// run the check; `None` when every change runs it.
    pub trigger: Option<(String, Part)>,
    pub plan: Node,
}

impl Delta {
    /// Returns the query `plan` computes, in the arena the checks are compiled into.
    pub(super) fn term(&self) -> Tm {
        self.term
    }

    /// Returns the check as `explain` shows it, `program` its compiled plan, over `schema` and
    /// `catalog`, the indexes of `from_heaps` named as served from the heaps.
    pub(super) fn explain(
        &self,
        program: &exec::Program,
        schema: &Schema,
        catalog: &Catalog,
        from_heaps: &BTreeSet<IndexId>,
    ) -> Result<CheckPlan, Unnamed> {
        let trigger = self.trigger.map(|t| {
            let i = self
                .inputs
                .iter()
                .find(|i| i.var == t)
                .expect("a check's trigger is one of its inputs");
            (scope_name(schema, i.rel, &i.ctors), i.part)
        });
        Ok(CheckPlan {
            trigger,
            plan: Describe::new(schema, catalog, from_heaps.clone()).program(program, None)?,
        })
    }
}

/// Why the constraints of a schema compile to no incremental checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Unadmitted {
    /// Each constraint without an index-bounded incremental check, with why.
    Refused(Vec<Refusal>),
    /// A guarantee of the checker does not hold.
    Internal(Broken),
    /// Building the incremental checks spent past the allowance of the text this thread compiles.
    Spent(Spent),
}

/// A delta query of a constraint, before it is planned.
struct Query {
    term: Tm,
    trigger: Option<Var>,
    /// The change that runs it, as a refusal names it.
    what: String,
    inputs: Vec<Input>,
}

/// A constraint the schema cannot admit: it has no index-bounded incremental check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    /// The constraint's qualified name.
    pub constraint: String,
    pub detail: String,
}

/// Returns the incremental checks of every constraint and check of `schema`, their terms added
/// to `terms`, a copy of `normal`'s arena, each planned over `catalog` with every relation read
/// through index probes.
///
/// Errors:
/// - A refusal per constraint and reason when some constraint has no such check.
/// - The internal error when compiling one breaks a guarantee of the checker.
/// - The spend refusal when its delta queries written out spend past the allowance of the text
///   this thread compiles.
pub(super) fn compile(
    schema: &Committed,
    normal: &NormalProgram,
    terms: &mut Terms,
    catalog: &Catalog,
) -> Result<Vec<Checks>, Unadmitted> {
    let named = denials(schema, normal).map_err(Unadmitted::Internal)?;
    let mut transitions = HashMap::new();
    let mut found = Vec::new();
    let mut refused = Vec::new();
    let mut total = Totality::new(schema, RootKind::Constraint)
        .with_aggregates(normal.terms(), normal.aggregate_parts());
    let mut written = Written::default();
    for NamedDenial { of, name, body } in named {
        let outside = polarity::non_monotone(schema, terms, body);
        if !outside.is_empty() {
            refused.extend(outside.into_iter().map(|detail| Refusal {
                constraint: name.clone(),
                detail,
            }));
            continue;
        }
        let mut reads = BTreeSet::new();
        let mut found_transitions = Vec::new();
        scan(
            terms,
            body,
            &mut BTreeSet::new(),
            &mut found_transitions,
            &mut reads,
        );
        let whole = unchanged(schema, terms, body);
        let open = open_priors(schema, terms, &mut total, &mut written, body);
        let open = open.map_err(Unadmitted::Spent)?;
        if !open.is_empty() {
            refused.extend(open.into_iter().map(|r| Refusal {
                constraint: name.clone(),
                detail: format!(
                    "a statement that changes nothing may violate it, as it reads `prior({r})`: compare it with rows of `inserted` or `deleted` in place of rows the statement may leave alone"
                ),
            }));
            continue;
        }
        let mut vars = HashMap::new();
        let mut own = Vec::new();
        for (at, transition) in found_transitions {
            let v = terms.var(&format!("%transition{}", at.0), terms.ty(at).clone());
            vars.insert(at, v);
            own.push((v, transition));
        }
        let t = terms.substitute(schema, body, |terms, at, _| {
            let v = *vars.get(&at)?;
            Some(Build::new(schema, terms).var(v))
        });
        let free = own.iter().map(|(v, ..)| *v).collect();
        adtb_lang::kernel::validate(schema, terms, &[(t, free)])
            .map_err(|e| Unadmitted::Internal(Broken::IllTyped(e)))?;
        found.push((of, name, t, reads, whole));
        transitions.extend(own);
    }
    let mut cx = Compiler {
        schema,
        terms,
        facts: Facts::default(),
        total,
        transitions,
        inputs: BTreeMap::new(),
        written,
    };
    let mut built = Vec::new();
    for (of, name, t, reads, whole) in found {
        let mut queries = Vec::new();
        for side in sides(cx.terms, t) {
            queries.extend(cx.constraint(side).map_err(Unadmitted::Spent)?);
        }
        built.push((of, name, reads, whole, queries));
    }
    let roots: Vec<_> = (built.iter().flat_map(|(.., queries)| queries))
        .map(|q| {
            (
                q.term,
                q.inputs.iter().map(|i| i.var).chain(q.trigger).collect(),
            )
        })
        .collect();
    let valid = adtb_lang::kernel::ValidTerms::new(schema, cx.terms.clone(), &roots)
        .map_err(|e| Unadmitted::Internal(Broken::IllTyped(e)))?;
    let ts: Vec<Tm> = roots.iter().map(|r| r.0).collect();
    let mut plans = plan::plan_bounded(
        schema,
        normal,
        catalog,
        valid.valid(),
        &ts,
        RootKind::Constraint,
    )
    .into_iter();
    let mut out = Vec::new();
    for (of, name, reads, whole, queries) in built {
        match cx.planned(queries.into_iter().zip(plans.by_ref()))? {
            Ok(deltas) => out.push(Checks {
                of,
                name,
                reads,
                deltas,
                whole,
            }),
            Err(why) => refused.extend(why.into_iter().map(|detail| Refusal {
                constraint: name.clone(),
                detail,
            })),
        }
    }
    if refused.is_empty() {
        Ok(out)
    } else {
        Err(Unadmitted::Refused(refused))
    }
}

/// A constraint that must return nothing.
#[derive(Clone, Debug)]
pub(crate) struct NamedDenial {
    pub(crate) of: DenialIdx,
    pub(crate) name: String,
    pub(crate) body: Tm,
}

/// Returns each constraint, then each check, of `schema` with its qualified name and normal form,
/// in declaration order.
///
/// Fail with [`Broken::NoDenial`] naming one that `normal` holds no normal form of.
pub(crate) fn denials(schema: &Schema, normal: &NormalProgram) -> Result<Vec<NamedDenial>, Broken> {
    let name = |m, n: &str| format!("{}::{n}", schema.module(m).name);
    let constraints = schema.constraint_defs().map(|(c, def)| {
        let of = DenialIdx::Constraint(c);
        (of, name(def.module, &def.name), normal.constraint(c))
    });
    let checks = schema.check_defs().map(|(c, def)| {
        let of = DenialIdx::Check(c);
        (of, name(def.module, &def.name), normal.check(c))
    });
    constraints
        .chain(checks)
        .map(|(of, name, t)| match t {
            Some(t) => Ok(NamedDenial { of, name, body: t }),
            None => Err(Broken::NoDenial(name)),
        })
        .collect()
}

/// Returns the sides of the union query `q` is, `q` alone when it is none.
fn sides(terms: &Terms, q: Tm) -> Vec<Tm> {
    if let Kind::Union(a, b) = *terms.kind(q) {
        return [sides(terms, a), sides(terms, b)].concat();
    }
    vec![q]
}

/// Returns `s`, the constructors a read of `r` keeps, every one of `r` when it is `None`.
fn ctors_or_all(schema: &Schema, r: RelId, s: &Option<CtorSet>) -> CtorSet {
    schema.selected(schema.relation(r).elem_def, s)
}

/// Returns the qualified name of `r`, with the constructor set `ctors` when it is not every
/// constructor.
pub(super) fn scope_name(schema: &Schema, r: RelId, ctors: &CtorSet) -> String {
    let rel = schema.relation(r);
    let name = format!("{}::{}", schema.module(rel.module).name, rel.name);
    let def = schema.ty(rel.elem_def);
    if ctors.len() == def.ctors().len() {
        return name;
    }
    let names: Vec<&str> = ctors
        .iter()
        .map(|c| def.ctors()[*c as usize].name.as_str())
        .collect();
    match names.as_slice() {
        [one] => format!("{name}.{one}"),
        many => format!("{name}.({})", many.join(" | ")),
    }
}

/// Add each transition read under `t` to `out`, and the relations every read under `t` names
/// to `reads`.
fn scan(
    terms: &Terms,
    t: Tm,
    seen: &mut BTreeSet<Tm>,
    out: &mut Vec<(Tm, TransitionOf)>,
    reads: &mut BTreeSet<RelId>,
) {
    if !seen.insert(t) {
        return;
    }
    let kind = terms.kind(t);
    if let Some((x, r, s)) = kind.as_transition() {
        out.push((
            t,
            TransitionOf {
                transition: x,
                rel: r,
                ctors: s.clone(),
            },
        ));
        reads.insert(r);
    }
    reads.extend(kind.as_rel().map(|(r, _)| r));
    if let Some(key) = kind.deref_key()
        && let Ty::Key {
            rel: RelRef::Declared(rel),
            ..
        } = terms.ty(key)
    {
        reads.insert(*rel);
    }
    for c in kind.children() {
        scan(terms, c, seen, out, reads);
    }
}

/// Which state a source of rows reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    State,
    Inserted,
    Deleted,
    Prior,
}

/// One read of a constructor set inside a constraint's query.
#[derive(Clone, Debug)]
struct Occurrence {
    rel: RelId,
    ctors: CtorSet,
    origin: Origin,
    /// The node that reads the rows: a source, or a `Deref`.
    node: Tm,
    /// The type of a row the node reads.
    elem: Ty,
    at: At,
}

#[derive(Clone, Copy, Debug)]
struct ForTm {
    node: Tm,
    var: Var,
    body: Tm,
}

#[derive(Clone, Debug)]
enum At {
    /// The source of a generator of the query's top level, the `For` node given, under the
    /// alternatives `choices` takes.
    Top(ForTm, Choices),
    /// A read inside an expression of the query: the row it binds and what of the expression
    /// encloses it.
    Nested { row: Row, within: Within },
}

/// The alternatives of the query's top level on the path to a read, each a `Union`, `If` or `Case`
/// node and the position among its children of the one the path takes.
type Choices = Vec<(Tm, usize)>;

/// What encloses a read inside an expression of the query.
#[derive(Clone, Debug, Default)]
struct Within {
    /// The generators enclosing it, each with its source when that is a constructor set.
    path: Vec<(Var, Option<Tm>)>,
    /// The conditions guarding it.
    guards: Vec<Tm>,
    /// The arms enclosing it, each a case and the position of the arm, outermost first.
    arms: Vec<(Tm, usize)>,
    /// The alternatives of the query's top level on the path to the expression.
    choices: Choices,
}

#[derive(Clone, Debug)]
enum Row {
    Gen(Var),
    /// A `Deref` of this key.
    Deref(Tm),
    /// A read that binds no row.
    Bare,
}

/// One step of a chain of generators and conditions.
#[derive(Clone, Copy, Debug)]
enum Link {
    Gen(Var, Tm),
    Cond(Tm),
}

/// A variable the query's top level binds, with the node binding it and its position.
#[derive(Clone, Copy, Debug)]
struct Binder {
    node: BinderTm,
    order: usize,
}

/// A node of the query's top level that binds a variable, with the child giving its values and
/// its body.
#[derive(Clone, Copy, Debug)]
enum BinderTm {
    For { node: Tm, src: Tm, body: Tm },
    Let { node: Tm, value: Tm, body: Tm },
}

impl BinderTm {
    fn node(self) -> Tm {
        match self {
            BinderTm::For { node, .. } | BinderTm::Let { node, .. } => node,
        }
    }
}

/// A constructor set a source reads, the state it reads and the type of a row of it.
struct Source {
    rel: RelId,
    ctors: CtorSet,
    origin: Origin,
    elem: Ty,
}

/// The transition of a relation a variable stands for, of the constructors `ctors`, `None` for
/// every one.
#[derive(Clone)]
struct TransitionOf {
    transition: Transition,
    rel: RelId,
    ctors: Option<CtorSet>,
}

/// What a set parameter holds: a part of the change of the constructors of a relation.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct InputKey {
    rel: RelId,
    ctors: CtorSet,
    part: Part,
}

struct Compiler<'a> {
    schema: &'a Committed,
    terms: &'a mut Terms,
    facts: Facts,
    total: Totality<'a>,
    transitions: HashMap<Var, TransitionOf>,
    /// The set parameters of the constraint being compiled.
    inputs: BTreeMap<InputKey, Var>,
    /// The written out size of each term of `terms`, which each delta query charges.
    written: Written,
}

impl Compiler<'_> {
    fn b(&mut self) -> Build<'_> {
        Build::new(self.schema, self.terms)
    }

    fn kind(&self, t: Tm) -> Kind {
        self.terms.kind(t).clone()
    }

    fn ty(&self, t: Tm) -> Ty {
        self.terms.ty(t).clone()
    }

    fn scope_name(&self, r: RelId, ctors: &CtorSet) -> String {
        scope_name(self.schema, r, ctors)
    }

    fn bool_ty(&self) -> Ty {
        Ty::Data {
            def: self.schema.prelude().bool(),
            args: Vec::new(),
            ctors: None,
        }
    }

    fn is_false(&self, t: Tm) -> bool {
        let Some((ctor, [])) = self.terms.kind(t).as_ctor() else {
            return false;
        };
        let false_ = self.schema.engine_ctors().bool_false();
        matches!(self.terms.ty(t), Ty::Data { def: d, .. } if *d == false_.def())
            && ctor == false_.index()
    }

    /// Add the conjuncts of `c` to `out`, a `let` of a copyable value at the root moved onto each.
    fn conjuncts(&mut self, c: Tm, out: &mut Vec<Tm>) {
        match self.terms.kind(c).form() {
            Form::If(a, b, f) if self.is_false(f) => {
                self.conjuncts(a, out);
                self.conjuncts(b, out);
            }
            Form::Let(x, e, b) if self.total.copyable(self.terms, e) => {
                let from = out.len();
                self.conjuncts(b, out);
                for k in &mut out[from..] {
                    *k = self.facts.sink_let(self.schema, self.terms, x, e, *k);
                }
            }
            Form::If(..)
            | Form::Empty
            | Form::One(_)
            | Form::Union(..)
            | Form::For(..)
            | Form::Case(..)
            | Form::Let(..)
            | Form::LetBang(..)
            | Form::Block(..)
            | Form::Whole => out.push(c),
        }
    }

    /// Returns the constructor set `src` reads, when it is one.
    fn source(&self, src: Tm) -> Option<Source> {
        let (Ty::Set(elem) | Ty::NonEmpty(elem)) = self.terms.ty(src) else {
            return None;
        };
        let elem = elem.as_ref().clone();
        let kind = self.terms.kind(src);
        if let Some((r, s)) = kind.as_rel() {
            return Some(Source {
                rel: r,
                ctors: ctors_or_all(self.schema, r, s),
                origin: Origin::State,
                elem,
            });
        }
        if let Some((inner, s)) = kind.as_restrict() {
            let inner = self.source(inner)?;
            return Some(Source {
                ctors: inner.ctors.into_iter().filter(|c| s.contains(c)).collect(),
                elem,
                ..inner
            });
        }
        let TransitionOf {
            transition: x,
            rel: r,
            ctors: s,
        } = self.transitions.get(&kind.as_var()?)?;
        let origin = match x {
            Transition::Inserted => Origin::Inserted,
            Transition::Deleted => Origin::Deleted,
            Transition::Prior => Origin::Prior,
        };
        Some(Source {
            rel: *r,
            ctors: ctors_or_all(self.schema, *r, s),
            origin,
            elem,
        })
    }

    /// Returns the variable of the set parameter of `part` of `ctors` of `rel`, typed as a read
    /// of those constructors is.
    fn input(&mut self, rel: RelId, ctors: &CtorSet, part: Part) -> Var {
        let k = InputKey {
            rel,
            ctors: ctors.clone(),
            part,
        };
        if let Some(v) = self.inputs.get(&k) {
            return *v;
        }
        let read = self.read(rel, ctors);
        let ty = self.ty(read);
        let v = self.terms.var(&format!("%{}{}", part.name(), rel.0), ty);
        self.inputs.insert(k, v);
        v
    }

    /// Returns the read of `ctors` of `rel` in the state after the change.
    fn read(&mut self, rel: RelId, ctors: &CtorSet) -> Tm {
        let selected = (*ctors != ctors_or_all(self.schema, rel, &None)).then(|| ctors.clone());
        self.b().rel(rel, selected)
    }

    /// Returns the set parameter a transition variable stands for.
    fn transition_input(&self, v: Var) -> Option<Input> {
        let TransitionOf {
            transition: x,
            rel: r,
            ctors: s,
        } = self.transitions.get(&v)?;
        let part = match x {
            Transition::Inserted => Part::Inserted,
            Transition::Deleted => Part::Deleted,
            Transition::Prior => return None,
        };
        Some(Input {
            var: v,
            rel: *r,
            ctors: ctors_or_all(self.schema, *r, s),
            part,
        })
    }

    /// Returns the delta queries of `q`, a side of a constraint's query, each charged to the spend.
    fn constraint(&mut self, q: Tm) -> Result<Vec<Query>, Spent> {
        self.inputs.clear();
        let q = self.arm_queries(q);
        let q = self.inner_ordered(q, &mut HashMap::new());
        let mut binders = HashMap::new();
        let mut occurrences = Vec::new();
        self.top(q, &mut binders, &mut Vec::new(), &mut occurrences);
        let mut terms: Vec<(Tm, Option<Var>, String)> = Vec::new();
        let whole = occurrences.iter().any(|o| {
            matches!(o.at, At::Top(..)) && matches!(o.origin, Origin::Inserted | Origin::Deleted)
        });
        if whole {
            let t = self.reordered(q);
            self.charge(t)?;
            terms.push((t, None, "the change".to_string()));
        } else {
            for o in &occurrences {
                let what = format!("changes to {}", self.scope_name(o.rel, &o.ctors));
                let (t, trigger) = match (&o.at, o.origin) {
                    (_, Origin::Prior) => continue,
                    (At::Top(f, choices), _) => self.top_delta(q, *f, choices, o),
                    (At::Nested { row, within }, _) => {
                        self.nested_delta(q, o, row, within, &binders)
                    }
                };
                self.charge(t)?;
                terms.push((t, Some(trigger), what));
            }
        }
        let queries = terms.into_iter().map(|(t, trigger, what)| {
            let term = self.priors(t);
            Query {
                term,
                trigger,
                what,
                inputs: self.inputs_of(term),
            }
        });
        Ok(queries.collect())
    }

    /// Returns the incremental checks of one constraint from each of its delta queries paired with
    /// its plan, or every reason the constraint is outside the bound.
    ///
    /// Fail with the [`Broken`] a plan's error carries when planning broke a guarantee, and when
    /// planning spent past the allowance of the text.
    fn planned(
        &mut self,
        pairs: impl Iterator<Item = (Query, Result<Plan, plan::Error>)>,
    ) -> Result<Result<Vec<Delta>, Vec<String>>, Unadmitted> {
        let mut deltas = Vec::new();
        let mut why: Vec<String> = Vec::new();
        let mut add = |r: String| {
            if !why.contains(&r) {
                why.push(r);
            }
        };
        for (q, plan) in pairs {
            for reason in self.shapes(q.term) {
                add(format!("{}: {reason}", q.what));
            }
            match plan {
                Ok(plan) => deltas.push(Delta {
                    inputs: q.inputs,
                    trigger: q.trigger,
                    term: q.term,
                    plan,
                }),
                Err(plan::Error::Spent(spent)) => return Err(Unadmitted::Spent(spent)),
                Err(e) => add(self.reason(&q, e).map_err(Unadmitted::Internal)?),
            }
        }
        Ok(if why.is_empty() { Ok(deltas) } else { Err(why) })
    }

    /// Charge delta query `t` written out to the text this thread compiles.
    fn charge(&mut self, t: Tm) -> Result<(), Spent> {
        self.written.charge(Pass::Delta, self.terms, t)
    }

    /// Returns why `q` has no bounded check, for `e`; fails with an internal error as itself.
    fn reason(&mut self, q: &Query, e: plan::Error) -> Result<String, Broken> {
        match e.broken() {
            Ok(b) => Err(Broken::BoundedPlan(b)),
            Err(e) => {
                let (links, _) = self.chain(q.term);
                let of_group =
                    |l: &Link| matches!(*l, Link::Gen(_, s) if self.terms.kind(s).is_group());
                let grouped = links.iter().any(of_group);
                let hint = if self.joined_late(q.term, false) {
                    ": a condition written after one that may fault does not connect them, so write the joining condition first"
                } else if grouped {
                    ": a grouping reads every row, so aggregate the rows that share the key of one, as in `from x in r where count(y for y in r where y.g == x.g) > 2`"
                } else {
                    ""
                };
                Ok(format!("{}: {}", q.what, self.refusal(&e, hint)))
            }
        }
    }

    /// Returns whether `t`, met after a condition that may fault when `late`, compares two values
    /// by a total `==` after one.
    fn joined_late(&mut self, t: Tm, late: bool) -> bool {
        match self.terms.kind(t).form() {
            Form::If(c, a, _) => {
                let total = self.total.total(self.terms, c);
                late && total && matches!(self.terms.kind(c).as_prim(), Some((Prim::Eq, _)))
                    || self.joined_late(a, late || !total)
            }
            Form::For(_, _, body) | Form::Let(_, _, body) => self.joined_late(body, late),
            Form::One(_)
            | Form::Empty
            | Form::Union(..)
            | Form::Case(..)
            | Form::LetBang(..)
            | Form::Block(..)
            | Form::Whole => false,
        }
    }

    /// Returns `e` as a refusal states it, with `hint` where no field connects a read.
    fn refusal(&self, e: &plan::Error, hint: &str) -> String {
        match e {
            plan::Error::Unbounded { rel, ctors, fields } if fields.is_empty() => format!(
                "no field connects them to {}, so every row of it is read{hint}",
                self.scope_name(*rel, ctors)
            ),
            plan::Error::Unbounded { rel, ctors, fields } => format!(
                "index ({}) in {} is missing",
                fields.join(", "),
                self.scope_name(*rel, ctors)
            ),
            plan::Error::Outside(op) => format!("`{op}` is outside the bound"),
            other => other.to_string(),
        }
    }

    /// Returns the inputs the free variables of `t` stand for.
    fn inputs_of(&mut self, t: Tm) -> Vec<Input> {
        let free = self.facts.free(self.terms, t);
        let mut out = Vec::new();
        for (InputKey { rel, ctors, part }, var) in &self.inputs {
            if free.contains(var) {
                out.push(Input {
                    var: *var,
                    rel: *rel,
                    ctors: ctors.clone(),
                    part: *part,
                });
            }
        }
        for v in free.iter() {
            if let Some(i) = self.transition_input(*v) {
                out.push(i);
            }
        }
        out
    }

    /// Returns `q` with the top level generator `f` reading the rows the change set inserts
    /// into its source, and that input.
    ///
    /// Precondition: `f` reads a constructor set in the state after the change, and `top` reached
    /// it from `q` through `choices`.
    fn top_delta(&mut self, q: Tm, f: ForTm, choices: &[(Tm, usize)], o: &Occurrence) -> (Tm, Var) {
        let ForTm {
            node: f,
            var: x,
            body,
        } = f;
        let d = self.input(o.rel, &o.ctors, Part::Inserted);
        let set = self.b().var(d);
        let ty = self.ty(f);
        let new = self.b().for_(x, set, body, ty);
        let t = self.chosen(q, choices, Some((f, new)));
        let (links, tail) = self.chain(t);
        let changed = |l: &Link| matches!(l, Link::Gen(_, s) if *s == set);
        let from = links.iter().position(changed).unwrap_or(0);
        (self.ordered(links, tail, self.ty(q), from), d)
    }

    /// Returns `t` of the query's top level with each alternative off `choices` empty, and the
    /// first term of `by` replaced by its second: the rows of `t` a change read there can affect.
    ///
    /// Precondition: `top` reached the read from `t` through `choices`.
    fn chosen(&mut self, t: Tm, choices: &[(Tm, usize)], by: Option<(Tm, Tm)>) -> Tm {
        if let Some((f, new)) = by
            && t == f
        {
            return new;
        }
        if by.is_none() && choices.is_empty() {
            return t;
        }
        let mut children = self.terms.children(t);
        match self.terms.kind(t).form() {
            Form::For(..) | Form::Let(..) => {
                let body = children.len() - 1;
                children[body] = self.chosen(children[body], choices, by);
            }
            Form::Union(a, b) => {
                let chosen = if choices[0].1 == 0 { a } else { b };
                return self.chosen(chosen, &choices[1..], by);
            }
            Form::Empty
            | Form::One(_)
            | Form::If(..)
            | Form::Case(..)
            | Form::LetBang(..)
            | Form::Block(..)
            | Form::Whole => {
                let ty = self.ty(t);
                for (i, c) in children.iter_mut().enumerate().skip(1) {
                    *c = if i == choices[0].1 {
                        self.chosen(*c, &choices[1..], by)
                    } else {
                        self.b().empty_set(ty.clone())
                    };
                }
            }
        }
        self.b().rebuild_kept(t, &children)
    }

    /// Returns `q` restricted to the bindings of its top level that a changed row of the nested
    /// read `o` can affect, and the input of those rows.
    fn nested_delta(
        &mut self,
        q: Tm,
        o: &Occurrence,
        row: &Row,
        within: &Within,
        binders: &HashMap<Var, Binder>,
    ) -> (Tm, Var) {
        let elem = match row {
            Row::Gen(y) => self.terms.var_info(*y).ty.clone(),
            Row::Deref(_) | Row::Bare => o.elem.clone(),
        };
        let given = self.kind(o.node).as_var();
        let (input, elem) = match (o.origin, given) {
            (Origin::Inserted | Origin::Deleted, Some(v)) => (v, o.elem.clone()),
            _ => (self.input(o.rel, &o.ctors, Part::Changed), elem),
        };
        let d = self.terms.var("%changed", elem);
        let mut sub: HashMap<Var, Var> = HashMap::new();
        let mut prefix: Vec<(Var, Option<Tm>)> = vec![(d, None)];
        if let Row::Gen(y) = row {
            sub.insert(*y, d);
        }
        for (p, src) in within.path.iter().rev() {
            if let Some(src) = src {
                let ty = self.terms.var_info(*p).ty.clone();
                let fresh = self.terms.var(&self.terms.var_info(*p).name.clone(), ty);
                sub.insert(*p, fresh);
                prefix.push((fresh, Some(*src)));
            }
        }
        let mut candidates: Vec<Tm> = within.guards.clone();
        let mut allowed: BTreeSet<Var> = BTreeSet::new();
        if let Row::Deref(key) = row {
            let mut via = Vec::new();
            let mut conds = Vec::new();
            let key = self.unfold(*key, &mut via, &mut conds);
            let bool_ty = self.bool_ty();
            let dv = self.b().var(d);
            let k = self.b().key(dv, o.rel);
            let eq = self.b().prim(Prim::Eq, vec![k, key], bool_ty);
            candidates.insert(0, eq);
            candidates.extend(conds);
            for (v, src) in via {
                allowed.insert(v);
                prefix.push((v, Some(src)));
            }
        }
        allowed.extend(sub.keys().copied());
        allowed.insert(d);
        allowed.extend(binders.keys().copied());
        let mut kept = Vec::new();
        for c in candidates {
            let c = self.within_arms(c, &within.arms);
            let free = self.facts.free(self.terms, c);
            if free.iter().all(|v| allowed.contains(v))
                && self.facts.scalar(self.terms, c)
                && self.total.total(self.terms, c)
            {
                kept.push(self.subst(c, &sub));
            }
        }
        let used: BTreeSet<Var> = kept
            .iter()
            .flat_map(|c| {
                self.facts
                    .free(self.terms, *c)
                    .iter()
                    .copied()
                    .collect::<Vec<_>>()
            })
            .collect();
        prefix.retain(|(v, src)| src.is_none() || used.contains(v));
        let q = self.chosen(q, &within.choices, None);
        let (top, _) = self.chain(q);
        let chained: BTreeSet<Var> = top
            .iter()
            .filter_map(|l| match l {
                Link::Gen(v, _) => Some(*v),
                Link::Cond(_) => None,
            })
            .collect();
        let mut links: Vec<Link> = Vec::new();
        for (v, src) in &prefix {
            let src = match src {
                Some(s) => *s,
                None => self.b().var(input),
            };
            links.push(Link::Gen(*v, src));
        }
        let mut at_top: HashMap<Tm, (BinderTm, Vec<Tm>)> = HashMap::new();
        for c in kept {
            let free = self.facts.free(self.terms, c);
            let deepest = free
                .iter()
                .filter_map(|v| binders.get(v).map(|b| (*v, b)))
                .max_by_key(|(_, b)| b.order);
            match deepest {
                Some((v, b)) if !chained.contains(&v) => {
                    at_top
                        .entry(b.node.node())
                        .or_insert_with(|| (b.node, Vec::new()))
                        .1
                        .push(c);
                }
                _ => links.push(Link::Cond(c)),
            }
        }
        let ty = self.ty(q);
        let mut map = HashMap::new();
        for (node, (binder, conds)) in at_top {
            let children = match binder {
                BinderTm::For { src, body, .. } => [src, self.guard(&conds, body, &ty)],
                BinderTm::Let { value, body, .. } => [value, self.guard(&conds, body, &ty)],
            };
            let n = self.b().rebuild_kept(node, &children);
            map.insert(node, n);
        }
        let injected = self.replace(q, &map);
        let (rest, tail) = self.chain(injected);
        let from = links.len();
        links.extend(rest);
        (self.ordered(links, tail, ty, from), input)
    }

    /// Returns key `t` with each row it reads through a key replaced by a generator over the
    /// key's relation variable, adding each generator and its source to `via` and the equality
    /// of its key with the key it replaces to `conds`.
    fn unfold(&mut self, t: Tm, via: &mut Vec<(Var, Tm)>, conds: &mut Vec<Tm>) -> Tm {
        if let Kind::Deref { key, .. } = self.kind(t)
            && let Ty::Key {
                rel: RelRef::Declared(rel),
                ctors,
            } = self.ty(key)
        {
            let key = self.unfold(key, via, conds);
            let e = self.terms.var("%via", self.ty(t));
            let bool_ty = self.bool_ty();
            let src = self.b().rel(rel, ctors.committed().cloned());
            let row = self.b().var(e);
            let own = self.b().key(row, rel);
            let eq = self.b().prim(Prim::Eq, vec![own, key], bool_ty);
            via.push((e, src));
            conds.push(eq);
            return row;
        }
        let cs = self.terms.children(t);
        let new: Vec<Tm> = cs.iter().map(|c| self.unfold(*c, via, conds)).collect();
        if new == cs {
            t
        } else {
            self.b().rebuild_kept(t, &new)
        }
    }

    /// Returns condition `c`, read inside `arms`, as a condition read outside them: for each arm
    /// whose variable it reads, innermost first, a case over that arm's scrutinee holding `c` in
    /// that arm and false in the others.
    fn within_arms(&mut self, c: Tm, arms: &[(Tm, usize)]) -> Tm {
        let mut out = c;
        for (case, at) in arms.iter().rev() {
            let Kind::Case {
                scrutinee,
                arms: cases,
            } = self.kind(*case)
            else {
                continue;
            };
            let CaseArm { var: v, .. } = cases[*at];
            if !self.facts.mentions(self.terms, out, &[v]) {
                continue;
            }
            let no = self.falsity();
            let mut wrapped = Vec::new();
            for (
                i,
                CaseArm {
                    ctor: k, var: w, ..
                },
            ) in cases.iter().enumerate()
            {
                let ty = self.terms.var_info(*w).ty.clone();
                let fresh = self.terms.var(&self.terms.var_info(*w).name.clone(), ty);
                let body = if i == *at {
                    self.subst(out, &HashMap::from([(v, fresh)]))
                } else {
                    no
                };
                wrapped.push(CaseArm {
                    ctor: *k,
                    var: fresh,
                    body,
                });
            }
            let bool_ty = self.bool_ty();
            out = self.b().case(scrutinee, wrapped, bool_ty);
        }
        out
    }

    fn falsity(&mut self) -> Tm {
        let ctor = self.schema.engine_ctors().bool_false().index();
        let bool_ty = self.bool_ty();
        self.b().ctor(ctor, Vec::new(), bool_ty)
    }

    /// Returns the leading generators and conditions of the top level of `q`, and what they
    /// range over.
    fn chain(&mut self, q: Tm) -> (Vec<Link>, Tm) {
        let mut links = Vec::new();
        let mut t = q;
        loop {
            match self.terms.kind(t).form() {
                Form::For(x, src, body) => {
                    links.push(Link::Gen(x, src));
                    t = body;
                }
                Form::If(c, a, b) if self.terms.kind(b).is_empty_set() => {
                    let mut cs = Vec::new();
                    self.conjuncts(c, &mut cs);
                    links.extend(cs.into_iter().map(Link::Cond));
                    t = a;
                }
                Form::If(..)
                | Form::Empty
                | Form::One(_)
                | Form::Union(..)
                | Form::Case(..)
                | Form::Let(..)
                | Form::LetBang(..)
                | Form::Block(..)
                | Form::Whole => return (links, t),
            }
        }
    }

    /// Returns the chain `links` over `tail`, a set term of type `ty`, its generators ordered so
    /// that each reads a constructor set through an equality with the rows bound before it
    /// where one exists, those over a change set first.
    ///
    /// The change can affect what `links` from `from` on give: none is put before a condition
    /// among them written before it that may fault, so each fault a changed row causes is met. A
    /// generator whose source reads a row bound before it or may fault keeps the order of the
    /// whole chain. A condition comes after every row it reads; one not scalar or not total also
    /// after everything written before it.
    fn ordered(&mut self, links: Vec<Link>, tail: Tm, ty: Ty, from: usize) -> Tm {
        let n = links.len();
        let (mut vars, mut fixed) = (Vec::new(), false);
        let (mut late, mut faults) = (vec![false; n], vec![false; n]);
        for (i, l) in links.iter().enumerate() {
            match *l {
                Link::Gen(v, s) => {
                    let read = self.facts.free(self.terms, s);
                    fixed |=
                        read.iter().any(|v| vars.contains(v)) || !self.total.total(self.terms, s);
                    vars.push(v);
                }
                Link::Cond(c) => {
                    let total = self.total.total(self.terms, c);
                    late[i] = !total || !self.facts.scalar(self.terms, c);
                    faults[i] = !total && i >= from;
                }
            }
        }
        let mut placed: BTreeSet<Var> = BTreeSet::new();
        let mut steps: Vec<usize> = Vec::new();
        while steps.len() < n {
            let left = |i: &usize| !steps.contains(i);
            let stop = (0..n).find(|i| faults[*i] && left(i)).unwrap_or(n - 1);
            let open = Vec::from_iter((0..=stop).filter(left));
            let joined = |c: &mut Self, v: Var| {
                let by = links[..=stop].iter().filter_map(|l| match *l {
                    Link::Cond(t) => c.connects(t, v, &vars, &placed),
                    Link::Gen(..) => None,
                });
                by.min().unwrap_or(3)
            };
            let mut best = (8, open[0]);
            for &i in &open {
                let rank = match links[i] {
                    Link::Cond(c) => {
                        let free = self.facts.free(self.terms, c);
                        let ready = |v: &Var| !vars.contains(v) || placed.contains(v);
                        let filled = |j: &usize| {
                            matches!(links[*j], Link::Gen(_, all) if steps.iter().any(
                                |k| matches!(links[*k], Link::Gen(_, s) if self.filled(s, all)),
                            ))
                        };
                        let under = !late[i] || open.iter().take_while(|j| **j < i).all(filled);
                        // One before it may still read a row bound only after it.
                        match (free.iter().all(ready), under) {
                            (true, true) => u8::from(late[i]),
                            (true, false) => 7,
                            (false, _) => 8,
                        }
                    }
                    Link::Gen(_, s) if fixed || self.is_input(s) => 2,
                    Link::Gen(v, _) => 3 + joined(self, v),
                };
                if rank < best.0 {
                    best = (rank, i);
                }
            }
            if let Link::Gen(v, _) = links[best.1] {
                placed.insert(v);
            }
            steps.push(best.1);
        }
        let mut out = tail;
        for i in steps.into_iter().rev() {
            out = match links[i] {
                Link::Gen(v, s) => self.b().for_(v, s, out, ty.clone()),
                Link::Cond(c) => self.guard(&[c], out, &ty),
            };
        }
        out
    }

    /// Returns `t` with the generators of each comprehension an `exists`, an aggregate or another
    /// reduction ranges over ordered as [`Compiler::ordered`] orders those of a top level, so the
    /// first is one the rows outside connect to: the check of a change to its rows reads none of
    /// those after it, which the same statement may have changed too. `done` holds the terms
    /// ordered already.
    fn inner_ordered(&mut self, t: Tm, done: &mut HashMap<Tm, Tm>) -> Tm {
        if let Some(new) = done.get(&t) {
            return *new;
        }
        let children = self.terms.children(t);
        let kind = self.terms.kind(t);
        let reduces = kind.is_reduction() || !matches!(self.terms.ty(t), Ty::Set(_));
        let mut new = children.clone();
        for c in &mut new {
            *c = self.inner_ordered(*c, done);
            if reduces {
                *c = self.reordered(*c);
            }
        }
        let out = match new == children {
            true => t,
            false => self.b().rebuild_kept(t, &new),
        };
        done.insert(t, out);
        out
    }

    /// Returns set term `t` with its generators ordered as [`Compiler::ordered`] orders them, those
    /// inside each side of a union they range over with them.
    fn reordered(&mut self, t: Tm) -> Tm {
        let (links, tail) = self.chain(t);
        let ty = self.ty(t);
        let Kind::Union(a, b) = *self.terms.kind(tail) else {
            return self.ordered(links, tail, ty, 0);
        };
        let [a, b] = [a, b].map(|side| {
            let one = self.ordered(links.clone(), side, ty.clone(), 0);
            self.reordered(one)
        });
        self.b().union(a, b, ty)
    }

    /// Returns whether `all` has a row wherever `some` does, each the source of a generator: both
    /// read one state, or rows inserted now stand in the state, or rows deleted stood in the one
    /// before.
    fn filled(&self, some: Tm, all: Tm) -> bool {
        let (Some(some), Some(all)) = (self.source(some), self.source(all)) else {
            return false;
        };
        let stands = match some.origin {
            Origin::State | Origin::Inserted => Origin::State,
            Origin::Prior | Origin::Deleted => Origin::Prior,
        };
        some.rel == all.rel
            && all.origin == stands
            && some.ctors.iter().all(|c| all.ctors.contains(c))
    }

    /// Returns whether `src` is a set parameter of the change set, or some constructors of one.
    fn is_input(&self, src: Tm) -> bool {
        let var = self.terms.kind(src).as_var();
        let changed = |s: Source| matches!(s.origin, Origin::Inserted | Origin::Deleted);
        var.is_some_and(|v| self.inputs.values().any(|i| *i == v))
            || self.source(src).is_some_and(changed)
    }

    /// Returns how `c` fixes a field or the key of row `y` to a value over the rows of `placed`
    /// among `vars`, `None` when it does not: 0 by an equality, of it or of a constructor of it
    /// alone, 1 when a case holds one, which may be of another row, and 2 by one with a constant.
    fn connects(&mut self, c: Tm, y: Var, vars: &[Var], placed: &BTreeSet<Var>) -> Option<u8> {
        let given = |v: &Var| !vars.contains(v) || placed.contains(v);
        if let Kind::Prim(Prim::Eq, args) = self.kind(c) {
            let [a, b] = args[..] else { return None };
            let by = [(a, b), (b, a)].into_iter().filter_map(|(this, other)| {
                let this = match self.terms.kind(this).built_fields() {
                    Some([(_, one)]) => *one,
                    _ => this,
                };
                let k = self.terms.kind(this);
                let row = k.as_field().map(|(row, _)| row).or(k.as_key())?;
                let free = self.facts.free(self.terms, other);
                let fixed = self.terms.kind(row).as_var() == Some(y) && free.iter().all(given);
                fixed.then(|| if free.iter().count() == 0 { 2 } else { 0 })
            });
            return by.min();
        }
        let Kind::Case { arms, .. } = self.kind(c) else {
            return None;
        };
        let free = self.facts.free(self.terms, c);
        if !free.contains(&y)
            || free.iter().count() == 1
            || !free.iter().all(|v| *v == y || given(v))
        {
            return None;
        }
        let mut needs = Vec::new();
        (arms.iter()).for_each(|a| self.conjuncts(a.body, &mut needs));
        let equal = |c: &Tm| matches!(self.terms.kind(*c).as_prim(), Some((Prim::Eq, _)));
        needs.iter().any(equal).then_some(1)
    }

    /// Returns `body` guarded by each of `conds`, a set term of type `ty`.
    fn guard(&mut self, conds: &[Tm], body: Tm, ty: &Ty) -> Tm {
        let mut out = body;
        for c in conds.iter().rev() {
            let e = self.b().empty_set(ty.clone());
            out = self.b().if_(*c, out, e, ty.clone());
        }
        out
    }

    fn replace(&mut self, t: Tm, map: &HashMap<Tm, Tm>) -> Tm {
        self.terms
            .substitute(self.schema, t, |_, s, _| map.get(&s).copied())
    }

    /// Returns `t` with each free variable of `sub` renamed.
    fn subst(&mut self, t: Tm, sub: &HashMap<Var, Var>) -> Tm {
        let schema = self.schema;
        self.terms.substitute(schema, t, |terms, s, _| {
            let w = *sub.get(&terms.kind(s).as_var()?)?;
            Some(Build::new(schema, terms).var(w))
        })
    }

    /// Returns `t` with each read of a `prior` relation replaced by the rows of the state after
    /// the change that it does not insert, with the rows it deletes.
    fn priors(&mut self, t: Tm) -> Tm {
        let mut map = HashMap::new();
        let mut seen = BTreeSet::new();
        self.find_priors(t, &mut seen, &mut map);
        if map.is_empty() {
            return t;
        }
        self.replace(t, &map)
    }

    fn find_priors(&mut self, t: Tm, seen: &mut BTreeSet<Tm>, map: &mut HashMap<Tm, Tm>) {
        if !seen.insert(t) {
            return;
        }
        if let Kind::For(y, src, body) = self.kind(t)
            && let Some(Source {
                rel,
                ctors,
                origin: Origin::Prior,
                ..
            }) = self.source(src)
        {
            let body = self.priors(body);
            let new = self.prior_for(y, rel, &ctors, body, self.ty(t));
            map.insert(t, new);
            return;
        }
        if let Kind::Var(_) = self.kind(t)
            && let Some(Source {
                rel,
                ctors,
                origin: Origin::Prior,
                elem,
            }) = self.source(t)
        {
            let ty = Ty::Set(Box::new(elem.clone()));
            let y = self.terms.var("%prior", elem);
            let row = self.b().var(y);
            let body = self.b().singleton(row, ty.clone());
            let new = self.prior_for(y, rel, &ctors, body, ty);
            map.insert(t, new);
            return;
        }
        for c in self.terms.children(t) {
            self.find_priors(c, seen, map);
        }
    }

    /// Returns `for y in prior(ctors of rel) do body`, a set term of type `ty`.
    fn prior_for(&mut self, y: Var, rel: RelId, ctors: &CtorSet, body: Tm, ty: Ty) -> Tm {
        let elem = self.terms.var_info(y).ty.clone();
        let set_ty = Ty::Set(Box::new(elem.clone()));
        let plus = self.input(rel, ctors, Part::Inserted);
        let minus = self.input(rel, ctors, Part::Deleted);
        let bool_ty = self.bool_ty();
        let z = self.terms.var("%inserted", elem);
        let mut b = self.b();
        let zv = b.var(z);
        let yv = b.var(y);
        let zk = b.key(zv, rel);
        let yk = b.key(yv, rel);
        let same = b.prim(Prim::Eq, vec![zk, yk], bool_ty);
        let one = b.singleton(zv, set_ty.clone());
        let none = b.empty_set(set_ty.clone());
        let hit = b.if_(same, one, none, set_ty.clone());
        let plus_set = b.var(plus);
        let hits = b.for_(z, plus_set, hit, set_ty);
        let kept = b.is_empty(hits);
        let guarded = self.guard_inside(body, kept, &ty);
        let src = self.read(rel, ctors);
        let mut b = self.b();
        let state = b.for_(y, src, guarded, ty.clone());
        let minus_set = b.var(minus);
        let deleted = b.for_(y, minus_set, body, ty.clone());
        b.union(state, deleted, ty)
    }

    /// Returns `body` with `cond` guarding what its leading total conditions guard.
    fn guard_inside(&mut self, body: Tm, cond: Tm, ty: &Ty) -> Tm {
        let (mut conds, inner) = self.peel(body);
        let partial = conds.iter().position(|c| !self.total.total(self.terms, *c));
        conds.insert(partial.unwrap_or(conds.len()), cond);
        self.guard(&conds, inner, ty)
    }

    /// Returns why the shapes of `t` are outside the bound: a `min` or `max` with no index on
    /// its field within its group, and an exclusion under `overlaps` with no interval index.
    fn shapes(&mut self, t: Tm) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        self.find_shapes(t, &mut seen, &mut out);
        out
    }

    fn find_shapes(&mut self, t: Tm, seen: &mut BTreeSet<Tm>, out: &mut Vec<String>) {
        if !seen.insert(t) {
            return;
        }
        let kind = self.kind(t);
        if let Some((op @ (Agg::Min | Agg::Max), var, source, body)) = kind.as_agg()
            && let Some(why) = self.extreme(op, var, source, body)
        {
            out.push(why);
        }
        let each = match kind.form() {
            Form::For(y, src, body) => Some((y, src, body)),
            Form::Empty
            | Form::One(_)
            | Form::Union(..)
            | Form::If(..)
            | Form::Case(..)
            | Form::Let(..)
            | Form::LetBang(..)
            | Form::Block(..)
            | Form::Whole => None,
        };
        if let Some((y, src, body)) = each
            && let Kind::Rel(rel, s) = self.kind(src)
            && let Some(why) = self.overlap(y, rel, &ctors_or_all(self.schema, rel, &s), body)
        {
            out.push(why);
        }
        for c in self.terms.children(t) {
            self.find_shapes(c, seen, out);
        }
    }

    /// Returns the conditions guarding `body` directly, and what they guard.
    fn peel(&mut self, mut body: Tm) -> (Vec<Tm>, Tm) {
        let mut conds = Vec::new();
        while let Kind::If(c, a, b) = self.terms.kind(body)
            && self.terms.kind(*b).is_empty_set()
        {
            let (c, a) = (*c, *a);
            self.conjuncts(c, &mut conds);
            body = a;
        }
        (conds, body)
    }

    /// Returns the fields of row `y` of `rel` that the equalities among `conds` fix to values
    /// not mentioning `y`.
    fn fixed(&mut self, rel: RelId, y: Var, conds: &[Tm]) -> Vec<String> {
        let mut out = Vec::new();
        for c in conds {
            let Kind::Prim(Prim::Eq, args) = self.kind(*c) else {
                continue;
            };
            let [a, b] = args[..] else { continue };
            for (this, other) in [(a, b), (b, a)] {
                if self.facts.mentions(self.terms, other, &[y]) {
                    continue;
                }
                let k = self.terms.kind(this);
                let on_y = |row: Tm| self.terms.kind(row).as_var() == Some(y);
                if let Some((row, f)) = k.as_field()
                    && on_y(row)
                {
                    out.push(f.to_owned());
                } else if k.as_key().is_some_and(on_y) {
                    out.extend(self.schema.relation(rel).key.iter().cloned());
                }
            }
        }
        out
    }

    /// Returns the declared indexes of `rel` that cover `ctors`, each with its fields and
    /// whether it is an interval index.
    fn indexes(&self, rel: RelId, ctors: &CtorSet) -> Vec<(Vec<String>, bool)> {
        let r = self.schema.relation(rel);
        let mut out = vec![(r.key.clone(), false)];
        for def in &r.indexes {
            let covers = def
                .scope
                .as_ref()
                .is_none_or(|s| ctors.iter().all(|c| s.contains(c)));
            if covers && let Some(fields) = indexed_fields(def) {
                out.push((fields, def.interval));
            }
        }
        out
    }

    /// Returns why `op` of a field over the rows sharing a group key has no index on the field
    /// within the group, when the aggregate has that shape.
    fn extreme(&mut self, op: Agg, var: Var, source: Tm, body: Tm) -> Option<String> {
        let Kind::Field(of, field) = self.kind(body) else {
            return None;
        };
        if self.terms.kind(of).as_var() != Some(var) {
            return None;
        }
        let Kind::For(y, src, inner) = self.kind(source) else {
            return None;
        };
        let Source { rel, ctors, .. } = self.source(src)?;
        let (conds, _) = self.peel(inner);
        let group = self.fixed(rel, y, &conds);
        if group.is_empty() {
            return None;
        }
        let covered = self.indexes(rel, &ctors).into_iter().any(|(fs, _)| {
            fs.iter()
                .position(|f| *f == field)
                .is_some_and(|i| i > 0 && fs[..i].iter().all(|f| group.contains(f)))
        });
        if covered {
            return None;
        }
        let name = if op == Agg::Min { "min" } else { "max" };
        Some(format!(
            "`{name}` of {field} needs index ({}, {field}) in {}",
            group.join(", "),
            self.scope_name(rel, &ctors)
        ))
    }

    /// Returns why the generator `y` over `ctors` of `rel`, filtered by `overlaps` on a range
    /// field, has no interval index over that field after its equality fields.
    fn overlap(&mut self, y: Var, rel: RelId, ctors: &CtorSet, body: Tm) -> Option<String> {
        let (conds, _) = self.peel(body);
        let mut ranges = Vec::new();
        for c in &conds {
            let Kind::Prim(Prim::Overlaps, args) = self.kind(*c) else {
                continue;
            };
            let [a, b] = args[..] else { continue };
            for (this, other) in [(a, b), (b, a)] {
                if let Kind::Field(row, f) = self.kind(this)
                    && self.terms.kind(row).as_var() == Some(y)
                    && !self.facts.mentions(self.terms, other, &[y])
                {
                    ranges.push(f);
                }
            }
        }
        if ranges.is_empty() {
            return None;
        }
        let equal = self.fixed(rel, y, &conds);
        let key = &self.schema.relation(rel).key;
        if key.iter().all(|k| equal.contains(k)) {
            return None;
        }
        let indexes = self.indexes(rel, ctors);
        let range = ranges.into_iter().find(|f| {
            !indexes.iter().any(|(fs, interval)| {
                *interval
                    && fs.last() == Some(f)
                    && fs[..fs.len() - 1].iter().all(|g| equal.contains(g))
            })
        })?;
        let mut fields = equal;
        fields.push(range.clone());
        Some(format!(
            "an exclusion under `overlaps` on {range} needs interval index ({}) in {}",
            fields.join(", "),
            self.scope_name(rel, ctors)
        ))
    }
}

/// Returns the stored fields an index's clause names, or `None` if one of its elements is no
/// stored field.
fn indexed_fields(def: &IndexDef) -> Option<Vec<String>> {
    (0..def.fields.len())
        .map(|k| def.stored_field(k).map(str::to_owned))
        .collect()
}

//! The read set of each drawn query against what the reference reads evaluating it.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use adtb::{CreateOptions, Database as Engine, Log, OpenOptions};
use adtb_lang::ast::BundleItem;
use adtb_lang::check::{Query, check_query};
use adtb_lang::ids::CatFieldId;
use adtb_lang::kernel::{Kind, Terms, Tm, Var};
use adtb_lang::parse::{Options, parse_bundle_body};
use adtb_lang::permission::{EffectiveGrant, EffectiveGrants, Requirement, Right, Target};
use adtb_lang::reads::{self, Charge, ReadSet};
use adtb_lang::schema::{FieldRef, Schema};
use adtb_lang::types::{FnId, ModuleId, RelId, Ty, TypeId};
use adtb_reference::{Abort, Database, Interpreter, Observe, Value, Whole};
use adtb_sim::{Config, Outcome as SimOutcome, Sim, SimRuntime};
use adtb_testkit::fixture::Fixture;
use adtb_testkit::fuzz;

use super::{FIX_ROUNDS, FUZZ_LOAD, seeds};

/// Queries drawn per default run.
const READ_SEEDS: u64 = 1000;

/// Each kind of case, and the fewest drawn cases of it a run reaches per [`READ_SEEDS`] seeds,
/// and at least one.
const FLOORS: [(&str, usize); 20] = [
    ("field access", 10),
    ("whole row", 10),
    ("union", 30),
    ("select", 10),
    ("match", 10),
    ("field deciding", 10),
    ("admitted with the charged fields", 10),
    ("refused without a charged field", 10),
    ("dereference", 10),
    ("constructor set", 10),
    ("group", 10),
    ("function value", 10),
    ("user aggregate", 10),
    ("call", 10),
    ("branch on a constant", 10),
    ("unused let", 10),
    ("ignored argument", 10),
    ("both relations of one row type", 10),
    ("keyed merge", 10),
    ("constructor-selected read", 10),
];

/// The rows the drawn queries range over, one write a line: rows of `staff` and `alumni` share
/// no value, so each stored row is a row of one relation.
const READS_LOAD: &str = r#"insert staff { who: "ann", n: 1, note: "s" }
insert staff { who: "bo", n: 2, note: "t" }
insert alumni { who: "cy", n: 3, note: "u" }
insert alumni { who: "di", n: 4, note: "v" }"#;

/// What a variable's value, or the value of an evaluation, was computed from: the fields read and
/// the declared types looked at whole.
#[derive(Clone, Debug, Default)]
struct Taint {
    fields: BTreeSet<FieldRef>,
    wholes: BTreeSet<TypeId>,
}

impl Taint {
    fn extend(&mut self, other: &Taint) {
        self.fields.extend(&other.fields);
        self.wholes.extend(&other.wholes);
    }
}

/// An evaluation under way: whether its term builds a product, calls a function with a body, calls
/// `ignored`, or calls a body the read set judges from its own root and has passed every argument,
/// what its value is computed from so far, the arguments it passed and how many of them a
/// parameter is bound to. A call of a function with a body computes its value from its arguments
/// only through its parameters, and a term from the value a `let` binds only through its
/// variable.
#[derive(Debug)]
struct Frame {
    builds: bool,
    binds: bool,
    bodied: bool,
    ignores: bool,
    arity: Option<usize>,
    in_body: bool,
    taint: Taint,
    args: Vec<Taint>,
    bound: usize,
}

/// What one evaluation read.
#[derive(Debug, Default)]
struct Recorded {
    stack: Vec<Frame>,
    last: Taint,
    vars: BTreeMap<(usize, Var), Taint>,
    fields: BTreeSet<FieldRef>,
    rows: BTreeSet<TypeId>,
    /// Each field a `match` or an `if` outside a product's field argument chose a branch by.
    decided: BTreeSet<FieldRef>,
    hows: BTreeSet<Whole>,
    matched: bool,
    /// The parameter of each function value the query writes.
    lambdas: BTreeSet<Var>,
    derefs: bool,
    restricted: bool,
    groups: bool,
    applied: bool,
    aggregates: bool,
    calls: bool,
    constant: bool,
    /// Whether the value of a `let` of the query whose variable its body never uses read a field.
    unused_let: bool,
    /// Whether an argument of a call of `ignored` read a field.
    ignored_arg: bool,
    /// Each field read of each stored row, or of each stored row a value used whole holds, by
    /// the relation and constructor the row is stored in.
    charged: BTreeSet<Charge>,
    /// The relations whose stored rows were read.
    read_rels: BTreeSet<RelId>,
    /// Whether a union or `for` merged stored rows of one relation only.
    keyed: bool,
    /// The constructors of each relation ranged over with a set that leaves one out.
    selected: BTreeMap<RelId, BTreeSet<u32>>,
    /// The relations ranged over with every constructor.
    unselected: BTreeSet<RelId>,
}

/// The observer of one evaluation over `schema` of a query whose terms are the arena `query`.
struct Seen<'s> {
    schema: &'s Schema,
    query: usize,
    /// The variable of each `let` of the query whose body never uses it.
    unused: BTreeSet<Var>,
    /// The function `ignored`, whose body never uses its parameter.
    ignored: FnId,
    /// Each function with a body.
    bodied: BTreeSet<FnId>,
    /// The value each `let` of an arena binds, by the arena's address.
    lets: RefCell<BTreeMap<usize, BTreeSet<Tm>>>,
    db: &'s Database,
    /// The relations of each row type.
    rels: &'s BTreeMap<TypeId, Vec<RelId>>,
    at: RefCell<Recorded>,
}

/// Returns the arena `terms` is, by address.
fn arena(terms: &Terms) -> usize {
    std::ptr::from_ref(terms) as usize
}

/// Add each declared type a value of `ty` holds at any depth, through no reference.
fn declared(ty: &Ty, out: &mut BTreeSet<TypeId>) {
    match ty {
        Ty::Data { def, args, .. } => {
            out.insert(*def);
            args.iter().for_each(|a| declared(a, out));
        }
        Ty::Set(t) | Ty::NonEmpty(t) | Ty::Tag(t) => declared(t, out),
        Ty::Group(k, v) | Ty::Fn(k, v) => {
            declared(k, out);
            declared(v, out);
        }
        Ty::Record(fs) => fs.iter().for_each(|(_, t)| declared(t, out)),
        Ty::Sum { ctors, .. } => ctors
            .iter()
            .flat_map(|(_, fs)| fs)
            .for_each(|(_, t)| declared(t, out)),
        Ty::Base(_) | Ty::Param(_) | Ty::Key { .. } | Ty::Unit | Ty::Change => {}
    }
}

impl Seen<'_> {
    /// Returns every field of the declared types `defs`.
    fn every_field(&self, defs: &BTreeSet<TypeId>) -> BTreeSet<FieldRef> {
        defs.iter()
            .flat_map(|&d| self.schema.ty(d).field_refs().map(|(f, _)| f))
            .collect()
    }

    /// Returns the relation and constructor `v`, of type `ty`, is stored in, `None` for a value
    /// no relation stores.
    fn stored(&self, v: &Value, ty: &Ty) -> Option<(RelId, u32)> {
        let (Ty::Data { def, .. }, Some(c)) = (ty, v.tag()) else {
            return None;
        };
        let mut at = self
            .rels
            .get(def)?
            .iter()
            .filter(|&&r| self.db.get(&(r, c)).is_some_and(|rows| rows.contains(v)));
        let r = *at.next()?;
        assert!(
            at.next().is_none(),
            "a loaded row is stored in one relation: {v:?}"
        );
        Some((r, c))
    }

    /// Add to `rows` each declared type `v`, of type `ty`, holds a value of at any depth of
    /// `ty`, and to `stored` each stored row it holds.
    fn holds(
        &self,
        v: &Value,
        ty: &Ty,
        rows: &mut BTreeSet<TypeId>,
        stored: &mut BTreeSet<(RelId, u32)>,
    ) {
        match (ty, v) {
            (Ty::Set(t) | Ty::NonEmpty(t), Value::Set(vs)) => {
                vs.iter().for_each(|e| self.holds(e, t, rows, stored));
            }
            (Ty::Set(t) | Ty::NonEmpty(t), Value::List(vs)) => {
                vs.iter().for_each(|e| self.holds(e, t, rows, stored));
            }
            (Ty::Record(fs), _) => {
                for (n, t) in fs {
                    if let Some(f) = v.field(n) {
                        self.holds(f, t, rows, stored);
                    }
                }
            }
            (Ty::Data { def, args, .. }, Value::Ctor(_, fs)) => {
                rows.insert(*def);
                if let Some(at) = self.stored(v, ty) {
                    stored.insert(at);
                }
                for (_, f) in fs {
                    args.iter().for_each(|a| self.holds(f, a, rows, stored));
                }
            }
            _ => {}
        }
    }

    /// Record in `at` the read features that `kind`, a node of `terms`, shows.
    fn note_kind(&self, at: &mut Recorded, terms: &Terms, kind: &Kind) {
        match kind {
            Kind::Deref { .. } => at.derefs = true,
            Kind::Rel(r, Some(cs)) => {
                at.restricted = true;
                let all = self
                    .schema
                    .ty(self.schema.relation(*r).elem_def)
                    .ctors()
                    .len();
                if cs.len() < all {
                    at.selected.entry(*r).or_default().extend(cs);
                } else {
                    at.unselected.insert(*r);
                }
            }
            Kind::Rel(r, None) => {
                at.unselected.insert(*r);
            }
            Kind::Restrict(..) => at.restricted = true,
            Kind::Group { .. } => at.groups = true,
            Kind::Call { .. } => at.calls = true,
            Kind::If(c, ..) if terms.kind(*c).as_ctor().is_some() => at.constant = true,
            Kind::Lam(v, _) if arena(terms) == self.query => {
                at.lambdas.insert(*v);
            }
            Kind::If(..)
            | Kind::Lam(..)
            | Kind::Var(_)
            | Kind::Const(_)
            | Kind::Prim(..)
            | Kind::Record(_)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Case { .. }
            | Kind::Let(..)
            | Kind::App(..)
            | Kind::Caller
            | Kind::Key(_)
            | Kind::KeyOf(..)
            | Kind::Tag(_)
            | Kind::Try(_)
            | Kind::Transition(..)
            | Kind::EmptySet
            | Kind::Singleton(_)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(_)
            | Kind::Exists(_)
            | Kind::Agg { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::Only(_)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(_)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Replace(..)
            | Kind::Upsert { .. }
            | Kind::Rejects { .. }
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..) => {}
        }
    }

    /// Record that the stored rows of `at` were read whole.
    fn read_whole(&self, at: &mut Recorded, stored: &BTreeSet<(RelId, u32)>) {
        for &(r, c) in stored {
            at.read_rels.insert(r);
            let def = self.schema.relation(r).elem_def;
            for (f, _) in self.schema.ty(def).field_refs() {
                if f.ctor().is_none_or(|k| k == c) {
                    at.charged.insert(Charge {
                        rel: r,
                        ctor: c,
                        field: f,
                    });
                }
            }
        }
    }
}

impl Observe for Seen<'_> {
    fn enter(&self, terms: &Terms, t: Tm) {
        let mut at = self.at.borrow_mut();
        let mut taint = Taint::default();
        if let Kind::Var(v) = terms.kind(t)
            && let Some(held) = at.vars.get(&(arena(terms), *v))
        {
            taint.extend(held);
        }
        let kind = terms.kind(t);
        self.note_kind(&mut at, terms, kind);
        let binds = self
            .lets
            .borrow_mut()
            .entry(arena(terms))
            .or_insert_with(|| {
                terms
                    .iter()
                    .filter_map(|n| n.kind.as_let().map(|(_, e, _)| e))
                    .collect()
            })
            .contains(&t);
        let call = kind.as_call();
        let arity = call.map(|(_, args)| args.len());
        at.stack.push(Frame {
            builds: kind.built_fields().is_some(),
            binds,
            bodied: call.is_some_and(|(func, _)| self.bodied.contains(&func)),
            ignores: call.is_some_and(|(func, _)| func == self.ignored),
            arity,
            in_body: arity == Some(0),
            taint,
            args: Vec::new(),
            bound: 0,
        });
    }

    fn leave(&self, _terms: &Terms, _t: Tm) {
        let mut at = self.at.borrow_mut();
        let f = at.stack.pop().expect("an evaluation ends after it begins");
        if let Some(parent) = at.stack.last_mut()
            && !f.binds
        {
            parent.taint.extend(&f.taint);
        }
        at.last = f.taint;
    }

    fn field(&self, terms: &Terms, t: Tm, base: &Ty, value: &Value) {
        let Kind::Field(x, name) = terms.kind(t) else {
            panic!("a field read is a field access");
        };
        // A field `with` carries unchanged, or of a value built in place, reads no stored row.
        if terms.is_transport(t) || terms.kind(*x).built_fields().is_some() {
            return;
        }
        let Ty::Data { def, .. } = base else {
            return;
        };
        let ctor = value.tag();
        let f = self
            .schema
            .ty(*def)
            .field_refs()
            .find(|(f, d)| d.name == *name && f.ctor().is_none_or(|c| Some(c) == ctor))
            .map(|(f, _)| f)
            .unwrap_or_else(|| panic!("a value's type declares the field `{name}` it holds"));
        let mut at = self.at.borrow_mut();
        at.fields.insert(f);
        if let Some((r, c)) = self.stored(value, base) {
            at.charged.insert(Charge {
                rel: r,
                ctor: c,
                field: f,
            });
            at.read_rels.insert(r);
        }
        if let Some(top) = at.stack.last_mut() {
            top.taint.fields.insert(f);
        }
    }

    fn whole(&self, ty: &Ty, how: Whole, values: &[Value]) {
        let elem = match (how, ty) {
            (Whole::Union | Whole::Select, Ty::Set(t) | Ty::NonEmpty(t)) => &**t,
            _ => ty,
        };
        let rels: BTreeSet<Option<RelId>> = values
            .iter()
            .map(|v| self.stored(v, elem).map(|(r, _)| r))
            .collect();
        let mut defs = BTreeSet::new();
        declared(ty, &mut defs);
        let mut at = self.at.borrow_mut();
        if !defs.is_empty() {
            at.hows.insert(how);
        }
        // Rows of one relation as stored are equal exactly when their keys are.
        if matches!(how, Whole::Union | Whole::Select)
            && rels.len() == 1
            && rels.first().is_some_and(Option::is_some)
        {
            at.keyed = true;
            return;
        }
        let mut stored = BTreeSet::new();
        for v in values {
            self.holds(v, elem, &mut BTreeSet::new(), &mut stored);
        }
        self.read_whole(&mut at, &stored);
        if defs.is_empty() {
            return;
        }
        at.rows.extend(&defs);
        // A merge chooses which elements a set holds, not their values.
        if matches!(how, Whole::Operand | Whole::Compared)
            && let Some(top) = at.stack.last_mut()
        {
            top.taint.wholes.extend(&defs);
        }
    }

    fn bound(&self, terms: &Terms, v: Var) {
        let mut at = self.at.borrow_mut();
        let last = at.last.clone();
        at.applied |= arena(terms) == self.query && at.lambdas.contains(&v);
        at.unused_let |=
            arena(terms) == self.query && self.unused.contains(&v) && !last.fields.is_empty();
        at.vars.insert((arena(terms), v), last);
    }

    fn argument(&self) {
        let mut at = self.at.borrow_mut();
        let last = at.last.clone();
        let call = at.stack.last_mut().expect("a call is under way");
        let ignored = call.ignores && !last.fields.is_empty();
        if call.bodied {
            call.taint = Taint::default();
        }
        call.args.push(last);
        call.in_body = call.arity == Some(call.args.len());
        at.ignored_arg |= ignored;
    }

    fn parameter(&self, terms: &Terms, v: Var) {
        let mut at = self.at.borrow_mut();
        let call = at.stack.last_mut().expect("a call is under way");
        let arg =
            call.args.get(call.bound).cloned().unwrap_or_else(|| {
                panic!("a call binds no more parameters than it passes arguments")
            });
        call.bound += 1;
        at.vars.insert((arena(terms), v), arg);
    }

    fn accumulator(&self, terms: &Terms, v: Var) {
        let mut at = self.at.borrow_mut();
        at.aggregates = true;
        let agg = at.stack.last_mut().expect("an aggregate is under way");
        agg.in_body = true;
        let mut all = Taint::default();
        for a in &agg.args {
            all.extend(a);
        }
        at.vars.insert((arena(terms), v), all);
    }

    fn chose(&self, terms: &Terms, t: Tm) {
        let mut at = self.at.borrow_mut();
        if let Kind::Case { arms, .. } = terms.kind(t) {
            if arms.iter().all(|a| a.body == arms[0].body) {
                return;
            }
            at.matched = true;
        }
        // A function value the query writes is judged where the query writes it.
        let in_query = arena(terms) == self.query;
        for f in at.stack.iter().rev() {
            if f.builds {
                return;
            }
            if f.in_body && !in_query {
                break;
            }
        }
        let mut decided = at.last.fields.clone();
        decided.extend(self.every_field(&at.last.wholes));
        at.decided.extend(decided);
    }
}

/// Returns the registered query of ad hoc query `text` in `fx`, or why it does not check.
fn registered(fx: &Fixture, module: ModuleId, text: &str) -> Result<Query, String> {
    let items = adtb_lang::parse::parse_adhoc(text, Options::default())
        .ok()
        .map_err(|ds| format!("it does not parse: {ds:?}"))?;
    let adhoc = adtb_lang::check::check_adhoc(fx.compiled(), &items, &BTreeMap::new())
        .map_err(|ds| format!("it does not check: {ds:?}"))?;
    let [item] = adhoc.items() else {
        return Err(format!("it is {} items, not one", adhoc.items().len()));
    };
    let ty = fx.schema().show_ty(adhoc.terms().ty(*item));
    let body = text.trim().replace('\n', "\n  ");
    let decl = format!("import app\nquery q () -> {ty} =\n  {body}\n");
    let (_, items) = parse_bundle_body(&decl, Options::default())
        .ok()
        .map_err(|ds| format!("its query declaration does not parse: {ds:?}\n{decl}"))?;
    let [BundleItem::Query(q)] = items.as_slice() else {
        return Err(format!("its query declaration is not one query\n{decl}"));
    };
    check_query(fx.compiled(), module, q)
        .map_err(|d| format!("its query declaration does not check: {d:?}\n{decl}"))
}

/// Check that the engine's ad hoc gate finds a role granted exactly what `rs`, the read set of
/// `text` over the fixture's `schema`, reads lacking nothing, and one granted that less any one
/// field but a key that `observed`, what the reference read evaluating `text`, charges lacking
/// that field alone. Returns how many such fields there were, or what failed.
///
/// The requirements of registered calls and of translated registrations are joined outside the
/// gate's step and outside this search.
fn granted(
    db: &Engine<SimRuntime>,
    schema: &Schema,
    text: &str,
    rs: &ReadSet,
    observed: &BTreeSet<Charge>,
) -> Result<usize, String> {
    let engine = db.schema();
    let engine: &Schema = &engine;
    let target = |r: RelId, c: u32| {
        let name = &schema.relation(r).name;
        let at = engine
            .relations
            .iter()
            .position(|e| e.name == *name && engine.module(e.module).name == "app")
            .unwrap_or_else(|| panic!("the engine declares relation app::{name}"));
        let rel = RelId(u32::try_from(at).expect("few relations"));
        let ctor = engine.ty(engine.relation(rel).elem_def).ctor_at(c);
        let ids = engine.ids();
        (
            rel,
            Target {
                relation: ids.relation_id(rel).expect("a catalogued relation"),
                constructor: ids
                    .ctor_id(ctor.expect("a constructor"))
                    .expect("catalogued"),
            },
        )
    };
    let field = |r: RelId, c: u32, f: FieldRef| {
        let (rel, t) = target(r, c);
        let td = engine.ty(engine.relation(rel).elem_def);
        let name = &schema.ty(f.def()).field_def(f).name;
        let f = td
            .field(td.ctor_at(c), name)
            .unwrap_or_else(|| panic!("the engine's row type declares field {name}"));
        (t, engine.ids().field_id(f).expect("a catalogued field"))
    };
    let mut fields: BTreeMap<Target, BTreeSet<CatFieldId>> = BTreeMap::new();
    for (&r, cs) in rs.ranged() {
        for &c in cs {
            fields.entry(target(r, c).1).or_default();
        }
    }
    for (r, admits) in rs.references() {
        let every = || (0..schema.ty(schema.relation(*r).elem_def).ctors().len() as u32).collect();
        for c in admits.clone().unwrap_or_else(every) {
            fields.entry(target(*r, c).1).or_default();
        }
    }
    for &Charge {
        rel: r,
        ctor: c,
        field: f,
    } in rs.charged().keys()
    {
        let (t, id) = field(r, c, f);
        fields.entry(t).or_default().insert(id);
    }
    let grants = |fields: &BTreeMap<Target, BTreeSet<CatFieldId>>| EffectiveGrants {
        relations: fields
            .iter()
            .map(|(&target, fields)| EffectiveGrant {
                right: Right::Read {
                    target,
                    fields: fields.clone(),
                },
                grant_option: false,
            })
            .collect(),
        read_files: false,
    };
    let lacking = |fields: &BTreeMap<Target, BTreeSet<CatFieldId>>| {
        db.testing()
            .granted_lacking(text, grants(fields))
            .map_err(|e| format!("the gate refuses it: {e}"))
    };
    let missing = lacking(&fields)?;
    if !missing.is_empty() {
        return Err(format!(
            "grants of what the read set reads leave {missing:?} lacking"
        ));
    }
    let mut refused = 0;
    for &Charge {
        rel: r,
        ctor: c,
        field: f,
    } in observed
    {
        let name = &schema.ty(f.def()).field_def(f).name;
        if schema.relation(r).key.contains(name) {
            continue;
        }
        let (t, id) = field(r, c, f);
        let mut less = fields.clone();
        less.entry(t).or_default().remove(&id);
        let missing = lacking(&less)?;
        if missing != [Requirement::ReadField(t, id)] {
            return Err(format!(
                "grants without field {} the reference read leave {missing:?} lacking",
                show(schema, f)
            ));
        }
        refused += 1;
    }
    Ok(refused)
}

/// Returns whether `at` read a stored row of a constructor a ranging selected, of a relation it
/// neither ranged over with every constructor nor reached by a dereference.
fn selected_read(at: &Recorded) -> bool {
    !at.derefs
        && at.charged.iter().any(
            |Charge {
                 rel: r, ctor: c, ..
             }| {
                !at.unselected.contains(r) && at.selected.get(r).is_some_and(|cs| cs.contains(c))
            },
        )
}

/// What the judge looks up in the schema: the relations of each row type, and the two relations
/// of one row type.
struct Facts {
    rels: BTreeMap<TypeId, Vec<RelId>>,
    pair: BTreeSet<RelId>,
}

/// Where a judged query comes from.
#[derive(Clone, Copy, Debug)]
enum Case {
    Kept,
    Given,
    Drawn(u64),
}

/// The queries a run judged, the drawn ones of each kind of [`FLOORS`], every disagreement and each
/// over-count of a kept query.
#[derive(Debug, Default)]
struct Run {
    judged: usize,
    drawn: usize,
    reached: [usize; FLOORS.len()],
    failures: Vec<String>,
    /// What the read set of each kept query counts that the reference never inspects.
    over: Vec<String>,
}

impl Run {
    /// Judge the read set of `q`, written as `text`, against the reads of its evaluation in `fx`.
    /// Count the kinds of case it reaches only when it is drawn.
    #[expect(clippy::too_many_lines, reason = "split it below the threshold")]
    #[expect(clippy::cognitive_complexity, reason = "split it below the threshold")]
    fn judge(
        &mut self,
        fx: &Fixture,
        db: &Engine<SimRuntime>,
        facts: &Facts,
        case: Case,
        text: &str,
        q: &Query,
    ) {
        let drawn = matches!(case, Case::Drawn(_));
        let case = match case {
            Case::Kept => "kept".to_string(),
            Case::Given => "ADTB_READS_TEXT".to_string(),
            Case::Drawn(seed) => format!("seed {seed}"),
        };
        let schema: &Schema = fx.schema();
        let seen = Seen {
            schema,
            query: arena(q.terms()),
            unused: unused_lets(q.terms(), q.term()),
            ignored: ignored(schema),
            bodied: (0..schema.functions.len())
                .map(|f| FnId(u32::try_from(f).expect("few functions")))
                .filter(|&f| fx.program().function_source(f).is_some())
                .collect(),
            lets: RefCell::default(),
            db: &fx.db,
            rels: &facts.rels,
            at: RefCell::default(),
        };
        let got = Interpreter::new(fx.schema(), fx.program(), &fx.db)
            .with_fix_limit(FIX_ROUNDS)
            .apply_observed(q.terms(), q.term(), Vec::new(), &seen);
        if let Err(Abort::Internal(why)) = &got {
            self.failures.push(format!(
                "{case}: the reference aborts with `Internal`: {why}\n{text}"
            ));
            return;
        }
        let mut at = seen.at.take();
        if let (Ok(v), Ty::Fn(_, out)) = (&got, q.terms().ty(q.term())) {
            let mut stored = BTreeSet::new();
            seen.holds(v, out, &mut at.rows, &mut stored);
            seen.read_whole(&mut at, &stored);
        }
        let rs = reads::of(fx.compiled(), q.source()).expect("a drawn query is within the limit");
        let granted = granted(db, schema, text, &rs, &at.charged);
        self.judged += 1;
        if drawn {
            self.drawn += 1;
            let reached = [
                !at.fields.is_empty(),
                at.hows.contains(&Whole::Operand) || at.hows.contains(&Whole::Compared),
                at.hows.contains(&Whole::Union),
                at.hows.contains(&Whole::Select),
                at.matched,
                !at.decided.is_empty(),
                granted.is_ok(),
                granted.as_ref().is_ok_and(|&refused| refused > 0),
                at.derefs,
                at.restricted,
                at.groups,
                at.applied,
                at.aggregates,
                at.calls,
                at.constant,
                at.unused_let,
                at.ignored_arg,
                at.read_rels.is_superset(&facts.pair),
                at.keyed,
                selected_read(&at),
            ];
            for (n, r) in self.reached.iter_mut().zip(reached) {
                *n += usize::from(r);
            }
        }
        let key = |f: FieldRef| {
            schema.relations.iter().any(|rel| {
                rel.elem_def == f.def() && rel.key.contains(&schema.ty(f.def()).field_def(f).name)
            })
        };
        let mut missed = Vec::new();
        for f in &at.fields {
            if !rs.fields().contains_key(f) {
                missed.push(format!("field {} read", show(schema, *f)));
            }
        }
        for d in &at.rows {
            if !rs.rows().contains(d) {
                missed.push(format!("type {} used whole", schema.ty(*d).name));
            }
        }
        for c @ &Charge {
            rel: r,
            ctor: k,
            field: f,
        } in &at.charged
        {
            if !rs.charged().contains_key(c) {
                let rel = schema.relation(r);
                let ctor = &schema.ty(rel.elem_def).ctors()[k as usize].name;
                missed.push(format!(
                    "field {} of {}.{ctor} read",
                    show(schema, f),
                    rel.name
                ));
            }
        }
        for f in &at.decided {
            if !rs
                .fields()
                .get(f)
                .is_some_and(|u| u.decides() && u.distinguishes())
            {
                missed.push(format!(
                    "field {} decides, read as {:?}",
                    show(schema, *f),
                    rs.fields().get(f)
                ));
            }
        }
        if let Err(why) = &granted {
            missed.push(why.clone());
        }
        if !missed.is_empty() {
            self.failures
                .push(format!("{case}: {}\n{text}", missed.join("; ")));
        }
        if !drawn {
            let over: Vec<String> = rs
                .fields()
                .keys()
                .filter(|&&f| !at.fields.contains(&f) && !at.rows.contains(&f.def()) && !key(f))
                .map(|&f| format!("field {}", show(schema, f)))
                .chain(
                    rs.rows()
                        .difference(&at.rows)
                        .filter(|&&d| schema.ty(d).field_refs().next().is_some())
                        .map(|&d| format!("type {} whole", schema.ty(d).name)),
                )
                .collect();
            if !over.is_empty() {
                self.over.push(format!(
                    "{case}: counted, never inspected: {}\n{text}",
                    over.join("; ")
                ));
            }
        }
    }
}

/// Returns the variable of each `let` under `root` whose body never uses it.
fn unused_lets(terms: &Terms, root: Tm) -> BTreeSet<Var> {
    let mut out = BTreeSet::new();
    let mut stack = vec![root];
    while let Some(t) = stack.pop() {
        if let Kind::Let(v, _, body) = terms.kind(t)
            && !occurs(terms, *body, *v)
        {
            out.insert(*v);
        }
        stack.extend(terms.children(t));
    }
    out
}

/// Returns whether variable `v` occurs in `t`.
fn occurs(terms: &Terms, t: Tm, v: Var) -> bool {
    terms.kind(t).as_var() == Some(v) || terms.children(t).into_iter().any(|c| occurs(terms, c, v))
}

/// Returns the function `ignored` of the fuzz schema.
fn ignored(schema: &Schema) -> FnId {
    let at = schema
        .functions
        .iter()
        .position(|f| f.name == "ignored")
        .expect("the fuzz schema declares `ignored`");
    FnId(u32::try_from(at).expect("few functions"))
}

/// Returns `f` as `Type.Ctor.field`.
fn show(schema: &Schema, f: FieldRef) -> String {
    let td = schema.ty(f.def());
    let name = &td.field_def(f).name;
    match f.ctor() {
        Some(c) => format!("{}.{}.{name}", td.name, td.ctors()[c as usize].name),
        None => format!("{}.{name}", td.name),
    }
}

/// Every field and row the reference reads evaluating a drawn query is in the query's read set,
/// each field read of a stored row, or of a stored row a value used whole holds, is charged to the
/// relation and constructor the row is stored in, each field a `match` or `if` outside a
/// product's field argument chooses by, through calls, function values and user aggregates,
/// decides and distinguishes there. A union or `for` that merges stored rows of one relation only
/// compares their keys and reads no other field of them. The engine's ad hoc gate finds a role
/// granted exactly what the read set reads lacking nothing of the query, and one granted that less
/// any one field but a key the reference read lacking that field alone.
///
/// The observer shares these rules with the read set, so the search cannot find them wrong: a
/// choice within a field argument of a product the query builds, the query's function values
/// included, decides nothing; a `match` whose arms all have one body does not distinguish; a
/// field `with` carries unchanged, or of a value built in place, reads no stored row; a `for`
/// yielding an element one of its generators bound merges no rows; and a union or `for` that
/// merges rows chooses which elements a set holds, not their values.
///
/// The read set counts more than the observer sees where a function value is applied: the
/// argument decides by every field of its types, whatever the function value's body reads. Each
/// field or type of a kept query the read set counts and the reference never inspects is printed
/// as an over-count, not a failure.
///
/// `ADTB_READS_TEXT` judges that query once in place of the drawn ones and asserts no floor.
#[test]
#[expect(clippy::too_many_lines, reason = "split it below the threshold")]
fn drawn_query_reads_are_within_the_read_set() {
    let reads_schema = fuzz::reads_schema();
    let src = reads_schema
        .strip_prefix("module app\n")
        .expect("the fuzz schema is module `app`");
    let mut fx = Fixture::new(src);
    for w in FUZZ_LOAD.lines().chain(READS_LOAD.lines()) {
        fx.run(w).unwrap_or_else(|a| panic!("`{w}` runs: {a:?}"));
    }
    let schema: &Schema = fx.schema();
    let module = ModuleId(
        u32::try_from(
            schema
                .modules
                .iter()
                .position(|m| m.name == "app")
                .expect("module `app`"),
        )
        .expect("few modules"),
    );
    let mut rels: BTreeMap<TypeId, Vec<RelId>> = BTreeMap::new();
    for (i, rel) in schema.relations.iter().enumerate() {
        let r = RelId(u32::try_from(i).expect("few relations"));
        rels.entry(rel.elem_def).or_default().push(r);
    }
    let pair = ["staff", "alumni"]
        .iter()
        .map(|n| {
            let at = schema.relations.iter().position(|r| r.name == *n);
            RelId(u32::try_from(at.expect("the reads schema's relations")).expect("few"))
        })
        .collect();
    let facts = Facts { rels, pair };
    let log = adtb_conformance::migrations(&reads_schema)
        .unwrap_or_else(|e| panic!("the reads schema has no migrations: {e}"));
    let options = OpenOptions {
        create: Some(CreateOptions::default()),
        ..OpenOptions::default()
    };
    let mut sim = Sim::new(0, Config::default());
    let outcome = sim.run(|rt| {
        let db = Engine::open_in(rt, "reads.adt", &Log::new(log), &options)
            .unwrap_or_else(|e| panic!("the engine does not open the reads schema: {e:?}"));
        let mut run = Run::default();
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/soundness/reads.txt");
        let kept = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        for text in kept
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
        {
            let q = registered(&fx, module, text)
                .unwrap_or_else(|why| panic!("the kept query {text}: {why}"));
            run.judge(&fx, &db, &facts, Case::Kept, text, &q);
        }
        for over in &run.over {
            eprintln!("{over}");
        }
        if let Ok(text) = std::env::var("ADTB_READS_TEXT") {
            let q = registered(&fx, module, &text)
                .unwrap_or_else(|why| panic!("ADTB_READS_TEXT {text}: {why}"));
            run.judge(&fx, &db, &facts, Case::Given, &text, &q);
            assert!(
                run.failures.is_empty(),
                "the query reads outside its read set:\n{}",
                run.failures.join("\n---\n")
            );
            return;
        }
        let seeds = seeds(READ_SEEDS);
        let cases = seeds.clone().count();
        for seed in seeds {
            let text = fuzz::reads_text(seed);
            if let Ok(q) = registered(&fx, module, &text) {
                run.judge(&fx, &db, &facts, Case::Drawn(seed), &text, &q);
            }
        }
        let floors: Vec<(&str, usize, usize)> = FLOORS
            .iter()
            .zip(run.reached)
            .map(|(&(kind, per), n)| {
                let floor = (per * cases / usize::try_from(READ_SEEDS).expect("few seeds")).max(1);
                (kind, n, floor)
            })
            .collect();
        eprintln!("judged {}, {} drawn: {floors:?}", run.judged, run.drawn);
        assert!(
            run.failures.is_empty(),
            "{} of {} judged queries read outside their read set:\n{}",
            run.failures.len(),
            run.judged,
            run.failures.join("\n---\n")
        );
        for (kind, n, floor) in floors {
            assert!(
                n >= floor,
                "{n} of {} drawn queries reach a {kind}, under {floor}",
                run.drawn
            );
        }
        db.close()
            .unwrap_or_else(|e| panic!("the engine does not close: {e}"));
    });
    assert!(
        matches!(outcome, SimOutcome::Finished),
        "the simulated run ends {outcome:?}"
    );
}

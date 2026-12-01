//! The read set of each drawn query against what the reference reads evaluating it.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use adtb_lang::ast::BundleItem;
use adtb_lang::check::{Query, check_query};
use adtb_lang::ids::CatFieldId;
use adtb_lang::kernel::{Kind, Terms, Tm, Var};
use adtb_lang::parse::{Options, parse_bundle_body};
use adtb_lang::permission::{self, Requirement};
use adtb_lang::reads::{self, ReadSet};
use adtb_lang::schema::{FieldRef, Schema};
use adtb_lang::types::{ModuleId, Ty, TypeId};
use adtb_reference::{Abort, Interpreter, Observe, Whole};
use adtb_testkit::fixture::Fixture;
use adtb_testkit::fuzz;

use super::{FIX_ROUNDS, FUZZ_LOAD, seeds};

/// Queries drawn per default run.
const READ_SEEDS: u64 = 1000;

/// Each kind of case, and the fewest drawn cases of it a run reaches per [`READ_SEEDS`] seeds,
/// and at least one.
const FLOORS: [(&str, usize); 12] = [
    ("field access", 10),
    ("whole row", 10),
    ("union", 30),
    ("select", 10),
    ("match", 10),
    ("field deciding", 10),
    ("permission analysis", 10),
    ("dereference", 10),
    ("constructor set", 10),
    ("group", 10),
    ("function value", 10),
    ("user aggregate", 10),
];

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

/// An evaluation under way: whether its term builds a product, or calls a body the read set
/// judges from its own root and has passed every argument, what its value is computed from so
/// far, the arguments it passed and how many of them a parameter is bound to.
#[derive(Debug)]
struct Frame {
    builds: bool,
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
}

/// The observer of one evaluation over `schema` of a query whose terms are the arena `query`.
struct Seen<'s> {
    schema: &'s Schema,
    query: usize,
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
        match kind {
            Kind::Deref { .. } => at.derefs = true,
            Kind::Rel(_, Some(_)) | Kind::Restrict(..) => at.restricted = true,
            Kind::Group { .. } => at.groups = true,
            Kind::Lam(v, _) if arena(terms) == self.query => {
                at.lambdas.insert(*v);
            }
            _ => {}
        }
        let arity = match kind {
            Kind::Call { args, .. } => Some(args.len()),
            _ => None,
        };
        at.stack.push(Frame {
            builds: matches!(kind, Kind::Ctor { .. } | Kind::Record(..)),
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
        if let Some(parent) = at.stack.last_mut() {
            parent.taint.extend(&f.taint);
        }
        at.last = f.taint;
    }

    fn field(&self, terms: &Terms, t: Tm, base: &Ty, ctor: Option<u32>) {
        let Kind::Field(x, name) = terms.kind(t) else {
            panic!("a field read is a field access");
        };
        // A field `with` carries unchanged, or of a value built in place, reads no stored row.
        if terms.is_transport(t) || matches!(terms.kind(*x), Kind::Ctor { .. } | Kind::Record(..)) {
            return;
        }
        let Ty::Data { def, .. } = base else {
            return;
        };
        let f = self
            .schema
            .ty(*def)
            .field_refs()
            .find(|(f, d)| d.name == *name && f.ctor().is_none_or(|c| Some(c) == ctor))
            .map(|(f, _)| f)
            .unwrap_or_else(|| panic!("a value's type declares the field `{name}` it holds"));
        let mut at = self.at.borrow_mut();
        at.fields.insert(f);
        if let Some(top) = at.stack.last_mut() {
            top.taint.fields.insert(f);
        }
    }

    fn whole(&self, ty: &Ty, how: Whole) {
        let mut defs = BTreeSet::new();
        declared(ty, &mut defs);
        if defs.is_empty() {
            return;
        }
        let mut at = self.at.borrow_mut();
        at.hows.insert(how);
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
        at.vars.insert((arena(terms), v), last);
    }

    fn argument(&self) {
        let mut at = self.at.borrow_mut();
        let last = at.last.clone();
        let call = at.stack.last_mut().expect("a call is under way");
        call.args.push(last);
        call.in_body = call.arity == Some(call.args.len());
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
            if arms.iter().all(|&(_, _, b)| b == arms[0].2) {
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
    let [item] = adhoc.items.as_slice() else {
        return Err(format!("it is {} items, not one", adhoc.items.len()));
    };
    let ty = fx.schema().show_ty(adhoc.terms.ty(*item));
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

/// Returns whether `rs` reads field `f` or uses its type whole.
fn covers(rs: &ReadSet, f: FieldRef) -> bool {
    rs.fields().contains_key(&f) || rs.rows().contains(&f.def())
}

/// Where a judged query comes from.
#[derive(Clone, Copy, Debug)]
enum Case {
    Kept,
    Given,
    Drawn(u64),
}

/// The queries a run judged, the drawn ones of each kind of [`FLOORS`], and every disagreement.
#[derive(Debug, Default)]
struct Run {
    judged: usize,
    drawn: usize,
    reached: [usize; FLOORS.len()],
    failures: Vec<String>,
}

impl Run {
    /// Judge the read set of `q`, written as `text`, against the reads of its evaluation in `fx`.
    /// Count the kinds of case it reaches only when it is drawn.
    fn judge(
        &mut self,
        fx: &Fixture,
        fields: &BTreeMap<CatFieldId, FieldRef>,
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
        let mut at = seen.at.into_inner();
        if let Ty::Fn(_, out) = q.terms().ty(q.term()) {
            declared(out, &mut at.rows);
        }
        let rs = reads::of(fx.compiled(), q.source());
        let required = permission::query(fx.compiled(), q);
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
                required.is_ok(),
                at.derefs,
                at.restricted,
                at.groups,
                at.applied,
                at.aggregates,
            ];
            for (n, r) in self.reached.iter_mut().zip(reached) {
                *n += usize::from(r);
            }
        }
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
        if let Ok(required) = required {
            for r in required.iter() {
                let Requirement::ReadField(_, id) = r else {
                    continue;
                };
                let f = fields[id];
                let key = schema.relations.iter().any(|rel| {
                    rel.elem_def == f.def()
                        && rel.key.contains(&schema.ty(f.def()).field_def(f).name)
                });
                if !key && !covers(&rs, f) {
                    missed.push(format!(
                        "field {} the permission analysis reads",
                        show(schema, f)
                    ));
                }
            }
        }
        if !missed.is_empty() {
            self.failures
                .push(format!("{case}: {}\n{text}", missed.join("; ")));
        }
    }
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
/// each field a `match` or `if` outside a product's field argument chooses by, through calls,
/// function values and user aggregates, decides and distinguishes there, and every field but a
/// key the permission analysis requires is in it.
///
/// The observer shares these rules with the read set, so the search cannot find them wrong: a
/// choice within a field argument of a product the query builds, the query's function values
/// included, decides nothing; a `match` whose arms all have one body does not distinguish; a
/// field `with` carries unchanged, or of a value built in place, reads no stored row; a `for`
/// yielding an element one of its generators bound merges no rows; and a union or `for` that
/// merges rows chooses which elements a set holds, not their values.
///
/// The read set counts more than the observer sees where a function value is applied: the
/// argument decides by every field of its types, whatever the function value's body reads.
///
/// `ADTB_READS_TEXT` judges that query once in place of the drawn ones and asserts no floor.
#[test]
fn drawn_query_reads_are_within_the_read_set() {
    let src = fuzz::SCHEMA
        .strip_prefix("module app\n")
        .expect("the fuzz schema is module `app`");
    let mut fx = Fixture::new(src);
    for w in FUZZ_LOAD.lines() {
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
    let fields: BTreeMap<CatFieldId, FieldRef> = (0..schema.types.len())
        .flat_map(|d| {
            let def = TypeId(u32::try_from(d).expect("few types"));
            schema
                .ty(def)
                .field_refs()
                .map(|(f, _)| f)
                .collect::<Vec<_>>()
        })
        .filter_map(|f| fx.schema().ids().field_id(f).map(|id| (id, f)))
        .collect();
    let mut run = Run::default();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/soundness/reads.txt");
    let kept = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    for text in kept
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let q = registered(&fx, module, text)
            .unwrap_or_else(|why| panic!("the kept query {text}: {why}"));
        run.judge(&fx, &fields, Case::Kept, text, &q);
    }
    if let Ok(text) = std::env::var("ADTB_READS_TEXT") {
        let q = registered(&fx, module, &text)
            .unwrap_or_else(|why| panic!("ADTB_READS_TEXT {text}: {why}"));
        run.judge(&fx, &fields, Case::Given, &text, &q);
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
            run.judge(&fx, &fields, Case::Drawn(seed), &text, &q);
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
}

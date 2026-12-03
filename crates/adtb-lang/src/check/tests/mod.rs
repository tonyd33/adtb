use super::*;
use crate::ast::{BundleItem, ExampleItem};
use crate::capability::RootKind;
use crate::kernel::Const;
use crate::parse::{Options, parse_adhoc, parse_example, parse_schema, parse_type};
use crate::schema::{Committed, build};

mod adhoc;
mod binding_sites;
mod call_cycles;
mod capability;
mod computed_scope;
mod demanded;
mod elaboration;
mod generic_solving;
mod or_patterns;
mod principal;
mod row_provenance;
mod type_laws;
mod writes;

thread_local! {
    static STEPS: Cell<u64> = const { Cell::new(0) };
}

/// Count one check or synthesis of an expression.
pub(super) fn step() {
    STEPS.with(|s| s.set(s.get() + 1));
}

/// Returns how many checks and syntheses of expressions this thread has made.
pub(super) fn steps() -> u64 {
    STEPS.with(Cell::get)
}

const RUNNING: &str = r"
module auth
type User = { id: Key users, name: Text }
type Identity { id: Key identities, user: Key users }
  = EmailPass { email: Text, hash: Bytes }
  | Google    { gid: Text }
  | Apple     { sub: Text }
relation users : User key id generate sequence
relation identities : Identity
  key id generate uuidv7
  unique (email) in EmailPass
  unique (gid) in Google
set OAuth of identities = Google | Apple
fn display_name (i: Identity) -> Text = match i
  | EmailPass e -> e.email
  | Google g    -> g.gid
  | Apple a     -> a.sub

type Post = { id: Key posts, author: Key users, created_at: Instant, title: Text }
type Phone = { id: Key phones, owner: Key users on delete cascade, seen: Instant }
type Follow = { src: Key users, dst: Key users }
type Employee = { id: Key employees, name: Text, manager: Option (Key employees) }
type Order = { id: Key orders, user: Key users, total: I64, qty: I64 }
type Reset = { id: Key resets, identity: Key identities.EmailPass on delete cascade }
type Raw = { id: Key raws, n: I64 }
relation posts : Post key id generate sequence
relation phones : Phone key id generate sequence
relation follows : Follow key (src, dst)
relation employees : Employee key id generate sequence
relation orders : Order key id generate sequence
relation resets : Reset key id generate sequence
relation raws : Raw key id generate sequence

type Status = Draft | Sent { at: Instant } | Paid { at: Instant }
type Invoice = { id: Key invoices, status: Status, issued: Instant }
relation invoices : Invoice key id generate sequence
type Via = Courier { name: Text } | Mail { tracking: Text }
type Shipment = Pending | Shipped { via: Via }
type Session = { id: Key sessions, owner: Option (Key users) }
relation sessions : Session key id generate sequence
type Sale = { id: Key sales, qty: I32, unit_cents: I64 }
relation sales : Sale key id generate sequence
";

fn source(extra: &str) -> String {
    format!("{RUNNING}\n{extra}")
}

fn schema(extra: &str) -> Result<Committed, Vec<String>> {
    let src = source(extra);
    let parsed = parse_schema(&src, Options::default());
    if !parsed.diags.is_empty() {
        panic!(
            "{extra}\ndoes not parse: {:?}",
            parsed
                .diags
                .iter()
                .map(|d| d.render(&src))
                .collect::<Vec<_>>()
        );
    }
    let file = parsed.ok().expect("parsed");
    build(&[(FileId(0), file)]).map_err(|ds| ds.into_iter().map(|d| d.diag.message).collect())
}

fn program(extra: &str) -> Result<Compiled, Vec<String>> {
    check_program(schema(extra)?)
}

fn check_program(s: Committed) -> Result<Compiled, Vec<String>> {
    match check_schema(s) {
        Ok(c) => {
            assert_one_binding_site("checked", &c.program().terms, &program_roots(c.program()));
            one_binding_site(&c);
            Ok(c)
        }
        Err(ds) => Err(ds.into_iter().map(|d| d.diag.message).collect()),
    }
}

/// Assert that no variable of `terms` has two binding sites among the terms under `roots`.
pub(crate) fn assert_one_binding_site(what: &str, terms: &Terms, roots: &[Tm]) {
    if let Some((v, a, b)) = terms.rebound(roots.iter().copied()) {
        panic!(
            "{what}: `{}` is bound at two binding sites, {:?} and {:?}",
            terms.var_info(v).name,
            terms.kind(a),
            terms.kind(b)
        );
    }
}

/// Returns the checked bodies of `p`.
pub(crate) fn program_roots(p: &Program) -> Vec<Tm> {
    p.functions
        .iter()
        .flatten()
        .chain(p.domains.values().map(|(_, t)| t))
        .chain(p.retags.values())
        .chain(p.defaults.values())
        .chain(p.computed.values().map(|(_, t)| t))
        .chain(p.index_fields.values().map(|f| &f.value))
        .copied()
        .chain(p.constraints().map(|(_, t)| t))
        .chain(p.checks().map(|(_, t)| t))
        .chain(
            p.aggregates
                .iter()
                .flatten()
                .flat_map(|a| [a.init, a.step, a.merge, a.finish]),
        )
        .collect()
}

/// Assert that every variable of the normal forms of the bodies of `p` has one binding site.
fn one_binding_site(c: &Compiled) {
    let n = crate::norm::program(c).unwrap_or_else(|e| panic!("normalises: {e:?}"));
    let roots: Vec<Tm> = n
        .functions()
        .iter()
        .flatten()
        .map(|(_, t)| t)
        .chain(n.domains().values().map(|(_, t)| t))
        .chain(n.retags().values().map(|(_, t)| t))
        .chain(n.defaults().values())
        .chain(n.computed().values().map(|(_, t)| t))
        .chain(n.index_fields().values().map(|(_, f)| &f.value))
        .copied()
        .chain(n.constraints().map(|(_, t)| t))
        .chain(n.checks().map(|(_, t)| t))
        .chain(
            n.aggregates()
                .iter()
                .flatten()
                .flat_map(|a| [a.init(), a.step().1, a.merge().1, a.finish().1]),
        )
        .collect();
    assert_one_binding_site("normalised", n.terms(), &roots);
}

/// Returns the items and command terms of ad hoc text.
pub(crate) fn adhoc_roots(items: &[Tm], commands: &[AdhocCommand]) -> Vec<Tm> {
    items
        .iter()
        .copied()
        .chain(commands.iter().flat_map(|c| c.command.terms()))
        .collect()
}

/// Assert that every variable of the normal forms of ad hoc `a` has one binding site.
fn adhoc_one_binding_site(c: &Compiled<&Committed>, a: &Adhoc) {
    assert_one_binding_site("checked", &a.terms, &adhoc_roots(&a.items, &a.commands));
    let n = crate::norm::adhoc(c, a).unwrap_or_else(|e| panic!("normalises: {e:?}"));
    assert_one_binding_site(
        "normalised",
        n.terms(),
        &adhoc_roots(n.items(), n.commands()),
    );
}

fn accepts(extra: &str) {
    if let Err(errs) = program(extra) {
        panic!("{extra}\nrefused: {errs:?}");
    }
}

fn refuses(extra: &str, needle: &str) {
    match program(extra) {
        Ok(_) => panic!("{extra}\naccepted; expected an error containing {needle:?}"),
        Err(errs) => assert!(
            errs.iter().any(|e| e.contains(needle)),
            "{extra}\nno error containing {needle:?} in {errs:?}"
        ),
    }
}

/// Run `f` on a thread with the 2 MiB stack a spawned thread gets by default.
fn on_small_stack<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn_scoped(s, f)
            .expect("a test thread starts")
            .join()
            .unwrap_or_else(|p| std::panic::resume_unwind(p))
    })
}

fn rel_id(s: &Schema, name: &str) -> RelId {
    RelId(
        s.relations
            .iter()
            .position(|r| r.name == name)
            .expect("a relation of that name") as u32,
    )
}

/// Check ad hoc `text` against the running schema, its parameters given as `name: Type`.
fn adhoc(params: &[(&str, &str)], text: &str) -> Result<(Committed, Adhoc), Vec<String>> {
    adhoc_in(&[], params, text)
}

/// A registered query of a live bundle: family, version, query name and parameter types.
type RegisteredQuery<'a> = (&'a str, &'a str, &'a str, &'a [&'a str]);

/// Check ad hoc `text` as [`adhoc`] does, knowing the registered queries `bundles`.
fn adhoc_in(
    bundles: &[RegisteredQuery],
    params: &[(&str, &str)],
    text: &str,
) -> Result<(Committed, Adhoc), Vec<String>> {
    let s = schema("").expect("the running schema builds");
    let mut tys = BTreeMap::new();
    let mut known = Bundles::default();
    {
        let c = Checker::of_adhoc(&s, Visible::all(&s));
        let resolve = |t: &str| {
            let parsed = parse_type(t, Options::default()).ok().expect("a type");
            c.resolve_type(&parsed, FnTypes::Allowed)
                .expect("a known type")
        };
        for (name, t) in params {
            tys.insert(name.to_string(), resolve(t));
        }
        for (family, version, query, ps) in bundles {
            known.insert(
                family,
                version,
                query,
                ps.iter().map(|t| resolve(t)).collect(),
            );
        }
    }
    let parsed = parse_adhoc(text, Options::default());
    if !parsed.diags.is_empty() {
        panic!(
            "{text}\ndoes not parse: {:?}",
            parsed
                .diags
                .iter()
                .map(|d| d.render(text))
                .collect::<Vec<_>>()
        );
    }
    let items = parsed.ok().expect("parsed");
    let program = check_schema(&s).expect("the schema checks");
    match check_adhoc_recording(&program, &items, &tys, &known, None) {
        Ok(a) => {
            adhoc_one_binding_site(&program, &a);
            Ok((s, a))
        }
        Err(ds) => Err(ds.into_iter().map(|d| d.message).collect()),
    }
}

fn adhoc_accepts(params: &[(&str, &str)], text: &str) {
    if let Err(errs) = adhoc(params, text) {
        panic!("{text}\nrefused: {errs:?}");
    }
}

fn adhoc_refuses(params: &[(&str, &str)], text: &str, needle: &str) {
    match adhoc(params, text) {
        Ok(_) => panic!("{text}\naccepted; expected an error containing {needle:?}"),
        Err(errs) => assert!(
            errs.iter().any(|e| e.contains(needle)),
            "{text}\nno error containing {needle:?} in {errs:?}"
        ),
    }
}

/// Check ad hoc `text` against the running schema extended by `extra`.
fn adhoc_over(extra: &str, text: &str) -> Result<Adhoc, Vec<String>> {
    let s = schema(extra).expect("the schema builds");
    let program = check_schema(&s).expect("the schema checks");
    let items = parse_adhoc(text, Options::default()).ok().expect("parsed");
    let a = check_adhoc(&program, &items, &BTreeMap::new())
        .map_err(|ds| ds.into_iter().map(|d| d.message).collect::<Vec<_>>())?;
    adhoc_one_binding_site(&program, &a);
    Ok(a)
}

/// Check a registered query `text` against the running schema extended by `extra`.
fn query(extra: &str, text: &str) -> Result<(), String> {
    let s = schema(extra).expect("the schema builds");
    let items = parse_example(text, Options::default())
        .ok()
        .expect("parses");
    let Some(ExampleItem::BundleItem(BundleItem::Query(q))) = items.into_iter().next() else {
        panic!("{text}\nis not a query");
    };
    let module = s.module_named("auth").expect("module auth");
    let program = check_schema(&s).expect("the schema checks");
    let checked = check_query(&program, module, &q).map_err(|d| d.message)?;
    assert_one_binding_site("checked", &checked.terms, &[checked.term]);
    let n = crate::norm::query(&program, &checked).unwrap_or_else(|e| panic!("normalises: {e:?}"));
    assert_one_binding_site("normalised", n.terms(), &[n.body()]);
    Ok(())
}

/// Returns the registered transaction `text` checked against the running schema extended by `extra`.
fn txn_over(extra: &str, text: &str) -> Result<(Committed, Txn), String> {
    let s = schema(extra).expect("the schema builds");
    let items = parse_example(text, Options::default())
        .ok()
        .expect("parses");
    let Some(ExampleItem::BundleItem(BundleItem::Txn(t))) = items.into_iter().next() else {
        panic!("{text}\nis not a txn");
    };
    let module = s.module_named("auth").expect("module auth");
    let program = check_schema(&s).expect("the schema checks");
    match check_txn(&program, module, &t) {
        Ok(t) => {
            assert_one_binding_site("checked", t.terms(), &[t.term()]);
            let n = crate::norm::txn(&program, &t).unwrap_or_else(|e| panic!("normalises: {e:?}"));
            assert_one_binding_site("normalised", n.terms(), &[n.body()]);
            Ok((s, t))
        }
        Err(d) => Err(d.message),
    }
}

fn query_accepts(text: &str) {
    if let Err(e) = query("", text) {
        panic!("{text}\nrefused: {e}");
    }
}

/// Returns `t` printed in full, each variable named by its name and the order of its first
/// occurrence.
fn sexp(terms: &Terms, t: Tm) -> String {
    let mut p = Printer {
        terms,
        names: BTreeMap::new(),
        out: String::new(),
    };
    p.tm(t);
    p.out
}

struct Printer<'t> {
    terms: &'t Terms,
    names: BTreeMap<Var, String>,
    out: String,
}

impl Printer<'_> {
    fn var(&mut self, v: Var) {
        let n = self.names.len();
        let name = self
            .names
            .entry(v)
            .or_insert_with(|| format!("{}{n}", self.terms.var_info(v).name));
        self.out.push_str(name);
    }

    fn list(&mut self, xs: &[Tm]) {
        for x in xs {
            self.out.push(' ');
            self.tm(*x);
        }
    }

    fn tm(&mut self, t: Tm) {
        match self.terms.kind(t) {
            Kind::Var(v) => self.var(*v),
            Kind::Const(Const::Int(i)) => self.out.push_str(&i.to_string()),
            Kind::Const(Const::Text(x)) => self.out.push_str(&format!("{x:?}")),
            Kind::Ctor { ctor, fields } if fields.is_empty() => {
                self.out.push_str(&format!("#{ctor}"));
            }
            Kind::Field(e, l) => {
                self.tm(*e);
                self.out.push_str(&format!(".{l}"));
            }
            Kind::Let(x, e, b) => {
                self.out.push_str("(let ");
                self.var(*x);
                self.list(&[*e, *b]);
                self.out.push(')');
            }
            Kind::Case { scrutinee, arms } => {
                self.out.push_str("(case");
                self.list(&[*scrutinee]);
                for (c, x, e) in arms {
                    self.out.push_str(&format!(" ({c} "));
                    self.var(*x);
                    self.list(&[*e]);
                    self.out.push(')');
                }
                self.out.push(')');
            }
            Kind::Prim(p, args) => {
                self.out.push_str(&format!("({p:?}"));
                self.list(args);
                self.out.push(')');
            }
            Kind::Unreachable => self.out.push_str("unreachable"),
            k => {
                let shown = format!("{k:?}");
                let head = shown.split(['(', ' ', '{']).next().unwrap_or_default();
                self.out.push_str(&format!("({}", head.to_lowercase()));
                self.list(&k.children());
                self.out.push(')');
            }
        }
    }
}

/// Returns each anonymous constructor value under `t` as its sum's constructor names, its name
/// and its field names, sorted and distinct.
fn anon_ctors(terms: &Terms, t: Tm) -> Vec<(Vec<String>, String, Vec<String>)> {
    let mut out = Vec::new();
    let mut stack = vec![t];
    while let Some(t) = stack.pop() {
        if let (Kind::Ctor { ctor, fields }, Ty::Sum { ctors, .. }) = (terms.kind(t), terms.ty(t)) {
            out.push((
                ctors.iter().map(|(c, _)| c.clone()).collect(),
                ctors[*ctor as usize].0.clone(),
                fields.iter().map(|(f, _)| f.clone()).collect(),
            ));
        }
        stack.extend(terms.children(t));
    }
    out.sort();
    out.dedup();
    out
}

/// The body of function `name`, inside its `Lam`.
fn body_of(s: &Schema, p: &Program, name: &str) -> Tm {
    let i = s
        .functions
        .iter()
        .position(|f| f.name == name)
        .expect("a function of that name");
    let mut t = p.functions[i].expect("checked");
    for _ in 0..s.functions[i].params.len().max(1) {
        t = match p.terms.kind(t) {
            Kind::Lam(_, body) => *body,
            k => panic!("a function is one Lam per parameter, found {k:?}"),
        };
    }
    t
}

/// Returns the `reference` flag of each `Deref` under `t`.
fn deref_flags(terms: &Terms, t: Tm) -> Vec<bool> {
    let mut flags = Vec::new();
    terms.any(t, |k| {
        if let Kind::Deref { reference, .. } = k {
            flags.push(*reference);
        }
        false
    });
    flags
}

// Signatures and inference

// Subtyping

// Joins

// Records, constructors and fields

// key

// Navigation and backlinks

// Comprehensions and nested results

// Result sums

#[test]
fn a_constructor_of_four_thousand_fields_is_checked_for_coverage() {
    let fields: Vec<String> = (0..4000).map(|i| format!("f{i}: I64")).collect();
    let ty = format!("type Wide = A {{ {} }} | B", fields.join(", "));
    on_small_stack(|| {
        accepts(&format!(
            "{ty}\nfn f (w: Wide) -> I64 = match w | A {{ f3999: 1 }} -> 1 | A _ -> 2 | B -> 3"
        ));
        refuses(
            &format!("{ty}\nfn f (w: Wide) -> I64 = match w | A {{ f3999: 1 }} -> 1 | B -> 3"),
            "match does not cover `A _`",
        );
    });
}

// Match

// Patterns and binder types

// Exhaustiveness

// Grouping and aggregates

/// The aggregates reachable from `t`, each with whether its source has the nonempty type.
// Ordering and limits

// Recursion

// Functions, generics and lambdas

// Literals and numeric types

// Prelude overloads

// Constraints and other bodies

// Least types of arms

// Compound cursors

// Redundant alternatives

// Unary functions in the kernel

// Group is never written

#[test]
fn an_index_scope_naming_every_constructor_reads_rows_of_the_whole_sum() {
    let compiled = program(
        "type Note { id: Key notes, body: Text } = Plain | Other
relation notes : Note
  key id generate sequence
  index (body) in (Plain | Other)",
    )
    .expect("the schema checks");
    let (s, p) = (compiled.committed(), compiled.program());
    let value = p.index_fields[&(rel_id(s, "notes"), 0, 0)].value;
    let Kind::Lam(row, _) = p.terms.kind(value) else {
        panic!(
            "an index field is a `Lam` over the row: {:?}",
            p.terms.kind(value)
        );
    };
    let Ty::Data { ctors, .. } = &p.terms.var_info(*row).ty else {
        panic!("a row is of a declared sum");
    };
    assert_eq!(&None, ctors);
}

#[test]
fn an_index_scope_naming_every_constructor_reaches_the_fields_of_one_with_no_scope() {
    let declared = |scope: &str| {
        program(&format!(
            "type Note {{ id: Key notes }} = Plain {{ body: Text }} | Other {{ body: Text }}
relation notes : Note
  key id generate sequence
  index (body){scope}"
        ))
        .map(drop)
    };
    assert_eq!(Ok(()), declared(""));
    assert_eq!(Ok(()), declared(" in (Plain | Other)"));
}

#[test]
fn a_row_body_under_shared_branches_is_walked_once() {
    let compiled = program("").expect("the running schema checks");
    let mut terms = Terms::default();
    let c = terms.var("c", Ty::Unit);
    let test = terms.add_ill_typed(Kind::Var(c), Ty::Unit);
    let row = terms.var("row", Ty::Unit);
    let leaf = terms.add_ill_typed(Kind::Var(row), Ty::Unit);
    let body = terms.doubled(test, leaf, 64);
    let judge = crate::capability::Judge::new(&compiled);
    assert_eq!(Ok(()), judge.judge(RootKind::Fill, &terms, body));
}

//! Programs for fuzzing the front end: drawn from a grammar of well-typed statements and schemas,
//! and mutated at the token level, each a function of its seed alone.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use adtb_lang::check::{Compiled, InScope, check_adhoc, check_schema};
use adtb_lang::kernel::{Terms, Tm};
use adtb_lang::limit::Spend;
use adtb_lang::norm::{self, Cause, NormalAdhoc, NormalProgram};
use adtb_lang::parse::{
    Options, parse_adhoc, parse_bundle, parse_bundle_body, parse_example, parse_expr,
    parse_migration, parse_schema, parse_type,
};
use adtb_lang::schema::build;
use adtb_lang::signature::{self, Item};
use adtb_lang::span::{Diag, DiagKind, FileId};

use crate::Rng;

/// The schema every drawn ad hoc statement ranges over.
pub const SCHEMA: &str = r#"module app
type Status = Draft | Sent { at: I64 } | Paid { at: I64, by: Text }
type Item = { id: Key items, name: Text, n: I64, status: Status }
type Tagged { id: Key tags, item: Key items } = Small { size: I64 } | Large { label: Text }
relation items : Item key id generate sequence
relation tags : Tagged key id generate sequence
fn twice (x: I64) -> I64 = x * 2
fn label (s: Status) -> Text = match s | Draft -> "draft" | Sent _ -> "sent" | Paid p -> p.by
fn as_status (s: Status) -> Status = s
fn as_opt (o: Option I64) -> Option I64 = o
fn on (f: Status -> Text, s: Status) -> Text = f(s)
fn ignored (x: I64) -> I64 = 0
aggregate drafts (s: Status) -> I64 = state { n: I64 } init { n: 0 } step (st, s) -> match s | Draft -> { n: st.n + 1 } | Sent _ -> st | Paid _ -> st merge (a, b) -> { n: a.n + b.n } finish st -> st.n
"#;

/// The type and relations [`reads_schema`] adds to [`SCHEMA`]: two relations of one row type.
const READS_RELATIONS: &str = "type Pay = { who: Text, n: I64, note: Text }
relation staff : Pay key who
relation alumni : Pay key who
";

/// Returns the schema every query [`reads_text`] draws ranges over: [`SCHEMA`] with two relations
/// of one row type.
pub fn reads_schema() -> String {
    format!("{SCHEMA}{READS_RELATIONS}")
}

/// Which front-end entry points a case drives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// Ad hoc text over [`SCHEMA`].
    Adhoc,
    /// A schema file.
    Schema,
    /// Text of no known kind, given to every parser.
    Any,
}

/// One input to the front end.
#[derive(Clone, Debug)]
pub struct Case {
    pub kind: Kind,
    /// Whether the text was mutated after it was drawn.
    pub mutated: bool,
    pub text: String,
}

/// How far a case got through the front end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reached {
    Refused,
    Parsed,
    Checked,
    Normalised,
    /// Compiling it spent past the allowance of a text of its tokens.
    Spent,
}

/// The functions [`fixpoint_case`] joins sums through and what the texts of [`Growth`] read, which
/// [`Front`] adds to [`SCHEMA`].
const JOINING: &str = "type Step { id: I64, next: I64 } = Up | Down | Level
relation steps : Step key id
type Pair a = { l: a, r: a }
fn paired [a] (x: a) -> Pair a = Pair { l: x, r: x }
fn shape (n: I64) -> Alf | One { n: I64 } = if n == 0 then Alf else One { n: n }
fn same [a] (x: a) -> a = x
fn both [a] (x: Set a, y: Set a) -> Set a = x union y
";

/// The volatile function [`Growth::Composed`] calls, which [`Front::growing`] adds.
const TICK: &str = "fn tick (n: I64) -> I64 = host \"tick\" version \"1.0\"\n";

/// The constructors of the relation [`Growth::Wide`] reads.
const WIDE_CTORS: usize = 32;

/// Returns the schema of a [`Front`]: [`SCHEMA`] with what the texts of its cases read.
pub fn front_schema() -> String {
    let ctors: Vec<_> = (0..WIDE_CTORS).map(|c| format!("W{c}")).collect();
    let wide = ctors.join(" | ");
    format!(
        "{SCHEMA}{JOINING}type Wide {{ id: I64, next: I64 }} = {wide}\nrelation wides : Wide key id\n"
    )
}

/// The front end over [`front_schema`], built once and shared by every case.
#[derive(Debug)]
pub struct Front {
    compiled: Compiled,
    program: NormalProgram,
    plan: Option<Plan>,
    registered: AtomicU64,
}

/// A function that plans each item of a normalised text over the schema of a [`Front`], whose
/// program it takes, and returns whether that kept within the allowance of the text.
pub type Plan = fn(&Compiled, &NormalProgram, &NormalAdhoc) -> bool;

impl Default for Front {
    fn default() -> Front {
        Front::new()
    }
}

impl Front {
    pub fn new() -> Front {
        Front::over(&front_schema())
    }

    fn over(schema: &str) -> Front {
        let file = parse_schema(schema, Options::default())
            .ok()
            .unwrap_or_else(|ds| panic!("the fuzz schema does not parse: {ds:?}"));
        let schema = build(&[(FileId::FIRST, file)])
            .unwrap_or_else(|ds| panic!("the fuzz schema does not build: {ds:?}"));
        let compiled = check_schema(schema)
            .unwrap_or_else(|ds| panic!("the fuzz schema does not check: {ds:?}"));
        let program = norm::new_program(&compiled)
            .unwrap_or_else(|e| panic!("the fuzz schema does not normalise: {e}"));
        Front {
            compiled,
            program,
            plan: None,
            registered: AtomicU64::new(0),
        }
    }

    /// Returns a front end that also plans each text it normalises, by `plan`.
    pub fn planning(plan: Plan) -> Front {
        Front {
            plan: Some(plan),
            ..Front::new()
        }
    }

    /// Returns a front end that takes every text of [`Growth`], as [`Front::planning`] does.
    pub fn growing(plan: Plan) -> Front {
        Front {
            plan: Some(plan),
            ..Front::over(&(front_schema() + TICK))
        }
    }

    /// Run `case` through parse, check, normalise and plan as far as it is accepted.
    pub fn run(&self, case: &Case) -> Reached {
        match case.kind {
            Kind::Adhoc => self.adhoc(&case.text),
            Kind::Schema => schema(&case.text),
            Kind::Any => {
                let opts = Options::default();
                let other = [
                    parse_migration(&case.text, opts).ok().is_ok(),
                    parse_bundle(&case.text, opts).ok().is_ok(),
                    parse_example(&case.text, Options { elisions: true })
                        .ok()
                        .is_ok(),
                    parse_expr(&case.text, opts).ok().is_ok(),
                    parse_type(&case.text, opts).ok().is_ok(),
                ]
                .contains(&true);
                let reached = self.adhoc(&case.text).max(schema(&case.text));
                if other {
                    reached.max(Reached::Parsed)
                } else {
                    reached
                }
            }
        }
    }

    fn adhoc(&self, text: &str) -> Reached {
        let parsed = parse_adhoc(text, Options::default());
        let tokens = parsed.tokens();
        let Ok(items) = parsed.ok() else {
            return Reached::Refused;
        };
        let _spend = Spend::of_tokens(tokens);
        let adhoc = match check_adhoc(&self.compiled, &items, &BTreeMap::new()) {
            Ok(adhoc) => adhoc,
            Err(ds) => return failed(ds.iter()),
        };
        // Only the reads of a fixpoint are judged in rounds.
        let mut sources = adhoc.sources().into_iter();
        if text.contains("fix ")
            && sources.any(|s| adtb_lang::reads::of(&self.compiled, s).is_err())
        {
            return Reached::Spent;
        }
        let normal = norm::adhoc(&self.compiled, &adhoc);
        if let (Ok(normal), Some(plan), true) = (&normal, self.plan, adhoc.temps().is_none())
            && !plan(&self.compiled, &self.program, normal)
        {
            return Reached::Spent;
        }
        let reached = reached(normal.map(|_| ()));
        if let [item] = adhoc.items()
            && adhoc.commands().is_empty()
            && adhoc.temps().is_none()
        {
            self.registered(text, adhoc.terms(), *item);
        }
        reached
    }

    /// Normalise ad hoc `text`, whose one item is `item` of `terms`, as the body of a registered
    /// query, or of a registered transaction when it writes, when that checks.
    fn registered(&self, text: &str, terms: &Terms, item: Tm) {
        let body = text.trim().replace('\n', "\n  ");
        let ty = self.compiled.schema().show_ty(terms.ty(item));
        let decl = if terms.writes(item) {
            format!("txn t () -> {ty} =\n  {body}\n")
        } else {
            format!("query q () -> {ty} =\n  {body}\n")
        };
        let text = format!("import app\n{decl}");
        let Ok((imports, items)) = parse_bundle_body(&text, Options::default()).ok() else {
            return;
        };
        let Ok(vis) = signature::visible(self.compiled.schema(), &imports) else {
            return;
        };
        let calls = match signature::calls(&self.compiled, &vis, &InScope, &imports, &items) {
            Ok(calls) => calls,
            Err(d) => return sound([&d]),
        };
        let normal = match &calls.first().map(|c| &c.item) {
            Some(Item::Query(_, q)) => norm::query(&self.compiled, q).map(|_| ()),
            Some(Item::Txn(_, t)) => norm::txn(&self.compiled, t).map(|_| ()),
            Some(Item::Fn(..)) | None => return,
        };
        if reached(normal) == Reached::Normalised {
            self.registered.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Returns how many ad hoc texts normalised as the body of a registered query or
    /// transaction.
    pub fn registered_normalised(&self) -> u64 {
        self.registered.load(Ordering::Relaxed)
    }
}

/// Returns how far a text refused with `diags` got; panic as [`sound`] does.
fn failed<'d>(diags: impl Iterator<Item = &'d Diag> + Clone) -> Reached {
    sound(diags.clone());
    if diags.into_iter().any(|d| d.kind == DiagKind::Spent) {
        Reached::Spent
    } else {
        Reached::Parsed
    }
}

/// Panic naming the first of `diags` that states a broken guarantee of the checker.
fn sound<'d>(diags: impl IntoIterator<Item = &'d Diag>) {
    if let Some(d) = diags.into_iter().find(|d| d.kind == DiagKind::Internal) {
        panic!("{}", d.message);
    }
}

/// Returns how far a checked text whose normalisation ends in `normal` got; panic naming the root
/// when normalisation breaks a kernel invariant or a guarantee of the checker.
fn reached(normal: Result<(), norm::Error>) -> Reached {
    match normal {
        Ok(()) => Reached::Normalised,
        Err(e) if e.broken().is_some() || matches!(e.cause, Cause::Stuck(_)) => {
            panic!("{:?}: {e}", e.root)
        }
        Err(e) if matches!(e.cause, Cause::TooLarge(Some(_))) => Reached::Spent,
        Err(_) => Reached::Checked,
    }
}

fn schema(text: &str) -> Reached {
    let parsed = parse_schema(text, Options::default());
    let tokens = parsed.tokens();
    let Ok(file) = parsed.ok() else {
        return Reached::Refused;
    };
    let Ok(schema) = build(&[(FileId::FIRST, file)]) else {
        return Reached::Parsed;
    };
    let _spend = Spend::of_tokens(tokens);
    let compiled = match check_schema(&schema) {
        Ok(compiled) => compiled,
        Err(ds) => return failed(ds.iter().map(|d| &d.diag)),
    };
    reached(norm::new_program(&compiled).map(|_| ()))
}

/// Returns the text of every `adt` block in the markdown files of `dir`, in file name order.
pub fn spec_corpus(dir: &Path) -> Vec<String> {
    let mut paths: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.expect("a directory entry").path())
        .filter(|p| p.extension().is_some_and(|x| x == "md"))
        .collect();
    paths.sort();
    let mut out = Vec::new();
    for path in paths {
        let src = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let mut block: Option<String> = None;
        for line in src.lines() {
            match (line.trim_start().strip_prefix("```"), &mut block) {
                (Some(_), Some(text)) => {
                    out.push(std::mem::take(text));
                    block = None;
                }
                (Some(info), None) if info.trim().starts_with("adt") => block = Some(String::new()),
                (None, Some(text)) => {
                    text.push_str(line);
                    text.push('\n');
                }
                (Some(_) | None, None) => {}
            }
        }
    }
    out
}

/// Returns the case of `seed`, drawing mutation material from `corpus`.
pub fn case(seed: u64, corpus: &[String]) -> Case {
    let mut rng = Rng::new(seed);
    let (kind, text) = match rng.below(4) {
        0 | 1 => (Kind::Adhoc, adhoc(&mut rng)),
        2 => (Kind::Schema, schema_text(&mut rng)),
        _ if corpus.is_empty() => (Kind::Adhoc, adhoc(&mut rng)),
        _ => (Kind::Any, rng.pick(corpus).clone()),
    };
    if kind != Kind::Any && rng.below(2) == 0 {
        return Case {
            kind,
            mutated: false,
            text,
        };
    }
    let donor = if corpus.is_empty() {
        adhoc(&mut rng)
    } else {
        rng.pick(corpus).clone()
    };
    let text = mutate(&mut rng, &text, &donor);
    Case {
        kind,
        mutated: true,
        text,
    }
}

/// The types a drawn expression may have.
#[derive(Clone, Debug, PartialEq, Eq)]
enum G {
    Int,
    Text,
    Bool,
    Status,
    OptInt,
    /// A row of the relation with this index in the world.
    Row(usize),
    Set(Box<G>),
}

/// The relations an expression may range over and the scalar fields of their rows, and more
/// relations whose rows are of the row type of one of those, by its index.
struct World {
    rels: Vec<(String, Vec<(String, G)>)>,
    fns: Vec<(String, Vec<G>, G)>,
    alike: Vec<(String, usize)>,
}

impl World {
    fn fixed() -> World {
        World {
            rels: vec![(
                "items".into(),
                vec![
                    ("name".into(), G::Text),
                    ("n".into(), G::Int),
                    ("status".into(), G::Status),
                ],
            )],
            fns: vec![
                ("twice".into(), vec![G::Int], G::Int),
                ("label".into(), vec![G::Status], G::Text),
            ],
            alike: Vec::new(),
        }
    }

    /// Returns the world of [`reads_schema`].
    fn reads() -> World {
        let mut w = World::fixed();
        w.rels.push((
            "staff".into(),
            vec![("n".into(), G::Int), ("note".into(), G::Text)],
        ));
        w.alike.push(("alumni".into(), 1));
        w
    }

    /// Returns a relation whose rows are of the row type of `rels[r]`, drawing one only when
    /// there are several.
    fn of_row(&self, rng: &mut Rng, r: usize) -> String {
        let mut names = vec![&self.rels[r].0];
        names.extend(self.alike.iter().filter(|(_, i)| *i == r).map(|(n, _)| n));
        if names.len() == 1 {
            return names[0].clone();
        }
        rng.pick(&names).to_string()
    }
}

/// A generator of expressions of one world, naming binders freshly.
struct Gen<'w> {
    world: &'w World,
    env: Vec<(String, G)>,
    next: usize,
    /// Whether the expression is ad hoc text, where anonymous sums may be written.
    adhoc: bool,
    /// Whether the expression also selects, compares, merges and ranges over rows, and matches
    /// values it builds.
    reads: bool,
}

impl Gen<'_> {
    fn fresh(&mut self) -> String {
        self.next += 1;
        format!("v{}", self.next)
    }

    fn var_of(&self, rng: &mut Rng, g: &G) -> Option<String> {
        let vs: Vec<&String> = self
            .env
            .iter()
            .filter(|(_, t)| t == g)
            .map(|(n, _)| n)
            .collect();
        (!vs.is_empty()).then(|| rng.pick(&vs).to_string())
    }

    /// Returns a field access of type `g` on a row in scope.
    fn field_of(&self, rng: &mut Rng, g: &G) -> Option<String> {
        let mut out = Vec::new();
        for (n, t) in &self.env {
            if let G::Row(r) = t {
                for (f, ft) in &self.world.rels[*r].1 {
                    if ft == g {
                        out.push(format!("{n}.{f}"));
                    }
                }
            }
        }
        (!out.is_empty()).then(|| rng.pick(&out).clone())
    }

    fn with<T>(&mut self, name: &str, g: G, f: impl FnOnce(&mut Self) -> T) -> T {
        self.env.push((name.to_string(), g));
        let r = f(self);
        self.env.pop();
        r
    }

    fn expr(&mut self, rng: &mut Rng, g: &G, depth: u32) -> String {
        if depth == 0 || rng.below(4) == 0 {
            if let Some(v) = self.var_of(rng, g)
                && rng.below(2) == 0
            {
                return v;
            }
            if let Some(f) = self.field_of(rng, g)
                && rng.below(2) == 0
            {
                return f;
            }
            return self.leaf(rng, g);
        }
        let d = depth - 1;
        match g {
            G::Int => self.int(rng, d),
            G::Text => self.text(rng, d),
            G::Bool => self.boolean(rng, d),
            G::Status => match rng.below(4) {
                0 => "as_status(Draft)".into(),
                1 => format!("as_status(Sent {{ at: {} }})", self.expr(rng, &G::Int, d)),
                2 => format!(
                    "as_status(Paid {{ at: {}, by: {} }})",
                    self.expr(rng, &G::Int, d),
                    self.expr(rng, &G::Text, d)
                ),
                _ => self.conditional(rng, g, d),
            },
            G::OptInt => match rng.below(3) {
                0 => "as_opt(None)".into(),
                1 => format!("as_opt(Some {{ value: {} }})", self.expr(rng, &G::Int, d)),
                _ => self.conditional(rng, g, d),
            },
            G::Row(_) if self.reads => self.row(rng, g, d),
            G::Row(_) => self.leaf(rng, g),
            G::Set(elem) => self.set(rng, elem, d),
        }
    }

    fn leaf(&mut self, rng: &mut Rng, g: &G) -> String {
        match g {
            G::Int => rng
                .pick(&["0", "1", "-1", "7", "-42", "9223372036854775807", "1000000"])
                .to_string(),
            G::Text => rng
                .pick(&[
                    r#""""#,
                    r#""a""#,
                    r#""tab\there""#,
                    r#""quote \" and \\""#,
                    r#""é😀""#,
                ])
                .to_string(),
            G::Bool => rng.pick(&["true", "false"]).to_string(),
            G::Status => "as_status(Draft)".into(),
            G::OptInt => "as_opt(None)".into(),
            G::Row(r) => match self.var_of(rng, g) {
                Some(v) => v,
                None => format!(
                    "(top 1 by (r.n) (from r in {} select r))",
                    self.world.of_row(rng, *r)
                ),
            },
            G::Set(elem) => match elem.as_ref() {
                G::Row(r) => self.world.of_row(rng, *r),
                e => format!("[{}]", self.leaf(rng, e)),
            },
        }
    }

    fn conditional(&mut self, rng: &mut Rng, g: &G, d: u32) -> String {
        format!(
            "(if {} then {} else {})",
            self.expr(rng, &G::Bool, d),
            self.expr(rng, g, d),
            self.expr(rng, g, d)
        )
    }

    fn int(&mut self, rng: &mut Rng, d: u32) -> String {
        if self.reads && rng.below(2) == 0 {
            return self.read_int(rng, d);
        }
        match rng.below(12) {
            0..=2 => format!(
                "({} {} {})",
                self.expr(rng, &G::Int, d),
                rng.pick(&["+", "-", "*", "/", "%"]),
                self.expr(rng, &G::Int, d)
            ),
            3 => format!("-({})", self.expr(rng, &G::Int, d)),
            4 => self.call(rng, &G::Int, d),
            5 => {
                let (rel, y) = (self.rel(rng), self.fresh());
                let r = self.rel_index(&rel);
                let filter = self.with(&y, G::Row(r), |s| s.expr(rng, &G::Bool, d));
                format!("count({y} for {y} in {rel} where {filter})")
            }
            6 => {
                let (rel, y) = (self.rel(rng), self.fresh());
                let r = self.rel_index(&rel);
                let body = self.with(&y, G::Row(r), |s| s.expr(rng, &G::Int, d));
                format!("{}({body} for {y} in {rel})", rng.pick(&["sum", "count"]))
            }
            7 => {
                let s = self.expr(rng, &G::Status, d);
                let (a, b, c) = (self.fresh(), self.fresh(), self.expr(rng, &G::Int, d));
                format!("(match {s} | Draft -> {c} | Sent {a} -> {a}.at | Paid {b} -> {b}.at)")
            }
            8 => {
                let o = self.expr(rng, &G::OptInt, d);
                let (v, a) = (self.fresh(), self.expr(rng, &G::Int, d));
                format!("(match {o} | None -> {a} | Some {v} -> {v}.value)")
            }
            9 => format!("scalar_len({})", self.expr(rng, &G::Text, d)),
            10 if self.adhoc => self.joined_binder(rng, d),
            _ => self.conditional(rng, &G::Int, d),
        }
    }

    /// Returns an integer read through a binder of an or-pattern whose alternatives bind values
    /// of two anonymous sums.
    fn joined_binder(&mut self, rng: &mut Rng, d: u32) -> String {
        let c = self.expr(rng, &G::Bool, d);
        let (a, b) = (self.expr(rng, &G::Int, d), self.expr(rng, &G::Int, d));
        let (x, n, m) = (self.fresh(), self.fresh(), self.fresh());
        let joined = format!(
            "match (if {c} then A {{ x: P {{ n: {a} }} }} else B {{ x: Q {{ m: {b} }} }}) | A {{ x: {x} }} | B {{ x: {x} }} -> {x}"
        );
        format!("(match ({joined}) | P {{ n: {n} }} -> {n} | Q {{ m: {m} }} -> {m})")
    }

    fn text(&mut self, rng: &mut Rng, d: u32) -> String {
        match rng.below(4) {
            0 => format!(
                "({} ++ {})",
                self.expr(rng, &G::Text, d),
                self.expr(rng, &G::Text, d)
            ),
            1 => self.call(rng, &G::Text, d),
            2 => self.conditional(rng, &G::Text, d),
            _ => self.leaf(rng, &G::Text),
        }
    }

    fn boolean(&mut self, rng: &mut Rng, d: u32) -> String {
        if self.reads && rng.below(3) == 0 {
            return self.read_bool(rng, d);
        }
        match rng.below(8) {
            0 | 1 => format!(
                "({} {} {})",
                self.expr(rng, &G::Int, d),
                rng.pick(&["<", "<=", ">", ">=", "==", "!="]),
                self.expr(rng, &G::Int, d)
            ),
            2 => format!(
                "({} == {})",
                self.expr(rng, &G::Text, d),
                self.expr(rng, &G::Text, d)
            ),
            3 => format!(
                "({} {} {})",
                self.expr(rng, &G::Bool, d),
                rng.pick(&["and", "or"]),
                self.expr(rng, &G::Bool, d)
            ),
            4 => format!("(not {})", self.expr(rng, &G::Bool, d)),
            5 => {
                let (rel, y) = (self.rel(rng), self.fresh());
                let r = self.rel_index(&rel);
                let filter = self.with(&y, G::Row(r), |s| s.expr(rng, &G::Bool, d));
                format!("(exists {y} in {rel} where {filter})")
            }
            6 => {
                let s = self.expr(rng, &G::Status, d);
                format!("(match {s} | Draft -> true | Sent _ -> false | Paid _ -> false)")
            }
            _ => self.conditional(rng, &G::Bool, d),
        }
    }

    fn call(&mut self, rng: &mut Rng, g: &G, d: u32) -> String {
        let fns: Vec<(String, Vec<G>)> = self
            .world
            .fns
            .iter()
            .filter(|(_, _, r)| r == g)
            .map(|(n, ps, _)| (n.clone(), ps.clone()))
            .collect();
        if fns.is_empty() {
            return self.leaf(rng, g);
        }
        let (name, params) = rng.pick(&fns).clone();
        let args: Vec<String> = params.iter().map(|p| self.expr(rng, p, d)).collect();
        format!("{name}({})", args.join(", "))
    }

    fn rel(&self, rng: &mut Rng) -> String {
        let r = rng.below(self.world.rels.len() as u64) as usize;
        self.world.of_row(rng, r)
    }

    fn rel_index(&self, name: &str) -> usize {
        self.world
            .rels
            .iter()
            .position(|(n, _)| n == name)
            .or_else(|| {
                self.world
                    .alike
                    .iter()
                    .find(|(n, _)| n == name)
                    .map(|&(_, r)| r)
            })
            .expect("a relation of the world")
    }

    fn set(&mut self, rng: &mut Rng, elem: &G, d: u32) -> String {
        let draw = match rng.below(4) {
            3 if self.reads && matches!(elem, G::Row(_)) => 1,
            n => n,
        };
        match draw {
            0 => format!(
                "[{}]",
                (0..=rng.below(3))
                    .map(|_| self.expr(rng, elem, d))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            1 => format!(
                "({} union {})",
                self.expr(rng, &G::Set(Box::new(elem.clone())), d),
                self.expr(rng, &G::Set(Box::new(elem.clone())), d)
            ),
            _ => self.comprehension(rng, elem, d),
        }
    }

    fn comprehension(&mut self, rng: &mut Rng, elem: &G, d: u32) -> String {
        let (rel, y) = (self.rel(rng), self.fresh());
        let r = self.rel_index(&rel);
        let rel = if self.reads && rng.below(4) == 0 {
            let other = self.expr(rng, &G::Set(Box::new(G::Row(r))), d);
            format!("({rel} union {other})")
        } else {
            rel
        };
        self.with(&y, G::Row(r), |s| {
            let filter = if rng.below(2) == 0 {
                format!(" where {}", s.expr(rng, &G::Bool, d))
            } else {
                String::new()
            };
            let select = s.expr(rng, elem, d);
            format!("(from {y} in {rel}{filter} select {select})")
        })
    }
}

impl Gen<'_> {
    /// Returns an expression of row type `g`.
    fn row(&mut self, rng: &mut Rng, g: &G, d: u32) -> String {
        match rng.below(4) {
            0 => self.leaf(rng, g),
            1 => self.conditional(rng, g, d),
            2 => self.on_option(rng, g, d),
            _ => {
                let s = self.expr(rng, &G::Status, d);
                let arms: Vec<String> = ["Draft", "Sent _", "Paid _"]
                    .iter()
                    .map(|p| format!("{p} -> {}", self.expr(rng, g, d)))
                    .collect();
                format!("(match {s} | {})", arms.join(" | "))
            }
        }
    }

    /// Returns a `match` of type `g` on an option the expression builds, whose arms differ.
    fn on_option(&mut self, rng: &mut Rng, g: &G, d: u32) -> String {
        let value = self.expr(rng, &G::Int, d);
        let (none, some) = (self.expr(rng, g, d), self.expr(rng, g, d));
        format!("(match as_opt(Some {{ value: {value} }}) | None -> {none} | Some _ -> {some})")
    }

    /// Returns an integer that reads a row whole or in part, through a reference, a constructor
    /// set, a group, a function value or a user aggregate, matches a value it builds, or
    /// evaluates a value it never uses: an argument a function ignores, or a `match` with one
    /// wildcard arm.
    fn read_int(&mut self, rng: &mut Rng, d: u32) -> String {
        let row = G::Row(0);
        match rng.below(23) {
            0 => self.on_option(rng, &G::Int, d),
            18..=20 => format!("ignored({})", self.inspecting(rng, d)),
            21 | 22 => format!(
                "(match {} | _ -> {})",
                self.inspecting(rng, d),
                self.expr(rng, &G::Int, d)
            ),
            1 => {
                let (y, rows) = (self.fresh(), G::Set(Box::new(row)));
                let (a, b) = (self.expr(rng, &rows, d), self.expr(rng, &rows, d));
                format!("count(0 for {y} in ({a} union {b}))")
            }
            4 | 10 | 15 => {
                let (t, n) = (self.fresh(), self.expr(rng, &G::Int, d));
                let read = rng.pick(&["n", "status", "name"]);
                let test = match *read {
                    "n" => format!("{t}.item.n > {n}"),
                    "status" => format!("label({t}.item.status) == \"sent\""),
                    _ => format!("scalar_len({t}.item.name) == {n}"),
                };
                format!("count(0 for {t} in tags where {test})")
            }
            5 | 11 | 16 => {
                let t = self.fresh();
                if rng.below(2) == 0 {
                    let n = self.expr(rng, &G::Int, d);
                    format!("sum(({t}.size + {n}) for {t} in tags.Small)")
                } else {
                    let label = self.expr(rng, &G::Text, d);
                    format!("count(0 for {t} in tags.Large where {t}.label == {label})")
                }
            }
            6 | 8 | 17 => {
                let (t, g, k, m) = (self.fresh(), self.fresh(), self.fresh(), self.fresh());
                let by = self.with(&t, row.clone(), |s| match rng.below(4) {
                    0 => s.expr(rng, &G::Int, d),
                    1 => s.expr(rng, &G::Status, d),
                    2 => s.expr(rng, &G::Text, d),
                    _ => s.expr(rng, &row, d),
                });
                format!(
                    "count(0 for {k} in (from {t} in items group {t} by {by} into {g} select {{ key: {g}.key, n: count(0 for {m} in {g}) }}))"
                )
            }
            12..=14 => {
                let (t, o, none) = (self.fresh(), self.fresh(), self.expr(rng, &G::Int, d));
                let s = self.with(&t, row.clone(), |s| s.expr(rng, &G::Status, d));
                format!(
                    "(match drafts({s} for {t} in items) | None -> {none} | Some {o} -> {o}.value)"
                )
            }
            7 | 9 => {
                let (x, p) = (self.fresh(), self.fresh());
                let status = self.expr(rng, &G::Status, d);
                let (a, b) = (self.expr(rng, &G::Text, d), self.expr(rng, &G::Text, d));
                format!(
                    "scalar_len(on(fn {x} -> match {x} | Draft -> {a} | Sent _ -> {b} | Paid {p} -> {p}.by, {status}))"
                )
            }
            2 => format!(
                "{{ a: {}, b: {} }}.b",
                self.expr(rng, &row, d),
                self.expr(rng, &G::Int, d)
            ),
            _ => format!("({}).n", self.expr(rng, &row, d)),
        }
    }

    /// Returns an integer that divides by a field of a row in scope or chooses by one, when a row
    /// is in scope.
    fn inspecting(&mut self, rng: &mut Rng, d: u32) -> String {
        let e = self.expr(rng, &G::Int, d);
        if rng.below(2) == 0
            && let Some(f) = self.field_of(rng, &G::Int)
        {
            return format!("({e} / {f})");
        }
        match self.field_of(rng, &G::Status) {
            Some(s) => format!("(match {s} | Draft -> {e} | Sent _ -> 1 | Paid _ -> 2)"),
            None => e,
        }
    }

    /// Returns a boolean that compares rows whole, ranges over rows or matches a value it builds.
    fn read_bool(&mut self, rng: &mut Rng, d: u32) -> String {
        let row = G::Row(0);
        match rng.below(4) {
            0 => self.on_option(rng, &G::Bool, d),
            3 => {
                let (y, rows) = (self.fresh(), self.expr(rng, &G::Set(Box::new(row)), d));
                let filter = self.with(&y, G::Row(0), |s| s.expr(rng, &G::Bool, d));
                format!("(exists {y} in {rows} where {filter})")
            }
            n => format!(
                "({} {} {})",
                self.expr(rng, &row, d),
                if n == 1 { "==" } else { "!=" },
                self.expr(rng, &row, d)
            ),
        }
    }
}

impl Gen<'_> {
    /// Returns a statement around one long flat list: a chain of `and`, `or` or `union`, the
    /// items of a `transact`, the arms of a `match` or the elements of a set literal. At most
    /// [`NESTED`] of its items nest in its normal form.
    fn long(&mut self, rng: &mut Rng) -> String {
        let n = 2 + rng.below(1500) as usize;
        let x = self.fresh();
        match rng.below(6) {
            0 => {
                let op = rng.pick(&["and", "or"]).to_string();
                let terms: Vec<String> = self.with(&x, G::Row(0), |s| {
                    (0..n).map(|_| s.expr(rng, &G::Bool, 1)).collect()
                });
                format!(
                    "from {x} in items where {} select {x}",
                    terms.join(&format!(" {op} "))
                )
            }
            1 => {
                let int_set = G::Set(Box::new(G::Int));
                let sets: Vec<String> = (0..n).map(|_| self.expr(rng, &int_set, 1)).collect();
                sets.join(" union ")
            }
            2 => {
                let mut lets = 0;
                let items: String = (0..n)
                    .map(|i| {
                        let name = self.expr(rng, &G::Text, 1);
                        let insert =
                            format!("insert items {{ name: {name}, n: {i}, status: Draft }}");
                        if lets < NESTED && rng.below(2) == 0 {
                            lets += 1;
                            format!("  let {x}_{i} = {insert}\n")
                        } else {
                            format!("  {insert}\n")
                        }
                    })
                    .collect();
                format!("transact\n{items}")
            }
            3 => {
                let arms: String = self.with(&x, G::Row(0), |s| {
                    (0..n.min(NESTED))
                        .map(|i| format!(" | {i} -> {}", s.expr(rng, &G::Int, 1)))
                        .collect()
                });
                format!("from {x} in items select match {x}.n{arms} | _ -> 0")
            }
            4 => {
                let arms: String = (0..n.min(NESTED))
                    .map(|i| format!(" | {i} -> delete {x} in items where {x}.n == {i}"))
                    .collect();
                format!("transact\n  let n = count(y for y in items)\n  match n{arms} | _ -> skip")
            }
            _ => {
                let elems: Vec<String> = (0..n).map(|_| self.expr(rng, &G::Int, 1)).collect();
                format!("from {x} in [{}] select {x} + 1", elems.join(", "))
            }
        }
    }
}

/// The most items of a long list that nest, `let` items or `match` arms, below the height of the
/// run bound.
const NESTED: usize = 48;

fn scalar(rng: &mut Rng) -> G {
    rng.pick(&[G::Int, G::Text, G::Bool, G::Status, G::OptInt])
        .clone()
}

/// Returns the well-typed ad hoc statement of `seed` around one long flat list.
pub fn long_case(seed: u64) -> Case {
    let world = World::fixed();
    let mut g = Gen {
        world: &world,
        env: Vec::new(),
        next: 0,
        adhoc: true,
        reads: false,
    };
    Case {
        kind: Kind::Adhoc,
        mutated: false,
        text: g.long(&mut Rng::new(seed)),
    }
}

/// Returns the ad hoc text of `seed` whose fixpoints infer anonymous sums: steps that widen a
/// sum, binders that feed each other, fixpoints that seed others, and sums joined through the
/// fields of records and through functions.
pub fn fixpoint_case(seed: u64) -> Case {
    let mut rng = Rng::new(seed);
    let mut fixes = Fixes {
        ctors: match rng.below(6) {
            0 => &["shape(0)", "shape(1)"],
            1 => &["Alf", "One { n: 1 }", "shape(1)"],
            _ => &["Zed", "Alf", "Bea", "Cyd", "One { n: 1 }"],
        },
        rng,
        next: 0,
    };
    let records = fixes.rng.below(2) == 0;
    let depth = 1 + u32::from(fixes.rng.below(8) == 0);
    Case {
        kind: Kind::Adhoc,
        mutated: false,
        text: fixes.fix(records, depth),
    }
}

/// The items a read of [`Growth::Reads`] adds to the select.
const WIDE: usize = 10;

/// What a text of [`Growth::text`] does more of at each link.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Growth {
    /// A read of a relation of three constructors by the row of the read before, and [`WIDE`]
    /// items of the select reading the rows of every read.
    Reads,
    /// A read of a relation of [`WIDE_CTORS`] constructors by the row of the read before.
    Wide,
    /// An element more of a list joined with a relation.
    Listed,
    /// A binder of one fixpoint that reads the next, in a ring, each seeded by a
    /// constructor of its own.
    Ring,
    /// A fixpoint of seven binders around the one before.
    Fixpoints,
    /// A constructor holding the value before twice, the first value widened by another such value.
    Pairs,
    /// A generator over two new constructors of one sum, each holding the value before.
    Layers,
    /// A call of a generic function that holds its argument twice.
    Calls,
    /// A field more of the record whose fields a fixpoint rotates.
    Fields,
    /// A constructor more in a list.
    Constructors,
    /// A field more of a record, and a copy more of it with that field changed.
    Copies,
    /// A `let` of a function chosen by a condition, each applied to what the next gives.
    Functions,
    /// Two `let`s of functions, each made of both of the two before, applied over a relation.
    Composed,
    /// The same, applied only where no row reaches.
    Unapplied,
    /// A `let` of a block that returns every one.
    Lets,
    /// A `let` of a row a block inserts, whose keys it returns.
    Inserts,
    /// A value more, in a list, of one constructor that holds other sums.
    Tagged,
}

impl Growth {
    /// Each growth whose work outgrows its text, with the most links a text of it has.
    pub const REFUSED: [(Growth, usize); 12] = [
        (Growth::Reads, 12),
        (Growth::Wide, 6),
        (Growth::Ring, 72),
        (Growth::Fixpoints, 8),
        (Growth::Pairs, 16),
        (Growth::Layers, 16),
        (Growth::Calls, 20),
        (Growth::Fields, 72),
        (Growth::Constructors, 640),
        (Growth::Copies, 640),
        (Growth::Functions, 24),
        (Growth::Composed, 24),
    ];

    /// Each growth whose work grows as its text does, which an allowance admits at any length.
    pub const ACCEPTED: [Growth; 4] = [
        Growth::Lets,
        Growth::Inserts,
        Growth::Tagged,
        Growth::Unapplied,
    ];

    /// Each growth whose run grows as its text does, with the links of a text to run beside one of
    /// twice as many.
    pub const RUN: [(Growth, usize); 2] = [(Growth::Listed, 800), (Growth::Lets, 100)];

    /// Returns the ad hoc text over the schema of a [`Front`] of `links` links.
    pub fn text(self, links: usize) -> String {
        let each = |f: &dyn Fn(usize) -> String| (0..links).map(f).collect::<Vec<_>>();
        match self {
            Growth::Reads => {
                let read = |i| format!(" from x{} in steps where x{0}.id == x{i}.next", i + 1);
                let reads = each(&read).concat();
                let item = |i| format!("x{}.next + {i}", i % (links + 1));
                let items = (0..WIDE * links).map(item).collect::<Vec<_>>();
                format!(
                    "from x0 in steps where x0.id == 1{reads} select [{}]",
                    items.join(", ")
                )
            }
            Growth::Wide => {
                let read = |i| format!(" from x{} in wides where x{0}.id == x{i}.next", i + 1);
                let reads = each(&read).concat();
                format!("from x0 in wides where x0.id == 1{reads} select x{links}.id")
            }
            Growth::Listed => {
                let list = each(&|i| i.to_string()).join(", ");
                format!("from k in [{list}], s in steps where s.id == k select s.next")
            }
            Growth::Ring => {
                let bind = |i| {
                    let next = (i + 1) % links;
                    format!("r{i} = [C{i}] union (from x in r{next} select x)")
                };
                format!("fix {} in r0", each(&bind).join(", "))
            }
            Growth::Fixpoints => (0..links).fold("[1]".to_owned(), |inner, i| {
                let bind = |b| format!(", r{i}_{} = [] union r{i}_{b}", b + 1);
                let binds: String = (0..6).map(bind).collect();
                format!("(fix r{i}_0 = {inner}{binds} in r{i}_6)")
            }),
            Growth::Pairs => {
                let pair = |i| {
                    let pair = |of: &str| {
                        let up = of.to_uppercase();
                        format!(
                            "  let {of}{} = {up}{i} {{ l: {of}{i}, r: {of}{i} }}\n",
                            i + 1
                        )
                    };
                    pair("a") + &pair("b")
                };
                format!(
                    "transact\n  let a0 = Zed\n  let b0 = Yes\n{}  let both = [a0, Big {{ held: b{links} }}]\n  return count(x for x in both)\n",
                    each(&pair).concat()
                )
            }
            Growth::Layers => {
                let layer = |i| {
                    let next = i + 1;
                    format!(" from x{next} in [L{i} {{ x: x{i} }}, R{i} {{ x: x{i} }}]")
                };
                format!("from x0 in [Zed]{} select x{links}", each(&layer).concat())
            }
            Growth::Calls => format!(
                "count(x for x in [{}1{}])",
                "paired(".repeat(links),
                ")".repeat(links)
            ),
            Growth::Fields => {
                let seed = each(&|i| format!("f{i}: C{i}")).join(", ");
                let step = each(&|i| format!("f{i}: x.f{}", (i + 1) % links)).join(", ");
                format!("fix r = [{{ {seed} }}] union (from x in r select {{ {step} }}) in r")
            }
            Growth::Constructors => format!("[{}]", each(&|i| format!("C{i}")).join(", ")),
            Growth::Copies => {
                let row = each(&|i| format!("f{i}: {i}")).join(", ");
                let copies = each(&|i| format!("{{ x with f{i}: 0 }}")).join(", ");
                format!("from x in [{{ {row} }}] select [{copies}]")
            }
            Growth::Functions => {
                let one = |i| {
                    let chosen = "then fn (v: I64) -> v + 1 else fn (v: I64) -> v + 2";
                    format!("  let f{i} = if count(x for x in steps) == {i} {chosen}\n")
                };
                let calls = each(&|i| format!("f{i}(")).concat();
                let ends = ")".repeat(links);
                format!("transact\n{}  return {calls}1{ends}\n", each(&one).concat())
            }
            Growth::Composed | Growth::Unapplied => {
                let two = |i| {
                    let next = i + 1;
                    format!(
                        "  let f{next} = fn (v: I64) -> f{i}(g{i}(v))\n  let g{next} = fn (v: I64) -> g{i}(f{i}(v))\n"
                    )
                };
                let applied = format!("f{links}(x.id) + g{links}(x.id)");
                let select = if self == Growth::Composed {
                    applied
                } else {
                    format!("if false then {applied} else x.next")
                };
                format!(
                    "transact\n  let f0 = fn (v: I64) -> v + 1\n  let g0 = fn (v: I64) -> v + 2\n{}  let t = tick(1)\n  return (from x in steps select {select}) union [t]\n",
                    each(&two).concat()
                )
            }
            Growth::Tagged => {
                let one = |i| format!("{{ id: {i}, a: A {{ x: Yes, y: [Zed] }} }}");
                format!("[{}]", each(&one).join(", "))
            }
            Growth::Inserts => {
                let row = |i| format!("  let a{i} = insert steps.Level {{ id: {i}, next: 0 }}\n");
                let keys = each(&|i| format!("key a{i}")).join(", ");
                format!("transact\n{}  return [{keys}]\n", each(&row).concat())
            }
            Growth::Lets => {
                let read =
                    |i| format!("  let a{i} = from x in steps where x.id == {i} select x.id\n");
                let every = each(&|i| format!("a{i}")).join(" union ");
                format!("transact\n{}  return {every}\n", each(&read).concat())
            }
        }
    }
}

/// A generator of fixpoints over sums, or over records of two of them.
struct Fixes {
    rng: Rng,
    /// What writes a value of the sums: calls of a function, the constructors of its sum too, or
    /// constructors alone.
    ctors: &'static [&'static str],
    next: usize,
}

impl Fixes {
    fn ctor(&mut self) -> String {
        self.rng.pick(self.ctors).to_string()
    }

    fn elem(&mut self, records: bool) -> String {
        if records {
            format!("{{ a: {}, b: {} }}", self.ctor(), self.ctor())
        } else {
            self.ctor()
        }
    }

    fn seed(&mut self, records: bool, depth: u32) -> String {
        match self.rng.below(6) {
            0 | 2 | 3 if depth > 0 => format!("({})", self.fix(records, depth - 1)),
            1 => format!("[{}, {}]", self.elem(records), self.elem(records)),
            _ => format!("[{}]", self.elem(records)),
        }
    }

    /// Returns a set read from binders `r` and `s`, of elements the step may widen.
    fn step(&mut self, records: bool, r: &str, s: &str) -> String {
        let (c, d) = (self.ctor(), self.ctor());
        let select = match (records, self.rng.below(6)) {
            (true, 0 | 1) => "{ a: x.b, b: x.a }".to_string(),
            (true, 2) => format!("{{ a: x.a, b: {c} }}"),
            (true, _) => format!("{{ a: if x.a == {c} then {d} else x.a, b: x.b }}"),
            (false, 0) => "same(x)".to_string(),
            (false, 1) => return format!("(from x in {r}, y in {s} where x == y select y)"),
            (false, 2) => return format!("both({r}, [{c}])"),
            (false, _) => format!("if x == {c} then {d} else x"),
        };
        format!("(from x in {r} select {select})")
    }

    fn fix(&mut self, records: bool, depth: u32) -> String {
        let first = self.next;
        let count = 1 + self.rng.below(if first == 0 { 3 } else { 2 }) as usize;
        self.next += count;
        let binds: Vec<String> = (0..count)
            .map(|i| {
                let mut operands = vec![self.seed(records, depth)];
                for _ in 0..=self.rng.below(2) {
                    let mut binder =
                        || format!("r{}", first + self.rng.below(count as u64) as usize);
                    let (r, s) = (binder(), binder());
                    operands.push(self.step(records, &r, &s));
                }
                format!("r{} = {}", first + i, operands.join(" union "))
            })
            .collect();
        format!("fix {} in r{first}", binds.join(", "))
    }
}

/// Returns a well-typed ad hoc statement over [`SCHEMA`].
/// Returns the ad hoc text over [`SCHEMA`] of `seed`, unmutated.
pub fn adhoc_text(seed: u64) -> String {
    adhoc(&mut Rng::new(seed))
}

fn adhoc(rng: &mut Rng) -> String {
    let world = World::fixed();
    let mut g = Gen {
        world: &world,
        env: Vec::new(),
        next: 0,
        adhoc: true,
        reads: false,
    };
    let depth = 1 + rng.below(4) as u32;
    match rng.below(12) {
        10 | 11 => g.long(rng),
        0 => {
            let t = scalar(rng);
            g.expr(rng, &t, depth)
        }
        1 | 2 => {
            let t = scalar(rng);
            let q = g.comprehension(rng, &t, depth);
            q[1..q.len() - 1].to_string()
        }
        3 => {
            let x = g.fresh();
            let (key, n) = g.with(&x, G::Row(0), |s| {
                (s.expr(rng, &G::Int, depth), s.expr(rng, &G::Int, depth))
            });
            format!(
                "from {x} in items where ({key} < {n}) select {x} order by ({x}.n desc, key {x}) take {}",
                rng.below(5)
            )
        }
        4 => {
            let (x, k) = (g.fresh(), g.fresh());
            let by = g.with(&x, G::Row(0), |s| s.expr(rng, &G::Int, depth));
            format!(
                "from {x} in items group {x} by {by} into {k} select {{ key: {k}.key, n: count(y for y in {k}) }}"
            )
        }
        5 => format!(
            "insert items {{ name: {}, n: {}, status: {} }}",
            g.expr(rng, &G::Text, depth),
            g.expr(rng, &G::Int, depth),
            g.expr(rng, &G::Status, depth)
        ),
        6 => {
            let x = g.fresh();
            let filter = g.with(&x, G::Row(0), |s| s.expr(rng, &G::Bool, depth));
            format!("delete {x} in items where {filter}")
        }
        7 => {
            let x = g.fresh();
            let (filter, n) = g.with(&x, G::Row(0), |s| {
                (s.expr(rng, &G::Bool, depth), s.expr(rng, &G::Int, depth))
            });
            format!("update {x} in items where {filter} set {{ {x} with n: {n} }}")
        }
        8 => {
            let a = g.fresh();
            let size = g.expr(rng, &G::Int, depth);
            let label = g.expr(rng, &G::Text, depth);
            let name = g.expr(rng, &G::Text, depth);
            format!(
                "transact\n  let {a} = insert items {{ name: {name}, n: 1, status: Draft }}\n  insert tags.Small {{ item: key {a}, size: {size} }}\n  insert tags.Large {{ item: key {a}, label: {label} }}\n  return key {a}"
            )
        }
        _ => {
            let (r, y, z) = (g.fresh(), g.fresh(), g.fresh());
            let bound = g.expr(rng, &G::Int, depth);
            format!(
                "fix {r} = (from x in items select x.n) union (from {y} in {r} where {y} < {bound} select {y} + 1)\nin from {z} in {r} select {z}"
            )
        }
    }
}

/// Returns the query over [`reads_schema`] of `seed`, drawn to read rows and fields in every way a
/// read set judges: rows selected, compared, merged and ranged over, of two relations of one row
/// type, and values matched that the query builds.
pub fn reads_text(seed: u64) -> String {
    let rng = &mut Rng::new(seed);
    let world = World::reads();
    let mut g = Gen {
        world: &world,
        env: Vec::new(),
        next: 0,
        adhoc: true,
        reads: true,
    };
    let depth = 1 + rng.below(4) as u32;
    let t = rng
        .pick(&[G::Int, G::Text, G::Bool, G::Status, G::OptInt, G::Row(0)])
        .clone();
    let q = g.comprehension(rng, &t, depth);
    q[1..q.len() - 1].to_string()
}

/// Returns the schema file of `seed`, unmutated.
pub fn schema_file(seed: u64) -> String {
    schema_text(&mut Rng::new(seed))
}

/// Returns a schema file of a few types and relations, with functions, constraints and checks
/// over them.
fn schema_text(rng: &mut Rng) -> String {
    let n = 1 + rng.below(3) as usize;
    let mut out = String::from(
        "module m\ntype Status = Draft | Sent { at: I64 } | Paid { at: I64, by: Text }\n\
         fn as_status (s: Status) -> Status = s\n\
         fn as_opt (o: Option I64) -> Option I64 = o\n",
    );
    let mut rels = Vec::new();
    for i in 0..n {
        let mut fields = vec![("a".to_string(), G::Int)];
        for (f, g) in [("b", G::Text), ("c", G::Bool), ("s", G::Status)] {
            if rng.below(2) == 0 {
                fields.push((f.to_string(), g));
            }
        }
        let mut decl: Vec<String> = vec![format!("id: Key r{i}")];
        decl.extend(fields.iter().map(|(f, g)| format!("{f}: {}", type_name(g))));
        if i > 0 && rng.below(2) == 0 {
            decl.push(format!("up: Key r{}", rng.below(i as u64)));
        }
        if rng.below(2) == 0 {
            out.push_str(&format!("type T{i} = {{ {} }}\n", decl.join(", ")));
        } else {
            out.push_str(&format!(
                "type T{i} {{ {} }} = A{i} {{ x: I64 }} | B{i} | C{i} {{ y: Text }}\n",
                decl.join(", ")
            ));
        }
        out.push_str(&format!("relation r{i} : T{i} key id generate sequence"));
        if rng.below(3) == 0 {
            out.push_str(" unique (a)");
        }
        if rng.below(3) == 0 {
            out.push_str(" index (a)");
        }
        out.push('\n');
        rels.push((format!("r{i}"), fields));
    }
    let world = World {
        rels,
        fns: Vec::new(),
        alike: Vec::new(),
    };
    let mut g = Gen {
        world: &world,
        env: Vec::new(),
        next: 0,
        adhoc: false,
        reads: false,
    };
    for k in 0..rng.below(3) {
        let ret = scalar(rng);
        let body = g.with("p", G::Int, |s| {
            s.with("q", G::Text, |s| s.expr(rng, &ret, 3))
        });
        out.push_str(&format!(
            "fn f{k} (p: I64, q: Text) -> {} = {body}\n",
            type_name(&ret)
        ));
    }
    for k in 0..rng.below(2) {
        let r = rng.below(n as u64) as usize;
        let x = g.fresh();
        let filter = g.with(&x, G::Row(r), |s| s.expr(rng, &G::Bool, 2));
        out.push_str(&format!(
            "constraint c{k} = from {x} in r{r} where {filter} select {x}\n"
        ));
    }
    for k in 0..rng.below(2) {
        let r = rng.below(n as u64) as usize;
        let fields = world.rels[r].1.clone();
        let cond = std::iter::repeat_with(|| g.with_all(&fields, |s| s.expr(rng, &G::Bool, 2)))
            .find(|cond| !cond.contains(" in "))
            .expect("a draw that reads no relation");
        out.push_str(&format!("check k{k} on r{r} ({cond})\n"));
    }
    out
}

impl Gen<'_> {
    fn with_all<T>(&mut self, binds: &[(String, G)], f: impl FnOnce(&mut Self) -> T) -> T {
        let n = self.env.len();
        self.env.extend(binds.iter().cloned());
        let r = f(self);
        self.env.truncate(n);
        r
    }
}

fn type_name(g: &G) -> String {
    match g {
        G::Int => "I64".into(),
        G::Text => "Text".into(),
        G::Bool => "Bool".into(),
        G::Status => "Status".into(),
        G::OptInt => "Option I64".into(),
        G::Row(_) => "Item".into(),
        G::Set(e) => format!("Set ({})", type_name(e)),
    }
}

const VOCABULARY: &[&str] = &[
    "from",
    "select",
    "where",
    "in",
    "match",
    "fix",
    "fn",
    "exists",
    "top",
    "if",
    "then",
    "else",
    "not",
    "and",
    "or",
    "union",
    "key",
    "try",
    "insert",
    "update",
    "delete",
    "set",
    "transact",
    "let",
    "return",
    "group",
    "by",
    "into",
    "order",
    "take",
    "after",
    "true",
    "false",
    "type",
    "relation",
    "module",
    "constraint",
    "check",
    "unique",
    "index",
    "default",
    "generate",
    "sequence",
    "ordered",
    "new",
    "with",
    "on",
    "skip",
    "fail",
    "(",
    ")",
    "[",
    "]",
    "{",
    "}",
    "|",
    "->",
    ",",
    ".",
    ":",
    "=",
    "==",
    "!=",
    "<",
    "<=",
    ">",
    ">=",
    "+",
    "-",
    "*",
    "/",
    "%",
    "++",
    ".<",
    "_",
    "...",
    "items",
    "tags",
    "x",
    "Draft",
    "Sent",
    "Paid",
    "Set",
    "Option",
    "Key",
    "Text",
    "I64",
    "Bool",
    "None",
    "Some",
    "count",
    "sum",
    "twice",
    "0",
    "-1",
    "9223372036854775808",
    "1.5",
    "2d",
    "\"s\"",
    "\"",
    "\\",
    "--",
    "\n",
    "é",
    "\u{0}",
];

/// Split `text` into tokens and the whitespace between them, keeping every character.
fn chunks(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut class = 0u8;
    for ch in text.chars() {
        let c = if ch.is_alphanumeric() || ch == '_' {
            1
        } else if ch.is_whitespace() {
            2
        } else {
            3
        };
        if c != class || c == 3 {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            class = c;
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Returns `text` after one to four token-level mutations, splicing from `donor`.
fn mutate(rng: &mut Rng, text: &str, donor: &str) -> String {
    let mut cs = chunks(text);
    let donor = chunks(donor);
    for _ in 0..=rng.below(4) {
        if cs.is_empty() {
            cs.push(rng.pick(VOCABULARY).to_string());
        }
        let i = rng.below(cs.len() as u64) as usize;
        let j = (i + 1 + rng.below(4) as usize).min(cs.len());
        match rng.below(10) {
            0 => {
                cs.drain(i..j);
            }
            1 => {
                let dup: Vec<String> = cs[i..j].to_vec();
                cs.splice(j..j, dup);
            }
            2 => {
                let k = rng.below(cs.len() as u64) as usize;
                cs.swap(i, k);
            }
            3 => cs[i] = rng.pick(VOCABULARY).to_string(),
            4 => cs.insert(i, format!(" {} ", rng.pick(VOCABULARY))),
            5 if !donor.is_empty() => {
                let a = rng.below(donor.len() as u64) as usize;
                let b = (a + 1 + rng.below(12) as usize).min(donor.len());
                cs.splice(i..i, donor[a..b].iter().cloned());
            }
            6 => cs.truncate(i),
            7 => {
                let (open, close) =
                    *rng.pick(&[("(", ")"), ("[", "]"), ("not (", ")"), ("-(", ")")]);
                let k = 1 + rng.below(80) as usize;
                cs.insert(j, close.repeat(k));
                cs.insert(i, open.repeat(k));
            }
            8 => {
                let k = 1 + rng.below(80) as usize;
                let link = rng.pick(&[" + 1", " or true", ".n", " ++ \"a\""]);
                cs.insert(j, link.repeat(k));
            }
            _ => {
                let s = &mut cs[i];
                let at = s.chars().count();
                let mut chars: Vec<char> = s.chars().collect();
                let c = *rng.pick(&[
                    '\u{0}',
                    '\u{7f}',
                    'é',
                    '\u{1f600}',
                    '"',
                    '\\',
                    '\n',
                    '`',
                    '\u{ffff}',
                ]);
                chars.insert(rng.below(at as u64 + 1) as usize, c);
                *s = chars.into_iter().collect();
            }
        }
    }
    cs.concat()
}

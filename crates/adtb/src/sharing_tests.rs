//! Contract: the spend of a new text bounds the work of compiling a chain of shared calls, nested
//! reads under them included, through its plan, code and incremental checks. Each witness, at
//! every length, is compiled within a stated multiple of its allowance in allocations, or refused
//! naming the pass that ran out; each compiles at least once, then reaches its refusal.

use std::collections::BTreeMap;

use adtb_exec::exec;
use adtb_lang::capability::RootKind;
use adtb_lang::check::{check_adhoc, check_schema};
use adtb_lang::limit::{self, BASE_SPEND, Spend};
use adtb_lang::norm;
use adtb_lang::parse::{Options, parse_adhoc, parse_schema};
use adtb_lang::permission;
use adtb_lang::schema::build;
use adtb_lang::span::FileId;
use adtb_testkit::profile::every_case;

use crate::delta::admission::{Unadmitted, refusals};
use crate::plan::{self, fixture};
use crate::spend_tests::ALLOCATIONS_PER_SPEND;

const RAWS: &str = "type Raw = { id: Key raws, n: I64 }
relation raws : Raw key id generate sequence
  index (n)
type Cnt = { n: I64 }
relation cnts : Cnt key n
type Side = Low | High
fn side (x: I64) -> Side = if x < 0 then Low else High
";

/// A chain of functions, each link calling the one before twice, so each link doubles the size of
/// the term an inlined call writes out.
#[derive(Clone, Copy, Debug)]
enum Chain {
    Sum,
    Branch,
    Union,
    Map,
    Read,
    Arms,
}

impl Chain {
    fn decls(self, links: usize) -> String {
        let (name, first, next) = match self {
            Chain::Sum => (
                "d",
                "(x: I64) -> I64 = x + 1",
                "(x: I64) -> I64 = {p}(x) + {p}(x)",
            ),
            Chain::Branch => (
                "u",
                "(x: I64) -> Set I64 = [x]",
                "(x: I64) -> Set I64 = if x > {i} then {p}(x) else {p}(x)",
            ),
            Chain::Union => (
                "s",
                "(x: I64) -> Set I64 = [x]",
                "(x: I64) -> Set I64 = {p}(x) union {p}(x)",
            ),
            Chain::Map => (
                "g",
                "(s: Set I64) -> Set I64 = from x in s where x < 5 select x + 1",
                "(s: Set I64) -> Set I64 = {p}(s) union {p}(s)",
            ),
            Chain::Read => (
                "h",
                "(x: I64) -> Set Cnt = from c in cnts where c.n == x select c",
                "(x: I64) -> Set Cnt = {p}(x) union {p}(x)",
            ),
            Chain::Arms => (
                "a",
                "(x: I64) -> Set I64 = from c in cnts where c.n == x select c.n",
                "(x: I64) -> Set I64 = match side(x) | Low -> {p}(x) | High -> {p}(x)",
            ),
        };
        let mut out = format!("{RAWS}fn {name}0 {first}\n");
        for i in 0..links {
            let link = next
                .replace("{p}", &format!("{name}{i}"))
                .replace("{i}", &i.to_string());
            out.push_str(&format!("fn {name}{} {link}\n", i + 1));
        }
        out
    }
}

/// A text over a chain of `{n}` links, ad hoc or a constraint.
#[derive(Clone, Copy, Debug)]
enum Witness {
    Adhoc(Chain, &'static str),
    Constraint(Chain, &'static str),
}

const NORMALISING: &str = "the text spends past this build's limits normalising it";
const ANALYSING: &str = "the text spends past this build's limits analysing what it writes";
const DELTAS: &str =
    "the text spends past this build's limits building the incremental checks of its constraints";

/// Each witness and its refusal.
const WITNESSES: [(Witness, &str); 8] = [
    (
        Witness::Adhoc(Chain::Sum, "from r in raws select d{n}(r.n)"),
        NORMALISING,
    ),
    (
        Witness::Adhoc(Chain::Branch, "from r in raws, y in u{n}(r.n) select y"),
        NORMALISING,
    ),
    (
        Witness::Adhoc(
            Chain::Branch,
            "from r in raws select count(y for y in u{n}(r.n))",
        ),
        ANALYSING,
    ),
    (
        Witness::Adhoc(Chain::Union, "from r in raws, y in s{n}(r.n) select y"),
        NORMALISING,
    ),
    (
        Witness::Adhoc(
            Chain::Map,
            "fix r = [1] union g{n}(r) in count(x for x in r)",
        ),
        ANALYSING,
    ),
    (
        Witness::Constraint(Chain::Read, "from r in raws, k in h{n}(r.n) select r"),
        DELTAS,
    ),
    (
        Witness::Constraint(
            Chain::Branch,
            "from r in raws, y in u{n}(r.n) where y < 0 select r",
        ),
        DELTAS,
    ),
    (
        Witness::Constraint(
            Chain::Arms,
            "from r in raws, y in a{n}(r.n) where y < 0 select r",
        ),
        DELTAS,
    ),
];

impl Witness {
    /// Returns the allowance of the text of `links` links, the allocations compiling it under
    /// that allowance made, and its refusal, if any.
    fn compile(self, links: usize) -> (usize, usize, Option<String>) {
        match self {
            Witness::Adhoc(chain, text) => {
                let f = fixture::Fixture::new(&chain.decls(links));
                let text = text.replace("{n}", &links.to_string());
                spent(&text, || adhoc(&f, &text))
            }
            Witness::Constraint(chain, text) => {
                let text = format!(
                    "module app\n{}constraint c = {}\n",
                    chain.decls(links),
                    text.replace("{n}", &links.to_string())
                );
                spent(&text, || constraint(&text))
            }
        }
    }
}

/// Returns the allowance of `text`, the allocations `f` makes under it and what `f` returns.
fn spent(text: &str, f: impl FnOnce() -> Option<String>) -> (usize, usize, Option<String>) {
    let tokens = limit::tokens(text);
    let _spend = Spend::of_tokens(tokens);
    let before = adtb_heap_cap::allocations();
    let refused = f();
    let allocations = adtb_heap_cap::allocations() - before;
    (limit::allowance(tokens), allocations, refused)
}

/// Returns the refusal of compiling ad hoc `text` over `f` through every pass the engine runs on
/// it, if any.
fn adhoc(f: &fixture::Fixture, text: &str) -> Option<String> {
    let items = parse_adhoc(text, Options::default())
        .ok()
        .expect("it parses");
    let adhoc = match check_adhoc(f.compiled(), &items, &BTreeMap::new()) {
        Ok(a) => a,
        Err(ds) => return Some(ds[0].message.clone()),
    };
    let normal = match norm::adhoc(f.compiled(), &adhoc) {
        Ok(n) => n,
        Err(e) => return Some(e.to_string()),
    };
    let [root] = normal.items() else {
        panic!("{text} is one item")
    };
    let read = match adtb_lang::reads::of(f.compiled(), adhoc.sources()[0]) {
        Ok(r) => r,
        Err(s) => return Some(s.to_string()),
    };
    let reads = [permission::reads(f.schema(), &read)];
    match permission::needs(f.schema(), &f.normal, normal.terms(), [*root], &[], reads) {
        Ok(_) => {}
        Err(permission::Error::TooLarge(Some(s))) => return Some(s.to_string()),
        Err(e) => panic!("{e:?}"),
    }
    let planned = plan::plan(
        f.schema(),
        &f.normal,
        &f.catalog,
        normal.valid(),
        *root,
        RootKind::Adhoc,
        plan::Options::default(),
    )
    .expect("it plans");
    exec::compile(f.schema(), &f.catalog, &planned, None).expect("it compiles");
    None
}

/// Returns the refusal of admitting schema `text` and the incremental checks of its constraint,
/// if any.
fn constraint(text: &str) -> Option<String> {
    let file = parse_schema(text, Options::default())
        .ok()
        .expect("it parses");
    let schema = build(&[(FileId(0), file)]).expect("it builds");
    let compiled = match check_schema(schema) {
        Ok(c) => c,
        Err(ds) => return Some(ds[0].diag.message.clone()),
    };
    let normal = match norm::program(&compiled) {
        Ok(n) => n,
        Err(e) => return Some(e.to_string()),
    };
    let catalog = fixture::catalog(compiled.schema());
    match refusals(compiled.committed(), &normal, &catalog) {
        Ok(why) if why.is_empty() => None,
        Ok(why) => panic!("the witness is not admitted: {why:?}"),
        Err(Unadmitted::Spent(s)) => Some(s.to_string()),
        Err(e) => panic!("the witness breaks the checker: {e:?}"),
    }
}

/// The most links the search tries of a witness, by which it must have been refused.
const MOST_LINKS: usize = 24;

#[test]
fn every_chain_of_shared_calls_is_compiled_within_its_spend_or_refused_naming_the_pass() {
    let _base = (!every_case()).then(|| BASE_SPEND.hold(1 << 14));
    for (witness, refusal) in WITNESSES {
        let mut refused = None;
        for links in 1..=MOST_LINKS {
            let (allowance, allocations, got) = witness.compile(links);
            assert!(
                allocations <= ALLOCATIONS_PER_SPEND * allowance,
                "{witness:?} at {links} links: {allocations} allocations for {allowance}"
            );
            if got.is_some() {
                assert!(links > 1, "{witness:?} compiles at no length");
                refused = got;
                break;
            }
        }
        assert_eq!(refused.as_deref(), Some(refusal), "{witness:?}");
    }
}

/// Contract: building the incremental checks of a schema's constraints costs a constant multiple
/// of their own terms, so twice the constraints cost at most 2.5 times the allocations to admit.
#[test]
fn twice_the_constraints_cost_at_most_twice_and_a_half_the_allocations_to_admit() {
    let cost = |n| {
        let text = (0..n).fold(format!("module app\n{RAWS}"), |text, i| {
            text + &format!("constraint c{i} = from c in cnts, r in raws where r.n == c.n and c.n > {i} select r\n")
        });
        spent(&text, || constraint(&text))
    };
    let ((_, n, None), (_, twice, None)) = (cost(100), cost(200)) else {
        panic!("200 constraints are admitted")
    };
    assert!(
        twice * 2 <= n * 5,
        "{n} allocations at 100 constraints, {twice} at 200"
    );
}

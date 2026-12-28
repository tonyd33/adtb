//! Contract: the spend of a new text bounds the work of compiling a chain of shared calls, nested
//! reads under them included, of fixpoints in fixpoints, of sums inferred in sums and of reads of
//! one sum after another, through its plan, code and incremental checks. Each witness, at
//! every length, is compiled within a stated multiple of its allowance in allocations, or refused
//! naming the pass that ran out; each compiles at least once, then reaches its refusal.

use std::collections::BTreeMap;
use std::sync::LazyLock;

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

use crate::delta::{AdmissionError, refusals};
use crate::plan::{self, fixture};

const RAWS: &str = "type Raw = { id: Key raws, n: I64 }
relation raws : Raw key id generate sequence
  index (n)
type Cnt = { n: I64 }
relation cnts : Cnt key n
type Step { id: I64, next: I64 } = Up | Down | Level
relation steps : Step key id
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

/// A text over a chain of `{n}` links, ad hoc or a constraint, or an ad hoc text of `n` links.
#[derive(Clone, Copy, Debug)]
enum Witness {
    Adhoc(Chain, &'static str),
    Constraint(Chain, &'static str),
    Links(fn(usize) -> String),
}

/// Returns fixpoints nested `links` deep, the rows of the first binder of each reaching its last
/// a round for each of the others.
fn nested_fixes(links: usize) -> String {
    (0..links).fold("[1]".to_owned(), |inner, i| {
        let binds = (0..6).map(|b| format!(", r{i}_{} = [] union r{i}_{b}", b + 1));
        format!(
            "(fix r{i}_0 = {inner}{} in r{i}_6)",
            binds.collect::<String>()
        )
    })
}

/// Returns a text whose first sum, held twice by each of `links` sums in turn, gains a
/// constructor that holds another such chain.
fn grown_sum(links: usize) -> String {
    let chain = |of: &str, first: &str| {
        let next = |i: usize| {
            let up = of.to_uppercase();
            format!(
                "  let {of}{} = {up}{i} {{ l: {of}{i}, r: {of}{i} }}\n",
                i + 1
            )
        };
        format!(
            "  let {of}0 = {first}\n{}",
            (0..links).map(next).collect::<String>()
        )
    };
    format!(
        "transact\n{}{}  let both = [a0, Big {{ held: b{links} }}]\n  return count(x for x in both)\n",
        chain("a", "Zed"),
        chain("b", "Yes")
    )
}

/// Returns a query probing the key of a relation variable of a sum `links` times, each probe
/// keyed by the row of the one before.
fn probed_sums(links: usize) -> String {
    let probe = |i: usize| format!(" from x{} in steps where x{}.id == x{i}.next", i + 1, i + 1);
    let probes: String = (0..links).map(probe).collect();
    format!("from x0 in steps where x0.id == 1{probes} select x{links}.id")
}

const CHECKING: &str = "the text spends past this build's limits checking it";
const READING: &str = "the text spends past this build's limits judging what it reads";
const PLANNING: &str = "the text spends past this build's limits planning it";
const NORMALISING: &str = "the text spends past this build's limits normalising it";
const DELTAS: &str =
    "the text spends past this build's limits building the incremental checks of its constraints";

/// Each witness and its refusal, or each it may take first at one allowance or another.
const WITNESSES: [(Witness, &[&str]); 11] = [
    (Witness::Links(nested_fixes), &[CHECKING, READING]),
    (Witness::Links(grown_sum), &[CHECKING, NORMALISING]),
    (Witness::Links(probed_sums), &[PLANNING]),
    (
        Witness::Adhoc(Chain::Sum, "from r in raws select d{n}(r.n)"),
        &[NORMALISING, PLANNING],
    ),
    (
        Witness::Adhoc(Chain::Branch, "from r in raws, y in u{n}(r.n) select y"),
        &[NORMALISING, PLANNING],
    ),
    (
        Witness::Adhoc(
            Chain::Branch,
            "from r in raws select count(y for y in u{n}(r.n))",
        ),
        &[NORMALISING, PLANNING],
    ),
    (
        Witness::Adhoc(Chain::Union, "from r in raws, y in s{n}(r.n) select y"),
        &[NORMALISING, PLANNING],
    ),
    (
        Witness::Adhoc(
            Chain::Map,
            "fix r = [1] union g{n}(r) in count(x for x in r)",
        ),
        &[NORMALISING, PLANNING],
    ),
    (
        Witness::Constraint(Chain::Read, "from r in raws, k in h{n}(r.n) select r"),
        &[DELTAS, NORMALISING, PLANNING],
    ),
    (
        Witness::Constraint(
            Chain::Branch,
            "from r in raws, y in u{n}(r.n) where y < 0 select r",
        ),
        &[DELTAS, NORMALISING, PLANNING],
    ),
    (
        Witness::Constraint(
            Chain::Arms,
            "from r in raws, y in a{n}(r.n) where y < 0 select r",
        ),
        &[DELTAS, NORMALISING, PLANNING],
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
            Witness::Links(text) => {
                static F: LazyLock<fixture::Fixture> =
                    LazyLock::new(|| fixture::Fixture::new(RAWS));
                let (f, text) = (&*F, text(links));
                spent(&text, || adhoc(f, &text))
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
    permission::needs(f.schema(), normal.terms(), [*root], reads).expect("its writes are charged");
    let planned = match plan::plan(
        f.schema(),
        &f.normal,
        &f.catalog,
        normal.valid(),
        *root,
        RootKind::Adhoc,
        plan::Options::default(),
    ) {
        Ok(planned) => planned,
        Err(plan::Error::Spent(s)) => return Some(s.to_string()),
        // A `transact` block is planned a statement at a time.
        Err(plan::Error::NotAQuery(_)) => return None,
        Err(e) => panic!("{text} has no plan: {e}"),
    };
    match exec::compile(f.schema(), &f.catalog, &planned, &|| Ok(())) {
        Ok(_) => None,
        Err(exec::Error::Spent(s)) => Some(s.to_string()),
        Err(e) => panic!("{text} has no program: {e:?}"),
    }
}

/// Returns the refusal of admitting schema `text` and the incremental checks of its constraint,
/// if any.
fn constraint(text: &str) -> Option<String> {
    let file = parse_schema(text, Options::default())
        .ok()
        .expect("it parses");
    let schema = build(&[(FileId::FIRST, file)]).expect("it builds");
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
        Err(AdmissionError::Spent(s)) => Some(s.to_string()),
        Err(e) => panic!("the witness breaks the checker: {e:?}"),
    }
}

/// The most allocations compiling a text makes per unit of its allowance, refused or not.
const ALLOCATIONS_PER_SPEND: usize = 16;

/// The most links the search tries of a witness, by which it must have been refused.
const MOST_LINKS: usize = 24;

#[test]
fn every_chain_of_shared_calls_is_compiled_within_its_spend_or_refused_naming_the_pass() {
    let _base = (!every_case()).then(|| BASE_SPEND.hold(1 << 14));
    for (witness, refusals) in WITNESSES {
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
        let refused = refused.unwrap_or_else(|| panic!("{witness:?} is never refused"));
        assert!(
            refusals.iter().any(|r| *r == refused),
            "{witness:?}: {refused}"
        );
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

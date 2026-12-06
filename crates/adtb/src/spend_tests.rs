//! Contract: the spend of a text bounds the work of compiling it. Each wide witness at every size
//! is compiled, or refused naming the pass that ran out or past the nesting of `fix`, within a
//! stated multiple of its allowance in allocations, and one compiled at 2n takes at most a stated
//! factor of its work at n.

use std::collections::BTreeMap;

use adtb_lang::check::{Bundles, check_adhoc_in, check_schema};
use adtb_lang::limit::{self, BASE_SPEND, Spend, Spent};
use adtb_lang::parse::{Options, parse_adhoc, parse_schema};
use adtb_lang::schema::build;
use adtb_lang::span::{FileDiag, FileId};
use adtb_lang::{norm, permission, reads};
use adtb_testkit::profile::every_case;

use crate::plan::fixture::Fixture;

/// A text whose compile grows with `n` in one direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Witness {
    /// A function of `n` parameters.
    Params,
    /// A match over a sum of `n` constructors.
    Ctors,
    /// A list of `n` sums.
    List,
    /// `n` fixpoints, each nested in the seed of the next.
    NestedFix,
    /// `n` fixpoints, each seeded by the one before through a `let`.
    ChainedFix,
}

const WITNESSES: [Witness; 5] = [
    Witness::Params,
    Witness::Ctors,
    Witness::List,
    Witness::NestedFix,
    Witness::ChainedFix,
];

/// The most allocations compiling a text makes per unit of its allowance, refused or not.
const ALLOCATIONS_PER_SPEND: usize = 32;

/// The most a witness whose compile is polynomial allocates at `2n` over what it allocates at
/// `n`: every pass is at most quadratic in such a witness.
const GROWTH: f64 = 4.5;

/// The largest `n` the search tries of a witness the spend never refuses.
const MOST: usize = 1 << 12;

impl Witness {
    /// Returns whether a compile of the witness grows exponentially with `n`, so only the spend
    /// bounds it.
    fn exponential(self) -> bool {
        matches!(self, Witness::NestedFix | Witness::ChainedFix)
    }

    fn compiled(self, f: &Fixture, n: usize) -> Compiled {
        let (vars, ctors): (Vec<_>, Vec<_>) = (0..n)
            .map(|i| (format!("x{i}: I64"), format!("C{i}")))
            .unzip();
        match self {
            Witness::Params => schema(&format!(
                "module app\nfn f ({}) -> I64 = x0\n",
                vars.join(", ")
            )),
            Witness::Ctors => {
                let arms: Vec<String> = (0..n).map(|i| format!("| C{i} -> {i}")).collect();
                schema(&format!(
                    "module app\ntype S = {}\nfn f (s: S) -> I64 = match s {}\n",
                    ctors.join(" | "),
                    arms.join(" ")
                ))
            }
            Witness::List => {
                let sums: Vec<String> = (0..n).map(|i| format!("{i} + 1")).collect();
                adhoc(f, &format!("[{}]", sums.join(", ")))
            }
            Witness::NestedFix => {
                let mut text = String::from("[1]");
                for i in 0..n {
                    text = format!("(fix x{i} = {text} union (from y in x{i} select y) in x{i})");
                }
                adhoc(f, &text)
            }
            Witness::ChainedFix => {
                let mut text = String::from("transact let a0 = [1]\n");
                for i in 1..=n {
                    let p = i - 1;
                    text.push_str(&format!(
                        "let a{i} = fix x = a{p} union (from y in x select y) in x\n"
                    ));
                }
                text.push_str(&format!("return a{n}"));
                adhoc(f, &text)
            }
        }
    }
}

/// What compiling one text made: its tokens, the allocations of each pass run and the refusal,
/// if any.
#[derive(Debug)]
struct Compiled {
    tokens: usize,
    passes: BTreeMap<&'static str, usize>,
    refused: Option<String>,
}

impl Compiled {
    fn of(tokens: usize) -> Compiled {
        Compiled {
            tokens,
            passes: BTreeMap::new(),
            refused: None,
        }
    }

    /// Run `pass` named `name`, recording its allocations and its refusal.
    fn pass<T>(
        &mut self,
        name: &'static str,
        pass: impl FnOnce() -> Result<T, String>,
    ) -> Option<T> {
        let before = adtb_heap_cap::allocations();
        let out = pass();
        self.passes
            .insert(name, adtb_heap_cap::allocations() - before);
        out.map_err(|why| self.refused = Some(why)).ok()
    }

    fn allocations(&self) -> usize {
        self.passes.values().sum()
    }
}

/// Returns what checking and normalising schema `text` under its spend made. Check also
/// normalises, as its analysis does.
fn schema(text: &str) -> Compiled {
    let parsed = parse_schema(text, Options::default());
    let mut out = Compiled::of(parsed.tokens());
    let file = parsed.ok().expect("the witness parses");
    let schema = build(&[(FileId(0), file)]).expect("the witness builds");
    let _spend = Spend::of_tokens(out.tokens);
    let first = |ds: Vec<FileDiag>| ds[0].diag.message.clone();
    if let Some(c) = out.pass("check", || check_schema(schema).map_err(first)) {
        out.pass("normalise", || norm::program(&c).map_err(|e| e.to_string()));
    }
    out
}

/// Returns what checking, normalising, judging the reads of and analysing ad hoc `text` over
/// `f` under its spend made. Check also normalises.
fn adhoc(f: &Fixture, text: &str) -> Compiled {
    let parsed = parse_adhoc(text, Options::default());
    let mut out = Compiled::of(parsed.tokens());
    let items = parsed.ok().expect("the witness parses");
    let _spend = Spend::of_tokens(out.tokens);
    let none = BTreeMap::new();
    let checked = out.pass("check", || {
        check_adhoc_in(f.compiled(), None, &items, &none, &Bundles::default(), None)
            .map_err(|ds| ds[0].message.clone())
    });
    let Some((adhoc, normal)) = checked else {
        return out;
    };
    let over = f.compiled().of_text(&adhoc);
    let read = out.pass("reads", || {
        adhoc
            .sources()
            .into_iter()
            .map(|src| reads::of(&over, src).map(|r| permission::reads(f.schema(), &r)))
            .collect::<Result<Vec<_>, Spent>>()
            .map_err(|s| s.to_string())
    });
    if let Some(read) = read {
        let roots = normal.items().iter().copied();
        out.pass("analysis", || {
            permission::needs(f.schema(), &f.normal, normal.terms(), roots, &[], read).map_err(
                |e| match e {
                    permission::Error::Spent(s) => s.to_string(),
                    e => format!("{e:?}"),
                },
            )
        });
    }
    out
}

#[test]
fn every_wide_witness_is_compiled_or_refused_within_a_multiple_of_its_spend() {
    let _held = BASE_SPEND.hold(if every_case() {
        BASE_SPEND.shipped()
    } else {
        1 << 16
    });
    let refusals = [
        "the text spends past this build's limits checking it",
        "the text spends past this build's limits normalising it",
        "the text spends past this build's limits analysing what it writes",
        "the text spends past this build's limits judging what it reads",
        "this text nests too many `fix` expressions",
    ];
    let f = Fixture::new("");
    let mut failed = Vec::new();
    let mut refused = Vec::new();
    for w in WITNESSES {
        let mut before: Option<(usize, Compiled)> = None;
        let mut n = 2;
        while n <= MOST {
            let now = w.compiled(&f, n);
            let allowed = limit::allowance(now.tokens);
            if now.allocations() > ALLOCATIONS_PER_SPEND * allowed {
                failed.push(format!("{w:?} at {n}: {now:?} past {allowed} allowed"));
            }
            if let Some(why) = &now.refused {
                if !refusals.contains(&why.as_str()) {
                    failed.push(format!("{w:?} at {n}: refused with {why}"));
                }
                refused.push(w);
                break;
            }
            if let Some((m, b)) = before.as_ref().filter(|_| !w.exponential()) {
                for (pass, &at) in &b.passes {
                    let grown = now.passes[pass];
                    if grown as f64 > GROWTH * at as f64 {
                        failed.push(format!("{w:?} {pass}: {at} at {m}, {grown} at {n}"));
                    }
                }
            }
            before = Some((n, now));
            n *= 2;
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    let unrefused: Vec<_> = WITNESSES.iter().filter(|w| !refused.contains(w)).collect();
    assert_eq!(
        vec![&Witness::List],
        unrefused,
        "the witnesses the spend never refuses"
    );
}

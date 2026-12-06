//! Contract: the spend of a text bounds the work of compiling it. Each wide witness at every size
//! is compiled, or refused naming the pass that ran out, within a stated multiple of its allowance
//! in allocations, and one compiled at 2n takes at most a stated factor of its work at n.

use adtb_lang::check::check_schema;
use adtb_lang::limit::{self, Spend};
use adtb_lang::norm;
use adtb_lang::parse::{Options, parse_schema};
use adtb_lang::permission::EffectiveGrants;
use adtb_lang::schema::build;
use adtb_lang::span::FileId;
use adtb_sys::os::{Backend, OsRuntime};

use crate::{CreateOptions, Database, Log, OpenOptions};

/// The most allocations compiling a text makes per unit of its allowance, refused or not.
const ALLOCATIONS_PER_SPEND: usize = 32;

/// The largest `n` the search tries of a witness the spend never refuses.
const MOST: usize = 1 << 12;

/// Returns the tokens of schema `text` and the refusal of checking and normalising it under its
/// spend, if any.
fn schema(text: &str) -> (usize, Option<String>) {
    let parsed = parse_schema(text, Options::default());
    let tokens = parsed.tokens();
    let file = parsed.ok().expect("the witness parses");
    let schema = build(&[(FileId(0), file)]).expect("the witness builds");
    let _spend = Spend::of_tokens(tokens);
    let refused = match check_schema(schema) {
        Ok(c) => norm::program(&c).err().map(|e| e.to_string()),
        Err(ds) => Some(ds[0].diag.message.clone()),
    };
    (tokens, refused)
}

/// Returns the tokens of ad hoc `text` and the refusal of compiling it for a role holding no
/// grant in `db` through the engine's gate, if any.
fn adhoc(db: &Database<OsRuntime>, text: &str) -> (usize, Option<String>) {
    let got = db.granted_lacking(text, EffectiveGrants::default());
    (limit::tokens(text), got.err().map(|e| e.to_string()))
}

/// A witness: its name, its text at `n` compiled, the most it allocates at `2n` over what it
/// allocates at `n` if bounded, and the pass its refusal names at the shipped allowance, if any
/// size up to [`MOST`] has one.
type Witness<'f> = (
    &'static str,
    Box<dyn Fn(usize) -> (usize, Option<String>) + 'f>,
    Option<f64>,
    Option<&'static str>,
);

#[test]
fn every_wide_witness_is_compiled_or_refused_within_a_multiple_of_its_spend() {
    let scratch = adtb_testkit::scratch::Scratch::new("spend-fixtures", "spend");
    let rt = OsRuntime::new(scratch.path(), Backend::Pool { threads: 1 });
    let log = Log::new(["module app\nadd module app\n"]);
    let options = OpenOptions {
        create: Some(CreateOptions::default()),
        ..OpenOptions::default()
    };
    let f = Database::open_in(rt, "spend.adt", &log, &options).expect("the database opens");
    let each = |n: usize, item: &dyn Fn(usize) -> String| (0..n).map(item).collect::<Vec<_>>();
    let witnesses: [Witness<'_>; 3] = [
        (
            "a match over a sum of n constructors",
            Box::new(|n| {
                let ctors = each(n, &|i| format!("C{i}")).join(" | ");
                let arms = each(n, &|i| format!("| C{i} -> {i}")).join(" ");
                schema(&format!(
                    "module app\ntype S = {ctors}\nfn f (s: S) -> I64 = match s {arms}\n"
                ))
            }),
            // Each constructor is checked against a sum holding the others.
            Some(4.5),
            Some("checking it"),
        ),
        (
            "a list of n sums",
            Box::new(|n| {
                adhoc(
                    &f,
                    &format!("[{}]", each(n, &|i| format!("{i} + 1")).join(", ")),
                )
            }),
            Some(2.5),
            None,
        ),
        (
            "n fixpoints, each seeded by the one before through a `let`",
            Box::new(|n| {
                let lets = each(n, &|i| {
                    format!(
                        "let a{} = fix x = a{i} union (from y in x select y) in x\n",
                        i + 1
                    )
                });
                adhoc(
                    &f,
                    &format!("transact let a0 = [1]\n{}return a{n}", lets.concat()),
                )
            }),
            // Each fixpoint's seed is the whole of the one before, so only the spend bounds it.
            None,
            Some("analysing what it writes"),
        ),
    ];
    let mut failed = Vec::new();
    for (w, compile, growth, refusal) in &witnesses {
        let mut compiled = 0;
        let mut before: Option<(usize, usize)> = None;
        let mut refused = None;
        let mut n = 2;
        while n <= MOST {
            // The compile runs on this thread, whose allocations alone are counted.
            let at = adtb_heap_cap::allocations();
            let (tokens, why) = compile(n);
            let made = adtb_heap_cap::allocations() - at;
            let allowed = limit::allowance(tokens);
            if made > ALLOCATIONS_PER_SPEND * allowed {
                failed.push(format!(
                    "{w} at {n}: {made} allocations past {allowed} allowed"
                ));
            }
            if why.is_some() {
                refused = why;
                break;
            }
            if let (Some((m, was)), Some(growth)) = (before, growth)
                && made as f64 > growth * was as f64
            {
                failed.push(format!("{w}: {was} allocations at {m}, {made} at {n}"));
            }
            before = Some((n, made));
            compiled += 1;
            n *= 2;
        }
        if compiled < 2 {
            failed.push(format!(
                "{w}: {compiled} sizes compiled, too few to compare"
            ));
        }
        let want = refusal.map(|p| format!("the text spends past this build's limits {p}"));
        if refused != want {
            failed.push(format!("{w}: refused with {refused:?}, not {want:?}"));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// The one-line functions a create and a second migration each define: the two apply within a
/// few seconds. The migration model's work grows with the square of its operators.
const FUNCTIONS: usize = 150;

/// Contract: an ordinary schema is not refused for its size; the work the migration model repeats
/// per operator is not charged to the migration.
#[test]
fn a_create_and_a_migration_each_of_many_one_line_functions_are_accepted() {
    let fns = |from: usize| -> String {
        (from..from + FUNCTIONS)
            .map(|i| format!("define fn g{i} (x: I64) -> I64 = x + {i}\n"))
            .collect()
    };
    let scratch = adtb_testkit::scratch::Scratch::new("spend-fixtures", "functions");
    let rt = OsRuntime::new(scratch.path(), Backend::Pool { threads: 1 });
    let create = format!("module app\nadd module app\n{}", fns(0));
    let log = Log::new([create, format!("module app\n{}", fns(FUNCTIONS))]);
    let options = OpenOptions {
        create: Some(CreateOptions::default()),
        ..OpenOptions::default()
    };
    let opened = Database::open_in(rt, "functions.adt", &log, &options).map(drop);
    assert_eq!("Ok(())", format!("{opened:?}"));
}

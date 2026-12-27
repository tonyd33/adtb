//! Contract: the spend of a text bounds the work of compiling it. Each wide witness at every size
//! is compiled, or refused naming the pass that ran out, within a stated multiple of its allowance
//! in allocations, and one compiled at 2n takes at most a stated factor of its work at n.

use adtb_lang::check::check_schema;
use adtb_lang::evolve::Source;
use adtb_lang::limit::{self, BASE_SPEND, SPEND_PER_TOKEN, Spend};
use adtb_lang::norm;
use adtb_lang::parse::{Options, parse_migration, parse_schema};
use adtb_lang::permission::EffectiveGrants;
use adtb_lang::schema::build;
use adtb_lang::span::FileId;
use adtb_sim::SimRuntime;
use adtb_sys::os::{Backend, OsRuntime};

use adtb::{CreateOptions, Database, Error, Log, OpenOptions, Registration, RejectReason};
use adtb_simkit::open;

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
    let schema = build(&[(FileId::FIRST, file)]).expect("the witness builds");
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
    let got = db
        .testing()
        .granted_lacking(text, EffectiveGrants::default());
    (limit::tokens(text), got.err().map(|e| e.to_string()))
}

/// A witness: its name, its text at `n` compiled, the most it allocates at `2n` over what it
/// allocates at `n` if bounded, and its refusal at the shipped allowance, if any
/// size up to [`MOST`] has one.
type Witness<'f> = (
    &'static str,
    Box<dyn Fn(usize) -> (usize, Option<String>) + 'f>,
    Option<f64>,
    Option<&'static str>,
);

#[test]
fn every_wide_witness_is_compiled_or_refused_within_a_multiple_of_its_spend() {
    let _base = adtb_simkit::limits::base_spend();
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
            Some("the text spends past this build's limits checking it"),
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
            // Each fixpoint's seed is the whole of the one before, so only a limit bounds it.
            None,
            Some("the text expands past this build's limits"),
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
        let want = refusal.map(str::to_owned);
        if refused != want {
            failed.push(format!("{w}: refused with {refused:?}, not {want:?}"));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// A schema and the migration after it, whose result costs a check of its own.
const REPLAYED: [&str; 2] = [
    "module app
add module app
add type Note = { id: Key notes, n: I64 }
add relation notes : Note key id generate sequence
",
    "module app
define fn more (x: I64) -> I64 = x + 1 + 2 + 3 + 4 + 5 + 6 + 7 + 8 + 9
add type Label = { id: Key labels, name: Text }
add relation labels : Label key id generate sequence
",
];

/// Contract: what a text may spend does not depend on whether the process running it applied the
/// migrations its check resolves or read them from the log.
#[test]
fn a_bundle_at_its_allowance_registers_alike_in_the_migrating_process_and_after_a_reopen() {
    let _per_token = SPEND_PER_TOKEN.hold(0);
    let first = parse_migration(REPLAYED[0], Options::default()).ok();
    let source = Source::default().migrate(&first.expect("it parses"), REPLAYED[0]);
    let hash = adtb::version_hash(&source.expect("it applies")).expect("the log resolves");
    let hash = adtb_testkit::hex(&hash);
    let register = |db: &Database<SimRuntime>, name: &str, base: usize| {
        let bundle = Registration::bundle(format!(
            "bundle {name}{base}-1.0 pins 1 ({hash}) edition \"2026-10\"\nimport app\n\
             query all () -> Set I64 = from x in notes select x.n\n"
        ))
        .expect("the bundle parses");
        let _base = BASE_SPEND.hold(base);
        let authority = db.role_authority();
        let owner = authority.session("owner").expect("the owner has a session");
        authority.register(&owner, &bundle).map(drop)
    };
    adtb_testkit::process::once(1, |rt| {
        let at_version = |file: &str, versions: usize| {
            let log = Log::new(REPLAYED[..versions].iter().copied());
            open::opened(&rt, file, &log, &open::options(1))
        };
        let migrated = |file: &str| {
            at_version(file, 1).close().expect("the database closes");
            at_version(file, 2)
        };
        let applied = migrated("applied.adt");
        let (mut refused, mut least) = (0, BASE_SPEND.shipped());
        while least - refused > 1 {
            let mid = refused.midpoint(least);
            match register(&applied, "sought", mid) {
                Ok(()) => least = mid,
                Err(_) => refused = mid,
            }
        }
        migrated("reopened.adt")
            .close()
            .expect("the database closes");
        let reopened = at_version("reopened.adt", 2);
        let spent = Err(Error::Rejected {
            reason: RejectReason::Invalid {
                detail: "query `all`: the text spends past this build's limits normalising it"
                    .to_owned(),
            },
        });
        for (process, db) in [("migrating", &applied), ("reopened", &reopened)] {
            let got = [refused, least].map(|base| register(db, process, base));
            assert_eq!(
                [spent.clone(), Ok(())],
                got,
                "the {process} process at {least}"
            );
        }
    });
}

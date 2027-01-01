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

use adtb::{
    CallOptions, CreateOptions, Database, Error, Log, OpenError, OpenOptions, Registration,
    RejectReason,
};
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
        Ok(c) => norm::new_program(&c).err().map(|e| e.to_string()),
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
                detail: "the text spends past this build's limits planning it".to_owned(),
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

const STEPS: &str = "module app
add module app
add type Step { id: I64, next: I64 } = Up | Down | Level
add relation steps : Step key id
";

/// An allowance within which [`PLANNED`] checks and its last query plans.
const LOW: usize = 800;

/// A registration of two queries, the first of which plans past [`LOW`].
const PLANNED: &str = "import app
query deep () -> Set I64 =
  from a in steps where a.id == 1
  from b in steps where b.id == a.next
  from c in steps where c.id == b.next
  from d in steps where d.id == c.next
  select d.id
query all () -> Set I64 = from s in steps select s.id
";

/// Contract: an open refuses a bundle it is first given whose plans spend past the
/// allowance, and none the file holds: a query of one is then refused by the limit at each call,
/// runs no plan of `catalog::plans`, and beside it others run, until it plans within the allowance
/// again.
#[test]
fn plans_past_the_allowance_refuse_a_new_bundle_and_only_the_calls_of_one_the_file_holds() {
    let spent = || Error::Rejected {
        reason: RejectReason::Invalid {
            detail: "the text spends past this build's limits planning it".to_owned(),
        },
    };
    let bundled = |pin: &str| {
        let head = format!("bundle web-1.0 pins 1 ({pin}) edition \"2026-10\"\n");
        Registration::bundle(head + PLANNED).expect("the bundle parses")
    };
    let first = parse_migration(STEPS, Options::default()).ok();
    let source = Source::default().migrate(&first.expect("it parses"), STEPS);
    let hash = adtb::version_hash(&source.expect("it applies")).expect("the log resolves");
    let bundle = bundled(&adtb_testkit::hex(&hash));
    let low = || (BASE_SPEND.hold(LOW), SPEND_PER_TOKEN.hold(0));
    adtb_testkit::process::once(1, |rt| {
        let with = |registered: &[&Registration]| {
            let options = OpenOptions {
                registrations: registered.iter().map(|r| (*r).clone()).collect(),
                ..open::options(1)
            };
            open::open(&rt, "planned.adt", &Log::new([STEPS]), &options)
        };
        let call = |db: &Database<SimRuntime>, query: &str| {
            let web = db.registered("web-1.0").expect("the bundle is served");
            let ordinal = web.ordinal(query).expect("it declares the query");
            web.call(ordinal, &[], &CallOptions::default()).map(drop)
        };
        with(&[]).expect("it opens").close().expect("it closes");
        {
            let _low = low();
            for open in 1..=2 {
                match with(&[&bundle]).map(drop) {
                    Err(OpenError::RegistrationRefused { bundle, reason }) => {
                        assert_eq!(("web-1.0", spent()), (bundle.as_str(), reason));
                    }
                    got => panic!("open {open} with a new bundle ends as {got:?}"),
                }
            }
            let db = with(&[]).expect("it opens without the bundle");
            let text = "from q in catalog::registered select q.name";
            let held = db.query_text(text, &[], &CallOptions::default());
            assert_eq!(0, held.expect("the calls are read").items.remove(0).count());
            db.close().expect("it closes");
        }
        let current = |db: &Database<SimRuntime>| {
            let text = "from p in catalog::plans where p.state == Current select p.query.name";
            let got = db.query_text(text, &[], &CallOptions::default());
            got.expect("the plans are read").items.remove(0).count()
        };
        let db = with(&[&bundle]).expect("it plans within the shipped allowance");
        assert_eq!((Ok(()), 2), (call(&db, "deep"), current(&db)));
        db.close().expect("it closes");
        {
            let _low = low();
            let db = with(&[&bundle]).expect("an accepted bundle keeps no file shut");
            assert_eq!(
                [Err(spent()), Ok(())],
                ["deep", "all"].map(|q| call(&db, q))
            );
            assert_eq!(1, current(&db), "a refused query runs no plan");
            db.close().expect("it closes");
        }
        let db = with(&[&bundle]).expect("it opens");
        assert_eq!((Ok(()), 2), (call(&db, "deep"), current(&db)));
        db.close().expect("it closes");
    });
}

/// More reads for the first query of [`PLANNED`], so that one constructor more plans it far dearer.
const READS_MORE: &str = "  from e in steps where e.id == d.next
  from f in steps where f.id == e.next
  select f.id";

/// An allowance within which those queries plan over three constructors, and only the last over
/// four.
const PLANS: usize = 1 << 13;

/// An allowance within which [`GROWN`] applies and those queries do not check.
const CHECKS: usize = 1 << 7;

/// The migration after [`STEPS`], which makes each read of `steps` read a constructor more.
const GROWN: &str = "module app\nadd constructor Step.Side\n";

/// Contract: a registration with no header whose plans or check are past the allowance once a
/// migration has applied keeps no database from opening at an open that applies it, and none open under `apply
/// migrations`: its calls past the allowance are refused by the limit, and all else runs.
#[test]
fn a_registration_with_no_header_past_its_allowance_is_refused_alone_at_an_open_and_an_apply() {
    let scratch = adtb_testkit::scratch::Scratch::new("spend-fixtures", "bare");
    let path = scratch.path().join("0002-grown.adt");
    std::fs::write(&path, GROWN).expect("the migration is written");
    let refused = |pass: &str| Error::Rejected {
        reason: RejectReason::Invalid {
            detail: format!("the text spends past this build's limits {pass} it"),
        },
    };
    let bare = PLANNED.replace("  select d.id", READS_MORE);
    let _per_token = SPEND_PER_TOKEN.hold(0);
    // The allowance of the open at the first version and of what follows, with how the two queries
    // end once the file is at the later version.
    let ends = [
        (PLANS, PLANS, [Err(refused("planning")), Ok(())]),
        (
            BASE_SPEND.shipped(),
            CHECKS,
            [(); 2].map(|()| Err(refused("checking"))),
        ),
    ];
    for (first, allowed, ends) in ends {
        adtb_testkit::process::once(1, |rt| {
            let with = |file: &str, log: &[&str]| {
                let options = OpenOptions {
                    registrations: vec![Registration::new("bare", bare.clone())],
                    ..open::options(1)
                };
                let log = Log::new(log.iter().copied());
                open::open(&rt, file, &log, &options).expect("it opens")
            };
            let text = |db: &Database<SimRuntime>, text: &str| {
                let got = db.query_text(text, &[], &CallOptions::default());
                got.map(drop)
            };
            let calls = |db: &Database<SimRuntime>| {
                [1, 2].map(|q| {
                    let bare = db.registered("bare")?;
                    bare.call(q, &[], &CallOptions::default()).map(drop)
                })
            };
            for file in ["opened.adt", "applied.adt"] {
                with(file, &[STEPS]).close().expect("it closes");
            }
            rt.take_in(&scratch, &|_| true);
            let base = BASE_SPEND.hold(first);
            let applied = with("applied.adt", &[STEPS]);
            assert_eq!([Ok(()), Ok(())], calls(&applied), "at the first version");
            let before = applied.registered("bare").expect("it is served");
            drop(base);
            let _base = BASE_SPEND.hold(allowed);
            let apply = format!("apply migrations \"{}\"", path.display());
            assert_eq!(Ok(()), text(&applied, &apply));
            let opened = with("opened.adt", &[STEPS, GROWN]);
            for (what, db) in [("apply", &applied), ("open", &opened)] {
                assert_eq!(ends, calls(db), "after an {what} within {allowed}");
                assert_eq!(Ok(()), text(db, "insert steps.Up { id: 1, next: 1 }"));
            }
            let held = before.call(1, &[], &CallOptions::default()).map(drop);
            assert_eq!(ends[0], held, "through a handle bound before the apply");
            for db in [applied, opened] {
                db.close().expect("it closes");
            }
        });
    }
}

/// Contract: a log whose text of a migration is not the file's own, though it gives the version the
/// file's gave, opens the file within the allowance of a new text. Past it, it is another text.
#[test]
fn a_text_in_place_of_a_migration_is_judged_within_its_allowance_or_is_another_text() {
    let respaced = STEPS.replace(" key id", "  key id");
    adtb_testkit::process::once(1, |rt| {
        let with = |text: &str| {
            let got = open::open(&rt, "respaced.adt", &Log::new([text]), &open::options(1));
            got.map(|db| db.close().expect("it closes"))
        };
        with(STEPS).expect("it opens");
        with(&respaced).expect("the texts give one version");
        let _low = (BASE_SPEND.hold(8), SPEND_PER_TOKEN.hold(0));
        with(STEPS).expect("the file's own text is judged by its bytes");
        let got = with(&respaced);
        assert!(
            matches!(got, Err(OpenError::Diverged { version: 1 })),
            "{got:?}"
        );
    });
}

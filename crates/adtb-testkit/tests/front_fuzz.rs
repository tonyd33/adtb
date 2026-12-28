use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use adtb::{CallOptions, CreateOptions, Database, Log, OpenOptions, QueryMemory};
use adtb_exec::exec;
use adtb_exec::plan::{self, Catalog, fixture};
use adtb_lang::capability::RootKind;
use adtb_lang::check::Compiled;
use adtb_lang::limit::{self, BASE_SPEND, SPEND_PER_TOKEN};
use adtb_lang::norm::{NormalAdhoc, NormalProgram};
use adtb_testkit::fuzz::{
    Case, Front, Growth, Kind, Reached, case, fixpoint_case, front_schema, long_case, spec_corpus,
};
use adtb_testkit::{corpus, process, profile};

/// Cases per default run, [`profile::deep`] sized, unless `ADTB_FUZZ_CASES` says otherwise.
const CASES: u64 = 3000;

/// The first seed unless `ADTB_FUZZ_SEED` says otherwise.
const FIRST_SEED: u64 = 0x5eed_0000;

/// The stack each case runs on, the default of a spawned thread.
const STACK: usize = 2 << 20;

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |v| {
        v.parse()
            .unwrap_or_else(|_| panic!("{name} is not a number: {v}"))
    })
}

fn spec_texts() -> Vec<String> {
    spec_corpus(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/spec"))
}

/// The most allocations compiling a text makes per unit of its allowance, refused or not.
const ALLOCATIONS_PER_SPEND: usize = 16;

/// The bytes compiling the smallest text holds at once.
const BYTES_AT_LEAST: usize = 1 << 20;

/// The most bytes compiling a text of few tokens holds at once under the shipped allowance, which
/// bounds those of any text in proportion to its own.
const BYTES: usize = 256 << 20;

/// The programs [`plans`] compiled whose frames have fewer slots than their plans have variables.
static SHARING: AtomicUsize = AtomicUsize::new(0);

/// The programs of [`SHARING`] the drawn texts reach at least.
const SHARING_FLOOR: usize = 100;

/// Plan each item of `normal` as the engine plans ad hoc text. Returns whether every plan kept
/// within the allowance of the text.
fn plans(compiled: &Compiled, program: &NormalProgram, normal: &NormalAdhoc) -> bool {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    let schema = compiled.committed();
    let catalog = CATALOG.get_or_init(|| fixture::catalog(schema));
    normal.items().iter().all(|&item| {
        let options = plan::Options::default();
        let valid = normal.valid();
        let planned = plan::plan(
            schema,
            program,
            catalog,
            valid,
            item,
            RootKind::Adhoc,
            options,
        );
        match planned {
            Ok(planned) => {
                // A form the executor does not run is refused as the plan runs.
                let program = exec::compile(schema, catalog, &planned, &|| Ok(()));
                if let Ok(program) = &program {
                    let shared = program.slots() < planned.terms.var_count();
                    SHARING.fetch_add(usize::from(shared), Ordering::Relaxed);
                }
                !matches!(program, Err(exec::Error::Spent(_)))
            }
            Err(e) => !matches!(e, plan::Error::Spent(_)),
        }
    })
}

/// Run `c` on a thread of its own named after `seed`, so a stack overflow names it too, and so does
/// a text that allocates past the bound of its length, one that would never end included. Fail when
/// it holds more bytes at once than its allowance bounds.
fn bounded(front: &Front, seed: u64, c: &Case) -> Result<Reached, String> {
    // Text of no known kind compiles as ad hoc text and as a schema.
    let compiles = if c.kind == Kind::Any { 2 } else { 1 };
    let allowed = compiles * limit::allowance(c.text.len());
    let live = adtb_heap_cap::live();
    adtb_heap_cap::take_peak();
    let reached = thread::scope(|s| {
        let handle = thread::Builder::new()
            .name(format!("fuzz {seed}"))
            .stack_size(STACK)
            .spawn_scoped(s, || {
                adtb_heap_cap::bound_allocations(ALLOCATIONS_PER_SPEND * allowed);
                front.run(c)
            })
            .expect("a fuzz thread starts");
        handle.join().map_err(|p| {
            p.downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(ToString::to_string))
                .unwrap_or_else(|| "a panic".to_string())
        })
    })?;
    let held = adtb_heap_cap::take_peak().saturating_sub(live);
    if held > BYTES / BASE_SPEND.shipped() * allowed + BYTES_AT_LEAST {
        return Err(format!("it holds {held} bytes at once for {allowed} units"));
    }
    Ok(reached)
}

/// Run `c` as [`bounded`] does, failing when compiling it spends past its allowance too.
fn run(front: &Front, seed: u64, c: &Case) -> Result<Reached, String> {
    match bounded(front, seed, c)? {
        Reached::Spent => Err("it spends past its allowance".to_string()),
        reached => Ok(reached),
    }
}

#[test]
fn the_front_end_accepts_or_refuses_every_drawn_program() {
    let front = Front::planning(plans);
    let corpus = spec_texts();
    let first = env_u64("ADTB_FUZZ_SEED", FIRST_SEED);
    let cases = env_u64("ADTB_FUZZ_CASES", profile::deep(CASES));
    let mut failures = Vec::new();
    for seed in first..first + cases {
        let c = case(seed, &corpus);
        if let Err(why) = run(&front, seed, &c) {
            failures.push(format!(
                "seed {seed} ({:?}, mutated {}): {why}\n{}",
                c.kind, c.mutated, c.text
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {cases} cases from seed {first} crashed:\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
    let sharing = SHARING.load(Ordering::Relaxed);
    println!("{sharing} programs whose variables share slots");
    profile::assert_reached(
        "programs whose variables share slots",
        sharing,
        SHARING_FLOOR,
    );
}

#[test]
fn most_drawn_programs_reach_the_normaliser() {
    let front = Front::planning(plans);
    let mut reached: BTreeMap<Kind, Vec<Reached>> = BTreeMap::new();
    for seed in FIRST_SEED..FIRST_SEED + 400 {
        let c = case(seed, &[]);
        if !c.mutated {
            let r = run(&front, seed, &c).unwrap_or_else(|why| panic!("seed {seed}: {why}"));
            reached.entry(c.kind).or_default().push(r);
        }
    }
    assert!(
        front.registered_normalised() * 10 >= reached[&Kind::Adhoc].len() as u64 * 3,
        "{} of {} unmutated ad hoc cases normalise as a registered body",
        front.registered_normalised(),
        reached[&Kind::Adhoc].len()
    );
    for kind in [Kind::Adhoc, Kind::Schema] {
        let rs = reached.get(&kind).map_or(&[][..], Vec::as_slice);
        assert!(!rs.is_empty(), "{kind:?}: no unmutated case");
        let normalised = rs
            .iter()
            .filter(|r| matches!(r, Reached::Normalised))
            .count();
        assert!(
            normalised * 10 >= rs.len() * 7,
            "{kind:?}: {normalised} of {} unmutated cases normalise",
            rs.len()
        );
    }
}

#[test]
fn every_drawn_long_list_normalises() {
    let front = Front::planning(plans);
    for seed in profile::sweep(FIRST_SEED..FIRST_SEED + 20) {
        let c = long_case(seed);
        let r = run(&front, seed, &c).unwrap_or_else(|why| panic!("seed {seed}: {why}"));
        assert_eq!(r, Reached::Normalised, "seed {seed}:\n{}", c.text);
    }
}

/// The accepted texts of each form [`FIXPOINT_FORMS`] names that the search reaches.
const FIXPOINT_FLOOR: usize = 4;

/// What a drawn fixpoint holds, with the text that shows it.
const FIXPOINT_FORMS: [(&str, &str); 7] = [
    ("a step that widens a sum", "then"),
    ("a second binder", ", r1 = "),
    ("a fixpoint seeding another", "= (fix"),
    ("a sum a function gives", "shape("),
    ("a set joined through a function", "both("),
    ("an element passed through a function", "same("),
    ("fields that take each other's sum", "a: x.b, b: x.a"),
];

#[test]
fn every_drawn_fixpoint_over_inferred_sums_ends_within_its_allowance() {
    let front = Front::planning(plans);
    let mut accepted = [0; FIXPOINT_FORMS.len()];
    let mut failures = Vec::new();
    profile::sweep_until(FIRST_SEED..FIRST_SEED + 30, &mut |seed| {
        let c = fixpoint_case(seed);
        match run(&front, seed, &c) {
            Ok(Reached::Normalised) => {
                for (n, (_, form)) in accepted.iter_mut().zip(FIXPOINT_FORMS) {
                    *n += usize::from(c.text.contains(form));
                }
            }
            Ok(_) => {}
            Err(why) => failures.push(format!("seed {seed}: {why}\n{}", c.text)),
        }
        accepted.iter().any(|n| *n < FIXPOINT_FLOOR)
    });
    assert!(
        failures.is_empty(),
        "{} failed:\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
    for (n, (what, _)) in accepted.into_iter().zip(FIXPOINT_FORMS) {
        profile::assert_reached(what, n, FIXPOINT_FLOOR);
        println!("{what}: {n}");
    }
}

/// Contract: a text whose work doubles, or grows faster, at each link is compiled within its
/// allowance or refused past it, in memory and allocations the allowance bounds. A block of
/// thousands of bindings is compiled.
#[test]
fn every_growing_text_is_compiled_or_refused_within_the_bounds_of_its_allowance() {
    let _base = (!profile::every_case()).then(|| BASE_SPEND.hold(1 << 15));
    let _token = (!profile::every_case()).then(|| SPEND_PER_TOKEN.hold(16));
    let front = Front::planning(plans);
    let mut failures = Vec::new();
    for growth in Growth::ACCEPTED {
        let links = if profile::every_case() { 5000 } else { 1000 };
        let c = Case {
            kind: Kind::Adhoc,
            mutated: false,
            text: growth.text(links),
        };
        match bounded(&front, links as u64, &c) {
            Ok(Reached::Normalised) => {}
            got => failures.push(format!("{growth:?} {links}: {got:?}")),
        }
    }
    for (growth, most) in Growth::REFUSED {
        let mut links = 1;
        let mut refused = None;
        while links <= most && refused.is_none() {
            let text = growth.text(links);
            let c = Case {
                kind: Kind::Adhoc,
                mutated: false,
                text,
            };
            match bounded(&front, links as u64, &c) {
                Ok(Reached::Normalised) => {}
                Ok(Reached::Spent) => refused = Some(links),
                Ok(reached) => failures.push(format!("{growth:?} {links}: {reached:?}")),
                Err(why) => failures.push(format!("{growth:?} {links}: {why}")),
            }
            links = links + 1 + links / 4;
        }
        println!("{growth:?} is refused at {refused:?}");
        if refused.is_none_or(|links| links == 1) {
            failures.push(format!(
                "{growth:?} is refused at {refused:?} of {most} links"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The grant of a run, and the most it holds past what compiling its text does.
const GRANT: usize = 1 << 20;

/// The rows of each relation a text of [`Growth`] runs over, one leading to the next.
const ROWS: usize = 1600;

/// The fields of the row a wide select computes.
const COMPUTED: usize = 60;

/// Contract: what a run holds follows its text and stays within its grant. A text of twice the
/// links of another holds at most two and a half times the bytes, compiled and run, the reads of a
/// relation of many constructors run within the bytes of their allowance and their grant, and a
/// select of many computed fields runs in a grant that a morsel of a thousand of its rows is past.
#[test]
fn a_growing_text_runs_over_rows_in_memory_that_grows_as_it_does() {
    let schema = front_schema();
    let decls = schema.strip_prefix("module app\n").expect("one module");
    let log = Log::new([corpus::migration(decls).expect("the schema is a migration")]);
    let options = OpenOptions {
        create: Some(CreateOptions::default()),
        query_memory: QueryMemory::default().with_per_query(Some(GRANT as u64)),
        ..OpenOptions::default()
    };
    process::once(1, |rt| {
        let db = Database::open_in(rt, "growth.adt", &log, &options).expect("it opens");
        // The rows the text returns, the most its last statement held of its grant, and the most
        // it held in all.
        let run = |text: &str| {
            let live = adtb_heap_cap::live();
            adtb_heap_cap::take_peak();
            let got = db.query_text(text, &[], &CallOptions::default());
            let held = adtb_heap_cap::take_peak().saturating_sub(live);
            let got = got.unwrap_or_else(|e| panic!("{text:.200}: {e:?}"));
            let rows = got.items.into_iter().map(Iterator::count).sum::<usize>();
            (rows, db.testing().charged_peak().0, held)
        };
        let ones = (0..40)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        for relation in ["steps.Level", "wides.W0"] {
            for first in (0..ROWS).step_by(400) {
                run(&format!(
                    "insert {relation} from (from a in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9], b in [{ones}] \
                     select {{ id: {first} + a * 40 + b, next: {first} + a * 40 + b + 1 }})"
                ));
            }
        }
        for (growth, links) in Growth::RUN {
            let [one, two] = [links, 2 * links].map(|links| {
                let (rows, charged, held) = run(&growth.text(links));
                println!("{growth:?} at {links} links holds {held} bytes, {charged} of its grant");
                assert_eq!(links, rows, "{growth:?} returns a row for each link");
                assert!(
                    charged >= links * 24,
                    "{growth:?} at {links}: {charged} charged"
                );
                held
            });
            assert!(
                two * 2 <= one * 5 + BYTES_AT_LEAST,
                "{growth:?} holds {one} bytes at {links} links, {two} at twice as many"
            );
        }
        let text = Growth::Wide.text(2);
        let allowed = limit::allowance(limit::tokens(&text));
        let (rows, _, wide) = run(&text);
        assert_eq!(1, rows);
        assert!(
            wide <= BYTES / BASE_SPEND.shipped() * allowed + GRANT + BYTES_AT_LEAST,
            "three reads hold {wide} bytes for {allowed} units"
        );
        let fields = (0..COMPUTED).map(|i| format!("f{i}: s.id % 2 + {i}"));
        let fields = fields.collect::<Vec<_>>().join(", ");
        let (rows, charged, _) = run(&format!("from s in steps select {{ {fields} }}"));
        println!("{COMPUTED} fields charge {charged} bytes");
        assert_eq!(2, rows);
        assert!(
            charged >= GRANT / 16,
            "{charged} charged for {COMPUTED} fields"
        );
    });
}

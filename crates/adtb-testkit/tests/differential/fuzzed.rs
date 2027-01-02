//! The plans and the answers of the ad hoc statements the front end fuzzer draws, against the
//! planner's validator and the reference.

use adtb_testkit::fuzz::{self, Kind};

use super::*;

/// The rows the front-end fuzzer's statements range over, one write a line.
const FUZZ_LOAD: [&str; 5] = [
    r#"insert items { name: "a", n: 1, status: Draft }"#,
    r#"insert items { name: "b", n: 2, status: Sent { at: 5 } }"#,
    r#"insert items { name: "c", n: -3, status: Paid { at: 7, by: "x" } }"#,
    "insert tags.Small { item: items.key(1), size: 3 }",
    r#"insert tags.Large { item: items.key(2), label: "l" }"#,
];

/// Front-end fuzzer seeds per run, [`profile::deep`] sized. Each statement runs in a
/// transaction rolled back after it, over [`FUZZ_LOAD`].
const FUZZ_SEEDS: u64 = 1000;

/// The checks of the planner's validator the fuzzed statements must reach: all but `Past`, as the
/// generator writes no `at` block, and `Bounded`, as a statement declares no constraint, whose
/// incremental checks alone are planned bounded.
const FUZZ_REACHED: [PlanCheck; 9] = [
    PlanCheck::Bound,
    PlanCheck::Arms,
    PlanCheck::Scans,
    PlanCheck::Routes,
    PlanCheck::Ranges,
    PlanCheck::Conditions,
    PlanCheck::Builds,
    PlanCheck::Probes,
    PlanCheck::Totals,
];

/// The secondary indexes the fuzzed statements' schema adds to [`fuzz::SCHEMA`], each after the
/// declaration of its relation.
const FUZZ_INDEXES: [(&str, &str); 2] = [
    (
        "relation items : Item key id generate sequence",
        "index (n)",
    ),
    (
        "relation tags : Tagged key id generate sequence",
        "index (item)",
    ),
];

/// Returns [`fuzz::SCHEMA`] with [`FUZZ_INDEXES`].
fn fuzz_schema() -> String {
    let mut out = fuzz::SCHEMA.to_owned();
    for (relation, index) in FUZZ_INDEXES {
        assert_eq!(
            1,
            out.matches(relation).count(),
            "the fuzz schema declares `{relation}`"
        );
        out = out.replace(relation, &format!("{relation}\n  {index}"));
    }
    out
}

#[test]
fn every_plan_of_the_fuzzed_statements_keeps_the_plan_invariants_and_gives_the_references_rows() {
    let log = adtb_conformance::migrations(&fuzz_schema())
        .unwrap_or_else(|e| panic!("the fuzz schema has no migrations: {e}"));
    let corpus = fuzz::spec_corpus(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/spec"));
    let writes: Vec<String> = FUZZ_LOAD.iter().map(ToString::to_string).collect();
    let fx = reference(&Case::of_text(
        fuzz_schema(),
        String::new(),
        writes.clone(),
        Vec::new(),
    ));
    let compared = AtomicUsize::new(0);
    let step = if profile::every_case() { 1 } else { 2 };
    let before = plans_checked();
    process(&mut Sim::new(0, Config::default()), |rt| {
        let db = Database::open_in(rt, "fuzzed.adt", &Log::new(log), &creating())
            .unwrap_or_else(|e| panic!("the engine does not open the fuzz schema: {e:?}"));
        write(&db, &writes);
        for seed in (0..profile::deep(FUZZ_SEEDS)).step_by(step) {
            let c = fuzz::case(seed, &corpus);
            if c.kind != Kind::Adhoc {
                continue;
            }
            let want = fx.checks(&c.text).then(|| reference_eval(&fx, &c.text));
            compared.fetch_add(want.iter().len(), Ordering::Relaxed);
            for rw in [Rewrites::ALL, Rewrites::NONE] {
                let at = plans_checked();
                let mut t = db
                    .begin(&TxnOptions::default())
                    .unwrap_or_else(|e| panic!("no transaction begins: {e}"));
                let got = with_rewrites(rw, || {
                    answered(t.query_text(&c.text, &[], &TxnCallOptions::default()))
                });
                t.rollback()
                    .unwrap_or_else(|e| panic!("seed {seed}: the rollback fails: {e}"));
                let refused = plans_checked().get(PlanCheck::Refused) - at.get(PlanCheck::Refused);
                assert_eq!(0, refused, "seed {seed}, {rw:?}:\n{}", c.text);
                if let Some(want) = &want {
                    assert!(
                        got.agrees(want, 0.0),
                        "seed {seed}, {rw:?}: the engine gives {got:?}, the reference {want:?}:\n{}",
                        c.text
                    );
                }
            }
        }
        close(db);
    });
    let after = plans_checked();
    let ran = |c: PlanCheck| after.get(c) - before.get(c);
    profile::assert_reached(
        "plans of fuzzed statements",
        ran(PlanCheck::Plans) as usize,
        profile::deep(3500) as usize / step,
    );
    let compared = compared.into_inner();
    profile::assert_reached(
        "answers compared with the reference",
        compared,
        profile::deep(50) as usize,
    );
    let unreached: Vec<PlanCheck> = FUZZ_REACHED.into_iter().filter(|c| ran(*c) == 0).collect();
    assert_eq!(
        Vec::<PlanCheck>::new(),
        unreached,
        "the checks no plan of a fuzzed statement ran"
    );
}

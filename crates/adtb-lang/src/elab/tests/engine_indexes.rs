use super::*;
use crate::check::{checked_as, judge_schema};
use crate::limit::{Pass, Spend, charge, charged_by};
use adtb_testkit::profile::every_case;

/// Texts with indexes over fields of a sum, of a reference and of an expression, and with none.
const TEXTS: [&str; 4] = [
    "",
    "type Mark { id: I64, at: I64 } = Low | High { by: Text }
relation marks : Mark
  key id
  index (at)
  index (by) in High",
    "type Seen = { id: Key seen, of: Key users, n: I64 }
relation seen : Seen
  key id generate sequence
  unique (of, n)
  index (n + 1)",
    "constraint named = from u in users where u.name == \"\" select u",
];

fn walked(schema: &Schema, engine: EngineIndexes) -> Vec<FileRef> {
    let mut refs = Vec::new();
    bodies(schema, Some(&mut refs), Judged::Here, engine, None);
    refs
}

/// Leaving the engine's own indexes out of the names of a schema's bodies changes no name of
/// another file and nothing the text is charged, whether its allowance suffices or runs out.
#[test]
fn the_names_of_bodies_and_their_charge_are_those_of_a_walk_of_the_engines_indexes_too() {
    let mut ran_out = [0; 2];
    for text in TEXTS {
        let schema = schema(text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
        let whole = walked(&schema, EngineIndexes::Checked);
        let engines = whole.iter().filter(|r| r.file.is_engine()).count();
        assert!(engines > 0, "the engine's indexes name objects");
        let others: Vec<FileRef> = (whole.into_iter())
            .filter(|r| !r.file.is_engine())
            .collect();
        assert_eq!(others, schema_refs(&schema), "{text}");

        let whole = charged_by(|| drop(walked(&schema, EngineIndexes::Checked)));
        assert_eq!(whole, charged_by(|| drop(schema_refs(&schema))), "{text}");
        for allowed in (0..=whole + whole / 16).step_by(whole / 16) {
            let left = |engine| {
                let _spend = Spend::of(allowed);
                let refs: Vec<FileRef> = (walked(&schema, engine).into_iter())
                    .filter(|r| !r.file.is_engine())
                    .collect();
                (refs, charge(Pass::Check, 0).is_ok())
            };
            let checked = left(EngineIndexes::Checked);
            ran_out[usize::from(checked.1)] += 1;
            assert_eq!(checked, left(EngineIndexes::Charged), "{text} at {allowed}");
        }
    }
    assert!(ran_out[0] >= 32 && ran_out[1] >= 4, "{ran_out:?}");
}

/// Texts refused where a body, a unique or index, a call and what a body reads are judged, each
/// with its reason.
const REFUSED: [(&str, &str); 4] = [
    (
        "constraint calm = from c in sys::calls select c",
        "a constraint must not read a volatile relation",
    ),
    ("fn f (n: I64) -> Text = n", "expected Text, found I64"),
    (
        "type R = { id: I64, n: I64 }\nrelation rs : R\n  key id\n  index (n)\n  index (n)",
        "`rs` declares `index (n)` and `index (n)`, which are one",
    ),
    (
        "fn f (n: I64) -> I64 = f(n)",
        "function `f` calls itself; recursion is written with `fix`",
    ),
];

/// Judging a schema gives the errors and the charge that checking it whole gives, at allowances up
/// to past what the text charges: every one under the deep profile, else every seventh.
#[test]
fn a_judged_schema_fails_and_is_charged_as_one_checked_with_the_engines_indexes() {
    let step = if every_case() { 1 } else { 7 };
    let mut ran_out = BTreeMap::<Option<String>, usize>::new();
    for (text, refused) in
        (TEXTS.map(|t| (t, None)).into_iter()).chain(REFUSED.map(|(t, why)| (t, Some(why))))
    {
        let schema = schema(text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
        for judged in [Judged::Here, Judged::ByMigration] {
            let whole = || checked_as(&*schema, judged).map(drop);
            let judge = || judge_schema(&schema, judged);
            if judged == Judged::Here {
                let found = whole().err().unwrap_or_default();
                let found: Vec<&str> = found.iter().map(|d| &*d.diag.message).collect();
                assert_eq!(Vec::from_iter(refused), found, "{text}");
            }
            let charged = charged_by(|| drop(whole()));
            assert_eq!(charged, charged_by(|| drop(judge())), "{text}, {judged:?}");
            for allowed in (0..=charged + 8).step_by(step) {
                let left = |check: &dyn Fn() -> Result<(), Vec<FileDiag>>| {
                    let _spend = Spend::of(allowed);
                    let found = check();
                    (found, charge(Pass::Check, 0).err().map(|s| s.to_string()))
                };
                let checked = left(&whole);
                assert_eq!(checked, left(&judge), "{text}, {judged:?} at {allowed}");
                *ran_out.entry(checked.1).or_default() += 1;
            }
        }
    }
    assert_eq!(3, ran_out.len(), "{ran_out:?}");
    assert!(ran_out.values().all(|&n| n >= 16), "{ran_out:?}");
}

use super::*;
use crate::limit::{Pass, Spend, charge, charged_by};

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
    bodies(schema, Some(&mut refs), Judged::Here, engine);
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

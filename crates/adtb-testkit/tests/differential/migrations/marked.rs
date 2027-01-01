//! Reverts of migrations that deprecate and enable a rule, after later migrations.

use std::collections::BTreeSet;

use adtb_lang::evolve::Source;
use adtb_lang::ids::CatConstraintId;
use adtb_testkit::profile::count;
use adtb_testkit::schemas::{self, Kind, Migration};

use super::{applied, corpus, replayed};

/// Cases per default run, times [`adtb_testkit::profile::DEEP`] under the profile `deep`.
const CASES: u64 = 6;

/// Returns what the operators `ops` make of `source`, or each reason they are refused for.
fn migrated(source: &Source, ops: &str) -> Result<Source, String> {
    let done = applied(source, &format!("module app\n{ops}"));
    (done.unwrap_or_else(|f| panic!("{f:?}")))
        .map_err(|r| r.operators.iter().map(|d| &*d.message).collect())
}

fn deprecated(source: &Source) -> BTreeSet<CatConstraintId> {
    source.schema().expect("it builds").deprecated()
}

#[test]
fn a_revert_of_a_mark_gives_it_back_or_names_the_rule_that_is_gone() {
    let mut reached = BTreeSet::new();
    for seed in 0..count(CASES) {
        let case = schemas::case(seed, 0);
        let first = corpus::migration(&case.decls()).expect("it checks");
        let base = replayed(&[first]).expect("it replays");
        let drawn: Vec<_> = (0..4)
            .filter_map(|k| {
                let m = case.migration(seed << 8 | k, (Kind::Split, false, None), 4)?;
                Some(m.text().replacen("module app\n", "", 1))
            })
            .collect();
        for op in case.marks(seed).iter().flat_map(Migration::ops) {
            let marked = migrated(&base, op.text()).expect("it applies");
            let enable = op.text().replace("deprecate", "enable");
            let enabled = migrated(&marked, &enable).expect("it applies");
            let id = *deprecated(&marked).first().expect("it marks a rule");
            let drop = op.text().replace("deprecate", "drop");
            for (before, source, op) in [(&base, &marked, op.text()), (&marked, &enabled, &enable)]
            {
                for text in drawn.iter().chain([&drop]) {
                    let Ok(s) = migrated(source, text) else {
                        continue;
                    };
                    let schema = s.schema().expect("it builds");
                    let ids = schema.ids();
                    let held = ids.rule_of(id).is_some() || ids.denial_of(id).is_some();
                    let word = ["constraint", "unique"][usize::from(op.contains(" unique "))];
                    let gone =
                        format!("the inverse of `{op}` names a {word} a later migration dropped");
                    let want = held.then(|| deprecated(before)).ok_or(gone);
                    let got = migrated(&s, &format!("revert {:04}", source.version()));
                    assert_eq!(got.map(|s| deprecated(&s)), want, "{op}, then {text}");
                    reached.insert((*text == drop, held));
                }
            }
        }
    }
    // Of a dropped rule and of a split one: whether the rule is held.
    let every = [(true, false), (false, false), (false, true)];
    assert_eq!(reached, every.into());
}

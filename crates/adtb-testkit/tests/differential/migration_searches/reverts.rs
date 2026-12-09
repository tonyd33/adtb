//! The revert law over generated migrations, applied by the checker with no engine: a revert
//! right after an exact migration, or one whose other operators are exact and whose `drop field`
//! has a fill, restores the declarations, write states and grants before it, a revert of that
//! revert gives back the declarations after it, and a revert of that the declarations before it
//! again.

use std::collections::BTreeMap;

use adtb_lang::evolve::Source;
use adtb_testkit::schemas::{self, Kind, Migration};
use adtb_testkit::{corpus, profile};

use super::super::migrations::earlier::unfilled;
use super::super::migrations::unrestored;
use super::super::seeds_of;
use super::structural::applied;

/// The operators of the catalog this search judges no revert of, each by the
/// `catalog::Operator` constructor that logs it: `script`, `revert` and `adopt tzdb` have no
/// inverse a revert applies, and the generator installs no package. It draws a `rekey` only of a
/// relation keyed by a generated `id`, with a `drop field` of that `id` beside it, whose values
/// no fill can give back.
const UNJUDGED: [&str; 6] = [
    "Script",
    "Revert",
    "AdoptTzdb",
    "Install",
    "Uninstall",
    "Rekey",
];

/// How many seeds each kind may draw for each time its floor asks it.
const TRIES: usize = 8;

/// How many migrations a seed's walk commits, each drawn of a kind it then judges again.
const STEPS: u64 = 4;

/// The kinds a walk commits, the one at the seed plus the step: each adds what a kind of another
/// operator acts on.
const PREPARE: [Kind; 6] = [
    Kind::DefineFn,
    Kind::DefineAggregate,
    Kind::Store,
    Kind::Grant,
    Kind::Deprecate,
    Kind::Disable,
];

/// Returns `source` after `text`, a revert, with a fill of each field it asks one for of those
/// `fills` gives a literal of by its path, and whether it took one; or why it is refused.
fn filled(source: &Source, text: &str, fills: &[(&str, &str)]) -> Result<(Source, bool), String> {
    let mut given = String::new();
    loop {
        let full = format!("{text}{given}");
        let why = match applied(source, &full)? {
            Ok(got) => return Ok((got, !given.is_empty())),
            Err(why) => why,
        };
        let fill = (why.iter().find_map(|d| unfilled(d)))
            .and_then(|(path, key)| {
                let (_, lit) = fills.iter().find(|(p, _)| *p == path)?;
                Some(format!("  fill {key} = {lit}\n"))
            })
            .filter(|f| !given.contains(f.as_str()));
        match fill {
            Some(f) => given.push_str(&f),
            None => return Err(format!("`{full}` is refused: {why:?}")),
        }
    }
}

/// Returns why the revert law fails for migration `m` over `source`: it is refused, or one of
/// three reverts in turn, each of the migration before it, is refused or leaves the source
/// before that migration [`unrestored`]. A revert gives each field it adds back the literal `m`
/// holds for it when it asks for a fill. Returns whether a revert took a fill.
fn reverted(source: &Source, m: &Migration) -> Result<bool, String> {
    let (mut held, mut text) = (vec![source.clone()], m.text());
    let fills: Vec<(&str, &str)> = (m.ops().iter())
        .filter(|o| o.kind() == Kind::DropField)
        .filter_map(|o| Some((o.text().strip_prefix("drop field ")?, o.fill()?)))
        .collect();
    let mut took = false;
    for k in 0..4 {
        let (got, fill) = filled(&held[k], &text, &fills)?;
        took |= fill;
        if let [.., was, mid] = &held[..] {
            let lost = unrestored(was, mid, &got);
            if !lost.is_empty() {
                return Err(format!("`{text}` leaves:\n{}", lost.join("\n")));
            }
        }
        text = format!("module app\nrevert {:04}\n", got.version());
        held.push(got);
    }
    Ok(took)
}

/// Returns each operator the catalog logs, but those [`UNJUDGED`] lists, that `hits` holds no
/// kind of reverted `wanted` times, a move up or down logged as `MoveField`.
fn missing(hits: &BTreeMap<Kind, usize>, wanted: usize) -> Vec<&'static str> {
    let (.., ctors) = (adtb_lang::ids::TYPES.iter())
        .find(|(m, t, ..)| *m == "catalog" && *t == "Operator")
        .expect("the catalog declares `Operator`");
    let logged = |k: &Kind| format!("{k:?}").replace("Up", "").replace("Down", "");
    let met = |c: &str| hits.iter().any(|(k, &n)| n >= wanted && logged(k) == c);
    (ctors.iter())
        .map(|&(c, _)| c)
        .filter(|c| !UNJUDGED.contains(c) && !met(c))
        .collect()
}

/// Walk the case of `seed`, judging the revert law over each migration of a kind `hits` holds
/// fewer than `wanted` of, counting it there, a `drop field` only when a revert of it took a
/// fill. Returns the first failure.
fn walked(seed: u64, wanted: usize, hits: &mut BTreeMap<Kind, usize>) -> Result<(), String> {
    let mut case = schemas::case(seed, 0);
    let first = corpus::migration(&case.decls())?;
    let mut source = applied(&Source::default(), &first)?.map_err(|w| format!("refused: {w:?}"))?;
    for step in 0..STEPS {
        let mut next = None;
        for kind in Kind::ALL {
            let Some(m) = case.migration(seed + step, (kind, false, None), source.version() + 1)
            else {
                continue;
            };
            if hits.get(&kind) < Some(&wanted) && (m.exact() || m.revertible()) {
                let took =
                    reverted(&source, &m).map_err(|e| format!("{kind:?}: {e}\n{}", m.text()))?;
                if took || kind != Kind::DropField {
                    *hits.entry(kind).or_default() += 1;
                }
            }
            if kind == PREPARE[((seed + step) % PREPARE.len() as u64) as usize] {
                next = Some(m);
            }
        }
        let Some(m) = next else { break };
        source = applied(&source, &m.text())?.map_err(|w| format!("refused: {w:?}"))?;
        case = m.applied(seed, 0);
    }
    Ok(())
}

#[test]
fn a_revert_right_after_a_migration_of_each_kind_restores_the_source_before_it() {
    let wanted = profile::count(1) as usize;
    let mut hits = BTreeMap::new();
    let mut failures = Vec::new();
    for seed in (seeds_of(1).start..).take(wanted * TRIES) {
        if missing(&hits, wanted).is_empty() {
            break;
        }
        if let Err(e) = walked(seed, wanted, &mut hits) {
            failures.push(format!("seed {seed}: {e}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n----\n"));
    let missed = missing(&hits, wanted);
    assert!(
        missed.is_empty(),
        "operators no migration reverted {wanted} times: {missed:?}, of {hits:?}"
    );
}

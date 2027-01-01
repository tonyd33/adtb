//! The revert law over generated migrations, applied by the checker with no engine: a revert
//! right after an exact migration, or one whose other operators are exact and whose `drop field`
//! has a fill, restores the declarations, write states and grants before it, a revert of that
//! revert gives back the declarations after it, and a revert of that the declarations before it
//! again. A revert of a constructor's add or remove after a later migration leaves the source
//! that later migration leaves applied with no revert before it.

use std::collections::{BTreeMap, BTreeSet};

use adtb_lang::evolve::Source;
use adtb_testkit::schemas::{self, Kind, Migration};
use adtb_testkit::{corpus, profile};

use super::super::migrations::earlier::unfilled;
use super::super::migrations::{diff, lines, unrestored};
use super::super::seeds_of;
use super::structural::applied;

/// The operators of the catalog this search judges no revert of, each by the
/// `catalog::Operator` constructor that logs it: `script`, `revert` and `adopt tzdb` have no
/// inverse a revert applies, and the generator installs no package. It draws a `rekey` only of a
/// relation keyed by a generated `id`, with a `drop field` of that `id` beside it, whose values
/// no fill can give back. The search of generated migrations over an engine judges the revert of a
/// mark of a rule.
const UNJUDGED: [&str; 8] = [
    "Script",
    "Revert",
    "AdoptTzdb",
    "Install",
    "Uninstall",
    "Rekey",
    "DeprecateRule",
    "EnableRule",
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

/// The kinds of a migration a revert after a later one undoes.
const UNDONE: [Kind; 2] = [Kind::AddConstructor, Kind::RemoveConstructor];

/// The kinds of the later migration: a rename, an add and a remove of a constructor, and a
/// `disable` narrowing the constructors a write may name.
const LATER: [Kind; 4] = [
    Kind::RenameConstructor,
    Kind::AddConstructor,
    Kind::RemoveConstructor,
    Kind::Disable,
];

/// Returns the text of each check declaration of `s`.
fn checks(s: &Source) -> BTreeSet<&str> {
    (s.decls().iter())
        .map(|d| d.text.trim())
        .filter(|t| t.starts_with("check "))
        .collect()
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
fn walked(
    seed: u64,
    wanted: usize,
    hits: &mut BTreeMap<Kind, usize>,
    narrowed: &mut usize,
) -> Result<(), String> {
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
            let short = hits.get(&kind) < Some(&wanted)
                || kind == Kind::RemoveConstructor && *narrowed == 0;
            if short && (m.exact() || m.revertible()) {
                let took =
                    reverted(&source, &m).map_err(|e| format!("{kind:?}: {e}\n{}", m.text()))?;
                if took || kind != Kind::DropField {
                    *hits.entry(kind).or_default() += 1;
                }
                if kind == Kind::RemoveConstructor
                    && let Ok(Ok(after)) = applied(&source, &m.text())
                    && checks(&source) != checks(&after)
                    && checks(&source).len() == checks(&after).len()
                {
                    *narrowed += 1;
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
    let mut narrowed = 0;
    let mut failures = Vec::new();
    for seed in (seeds_of(1).start..).take(wanted * TRIES) {
        if missing(&hits, wanted).is_empty() && narrowed > 0 {
            break;
        }
        if let Err(e) = walked(seed, wanted, &mut hits, &mut narrowed) {
            failures.push(format!("seed {seed}: {e}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n----\n"));
    let missed = missing(&hits, wanted);
    assert!(
        missed.is_empty(),
        "operators no migration reverted {wanted} times: {missed:?}, of {hits:?}"
    );
    profile::assert_reached(
        "a revert of a remove constructor that narrowed a check",
        narrowed,
        1,
    );
}

/// How a revert of a migration after a later one is judged.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Commuted {
    /// It leaves what the later migration alone leaves.
    Judged,
    /// The later migration names what the reverted one added, so it does not apply alone.
    Dependent,
    /// The revert is refused for an object of its inverse a later migration dropped or renamed
    /// apart.
    Refused,
}

/// The refusals of a revert the specification states for a later migration: an inverse naming
/// an object it dropped, or a name it renamed apart.
const LATER_REFUSALS: [&str; 2] = ["a later migration dropped", "renamed apart"];

/// Returns how a revert of `undone`, a migration over `source`, after `later`, drawn over the
/// source after it, commutes with `later`, or why it fails to: the revert is refused for
/// another reason, or leaves other declarations, write states or grants than `later` applied to
/// `source`.
fn commuted(source: &Source, undone: &Migration, later: &str) -> Result<Commuted, String> {
    let mid = applied(source, &undone.text())?.map_err(|w| format!("refused: {w:?}"))?;
    let Ok(alone) = applied(source, later)? else {
        return Ok(Commuted::Dependent);
    };
    let after = applied(&mid, later)?.map_err(|w| format!("`{later}` is refused: {w:?}"))?;
    let revert = format!("module app\nrevert {:04}\n", mid.version());
    let got = match applied(&after, &revert)? {
        Ok(got) => got,
        Err(w) if (w.iter()).all(|m| LATER_REFUSALS.iter().any(|r| m.contains(r))) => {
            return Ok(Commuted::Refused);
        }
        Err(w) => return Err(format!("`{later}` then `{revert}` is refused: {w:?}")),
    };
    let (want, got) = (lines(&alone), lines(&got));
    match want == got {
        true => Ok(Commuted::Judged),
        false => Err(format!(
            "`{later}` then `{revert}` leaves:\n{}",
            diff(&want, &got)
        )),
    }
}

/// Returns the type of each record of `source`.
fn records(source: &Source) -> Vec<String> {
    (source.decls().iter())
        .filter_map(|d| d.text.trim().strip_prefix("type ")?.split_once(" = {"))
        .map(|(t, _)| t.trim().to_owned())
        .collect()
}

/// Returns why a revert of an `add constructor` over `source` widening record `t` to a sum with
/// a constructor of its fields but the key, after a rename of `t`'s first constructor, is not
/// refused naming the rename as a dependant, or the rename over `source` is not refused naming
/// the record. Returns `Ok(false)` when the widening is refused.
fn held_back(source: &Source, t: &str) -> Result<bool, String> {
    let rename = format!("module app\nrename constructor {t}.{t} to {t}R\n");
    let decls = source.decls();
    let key: Vec<&str> = (decls.iter())
        .find_map(|d| {
            d.text
                .split_once(&format!(": {t}\n"))?
                .1
                .trim()
                .strip_prefix("key ")
        })
        .and_then(|k| k.lines().next())
        .map_or(vec![], |k| {
            let k = k.split(" generate").next().unwrap_or(k);
            k.trim_matches(['(', ')', ' ']).split(", ").collect()
        });
    let fields: Vec<&str> = (decls.iter())
        .find_map(|d| {
            d.text
                .trim()
                .strip_prefix(&format!("type {t} = {{"))?
                .split_once('}')
        })
        .map_or(vec![], |(f, _)| f.split(',').map(str::trim).collect())
        .into_iter()
        .filter(|f| {
            f.split_once(':')
                .is_some_and(|(n, _)| !key.contains(&n.trim()))
        })
        .collect();
    let widen = format!(
        "module app\nadd constructor {t}.{t}W {{ {} }}\n",
        fields.join(", ")
    );
    let Ok(mid) = applied(source, &widen)? else {
        return Ok(false);
    };
    let want = vec![format!(
        "`{t}` is a record, whose one constructor takes its name"
    )];
    match applied(source, &rename)? {
        Err(w) if w == want => {}
        got => {
            return Err(format!(
                "`{rename}` over the record gives {:?}",
                got.map(|_| ())
            ));
        }
    }
    let after = applied(&mid, &rename)?.map_err(|w| format!("`{rename}` is refused: {w:?}"))?;
    let revert = format!("module app\nrevert {:04}\n", mid.version());
    let want = vec![format!(
        "`revert {:04}` is refused while migration {:04} depends on it: it names constructor \
         `app::{t}.{t}`",
        mid.version(),
        after.version()
    )];
    match applied(&after, &revert)? {
        Err(w) if w == want => Ok(true),
        got => Err(format!(
            "`{revert}` after `{rename}` gives {:?}",
            got.map(|_| ())
        )),
    }
}

/// Walk the case of `seed` as [`walked`] does, judging at each step a revert of a migration of
/// each kind of [`UNDONE`] after one of each kind of [`LATER`], each pair `hits` holds fewer
/// than `wanted` of, counting it there, and each revert refused for a later migration in
/// `refused`, and a revert of a widening of each record after a rename of its constructor in
/// `renamed`. Each migration holds its kind's operator and those it needs alone, so the two
/// change no object in common. Returns the first failure.
fn walked_later(
    seed: u64,
    wanted: usize,
    hits: &mut BTreeMap<(Kind, Kind), usize>,
    refused: &mut usize,
    renamed: &mut usize,
) -> Result<(), String> {
    let mut case = schemas::case(seed, 0);
    let first = corpus::migration(&case.decls())?;
    let mut source = applied(&Source::default(), &first)?.map_err(|w| format!("refused: {w:?}"))?;
    for step in 0..STEPS {
        let mut next = None;
        for t in records(&source) {
            if held_back(&source, &t)? {
                *renamed += 1;
            }
        }
        for kind in UNDONE {
            let v = source.version() + 1;
            let drawn = case.migration(seed + step, (kind, false, None), v);
            let Some(m) = drawn.and_then(|m| m.prefix(1)) else {
                continue;
            };
            if !m.exact() {
                continue;
            }
            let over = m.applied(seed, 0);
            for later in LATER {
                if hits.get(&(kind, later)) >= Some(&wanted) {
                    continue;
                }
                let drawn = over.migration(seed + step, (later, false, None), v + 1);
                let Some(l) = drawn.and_then(|l| l.prefix(1)) else {
                    continue;
                };
                let judged = commuted(&source, &m, &l.text())
                    .map_err(|e| format!("{kind:?} then {later:?}: {e}\n{}", m.text()))?;
                match judged {
                    Commuted::Judged => *hits.entry((kind, later)).or_default() += 1,
                    Commuted::Refused => *refused += 1,
                    Commuted::Dependent => {}
                }
            }
        }
        for kind in Kind::ALL {
            if kind == PREPARE[((seed + step) % PREPARE.len() as u64) as usize] {
                next = case.migration(seed + step, (kind, false, None), source.version() + 1);
            }
        }
        let Some(m) = next else { break };
        source = applied(&source, &m.text())?.map_err(|w| format!("refused: {w:?}"))?;
        case = m.applied(seed, 0);
    }
    Ok(())
}

#[test]
fn a_revert_of_a_constructor_change_after_a_later_one_leaves_the_later_one_alone_applied() {
    let wanted = profile::count(1) as usize;
    let pairs = || UNDONE.into_iter().flat_map(|u| LATER.map(|l| (u, l)));
    let short = |hits: &BTreeMap<(Kind, Kind), usize>| -> Vec<(Kind, Kind)> {
        pairs().filter(|p| hits.get(p) < Some(&wanted)).collect()
    };
    let (mut hits, mut refused, mut renamed) = (BTreeMap::new(), 0, 0);
    let mut failures = Vec::new();
    for seed in (seeds_of(1).start..).take(wanted * TRIES * 4) {
        if short(&hits).is_empty() && renamed > 0 {
            break;
        }
        if let Err(e) = walked_later(seed, wanted, &mut hits, &mut refused, &mut renamed) {
            failures.push(format!("seed {seed}: {e}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n----\n"));
    let missed = short(&hits);
    assert!(
        missed.is_empty(),
        "pairs no revert judged {wanted} times: {missed:?}, of {hits:?}, {refused} refused for a \
         later migration"
    );
    profile::assert_reached(
        "a revert of a widening of a record after a rename of its constructor",
        renamed,
        1,
    );
}

//! The size stage: the tokens of each Rust source of the workspace, as rust-code-analysis counts
//! its Halstead length, held to a limit per file and to a production and a test budget per member.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

use crate::ratchet::{self, Counts};
use crate::step::say;
use crate::workspace::Workspace;

mod blank;
mod reach;
#[cfg(test)]
mod tests;
mod tool;

use reach::Kind;
use tool::Measured;

pub(crate) const STEP: &str = "size";

/// The most tokens a source may hold without an entry in the row `OVER`.
const TOKEN_LIMIT: u64 = 10_000;

const TOOL: &str = "rust-code-analysis-cli";

/// The budget: each member's production and test tokens, each source over the limit, and each
/// source's bytes under nodes the tool cannot parse.
const PATH: &str = "lint/size.toml";

/// The row of `PATH` holding the tokens of each source over the limit.
const OVER: &str = "over";

/// The row of `PATH` holding each source's bytes under nodes the tool cannot parse.
const UNPARSED: &str = "unparsed";

/// The row of `PATH` holding, for each site the stage cannot resolve, how many its source holds.
const UNRESOLVED: &str = "unresolved";

const HEADER: &str = "\
# The size stage of `cargo xtask check` counts the tokens of each Rust source git tracks, and of
# each one a module tree reaches, as rust-code-analysis-cli counts its Halstead length, operators
# and operands. [prod] and [test] hold each member's budget for its production and its test
# code, code under a cfg that implies test or the feature testing counting as test code: the
# stage fails when a member holds more. [over] holds each source past 10000 tokens:
# the stage fails on a source past 10000 that holds more than its entry. [unparsed] holds each
# source's bytes under nodes the tool cannot parse, whose tokens may go uncounted: the stage fails
# when a source has more (none without an entry) and when it has fewer. [unresolved] holds each
# site the stage cannot resolve, a non-literal include!, a #[path] under cfg_attr, a use of include
# or macro tokens that may declare a module or read a file, with how many its source holds: the
# stage fails when the tree holds more or fewer. Entries only fall: `cargo
# xtask size --against REV` fails when an entry is above the one this file holds at REV, so a rise
# is a maintainer's act on main. `cargo xtask size --counts` prints this file for the tree.
";

/// Fail when a member holds more production or test tokens than its budget in `lint/size.toml`,
/// when a source past the token limit holds more than its entry, when a source's bytes under nodes
/// the tool cannot parse differ from its entry, when a module or `include!` names a file outside
/// its member or a file that is no Rust source, when a production source no longer parses with its
/// code compiled only for tests blanked, or when the count of a site the stage cannot resolve
/// differs from its entry. With `against`, also
/// fail on an entry above the one `lint/size.toml` holds at that revision. With `counts`, print
/// the budget for the tree instead.
pub(crate) fn run(
    workspace: &Workspace,
    against: Option<&str>,
    counts: bool,
) -> Result<(), String> {
    let problems = problems(workspace, against, counts)?;
    for problem in &problems {
        say(problem)?;
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!("{STEP} failed: {} problems", problems.len()))
    }
}

/// Returns a line for each problem `run` names. With `counts`, print the budget for the tree and
/// return only the sources the stage cannot follow.
fn problems(
    workspace: &Workspace,
    against: Option<&str>,
    counts: bool,
) -> Result<Vec<String>, String> {
    let root = &workspace.root;
    let (found, mut problems) = found(workspace)?;
    if counts {
        std::io::stdout()
            .lock()
            .write_all(ratchet::render(HEADER, &found).as_bytes())
            .map_err(|e| format!("{STEP}: writing to standard output: {e}"))?;
        return Ok(problems);
    }
    let text = std::fs::read_to_string(root.join(PATH))
        .map_err(|e| format!("{STEP}: reading {PATH}: {e}"))?;
    let listed = ratchet::parse(&text).map_err(|e| format!("{PATH}: {e}"))?;
    problems.extend(budget(&found, &listed));
    if let Some(revision) = against {
        match ratchet::at(STEP, root, revision, PATH)? {
            Some(base) => problems.extend(
                ratchet::rises(&listed, &base, PATH, revision)
                    .into_iter()
                    .map(|(_, line)| line),
            ),
            None => say(format_args!(
                "{STEP}: {revision} has no {PATH}, so the budget starts here"
            ))?,
        }
    }
    Ok(problems)
}

/// Returns the budget the tree holds and a line for each source the stage cannot follow.
fn found(workspace: &Workspace) -> Result<(Counts, Vec<String>), String> {
    let root = &workspace.root;
    let sources = reach::sources(workspace)?;
    let names: BTreeSet<String> = sources.files.keys().cloned().collect();
    let measured = tool::measure(root, &names)?;
    let scratch = workspace
        .target
        .join(STEP)
        .join(format!("blanked-{}", std::process::id()));
    let blanked = sources
        .files
        .iter()
        .filter_map(|(file, source)| Some((file.as_str(), source.blanked.as_deref()?)));
    let prod = tool::measure_texts(root, &scratch, blanked)?;
    let mut found = tally(&sources.files, &measured, &prod)?;
    found.insert(UNRESOLVED.to_owned(), sources.sites);
    Ok((found, sources.problems))
}

/// Returns the budget the tree holds. `prod` holds the production tokens of each production source
/// that holds code compiled only for tests, whose other tokens count as test code.
fn tally(
    sources: &BTreeMap<String, reach::Source>,
    measured: &BTreeMap<String, Measured>,
    prod: &BTreeMap<String, u64>,
) -> Result<Counts, String> {
    let mut counts = Counts::new();
    for (file, source) in sources {
        let Some(m) = measured.get(file) else {
            continue;
        };
        let test = match prod.get(file) {
            Some(&prod) => m.tokens.checked_sub(prod).ok_or_else(|| {
                format!(
                    "{STEP}: {file} has {} tokens, fewer than the {prod} left with its code compiled only for tests blanked",
                    m.tokens
                )
            })?,
            None => 0,
        };
        let row = counts.entry(source.kind.row().to_owned()).or_default();
        *row.entry(source.member.clone()).or_default() += m.tokens - test;
        if test > 0 {
            let row = counts.entry(Kind::Test.row().to_owned()).or_default();
            *row.entry(source.member.clone()).or_default() += test;
        }
        if m.tokens > TOKEN_LIMIT {
            counts
                .entry(OVER.to_owned())
                .or_default()
                .insert(file.clone(), m.tokens);
        }
        if m.unparsed > 0 {
            counts
                .entry(UNPARSED.to_owned())
                .or_default()
                .insert(file.clone(), m.unparsed);
        }
    }
    Ok(counts)
}

/// Returns a line for each member holding more tokens than its budget, each source past the limit
/// holding more than its entry, each source whose bytes under unparsed nodes differ from its
/// entry, each entry naming nothing measured and each row `PATH` does not know.
fn budget(found: &Counts, listed: &Counts) -> Vec<String> {
    let empty = BTreeMap::new();
    let rows = [
        Kind::Prod.row(),
        Kind::Test.row(),
        OVER,
        UNPARSED,
        UNRESOLVED,
    ];
    let mut problems: Vec<String> = listed
        .keys()
        .filter(|row| !rows.contains(&row.as_str()))
        .map(|row| format!("{PATH}: [{row}] is no row of the size budget"))
        .collect();
    for row in [Kind::Prod.row(), Kind::Test.row()] {
        let members = found.get(row).unwrap_or(&empty);
        let budgets = listed.get(row).unwrap_or(&empty);
        for name in members
            .keys()
            .chain(budgets.keys())
            .collect::<BTreeSet<_>>()
        {
            let have = members.get(name).copied().unwrap_or(0);
            let want = budgets.get(name).copied().unwrap_or(0);
            if have > want {
                problems.push(format!(
                    "{name} has {have} {row} tokens, budget {want}: remove code, do not raise the budget"
                ));
            } else if !members.contains_key(name) {
                problems.push(format!(
                    "{name} has no {row} sources, budget {want}: delete the entry"
                ));
            }
        }
    }
    let over = found.get(OVER).unwrap_or(&empty);
    let known = listed.get(OVER).unwrap_or(&empty);
    for file in over.keys().chain(known.keys()).collect::<BTreeSet<_>>() {
        let have = over.get(file).copied().unwrap_or(0);
        match known.get(file).copied() {
            None => problems.push(format!(
                "{file} has {have} tokens, over {TOKEN_LIMIT}: split it"
            )),
            Some(want) if have > want => problems.push(format!(
                "{file} has {have} tokens, over {TOKEN_LIMIT} and its entry {want}: split it, do not raise the entry"
            )),
            Some(want) if have == 0 => problems.push(format!(
                "{file} is within {TOKEN_LIMIT} tokens, entry {want}: delete the entry"
            )),
            Some(_) => {}
        }
    }
    let unparsed = found.get(UNPARSED).unwrap_or(&empty);
    let known = listed.get(UNPARSED).unwrap_or(&empty);
    for file in unparsed.keys().chain(known.keys()).collect::<BTreeSet<_>>() {
        let have = unparsed.get(file).copied().unwrap_or(0);
        let want = known.get(file).copied().unwrap_or(0);
        if have > want {
            problems.push(format!(
                "{file} has {have} bytes under nodes {TOOL} cannot parse, known {want}: their tokens may go uncounted, write syntax it parses"
            ));
        } else if have < want {
            let fix = if have == 0 {
                "delete the entry".to_owned()
            } else {
                format!("lower the entry to {have}")
            };
            problems.push(format!(
                "{file} has {have} bytes under nodes {TOOL} cannot parse, known {want}: stale, {fix}"
            ));
        }
    }
    problems.extend(unresolved(found, listed));
    problems
}

/// Returns a line for each site the stage cannot resolve whose count differs from its entry.
fn unresolved(found: &Counts, listed: &Counts) -> Vec<String> {
    let empty = BTreeMap::new();
    let sites = found.get(UNRESOLVED).unwrap_or(&empty);
    let known = listed.get(UNRESOLVED).unwrap_or(&empty);
    let mut problems = Vec::new();
    for site in sites.keys().chain(known.keys()).collect::<BTreeSet<_>>() {
        let have = sites.get(site).copied().unwrap_or(0);
        let want = known.get(site).copied().unwrap_or(0);
        if have > want {
            problems.push(format!(
                "{site}: {have} sites the size stage cannot resolve, known {want}: give include! and #[path] a string literal, outside a cfg_attr, and write mod and include outside macro tokens"
            ));
        } else if have < want {
            let fix = if have == 0 {
                "delete the entry".to_owned()
            } else {
                format!("lower the entry to {have}")
            };
            problems.push(format!(
                "{site}: {have} sites the size stage cannot resolve, known {want}: stale, {fix}"
            ));
        }
    }
    problems
}

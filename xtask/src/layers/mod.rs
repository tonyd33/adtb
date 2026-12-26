//! The layers stage: each shipped crate's top-level modules in a declared order, a reference from
//! a module to one above it counted per pair, and the test-support crates a shipped crate depends
//! on.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::ratchet::{self, Counts};
use crate::step::say;
use crate::workspace::Workspace;

mod edges;
mod refs;
#[cfg(test)]
mod tests;
mod tree;

pub(crate) const STEP: &str = "layers";

/// The order of each crate's top-level modules and the upward references each pair holds.
const PATH: &str = "lint/layers.toml";

/// The most top-level modules a crate may hold without a declared order.
const UNORDERED: usize = 2;

/// The size stage's budget, whose row `UNRESOLVED` lists the `include!` sites a counted crate may
/// hold.
const SIZE_PATH: &str = "lint/size.toml";

const UNRESOLVED: &str = "unresolved";

const HEADER: &str = "\
# The layers stage of `cargo xtask check` reads the module tree of each crate of a package without
# `test-support = true`, its code compiled for tests left out. [order] lists, lowest first, the
# top-level modules of each crate with more than two, a library by its package's name and a binary
# by its package's name, or PACKAGE/BINARY beside a library. The crate root's own items form the
# layer `crate`, above every top-level module. A key CRATE::PATH orders, lowest first, the child
# modules of the module at PATH of an ordered crate, each module below a child counted in it; the
# module's own items form the layer `self`, below every child, and a re-export among them counts
# nothing. Its references to and from modules outside it count only in the crate's order. A path
# the code writes, through `use`, in place or as a macro, is resolved through the crate's imports,
# re-exports and globs to the module defining what it names; a macro's path names only a macro,
# any other bare name outside `use` only an item, and a glob import also names the module it
# reaches into. Each distinct pair of a module and an item or module it names counts once, so
# splitting a module into submodules can raise a count. A method call names no path and counts
# nothing.
# [upward.CRATE] and [upward.\"CRATE::PATH\"] hold, for each pair of layers FROM and TO with TO
# above FROM, the references of FROM to TO: the stage fails when a pair holds more or fewer, and on
# a module the order lacks or names that is gone. Entries only fall: `cargo xtask layers --against
# REV` fails when an entry is above the one this file holds at REV, so a rise is a maintainer's act
# on main. `cargo xtask layers --counts` prints this file for the tree.
";

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Layers {
    #[serde(default)]
    order: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    upward: Counts,
}

impl Layers {
    fn parse(text: &str) -> Result<Self, String> {
        let layers: Self = toml::from_str(text).map_err(|e| e.to_string())?;
        ratchet::check(&layers.upward)?;
        Ok(layers)
    }
}

/// Fail on a crate whose top-level modules differ from its order in `lint/layers.toml`, on a pair
/// of top-level modules whose upward references differ from its entry, and on a shipped package
/// depending on a test-support crate, but for the ones the feature `testing` may link. With `against`, also fail
/// on an entry above the one `lint/layers.toml` holds at that revision. With `counts`, print the
/// file for the tree instead.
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

fn problems(
    workspace: &Workspace,
    against: Option<&str>,
    counts: bool,
) -> Result<Vec<String>, String> {
    let root = &workspace.root;
    let packages = edges::packages(workspace)?;
    let mut problems = edges::problems(&packages);
    let text = std::fs::read_to_string(root.join(PATH))
        .map_err(|e| format!("{STEP}: reading {PATH}: {e}"))?;
    let listed = Layers::parse(&text).map_err(|e| format!("{PATH}: {e}"))?;
    let unresolved = unresolved(root)?;
    let mut found = Counts::new();
    let mut seen = BTreeSet::new();
    for Counted {
        name,
        root: file,
        externs,
    } in crates(root, &packages)?
    {
        let krate = tree::Crate::load(root, &file);
        problems.extend(krate.problems.iter().cloned());
        let tops = krate.children(tree::ROOT);
        if tops.len() <= UNORDERED {
            continue;
        }
        if !seen.insert(name.clone()) {
            problems.push(format!(
                "two crates of {name} have more than {UNORDERED} top-level modules, and {PATH} orders them by one name: give the binaries a library"
            ));
            continue;
        }
        let Some(order) = listed.order.get(&name) else {
            problems.push(format!(
                "{name} has {} top-level modules and no order in {PATH}: list them, lowest first",
                tops.len()
            ));
            continue;
        };
        let scan = refs::scan(&krate, &externs);
        problems.extend(
            scan.includes
                .iter()
                .filter(|site| !unresolved.contains_key(*site))
                .map(|site| format!(
                    "{site}: the layers stage does not read the code it includes: write it as a module, or list the site under [{UNRESOLVED}] in {SIZE_PATH}"
                )),
        );
        let prefix = format!("{name}::");
        let gated = listed.order.iter().filter_map(|(key, order)| {
            let gate = key.strip_prefix(&prefix).filter(|gate| !gate.is_empty())?;
            Some((key, gate, order))
        });
        for (key, gate, order) in std::iter::once((&name, "", order)).chain(gated) {
            seen.insert(key.clone());
            let gate: Vec<String> = gate.split_terminator("::").map(str::to_owned).collect();
            let Some(module) = gate.iter().try_fold(tree::ROOT, |m, n| krate.child(m, n)) else {
                problems.push(format!(
                    "{PATH} orders {key}, which is no module: delete the order"
                ));
                continue;
            };
            let modules = krate.children(module);
            let what = if gate.is_empty() {
                "top-level module"
            } else {
                "submodule"
            };
            problems.extend(mismatch(key, order, &modules, what));
            let upward = scan.upward(&krate, &gate, order);
            if !upward.is_empty() {
                found.insert(key.clone(), upward);
            }
        }
        problems.extend(scan.problems);
    }
    for name in listed.order.keys().filter(|name| !seen.contains(*name)) {
        problems.push(format!(
            "{PATH} orders {name}, which is no shipped crate with more than {UNORDERED} top-level modules: delete the order"
        ));
    }
    if counts {
        let shown = render(&listed.order, &found);
        std::io::stdout()
            .lock()
            .write_all(shown.as_bytes())
            .map_err(|e| format!("{STEP}: writing to standard output: {e}"))?;
        return Ok(problems);
    }
    problems.extend(compare(&found, &listed.upward));
    if let Some(revision) = against {
        match ratchet::text_at(STEP, root, revision, PATH)? {
            Some(text) => {
                let base =
                    Layers::parse(&text).map_err(|e| format!("{PATH} at {revision}: {e}"))?;
                problems.extend(rises(&listed.upward, &base.upward, revision));
            }
            None => say(format_args!(
                "{STEP}: {revision} has no {PATH}, so the counts start here"
            ))?,
        }
    }
    Ok(problems)
}

/// Returns the row `UNRESOLVED` of the size stage's budget, empty when the workspace has none.
fn unresolved(root: &Path) -> Result<BTreeMap<String, u64>, String> {
    let text = match std::fs::read_to_string(root.join(SIZE_PATH)) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("{STEP}: reading {SIZE_PATH}: {e}")),
    };
    let mut sizes = ratchet::parse(&text).map_err(|e| format!("{SIZE_PATH}: {e}"))?;
    Ok(sizes.remove(UNRESOLVED).unwrap_or_default())
}

/// A crate the stage counts.
struct Counted {
    /// Its name in `lint/layers.toml`.
    name: String,
    /// Its root source from the workspace root.
    root: PathBuf,
    /// The names of the crates outside it that its code may start a path with.
    externs: BTreeSet<String>,
}

/// Returns each library and binary target of a shipped package.
fn crates(root: &Path, packages: &[edges::Package]) -> Result<Vec<Counted>, String> {
    let mut crates = Vec::new();
    for package in packages.iter().filter(|p| !p.test_support()) {
        let externs = package.externs();
        let library = package.targets.iter().any(edges::Target::library);
        for target in &package.targets {
            let name = if target.library() {
                package.name.clone()
            } else if target.kind.iter().any(|k| k == "bin") {
                if library {
                    format!("{}/{}", package.name, target.name)
                } else {
                    package.name.clone()
                }
            } else {
                continue;
            };
            let file = target.src_path.strip_prefix(root).map_err(|_| {
                format!(
                    "{STEP}: {} is outside the workspace",
                    target.src_path.display()
                )
            })?;
            crates.push(Counted {
                name,
                root: file.to_path_buf(),
                externs: externs.clone(),
            });
        }
    }
    Ok(crates)
}

/// Returns a line for each module of `modules`, the top-level modules or submodules `what` of
/// `name`, its order lacks, each it names twice and each it names that is gone.
fn mismatch(name: &str, order: &[String], modules: &BTreeSet<String>, what: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let mut listed = BTreeSet::new();
    for module in order {
        if !listed.insert(module) {
            problems.push(format!("{name}: {PATH} orders {module} twice: keep one"));
        } else if !modules.contains(module) {
            problems.push(format!(
                "{name}: {PATH} orders {module}, which is no {what}: delete it from the order"
            ));
        }
    }
    for module in modules.iter().filter(|m| !listed.contains(m)) {
        problems.push(format!(
            "{name}: {what} {module} is missing from its order in {PATH}: place it"
        ));
    }
    problems
}

/// Returns a line for each entry of `listed` above the one of `base`, `lint/layers.toml` at
/// `revision`.
fn rises(listed: &Counts, base: &Counts, revision: &str) -> Vec<String> {
    let mut rises = Vec::new();
    for (name, pairs) in listed {
        for (pair, &count) in pairs {
            let before = base
                .get(name)
                .and_then(|b| b.get(pair))
                .copied()
                .unwrap_or(0);
            if count > before {
                rises.push(format!(
                    "{name}: {pair}: allowed {count}, {PATH} at {revision} allows {before}: a rise is a maintainer's act on main"
                ));
            }
        }
    }
    rises
}

/// Returns a line for each pair whose upward references differ from its entry.
fn compare(found: &Counts, listed: &Counts) -> Vec<String> {
    let empty = BTreeMap::new();
    let mut problems = Vec::new();
    for name in found.keys().chain(listed.keys()).collect::<BTreeSet<_>>() {
        let have = found.get(name).unwrap_or(&empty);
        let want = listed.get(name).unwrap_or(&empty);
        for pair in have.keys().chain(want.keys()).collect::<BTreeSet<_>>() {
            let n = have.get(pair).copied().unwrap_or(0);
            let allowed = want.get(pair).copied().unwrap_or(0);
            if n > allowed {
                problems.push(format!(
                    "{name}: {pair}: {n} upward references, allowed {allowed}: name only modules below, do not raise the count"
                ));
            } else if n < allowed {
                let fix = if n == 0 {
                    "delete the entry".to_owned()
                } else {
                    format!("lower the entry to {n}")
                };
                problems.push(format!(
                    "{name}: {pair}: {n} upward references, allowed {allowed}: stale, {fix}"
                ));
            }
        }
    }
    problems
}

/// Returns `lint/layers.toml` with `order` and the counts `found`.
fn render(order: &BTreeMap<String, Vec<String>>, found: &Counts) -> String {
    let mut text = HEADER.to_owned();
    text.push_str("\n[order]\n");
    for (name, modules) in order {
        text.push_str(&format!("{name:?} = [\n"));
        for module in modules {
            text.push_str(&format!("  {module:?},\n"));
        }
        text.push_str("]\n");
    }
    for (name, pairs) in found {
        text.push_str(&format!("\n[upward.{name:?}]\n"));
        for (pair, count) in pairs {
            text.push_str(&format!("{pair:?} = {count}\n"));
        }
    }
    text
}

//! The test layout: a unit test sits in `foo/tests.rs` or an inline `mod tests`, a whole-database
//! test under its member's `tests` directory. The tracked files named `*_tests.rs` are counted per
//! workspace member against `lint/layout.toml`, and the counts only fall.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::{STEP, Tree};
use crate::ratchet;
use crate::step::say;

const PATH: &str = "lint/layout.toml";

/// The row of `PATH` holding each member's count of files named `*_tests.rs`.
const ROW: &str = "suffixed_tests";

const SUFFIX: &str = "_tests.rs";

const FIX: &str = "put a unit test in foo/tests.rs, declared `#[cfg(test)] mod tests;` from foo.rs, \
     or in an inline `mod tests` when short, and a whole-database test under the member's tests directory";

#[derive(Deserialize)]
struct Manifest {
    workspace: Members,
}

#[derive(Deserialize)]
struct Members {
    members: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
}

/// Returns a line for each member whose count of tracked files named `*_tests.rs` differs from
/// its entry in `PATH`, a missing entry counting as 0, for each such file in no workspace member,
/// and for each row of `PATH` the stage does not know.
pub(super) fn problems(tree: &Tree) -> Result<Vec<String>, String> {
    let members = members(tree)?;
    let mut problems = Vec::new();
    let mut found: BTreeMap<String, u64> = BTreeMap::new();
    for file in tree.files.iter().filter(|file| {
        file.file_name()
            .is_some_and(|name| name.to_string_lossy().ends_with(SUFFIX))
    }) {
        match members.iter().rev().find(|member| file.starts_with(member)) {
            Some(member) => *found.entry(member.display().to_string()).or_default() += 1,
            None => problems.push(format!(
                "{}: a file named *{SUFFIX} in no workspace member: {FIX}",
                file.display()
            )),
        }
    }
    let mut listed =
        ratchet::parse(&tree.read(Path::new(PATH))?).map_err(|e| format!("{STEP}: {PATH}: {e}"))?;
    let entries = listed.remove(ROW).unwrap_or_default();
    problems.extend(
        listed
            .keys()
            .map(|row| format!("{PATH} has the row [{row}], which the {STEP} stage does not know")),
    );
    let keys: BTreeSet<&String> = found.keys().chain(entries.keys()).collect();
    for key in keys {
        let have = found.get(key).copied().unwrap_or(0);
        let allowed = entries.get(key).copied().unwrap_or(0);
        if have > allowed {
            problems.push(format!(
                "{key}: files named *{SUFFIX}: {have}, {PATH} allows {allowed}: {FIX}"
            ));
        } else if have < allowed {
            problems.push(format!(
                "{key}: files named *{SUFFIX}: {have}, {PATH} lists {allowed}: lower the entry, deleting it at 0"
            ));
        }
    }
    Ok(problems)
}

/// Returns a line for each entry of `PATH` above the one it holds at `revision`, an absent entry
/// counting as 0.
pub(super) fn rises(root: &Path, tree: &Tree, revision: &str) -> Result<Vec<String>, String> {
    let listed =
        ratchet::parse(&tree.read(Path::new(PATH))?).map_err(|e| format!("{STEP}: {PATH}: {e}"))?;
    let Some(base) = ratchet::at(STEP, root, revision, PATH)? else {
        say(format_args!(
            "{STEP}: {revision} has no {PATH}, so the count starts here"
        ))?;
        return Ok(Vec::new());
    };
    Ok(ratchet::rises(&listed, &base, PATH, revision)
        .into_iter()
        .map(|(_, line)| line)
        .collect())
}

/// Returns the directory of each workspace member the root `Cargo.toml` lists, sorted so that a
/// member follows each member holding it. A pattern is a directory or a directory followed by
/// `/*`, which names each directory directly under it holding a tracked `Cargo.toml`.
fn members(tree: &Tree) -> Result<Vec<PathBuf>, String> {
    let manifest: Manifest = toml::from_str(&tree.read(Path::new("Cargo.toml"))?)
        .map_err(|e| format!("{STEP}: Cargo.toml lists no workspace members: {e}"))?;
    let Members { members, exclude } = manifest.workspace;
    let exclude: BTreeSet<&Path> = exclude.iter().map(Path::new).collect();
    let mut out = BTreeSet::new();
    for pattern in &members {
        let (dir, glob) = match pattern.strip_suffix("/*") {
            Some(dir) => (dir, true),
            None => (pattern.as_str(), false),
        };
        if dir.contains(['*', '?', '[', ']', '{', '}']) {
            return Err(format!(
                "{STEP}: Cargo.toml lists the member pattern {pattern:?}; the stage reads only a directory or a directory followed by /*"
            ));
        }
        let dir = Path::new(dir);
        if glob {
            out.extend(
                tree.under(dir)
                    .into_iter()
                    .filter(|path| path.parent() == Some(dir) && tree.is_dir(path))
                    .filter(|path| tree.is_file(&path.join("Cargo.toml")))
                    .map(Path::to_path_buf),
            );
        } else if tree.is_file(&dir.join("Cargo.toml")) {
            out.insert(dir.to_path_buf());
        } else {
            return Err(format!(
                "{STEP}: Cargo.toml lists the member {pattern:?}, which holds no tracked Cargo.toml"
            ));
        }
    }
    Ok(out
        .into_iter()
        .filter(|member| !exclude.contains(member.as_path()))
        .collect())
}

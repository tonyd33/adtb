//! Whether a check replays the traces of the corpus: which files the replays are about, and the
//! record of them as they were when a whole replay last passed.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::step::{self, say};
use crate::workspace::Workspace;

#[cfg(test)]
#[path = "tests/replay.rs"]
mod tests;

const STEP: &str = "replay";

/// The crates whose `src` and `tests` no replay is about: the engine below the wire, the
/// simulator, and those neither `adtb` nor the conformance runner links. The rest of each, its
/// manifest and the scripts of `adtb-sim` among them, calls for a replay.
const APART: [&str; 9] = [
    "adtb-codegen",
    "adtb-codegen-tests",
    "adtb-exec",
    "adtb-file",
    "adtb-heap",
    "adtb-lang",
    "adtb-sim",
    "adtb-store",
    "adtb-tree-sitter",
];

/// The tests of `adtb-sim` that write the traces of the engine scripts.
const WRITERS: &str = "crates/adtb-sim/tests/scripted";

/// What neither a build nor a run of the replays reads: prose and the rows and budgets of the
/// check's own stages.
const PROSE: [&str; 5] = ["AGENTS.md", "CLAUDE.md", "README.md", "docs", "lint"];

/// What a check replays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Replay {
    /// Every trace through the Rust, the TypeScript and the Python client.
    All,
    /// Every trace through the TypeScript and the Python client.
    Sdks,
    /// Nothing, and why.
    LeftOut(String),
}

impl Replay {
    /// Returns the replay `arg` named.
    pub(crate) fn parse(named: &str) -> Result<Self, String> {
        match (named, named.strip_prefix("none: ")) {
            ("all", _) => Ok(Self::All),
            ("sdks", _) => Ok(Self::Sdks),
            (_, Some(why)) => Ok(Self::LeftOut(why.to_owned())),
            _ => Err(format!("no replay {named}")),
        }
    }

    pub(crate) fn arg(&self) -> String {
        match self {
            Self::All => "all".to_owned(),
            Self::Sdks => "sdks".to_owned(),
            Self::LeftOut(why) => format!("none: {why}"),
        }
    }
}

/// Returns the directory the `sdk` stage keeps its files in.
pub(crate) fn home(workspace: &Workspace) -> PathBuf {
    workspace.target.join("sdk")
}

/// Returns the record of the inputs of the last whole replay that passed.
fn record(workspace: &Workspace) -> PathBuf {
    home(workspace).join("replayed")
}

/// Returns the inputs of the running check, as they were before its build.
fn pending(workspace: &Workspace) -> PathBuf {
    home(workspace).join("inputs")
}

/// Remove what an earlier check left in [`home`] but the record of its replay.
pub(crate) fn clear(workspace: &Workspace) -> Result<(), String> {
    let (home, record) = (home(workspace), record(workspace));
    let failed = |e: std::io::Error| format!("{STEP}: clearing {}: {e}", home.display());
    let entries = match std::fs::read_dir(&home) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries.map_err(failed)?,
    };
    for entry in entries {
        let entry = entry.map_err(failed)?;
        let path = entry.path();
        if path == record {
            continue;
        }
        if entry.file_type().map_err(failed)?.is_dir() {
            std::fs::remove_dir_all(&path).map_err(failed)?;
        } else {
            std::fs::remove_file(&path).map_err(failed)?;
        }
    }
    Ok(())
}

/// Note the inputs of the replays, print what the check replays and why, and return it: with
/// `all` every trace through every client, else through the SDKs, but nothing when the inputs are
/// those the last whole replay passed on.
///
/// Preconditions:
/// - No build of the check has started, and [`clear`] ran.
pub(crate) fn plan(workspace: &Workspace, all: bool) -> Result<Replay, String> {
    let changed = match inputs(&workspace.root) {
        Ok(now) => {
            let pending = pending(workspace);
            std::fs::create_dir_all(home(workspace))
                .and_then(|()| std::fs::write(&pending, &now))
                .map_err(|e| format!("{STEP}: writing {}: {e}", pending.display()))?;
            changed(&record(workspace), &now)
        }
        Err(e) => Some(e),
    };
    let (replay, line) = match (all, changed) {
        (true, _) => (
            Replay::All,
            "replays the corpus through every client".to_owned(),
        ),
        (false, Some(why)) => (
            Replay::Sdks,
            format!("replays the corpus through the TypeScript and Python clients: {why}"),
        ),
        (false, None) => {
            let why = "no file it is about changed since it last passed here";
            (Replay::LeftOut(why.to_owned()), left_out(why))
        }
    };
    say(format_args!("xtask check: {line}"))?;
    Ok(replay)
}

/// Returns the line saying that the replays are left out for `why`.
pub(crate) fn left_out(why: &str) -> String {
    format!("left out the replay of the corpus through the TypeScript and Python clients: {why}")
}

/// Record that a whole replay passed on the inputs [`plan`] noted, unless a file of them changed
/// since.
pub(crate) fn passed(workspace: &Workspace) -> Result<(), String> {
    let (pending, record) = (pending(workspace), record(workspace));
    let now = match inputs(&workspace.root) {
        Ok(now) => now,
        Err(e) => return say(format_args!("{STEP}: not recorded: {e}")),
    };
    if let Some(why) = changed(&pending, &now) {
        return say(format_args!("{STEP}: not recorded, since the check: {why}"));
    }
    std::fs::write(&record, now).map_err(|e| format!("{STEP}: writing {}: {e}", record.display()))
}

/// Returns how the inputs `now` differ from those `held` holds, or `None` when they are equal.
fn changed(held: &Path, now: &str) -> Option<String> {
    let before = match std::fs::read(held) {
        Ok(before) => before,
        Err(e) => return Some(format!("no record of one that passed: {e}")),
    };
    if before == now.as_bytes() {
        return None;
    }
    let before = String::from_utf8_lossy(&before);
    let [before, now]: [BTreeSet<&str>; 2] = [&before, now].map(|text| text.lines().collect());
    let paths: BTreeSet<&str> = before
        .symmetric_difference(&now)
        .map(|line| line.split_once(' ').map_or(*line, |(_, path)| path))
        .collect();
    let first = paths.first().unwrap_or(&"the record");
    Some(format!("{first} changed, of {} files", paths.len()))
}

/// Returns whether a replay is about the file at `path` from the root: every file but those of
/// [`PROSE`] and the sources and tests of [`APART`].
fn counts(path: &Path) -> bool {
    if path.starts_with(WRITERS) {
        return true;
    }
    let apart = (APART.iter()).any(|name| {
        let member = Path::new("crates").join(name);
        ["src", "tests"]
            .iter()
            .any(|dir| path.starts_with(member.join(dir)))
    });
    !apart && !PROSE.iter().any(|prose| path.starts_with(prose))
}

/// Returns a line for each file a replay is about, its hash and its path, of those git tracks or
/// would track in the checkout at `root`. Fails on an entry that is no regular file.
fn inputs(root: &Path) -> Result<String, String> {
    let git = |args: &[&str], paths: &[PathBuf]| {
        let mut git = Command::new("git");
        git.arg("-C").arg(root).args(args).args(paths);
        step::output(STEP, &mut git)
    };
    let listed = git(
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
        &[],
    )?;
    let mut files = BTreeSet::new();
    for path in listed.split(|&byte| byte == 0).filter(|p| !p.is_empty()) {
        let path = PathBuf::from(OsStr::from_bytes(path));
        if !counts(&path) {
            continue;
        }
        match root.join(&path).symlink_metadata() {
            Ok(found) if found.is_file() => {
                files.insert(path);
            }
            Ok(_) => return Err(format!("{} is no regular file", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("reading {}: {e}", path.display())),
        }
    }
    let files: Vec<PathBuf> = files.into_iter().collect();
    let mut hashes = BTreeMap::new();
    for some in files.chunks(1000) {
        let hashed = git(&["hash-object", "--no-filters", "--"], some)?;
        let hashed = String::from_utf8(hashed).map_err(|e| format!("git wrote no UTF-8: {e}"))?;
        let hashed: Vec<&str> = hashed.lines().collect();
        if hashed.len() != some.len() {
            return Err(format!(
                "git wrote {} hashes of {} files",
                hashed.len(),
                some.len()
            ));
        }
        hashes.extend(some.iter().zip(hashed.into_iter().map(str::to_owned)));
    }
    if hashes.is_empty() {
        return Err("git lists no file a replay is about".to_owned());
    }
    Ok((hashes.iter())
        .map(|(path, hash)| format!("{hash} {path:?}\n"))
        .collect())
}

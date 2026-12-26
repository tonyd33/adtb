//! The node table: which work of a check depends on which files, and the records by which a check
//! skips the work that passed on the same inputs.

mod inputs;
mod table;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::step::say;
use crate::workspace::Workspace;
use inputs::Snapshot;

const STEP: &str = "nodes";

/// The node of the corpus replays, which the `sdk` stage makes.
pub(crate) const REPLAY: &str = "replay";

/// Work a check skips when it passed on the same inputs.
struct Node {
    name: String,
    /// A part of the key that means nothing but that a record under another is void.
    number: u32,
    inputs: Vec<Input>,
}

/// What a node depends on beside what every node does.
enum Input {
    /// A file, or each file under a directory.
    Path(String),
    /// Each file of a workspace member and of each member it builds with, and the features cargo
    /// turns on in these and in their dependencies. Of a member in `apart`, not its `src` and
    /// `tests`.
    Links { member: String, apart: Vec<String> },
    /// A file as the revision the check compares with holds it.
    Base(String),
}

struct Table {
    nodes: Vec<Node>,
    /// The files and directories each node depends on, whichever node declares them.
    every_key: Vec<String>,
    /// The files and directories only work that every check does reads.
    every_check: Vec<String>,
}

/// What a check decided about one node.
struct Planned {
    /// The inputs as they were before the check started any work, or why they cannot be stated.
    key: Result<String, String>,
    /// Why it runs, `None` when it is skipped.
    runs: Option<String>,
}

/// The nodes of one check: which run, and the records of those that pass.
pub(crate) struct Nodes {
    table: Table,
    commands: BTreeMap<String, String>,
    base: Option<String>,
    planned: BTreeMap<String, Planned>,
}

impl Nodes {
    /// Decide which nodes run and print it with why, and remove the record of each that does.
    /// `commands` holds the command line of each node, without which it runs. With `all`, every node runs.
    ///
    /// Preconditions:
    /// - No build of the check has started.
    pub(crate) fn plan(
        workspace: &Workspace,
        base: Option<&str>,
        commands: BTreeMap<String, String>,
        all: bool,
    ) -> Result<Self, String> {
        Self::plan_of(table::table(), workspace, base, commands, all)
    }

    fn plan_of(
        table: Table,
        workspace: &Workspace,
        base: Option<&str>,
        commands: BTreeMap<String, String>,
        all: bool,
    ) -> Result<Self, String> {
        let mut nodes = Self {
            table,
            commands,
            base: base.map(str::to_owned),
            planned: BTreeMap::new(),
        };
        let mut skipped = Vec::new();
        for (name, key) in nodes.keys(workspace) {
            let record = record(workspace, &name);
            let runs = match &key {
                _ if all => Some("every node was asked for".to_owned()),
                Ok(key) => changed(&record, key),
                Err(e) => Some(e.clone()),
            };
            match &runs {
                Some(why) => {
                    remove(&record)?;
                    say(format_args!("xtask check: runs {name}: {why}"))?;
                }
                None => skipped.push(name.clone()),
            }
            nodes.planned.insert(name, Planned { key, runs });
        }
        if !skipped.is_empty() {
            say(format_args!(
                "xtask check: skips {}: no input of theirs changed since each last passed here",
                skipped.join(", ")
            ))?;
        }
        Ok(nodes)
    }

    /// Returns whether the check does the work of `name`: true of all that is no node.
    pub(crate) fn runs(&self, name: &str) -> bool {
        (self.planned.get(name)).is_none_or(|planned| planned.runs.is_some())
    }

    /// Returns the names of the nodes the check skips.
    pub(crate) fn skipped(&self) -> impl Iterator<Item = &str> {
        (self.planned.iter())
            .filter(|(_, planned)| planned.runs.is_none())
            .map(|(name, _)| name.as_str())
    }

    /// Record that each node of `names` that ran passed, unless an input of it changed since the
    /// plan. Nothing else writes a record.
    pub(crate) fn passed(&self, workspace: &Workspace, names: &[&str]) -> Result<(), String> {
        let ran: Vec<_> = (names.iter())
            .filter_map(|name| Some((*name, self.planned.get(*name)?)))
            .filter(|(_, planned)| planned.runs.is_some())
            .collect();
        if ran.is_empty() {
            return Ok(());
        }
        let now = self.keys(workspace);
        for (name, planned) in ran {
            let not = |why: &str| say(format_args!("xtask check: {name} is not recorded: {why}"));
            match (&planned.key, now.get(name)) {
                (Ok(before), Some(Ok(now))) => match difference(before, now) {
                    None => write(&record(workspace, name), now)?,
                    Some(why) => not(&format!("since the check started, {why}"))?,
                },
                (Err(e), _) | (_, Some(Err(e))) => not(e)?,
                (_, None) => not("the table lost it")?,
            }
        }
        Ok(())
    }

    /// Returns the key of each node on the files as they are now.
    fn keys(&self, workspace: &Workspace) -> BTreeMap<String, Result<String, String>> {
        let snapshot = Snapshot::take(workspace, &self.table, self.base.as_deref());
        (self.table.nodes.iter())
            .map(|node| {
                let key = (snapshot.as_ref())
                    .map_err(Clone::clone)
                    .and_then(|snapshot| {
                        let command = (self.commands.get(&node.name))
                            .ok_or_else(|| "it has no command line".to_owned())?;
                        snapshot.key(node, command)
                    });
                (node.name.clone(), key)
            })
            .collect()
    }
}

/// Clear the environment of `command` but for the variables whose values are in every key.
pub(crate) fn confine(command: &mut Command) {
    command.env_clear().envs(inputs::let_in());
}

/// Returns the file of the record of `name`.
fn record(workspace: &Workspace, name: &str) -> PathBuf {
    let file = name.replace(['/', ':'], "-");
    workspace.target.join("nodes").join(file)
}

fn remove(record: &Path) -> Result<(), String> {
    match std::fs::remove_file(record) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{STEP}: removing {}: {e}", record.display()))
        }
        _ => Ok(()),
    }
}

fn write(record: &Path, key: &str) -> Result<(), String> {
    let failed = |e| format!("{STEP}: writing {}: {e}", record.display());
    if let Some(dir) = record.parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    std::fs::write(record, key).map_err(failed)
}

/// Returns how the inputs `now` differ from those `record` holds, `None` when they are the same.
fn changed(record: &Path, now: &str) -> Option<String> {
    match std::fs::read(record) {
        Ok(before) => match String::from_utf8(before) {
            Ok(before) => difference(&before, now),
            Err(e) => Some(format!("its record does not parse: {e}")),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Some("no record says it passed here".to_owned())
        }
        Err(e) => Some(format!("its record does not read: {e}")),
    }
}

/// Returns the first input in which the keys differ and how many do, `None` when they are equal.
fn difference(before: &str, now: &str) -> Option<String> {
    if before == now {
        return None;
    }
    let [before, now]: [BTreeSet<&str>; 2] = [before, now].map(|text| text.lines().collect());
    let inputs: BTreeSet<&str> = (before.symmetric_difference(&now))
        .map(|line| line.split_once('\t').map_or(*line, |(input, _)| input))
        .collect();
    Some(match inputs.first() {
        Some(first) if inputs.len() == 1 => format!("{first} changed"),
        Some(first) => format!("{first} changed, one of {} inputs", inputs.len()),
        None => "its record does not parse".to_owned(),
    })
}

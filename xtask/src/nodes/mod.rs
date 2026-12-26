//! The node table: which work of a check depends on which files, and the records by which a check
//! skips the work that passed on the same inputs.

mod held;
mod inputs;
mod table;
#[cfg(test)]
mod tests;
mod watch;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::sets::{self, Source};
use crate::step::say;
use crate::workspace::Workspace;
pub(crate) use held::Held;
use inputs::{Key, Packages, Snapshot};
use watch::Undeclared;

const STEP: &str = "nodes";

/// The node of the corpus replays, which the `sdk` stage makes.
pub(crate) const REPLAY: &str = "replay";

/// The name by which the suite's test binaries share a command line.
pub(crate) const SUITE: &str = "tests";

/// The file of the target directory whose presence says that the nodes run unwatched.
const UNWATCHED: &str = "unwatched";

/// Work a check skips when it passed on the same inputs.
struct Node {
    name: String,
    /// A part of the key that means nothing but that a record under another is void.
    number: u32,
    inputs: Vec<Input>,
    /// The nodes that run whenever this one does.
    needs: Vec<String>,
    /// Whether it is a test binary, which the suite runs.
    in_suite: bool,
}

/// What a node depends on beside what every node does.
enum Input {
    /// A file, or each file under a directory.
    Path(String),
    /// Each file of a workspace member and of each member it builds with but the `tests` of these.
    /// Not those `apart` names or that are under a directory it names.
    Links { member: String, apart: Vec<String> },
}

struct Table {
    nodes: Vec<Node>,
    /// The files and directories each node depends on, whichever node declares them.
    every_key: Vec<String>,
    /// The files and directories only work that every check does reads.
    every_check: Vec<String>,
    /// The arguments that tell cargo which features the build turns on.
    features: &'static [&'static str],
}

/// What a check decided about one node.
struct Planned {
    /// The inputs as they were before the check started any work, or why they cannot be stated.
    key: Result<Key, String>,
    /// Why it runs, `None` when it is skipped.
    runs: Option<String>,
}

/// The hold of one check on its target directory, let go when it is dropped or the process ends.
pub(crate) struct Hold {
    _lock: File,
}

impl Hold {
    /// Take the target directory of `workspace`, or fail at once when another check holds it.
    pub(crate) fn take(workspace: &Workspace) -> Result<Self, String> {
        let target = &workspace.target;
        let path = target.join("check.lock");
        let lock = std::fs::create_dir_all(target)
            .and_then(|()| File::create(&path))
            .map_err(|e| format!("{STEP}: creating {}: {e}", path.display()))?;
        match lock.try_lock() {
            Ok(()) => Ok(Self { _lock: lock }),
            Err(TryLockError::WouldBlock) => Err(format!(
                "another check runs in {}: wait for it to end",
                target.display()
            )),
            Err(TryLockError::Error(e)) => Err(format!("{STEP}: locking {}: {e}", path.display())),
        }
    }
}

/// The nodes of one check: which run, and the records of those that pass.
pub(crate) struct Nodes {
    table: Table,
    commands: BTreeMap<String, String>,
    planned: BTreeMap<String, Planned>,
    /// Whether the kernel refuses to watch a node, so that no pass is recorded.
    unwatched: bool,
    _hold: Hold,
}

impl Nodes {
    /// Decide which nodes run and print it with why, and remove the record of each that does.
    /// `commands` holds the command line of each node, the test binaries' under [`SUITE`], without
    /// which it runs. With `all`, every node runs and no result of the lint is held, unwatched and
    /// unrecorded where the kernel refuses the watcher.
    ///
    /// Preconditions:
    /// - No build of the check has started.
    pub(crate) fn plan(
        workspace: &Workspace,
        hold: Hold,
        commands: BTreeMap<String, String>,
        all: bool,
    ) -> Result<Self, String> {
        // Without packages the suite has no node, and it runs whole.
        let tests = Packages::read(workspace, &sets::FEATURES).map(|packages| packages.tests);
        let table = table::table(tests.unwrap_or_default());
        Self::plan_of(table, workspace, hold, commands, all)
    }

    fn plan_of(
        table: Table,
        workspace: &Workspace,
        hold: Hold,
        commands: BTreeMap<String, String>,
        all: bool,
    ) -> Result<Self, String> {
        let refused = if all { watch::refused() } else { None };
        if all {
            held::drop_all(workspace)?;
        }
        let mut nodes = Self {
            table,
            commands,
            planned: BTreeMap::new(),
            unwatched: refused.is_some(),
            _hold: hold,
        };
        let unwatched = list_of(&workspace.target, UNWATCHED);
        remove(&unwatched)?;
        if let Some(why) = refused {
            say(format_args!(
                "xtask check: runs every node unwatched and records none: {why}"
            ))?;
            write(&unwatched, b"")?;
        }
        let snapshot = nodes.snapshot(workspace);
        for node in &nodes.table.nodes {
            let key = nodes.key(&snapshot, node);
            let runs = match &key {
                _ if all => Some("every node was asked for".to_owned()),
                Ok(key) => changed(&record(workspace, &node.name), &key.inputs),
                Err(e) => Some(e.clone()),
            };
            let undeclared = (snapshot.as_ref()).map_or(Vec::new(), |s| s.undeclared(node));
            let list = Undeclared::text(&workspace.root, &undeclared);
            write(&list_of(&workspace.target, &node.name), &list)?;
            nodes
                .planned
                .insert(node.name.clone(), Planned { key, runs });
        }
        let mut next: Vec<&Node> = nodes.table.nodes.iter().collect();
        while let Some(node) = next.pop() {
            for needed in &node.needs {
                if nodes.runs(&node.name) && !nodes.runs(needed) {
                    let why = format!("{} needs it", node.name);
                    (nodes.planned.entry(needed.clone())).and_modify(|n| n.runs = Some(why));
                    next.extend(nodes.table.nodes.iter().filter(|node| node.name == *needed));
                }
            }
        }
        let mut told: BTreeMap<Option<&str>, Vec<&str>> = BTreeMap::new();
        for (name, planned) in &nodes.planned {
            if planned.runs.is_some() {
                remove(&record(workspace, name))?;
            }
            told.entry(planned.runs.as_deref()).or_default().push(name);
        }
        for (why, names) in told {
            let names = names.join(", ");
            say(match why {
                Some(why) => format!("xtask check: runs {names}: {why}"),
                None => format!("xtask check: skips {names}: no input changed since each passed"),
            })?;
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

    /// Returns the names of the test binaries the suite holds as nodes.
    pub(crate) fn suite(&self) -> Vec<&str> {
        let nodes = self.table.nodes.iter().filter(|node| node.in_suite);
        nodes.map(|node| node.name.as_str()).collect()
    }

    /// Record that each node of `names` that ran passed, unless an input of it changed or was
    /// written since the plan. Nothing else writes a record.
    pub(crate) fn passed(&self, workspace: &Workspace, names: &[&str]) -> Result<(), String> {
        let ran: Vec<_> = (names.iter())
            .filter_map(|name| Some((*name, self.planned.get(*name)?)))
            .filter(|(_, planned)| planned.runs.is_some())
            .collect();
        if ran.is_empty() || self.unwatched {
            return Ok(());
        }
        let snapshot = self.snapshot(workspace);
        for (name, planned) in ran {
            let not = |why: &str| say(format_args!("xtask check: {name} is not recorded: {why}"));
            let node = self.table.nodes.iter().find(|node| node.name == name);
            let node = node.ok_or_else(|| format!("{STEP}: the table lost {name}"))?;
            match (&planned.key, self.key(&snapshot, node)) {
                (Ok(before), Ok(now)) => match difference(&before.inputs, &now.inputs)
                    .or_else(|| difference(&before.written, &now.written))
                {
                    None => write(&record(workspace, name), now.inputs.as_bytes())?,
                    Some(why) => not(&format!("since the check started, {why}"))?,
                },
                (Err(e), _) => not(e)?,
                (_, Err(e)) => not(&e)?,
            }
        }
        Ok(())
    }

    fn snapshot(&self, workspace: &Workspace) -> Result<Snapshot, String> {
        Snapshot::take(workspace, &self.table)
    }

    fn key(&self, snapshot: &Result<Snapshot, String>, node: &Node) -> Result<Key, String> {
        let command = self
            .commands
            .get(if node.in_suite { SUITE } else { &node.name });
        let command = command.ok_or_else(|| "it has no command line".to_owned())?;
        snapshot.as_ref().map_err(Clone::clone)?.key(node, command)
    }
}

/// Run `command` as `node`, or as the test binary nextest names when it is none, and end as it
/// does. Fails when it or a process under it opens a file the node does not declare. The listing of
/// a test binary's tests, and a binary that is no node, runs unwatched, as all do when the plan said so.
///
/// Preconditions:
/// - A check of the target directory this program is in planned the nodes.
pub(crate) fn watch(node: Option<String>, command: &[OsString]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("{STEP}: no path to xtask: {e}"))?;
    let target = (exe.ancestors().nth(2))
        .ok_or_else(|| format!("{STEP}: {} is in no target directory", exe.display()))?;
    let node = match (node, std::env::var("NEXTEST_BINARY_ID")) {
        (Some(node), _) | (None, Ok(node)) => node,
        (None, Err(e)) => return Err(format!("{STEP}: nextest names no test binary: {e}")),
    };
    if node == table::ALWAYS
        || command.iter().any(|arg| arg == "--list")
        || list_of(target, UNWATCHED).exists()
    {
        return Err(watch::become_it(command));
    }
    let undeclared = Undeclared::read(&list_of(target, &node))?;
    let status = watch::run(&node, command, &undeclared)?;
    watch::end_as(status)
}

/// Returns `command` run by [`watch`] as `node`, in the same directory and with the same variables.
pub(crate) fn watched(node: &str, command: &Command) -> Result<Command, String> {
    let exe = std::env::current_exe().map_err(|e| format!("{STEP}: no path to xtask: {e}"))?;
    let mut watch = Command::new(exe);
    watch.args(["watch", "--node", node, "--"]);
    watch.arg(command.get_program()).args(command.get_args());
    if let Some(dir) = command.get_current_dir() {
        watch.current_dir(dir);
    }
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => watch.env(name, value),
            None => watch.env_remove(name),
        };
    }
    Ok(watch)
}

/// Fail when a test binary was built from a file its node does not declare, or a library or by a
/// build script from one that the node of a test binary linking it does not.
///
/// Preconditions:
/// - The check planned the nodes.
pub(crate) fn built_from(workspace: &Workspace, sources: &[Source]) -> Result<(), String> {
    let packages = Packages::read(workspace, &sets::FEATURES)?;
    let mut problems = BTreeSet::new();
    for (id, member) in packages.tests.iter().filter(|(id, _)| id != table::ALWAYS) {
        let undeclared = Undeclared::read(&list_of(&workspace.target, id))?;
        let linked = packages.linked_members(member)?;
        for source in sources {
            let counts = match &source.test {
                Some(test) => test == id,
                None => linked.contains(source.member.as_str()),
            };
            // A source that is gone was built from before it went.
            if counts
                && let Ok(file) = workspace.root.join(&source.file).canonicalize()
                && let Some(file) = undeclared.holds(&file)
            {
                problems.insert(format!(
                    "{id} is built from {} by way of {}, which its row of \
                     xtask/src/nodes/table.rs does not declare",
                    file.display(),
                    source.member
                ));
            }
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    Err(Vec::from_iter(problems).join("\n"))
}

/// Remove the records of the test binaries `ids` names, which a run outside a check failed, and of
/// each node that runs one of them.
pub(crate) fn failed(workspace: &Workspace, ids: &[String]) -> Result<(), String> {
    let damage = (ids.iter().any(|id| id == table::STORAGE)).then_some(table::DAMAGE);
    (ids.iter().map(String::as_str).chain(damage)).try_for_each(|id| remove(&record(workspace, id)))
}

/// Clear the environment of `command` but for the variables whose values are in every key.
pub(crate) fn confine(command: &mut Command) {
    command.env_clear().envs(inputs::let_in());
}

/// Returns the file of the record of `name`.
fn record(workspace: &Workspace, name: &str) -> PathBuf {
    workspace.target.join("nodes").join(file_name(name))
}

/// Returns the file of the target directory that lists what `name` does not declare.
fn list_of(target: &Path, name: &str) -> PathBuf {
    target.join("undeclared").join(file_name(name))
}

fn file_name(node: &str) -> String {
    node.replace(['/', ':'], "-")
}

fn remove(record: &Path) -> Result<(), String> {
    match std::fs::remove_file(record) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{STEP}: removing {}: {e}", record.display()))
        }
        _ => Ok(()),
    }
}

fn write(record: &Path, key: &[u8]) -> Result<(), String> {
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

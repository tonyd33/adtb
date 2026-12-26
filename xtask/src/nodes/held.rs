//! The results of the lint's queries, each kept with every input it is a function of, so that a
//! query runs only over the files that have none.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{STEP, UNWATCHED, inputs, list_of, remove, table, write};
use crate::workspace::Workspace;

/// The directory of the records under that of the nodes.
const DIR: &str = "held";

/// The results held of one query, those of files changed since left out.
struct Query {
    /// What a result depends on beside its file, on one line.
    key: String,
    /// The JSON of each file's values.
    results: BTreeMap<String, String>,
    ran: BTreeSet<String>,
}

/// The results earlier runs left, and those this one adds.
///
/// Preconditions:
/// - A query's result for a file depends on nothing but the query, the modules under `lint/`, the
///   program, its arguments, and the path and text of the file.
pub(crate) struct Held {
    root: PathBuf,
    dir: PathBuf,
    /// The files and the queries as they were before any query ran.
    before: inputs::Files,
    queries: BTreeMap<String, Query>,
}

impl Held {
    /// Returns what the target directory of `workspace` holds of `queries`, files of `lint/`, over
    /// `files`, both by their paths from the root, with `program` run with `args`.
    ///
    /// Fail when the last check ran the nodes unwatched or a query cannot be read: nothing is then
    /// held or kept.
    pub(crate) fn open(
        workspace: &Workspace,
        program: &str,
        args: &[&str],
        queries: &BTreeSet<String>,
        files: &BTreeSet<String>,
    ) -> Result<Self, String> {
        if list_of(&workspace.target, UNWATCHED).exists() {
            return Err("the last check ran the nodes unwatched".to_owned());
        }
        let root = workspace.root.clone();
        let mut modules = BTreeSet::new();
        modules_under(&root, Path::new("lint"), &mut modules)?;
        let read = (files.iter().chain(queries).map(PathBuf::from)).chain(modules.clone());
        let before = inputs::Files::read(&root, read.collect())?;
        let program = found(program)?;
        let programs = inputs::Files::read(&root, BTreeSet::from([program.clone()]))?;
        let every = format!("{} {args:?} {}", table::LINT, programs.hash(&program)?);
        let dir = workspace.target.join("nodes").join(DIR);
        let mut held = BTreeMap::new();
        for query in queries {
            let mut key = every.clone();
            for file in modules.iter().chain([&PathBuf::from(query)]) {
                key += &format!(" {file:?} {}", before.hash(file)?);
            }
            let results = results(&dir.join(super::file_name(query)), &key, &before);
            let ran = BTreeSet::new();
            held.insert(query.clone(), Query { key, results, ran });
        }
        Ok(Self {
            root,
            dir,
            before,
            queries: held,
        })
    }

    /// Returns the values held of `query` for `file`, `None` when it must run.
    pub(crate) fn values(&self, query: &str, file: &str) -> Option<Vec<Value>> {
        serde_json::from_str(self.queries.get(query)?.results.get(file)?).ok()
    }

    /// Add the `values` that `query` run now gave for `file`.
    pub(crate) fn add(&mut self, query: &str, file: &str, values: &[Value]) {
        if let Some(query) = self.queries.get_mut(query) {
            let values = Value::from(values).to_string();
            query.results.insert(file.to_owned(), values);
            query.ran.insert(file.to_owned());
        }
    }

    /// Returns how many results this run added.
    pub(crate) fn added(&self) -> usize {
        self.queries.values().map(|query| query.ran.len()).sum()
    }

    /// Keep each result, but for those this run added of a file or a query that was written since
    /// [`Held::open`] read it.
    pub(crate) fn keep(mut self) -> Result<(), String> {
        self.queries.retain(|_, query| !query.ran.is_empty());
        if self.queries.is_empty() {
            return Ok(());
        }
        let after = inputs::Files::read(&self.root, self.before.paths())?;
        let same = |file: &Path| self.before.same(&after, file);
        let mut modules = BTreeSet::new();
        modules_under(&self.root, Path::new("lint"), &mut modules)?;
        if !modules.iter().all(|module| same(module)) {
            return Ok(());
        }
        for (name, query) in &self.queries {
            if !same(Path::new(name)) {
                continue;
            }
            let mut record = format!("{}\n", query.key);
            for (file, values) in &query.results {
                if query.ran.contains(file) && !same(Path::new(file)) {
                    continue;
                }
                let hash = self.before.hash(Path::new(file))?;
                let file = Value::from(file.as_str());
                record += &format!("{hash}\t{file}\t{values}\n");
            }
            let path = self.dir.join(super::file_name(name));
            let whole = path.with_extension(std::process::id().to_string());
            write(&whole, record.as_bytes())?;
            std::fs::rename(&whole, &path)
                .map_err(|e| format!("{STEP}: replacing {}: {e}", path.display()))?;
        }
        Ok(())
    }
}

/// Remove every result `workspace` holds.
pub(super) fn drop_all(workspace: &Workspace) -> Result<(), String> {
    let dir = workspace.target.join("nodes").join(DIR);
    let Ok(records) = std::fs::read_dir(&dir) else {
        return Ok(());
    };
    for record in records {
        remove(
            &record
                .map_err(|e| format!("{STEP}: reading {}: {e}", dir.display()))?
                .path(),
        )?;
    }
    Ok(())
}

/// Returns the results the record at `path` holds under `key`, but for those of a file whose hash
/// is not the one it has in `files`. A line that does not read holds none.
fn results(path: &Path, key: &str, files: &inputs::Files) -> BTreeMap<String, String> {
    let record = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines = record.lines();
    if lines.next() != Some(key) {
        return BTreeMap::new();
    }
    let result = |line: &str| {
        let (hash, rest) = line.split_once('\t')?;
        let (file, values) = rest.split_once('\t')?;
        let file: String = serde_json::from_str(file).ok()?;
        (files.hash(Path::new(&file)) == Ok(hash)).then(|| (file, values.to_owned()))
    };
    lines.filter_map(result).collect()
}

/// Add to `found` each module a query can import: a query refuses a name that starts with a small
/// letter, and a module is in the file of its name.
fn modules_under(root: &Path, dir: &Path, found: &mut BTreeSet<PathBuf>) -> Result<(), String> {
    let failed = |e| format!("{STEP}: reading {}: {e}", dir.display());
    for entry in std::fs::read_dir(root.join(dir)).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let name = entry.file_name();
        let path = dir.join(&name);
        let small =
            (name.to_str()).is_some_and(|n| n.starts_with(|c: char| c.is_ascii_lowercase()));
        if entry.file_type().map_err(failed)?.is_dir() {
            modules_under(root, &path, found)?;
        } else if !small && path.extension().is_some_and(|e| e == "tql") {
            found.insert(path);
        }
    }
    Ok(())
}

/// Returns the file `PATH` runs `program` from, its links resolved.
fn found(program: &str) -> Result<PathBuf, String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|file| file.is_file())
        .and_then(|file| file.canonicalize().ok())
        .ok_or_else(|| format!("{STEP}: {program} is not on PATH"))
}

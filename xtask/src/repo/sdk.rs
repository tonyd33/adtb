//! The client SDKs under `sdk`: no manifest declares a dependency, no file holds an em dash and
//! no source passes the length a source under `crates` may have.

use std::path::Path;

use super::Tree;

/// The most lines of a source.
const LINES: usize = 1500;

/// The keys of a `package.json` that name no package. Any other is refused, unread.
const KEYS: [&str; 8] = [
    "description",
    "engines",
    "exports",
    "license",
    "name",
    "private",
    "type",
    "version",
];

/// The manifests and lock files a package manager reads or writes besides a `package.json` and the
/// names [`managed`] knows by a part.
const MANAGED: [&str; 14] = [
    "Pipfile",
    "deno.json",
    "deno.jsonc",
    "environment.yaml",
    "environment.yml",
    "noxfile.py",
    "npm-shrinkwrap.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "pyproject.toml",
    "setup.cfg",
    "setup.py",
    "tox.ini",
];

/// The line that starts the metadata of a Python script, which can declare dependencies.
const SCRIPT: &str = "# /// script";

/// The directories a package manager installs into.
const INSTALLED: [&str; 2] = ["node_modules", "site-packages"];

/// Returns a line for each file under `sdk` that breaks a rule.
pub(super) fn problems(tree: &Tree) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for path in tree.under(Path::new("sdk")) {
        if !tree.is_file(path) {
            continue;
        }
        let shown = path.display();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        // A lock file may be no text.
        if managed(&name) {
            out.push(format!(
                "{shown}: a manifest or lock file this stage does not read; an SDK declares no \
                 dependency"
            ));
            continue;
        }
        if path
            .iter()
            .any(|part| INSTALLED.iter().any(|dir| part == *dir))
        {
            out.push(format!("{shown}: an installed package; an SDK has none"));
            continue;
        }
        let text = tree.read(path)?;
        if text.contains('\u{2014}') {
            out.push(format!("{shown}: holds an em dash"));
        }
        let lines = text.lines().count();
        if lines > LINES && path.extension().is_none_or(|e| e != "json") {
            out.push(format!("{shown}: {lines} lines, past {LINES}"));
        }
        if name == "package.json" {
            out.extend(declared(&text).map(|why| format!("{shown}: {why}")));
        }
        if name.ends_with(".py") && text.lines().any(|line| line.trim_end() == SCRIPT) {
            out.push(format!(
                "{shown}: holds the metadata of a script; an SDK declares no dependency"
            ));
        }
    }
    Ok(out)
}

/// Returns whether the file `name` is a manifest or lock file a package manager reads or writes.
fn managed(name: &str) -> bool {
    MANAGED.contains(&name)
        || ["constraints", "pylock", "requirements"]
            .iter()
            .any(|s| name.starts_with(s))
        || [".lock", ".lockb"].iter().any(|end| name.ends_with(end))
}

/// Returns why the `package.json` `text` may declare a dependency, if it may.
fn declared(text: &str) -> Option<String> {
    let json = match serde_json::from_str::<serde_json::Value>(text) {
        Ok(json) => json,
        Err(e) => return Some(format!("does not read as JSON: {e}")),
    };
    let Some(object) = json.as_object() else {
        return Some("holds no object".to_owned());
    };
    let other: Vec<_> = (object.keys())
        .filter(|key| !KEYS.contains(&key.as_str()))
        .collect();
    (!other.is_empty()).then(|| {
        format!("holds {other:?}; an SDK declares no dependency, and its keys are {KEYS:?}")
    })
}

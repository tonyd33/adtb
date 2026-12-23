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

/// The files a package manager reads or writes besides a `package.json`.
const MANAGED: [&str; 14] = [
    "Pipfile",
    "Pipfile.lock",
    "bun.lock",
    "deno.json",
    "npm-shrinkwrap.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "poetry.lock",
    "pyproject.toml",
    "setup.cfg",
    "setup.py",
    "uv.lock",
    "yarn.lock",
];

/// Returns a line for each file under `sdk` that breaks a rule.
pub(super) fn problems(tree: &Tree) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for path in tree.under(Path::new("sdk")) {
        if !tree.is_file(path) {
            continue;
        }
        let shown = path.display();
        let text = tree.read(path)?;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if text.contains('\u{2014}') {
            out.push(format!("{shown}: holds an em dash"));
        }
        let lines = text.lines().count();
        if lines > LINES && path.extension().is_none_or(|e| e != "json") {
            out.push(format!("{shown}: {lines} lines, past {LINES}"));
        }
        if name == "package.json" {
            out.extend(declared(&text).map(|why| format!("{shown}: {why}")));
        } else if MANAGED.contains(&&*name) || name.starts_with("requirements") {
            out.push(format!(
                "{shown}: a manifest or lock file this stage does not read; an SDK declares no \
                 dependency"
            ));
        } else if path.iter().any(|part| part == "node_modules") {
            out.push(format!("{shown}: an installed package; an SDK has none"));
        }
    }
    Ok(out)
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

//! The sources that modules a `cfg` gates hold.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use syn::ext::IdentExt;
use syn::{Attribute, Expr, ExprLit, Item, Lit, Meta};

/// Returns whether attributes gate what they annotate.
pub(super) type Gate = fn(&[Attribute]) -> bool;

/// A module a source declares in a file of its own.
struct Declared {
    /// The inline modules around the declaration, outermost first.
    inline: Vec<String>,
    name: String,
    path: Option<String>,
    /// Whether a gate sits on the declaration or an inline module around it.
    gated: bool,
}

/// A source with the modules it declares in files of their own.
struct Parsed {
    file: String,
    gated: bool,
    declared: Vec<Declared>,
}

/// Returns the sources under `root` that a module `gate` gates holds: each source of `files` whose
/// inner attributes `gate` holds of, the file of each module a source of `files` declares under
/// attributes it holds of, and every file the module tree of such a source reaches.
///
/// Returns an error naming a source that does not parse or a module of a gated source whose file
/// is not found.
pub(super) fn gated_files(
    root: &Path,
    files: &BTreeSet<String>,
    gate: Gate,
) -> Result<BTreeSet<String>, String> {
    let mut parsed = BTreeMap::new();
    for file in files {
        parsed.insert(file.clone(), parse(root, file, gate)?);
    }
    let path_targets: BTreeSet<PathBuf> = parsed
        .values()
        .flat_map(|p| {
            p.declared
                .iter()
                .filter(|d| d.inline.is_empty())
                .filter_map(|d| {
                    d.path
                        .as_ref()
                        .map(|path| normal(&parent(&p.file).join(path)))
                })
        })
        .collect();
    let mut queue = Vec::new();
    for p in parsed.values() {
        if p.gated {
            queue.push(p.file.clone());
        }
        for d in p.declared.iter().filter(|d| d.gated) {
            queue.push(child(root, &p.file, d, &path_targets)?);
        }
    }
    let mut gated = BTreeSet::new();
    while let Some(file) = queue.pop() {
        if !gated.insert(file.clone()) {
            continue;
        }
        if !parsed.contains_key(&file) {
            parsed.insert(file.clone(), parse(root, &file, gate)?);
        }
        for d in &parsed[&file].declared {
            queue.push(child(root, &file, d, &path_targets)?);
        }
    }
    Ok(gated)
}

fn parse(root: &Path, file: &str, gate: Gate) -> Result<Parsed, String> {
    let text =
        std::fs::read_to_string(root.join(file)).map_err(|e| format!("reading {file}: {e}"))?;
    let tree = syn::parse_file(&text).map_err(|e| format!("{file} does not parse: {e}"))?;
    let mut declared = Vec::new();
    collect(&tree.items, &mut Vec::new(), false, gate, &mut declared);
    Ok(Parsed {
        file: file.to_owned(),
        gated: gate(&tree.attrs),
        declared,
    })
}

fn collect(
    items: &[Item],
    inline: &mut Vec<String>,
    gated: bool,
    gate: Gate,
    out: &mut Vec<Declared>,
) {
    for item in items {
        let Item::Mod(m) = item else { continue };
        let gated = gated || gate(&m.attrs);
        let name = m.ident.unraw().to_string();
        match &m.content {
            Some((_, items)) => {
                inline.push(name);
                collect(items, inline, gated, gate, out);
                inline.pop();
            }
            None => out.push(Declared {
                inline: inline.clone(),
                name,
                path: path_attr(&m.attrs),
                gated,
            }),
        }
    }
}

fn path_attr(attrs: &[Attribute]) -> Option<String> {
    attrs.iter().find_map(|attr| match &attr.meta {
        Meta::NameValue(pair) if pair.path.is_ident("path") => match &pair.value {
            Expr::Lit(ExprLit {
                lit: Lit::Str(s), ..
            }) => Some(s.value()),
            _ => None,
        },
        _ => None,
    })
}

fn parent(file: &str) -> PathBuf {
    Path::new(file)
        .parent()
        .map_or_else(PathBuf::new, Path::to_path_buf)
}

/// Returns the file that holds module `d` of `file`, by the rules rustc resolves it with: a
/// `mod.rs`, a crate root or a file a `#[path]` names holds its children in its own directory,
/// any other file in the directory of its name; a `#[path]` outside inline modules is relative to
/// the directory of `file`.
fn child(
    root: &Path,
    file: &str,
    d: &Declared,
    path_targets: &BTreeSet<PathBuf>,
) -> Result<String, String> {
    let at = Path::new(file);
    let own = parent(file);
    let name_of = |p: &Path| {
        p.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned()
    };
    let mod_rs = matches!(
        name_of(at).as_str(),
        "mod.rs" | "lib.rs" | "main.rs" | "build.rs"
    ) || matches!(
        name_of(&own).as_str(),
        "bin" | "tests" | "benches" | "examples"
    ) || path_targets.contains(at);
    let found = match (&d.path, d.inline.is_empty()) {
        (Some(path), true) => vec![normal(&own.join(path))],
        (path, _) => {
            let mut dir = if mod_rs {
                own
            } else {
                own.join(at.file_stem().unwrap_or_default())
            };
            dir.extend(&d.inline);
            let candidates = match path {
                Some(path) => vec![dir.join(path)],
                None => vec![
                    dir.join(format!("{}.rs", d.name)),
                    dir.join(&d.name).join("mod.rs"),
                ],
            };
            candidates
                .iter()
                .map(|c| normal(c))
                .filter(|c| root.join(c).is_file())
                .collect()
        }
    };
    match found.as_slice() {
        [one] => one
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("{}: no UTF-8 path", one.display())),
        [] => Err(format!("{file}: no file holds the module {}", d.name)),
        _ => Err(format!(
            "{file}: both {0}.rs and {0}/mod.rs hold the module {0}",
            d.name
        )),
    }
}

/// Returns `path` with each `.` dropped and each `..` taking off the component before it.
fn normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

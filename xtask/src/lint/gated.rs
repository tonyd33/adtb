//! The sources that modules a `cfg` gates hold.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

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
    /// The attributes of the declaration and of the inline modules around it.
    attrs: Vec<Rc<Vec<Attribute>>>,
}

/// A source with the modules it declares in files of their own.
struct Parsed {
    /// Its inner attributes.
    attrs: Vec<Attribute>,
    declared: Vec<Declared>,
}

/// The sources under a root, each parsed once.
pub(super) struct Sources<'a> {
    root: &'a Path,
    parsed: BTreeMap<String, Parsed>,
}

impl<'a> Sources<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        let parsed = BTreeMap::new();
        Self { root, parsed }
    }

    /// Returns the sources under the root that a module `gate` gates holds: each source of `files`
    /// whose inner attributes `gate` holds of, the file of each module a source of `files` declares
    /// under attributes it holds of, and every file the module tree of such a source reaches.
    ///
    /// Returns an error naming a source that does not parse or a module of a gated source whose
    /// file is not found.
    pub(super) fn gated_files(
        &mut self,
        files: &BTreeSet<String>,
        gate: Gate,
    ) -> Result<BTreeSet<String>, String> {
        let root = self.root;
        let mut path_targets = BTreeSet::new();
        for file in files {
            let declared = self.parsed(file)?.declared.iter();
            path_targets.extend(
                (declared.filter(|d| d.inline.is_empty()))
                    .filter_map(|d| Some(normal(&parent(file).join(d.path.as_ref()?)))),
            );
        }
        let mut queue = Vec::new();
        for file in files {
            let p = self.parsed(file)?;
            if gate(&p.attrs) {
                queue.push(file.clone());
            }
            for d in p
                .declared
                .iter()
                .filter(|d| d.attrs.iter().any(|a| gate(a)))
            {
                queue.push(child(root, file, d, &path_targets)?);
            }
        }
        let mut gated = BTreeSet::new();
        while let Some(file) = queue.pop() {
            if !gated.insert(file.clone()) {
                continue;
            }
            for d in &self.parsed(&file)?.declared {
                queue.push(child(root, &file, d, &path_targets)?);
            }
        }
        Ok(gated)
    }

    fn parsed(&mut self, file: &str) -> Result<&Parsed, String> {
        match self.parsed.entry(file.to_owned()) {
            Entry::Occupied(held) => Ok(held.into_mut()),
            Entry::Vacant(free) => Ok(free.insert(parse(self.root, file)?)),
        }
    }
}

fn parse(root: &Path, file: &str) -> Result<Parsed, String> {
    let text =
        std::fs::read_to_string(root.join(file)).map_err(|e| format!("reading {file}: {e}"))?;
    let tree = syn::parse_file(&text).map_err(|e| format!("{file} does not parse: {e}"))?;
    let mut declared = Vec::new();
    collect(tree.items, &mut Vec::new(), &[], &mut declared);
    Ok(Parsed {
        attrs: tree.attrs,
        declared,
    })
}

fn collect(
    items: Vec<Item>,
    inline: &mut Vec<String>,
    around: &[Rc<Vec<Attribute>>],
    out: &mut Vec<Declared>,
) {
    for item in items {
        let Item::Mod(m) = item else { continue };
        let path = path_attr(&m.attrs);
        let attrs = [around, &[Rc::new(m.attrs)]].concat();
        let name = m.ident.unraw().to_string();
        match m.content {
            Some((_, items)) => {
                inline.push(name);
                collect(items, inline, &attrs, out);
                inline.pop();
            }
            None => out.push(Declared {
                inline: inline.clone(),
                name,
                path,
                attrs,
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

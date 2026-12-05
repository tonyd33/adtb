//! Which workspace member holds each Rust source the size stage counts, and whether the source is
//! test code, from each member's module tree.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use proc_macro2::{TokenStream, TokenTree};
use serde::Deserialize;
use syn::ext::IdentExt;
use syn::visit::Visit;
use syn::{Attribute, Expr, ExprLit, Lit, LitStr, Meta};

use super::STEP;
use super::blank::TestCode;
use crate::cfg::gated;
use crate::repo;
use crate::step;
use crate::workspace::Workspace;

/// The budget a source counts in. `Prod` orders first: a source any production path reaches is
/// production code.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(super) enum Kind {
    Prod,
    Test,
}

impl Kind {
    pub(super) fn row(self) -> &'static str {
        match self {
            Self::Prod => "prod",
            Self::Test => "test",
        }
    }
}

/// A source the stage counts: the directory of its member, from the root, its budget, and, for a
/// production source holding code compiled only for tests, its text with that code blanked.
pub(super) struct Source {
    pub(super) member: String,
    pub(super) kind: Kind,
    pub(super) blanked: Option<String>,
}

/// Each source the stage counts, by its path from the root, each site the stage cannot resolve
/// with how many times its source holds it, and a line for each module or `include!` naming a
/// file the stage refuses.
pub(super) struct Sources {
    pub(super) files: BTreeMap<String, Source>,
    pub(super) sites: BTreeMap<String, u64>,
    pub(super) problems: Vec<String>,
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    manifest_path: PathBuf,
    targets: Vec<Target>,
    metadata: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Target {
    kind: Vec<String>,
    src_path: PathBuf,
}

/// A workspace member: its directory from the root, that directory as text, whether its manifest says `test-support =
/// true` under `[package.metadata.adtb]`, and the root source of each target with its budget.
struct Member {
    dir: PathBuf,
    name: String,
    test_support: bool,
    roots: Vec<(PathBuf, Kind)>,
}

/// Returns every Rust source git tracks or would track in `workspace` and every one a member's module tree
/// reaches, each with its member and budget.
///
/// A source counts as test code when its member is a test-support crate, or when no module tree
/// reaches it but through a test target or code under a `cfg` that implies `test` or the feature
/// `testing`, or when none reaches it at all and it lies under its member's `tests` directory.
/// Every other source is production code, but for the code in it under such a `cfg`.
pub(super) fn sources(workspace: &Workspace) -> Result<Sources, String> {
    let root = &workspace.root;
    let members = members(workspace)?;
    let tracked = tracked(root)?;
    let walks: Vec<_> = std::thread::scope(|scope| {
        let walks: Vec<_> = members
            .iter()
            .map(|member| scope.spawn(|| walk(root, member)))
            .collect();
        walks
            .into_iter()
            .map(std::thread::ScopedJoinHandle::join)
            .collect()
    });
    let mut reached: BTreeMap<PathBuf, BTreeSet<Kind>> = BTreeMap::new();
    let mut problems = Vec::new();
    let mut sites_of = BTreeMap::new();
    let mut blanked = BTreeMap::new();
    for done in walks {
        let done = done.map_err(|_| format!("{STEP}: a thread walking a module tree panicked"))?;
        for (file, kinds) in done.reached {
            reached.entry(file).or_default().extend(kinds);
        }
        sites_of.extend(done.sites);
        blanked.extend(done.blanked);
        problems.extend(done.problems);
    }
    let mut sites = BTreeMap::new();
    for (site, count) in sites_of.into_values().flatten() {
        *sites.entry(site).or_default() += count;
    }
    let paths: BTreeSet<PathBuf> = tracked.into_iter().chain(reached.keys().cloned()).collect();
    let mut files = BTreeMap::new();
    for path in paths {
        let Some(name) = path.to_str() else {
            problems.push(format!("{} is no UTF-8 path", path.display()));
            continue;
        };
        let Some(member) = members
            .iter()
            .filter(|m| path.starts_with(&m.dir))
            .max_by_key(|m| m.dir.components().count())
        else {
            problems.push(format!(
                "{name} is in no workspace member: move it into one"
            ));
            continue;
        };
        let reached = reached.get(&path);
        let kind = if member.test_support {
            Kind::Test
        } else {
            match reached {
                Some(kinds) => kinds.first().copied().unwrap_or(Kind::Prod),
                None if path.starts_with(member.dir.join("tests")) => Kind::Test,
                None => Kind::Prod,
            }
        };
        let member = member.name.clone();
        let blanked = blanked.remove(&path).filter(|_| kind == Kind::Prod);
        files.insert(
            name.to_owned(),
            Source {
                member,
                kind,
                blanked,
            },
        );
    }
    Ok(Sources {
        files,
        sites,
        problems,
    })
}

/// Returns each workspace member as `cargo metadata` reports it.
fn members(workspace: &Workspace) -> Result<Vec<Member>, String> {
    let output = step::output(
        STEP,
        workspace
            .cargo(&["metadata"])
            .args(["--format-version", "1", "--no-deps"]),
    )?;
    let metadata: Metadata = serde_json::from_slice(&output)
        .map_err(|e| format!("{STEP}: cargo metadata printed no workspace: {e}"))?;
    let from_root = |path: &Path| {
        path.strip_prefix(&workspace.root)
            .map(Path::to_path_buf)
            .map_err(|_| format!("{STEP}: {} is outside the workspace", path.display()))
    };
    let mut members = Vec::new();
    for package in metadata.packages {
        let dir = from_root(package.manifest_path.parent().unwrap_or(Path::new("")))?;
        if dir.as_os_str().is_empty() {
            return Err(format!(
                "{STEP}: the size stage keys budgets by member directory and a member sits at the root"
            ));
        }
        let test_support = package
            .metadata
            .as_ref()
            .is_some_and(|m| m["adtb"]["test-support"] == true);
        let roots = package
            .targets
            .iter()
            .map(|target| {
                let kind = if target.kind.iter().any(|k| k == "test") {
                    Kind::Test
                } else {
                    Kind::Prod
                };
                Ok((from_root(&target.src_path)?, kind))
            })
            .collect::<Result<_, String>>()?;
        let name = dir
            .to_str()
            .ok_or_else(|| format!("{STEP}: {} is no UTF-8 path", dir.display()))?
            .to_owned();
        members.push(Member {
            dir,
            name,
            test_support,
            roots,
        });
    }
    Ok(members)
}

/// A source to read: where its `mod` declarations look for their files, and its budget.
struct Entry {
    file: PathBuf,
    /// The directory a `#[path]` of the source resolves against.
    dir: PathBuf,
    /// For a source named `NAME.rs` loaded without `#[path]`, `NAME`: a `mod` declaration without
    /// `#[path]` looks for its file under `dir/NAME`.
    relative: Option<String>,
    kind: Kind,
    included: bool,
}

/// A source read whole, or the statements of a source `include!` reads.
enum Parsed {
    File(syn::File),
    Block(syn::Block),
}

/// The walk of one member's module trees.
struct Walk<'a> {
    root: &'a Path,
    member: PathBuf,
    /// Each source reached, with the budgets of the paths that reached it.
    reached: BTreeMap<PathBuf, BTreeSet<Kind>>,
    /// The sites of each source read, by a line naming each and its source; a source read again
    /// gives the same sites.
    sites: BTreeMap<PathBuf, BTreeMap<String, u64>>,
    /// The text of each source read as production code that holds code compiled only for tests,
    /// with that code blanked.
    blanked: BTreeMap<PathBuf, String>,
    queue: Vec<Entry>,
    problems: Vec<String>,
}

impl Walk<'_> {
    fn run(&mut self) {
        while let Some(entry) = self.queue.pop() {
            let kinds = self.reached.entry(entry.file.clone()).or_default();
            if kinds.contains(&Kind::Prod) || !kinds.insert(entry.kind) {
                continue;
            }
            self.read(&entry);
        }
    }

    fn read(&mut self, entry: &Entry) {
        let name = entry.file.display().to_string();
        let text = match std::fs::read_to_string(self.root.join(&entry.file)) {
            Ok(text) => text,
            Err(e) => {
                self.problems.push(format!("{name}: reading it: {e}"));
                return;
            }
        };
        let parsed = match syn::parse_file(&text) {
            Ok(file) => Ok(Parsed::File(file)),
            Err(_) if entry.included => {
                syn::parse_str::<syn::Block>(&format!("{{{text}}}")).map(Parsed::Block)
            }
            Err(e) => Err(e),
        };
        let mut kind = entry.kind;
        if let Ok(Parsed::File(file)) = &parsed
            && gated(&file.attrs)
        {
            kind = Kind::Test;
            self.mark(&entry.file, kind);
        }
        if kind == Kind::Prod
            && let Ok(parsed) = &parsed
        {
            self.blank(&entry.file, &text, parsed);
        }
        let mut items = Items {
            walk: self,
            file: &entry.file,
            dir: entry.dir.clone(),
            relative: entry.relative.clone(),
            kind,
            sites: BTreeMap::new(),
        };
        match parsed {
            Ok(Parsed::File(file)) => items.visit_file(&file),
            Ok(Parsed::Block(block)) => items.visit_block(&block),
            Err(e) => items.problem(format_args!("the size stage cannot parse it: {e}")),
        }
        let sites = items.sites;
        self.sites.insert(entry.file.clone(), sites);
    }

    /// Keep the text of `file` with its code compiled only for tests blanked, when it holds any,
    /// or name `file` in a problem when the blanked text no longer parses.
    fn blank(&mut self, file: &Path, text: &str, parsed: &Parsed) {
        let mut found = TestCode::default();
        let shift = match parsed {
            Parsed::File(parsed) => {
                found.visit_file(parsed);
                let bom = if text.starts_with('\u{feff}') { 3 } else { 0 };
                let head = bom + parsed.shebang.as_ref().map_or(0, String::len);
                isize::try_from(head).unwrap_or(isize::MAX)
            }
            Parsed::Block(parsed) => {
                found.visit_block(parsed);
                -1
            }
        };
        let reparsed = found.blank(text, shift).and_then(|blanked| {
            let Some(blanked) = blanked else {
                return Ok(None);
            };
            match parsed {
                Parsed::File(_) => syn::parse_file(&blanked).map(drop),
                Parsed::Block(_) => {
                    syn::parse_str::<syn::Block>(&format!("{{{blanked}}}")).map(drop)
                }
            }
            .map_err(|e| format!("it no longer parses: {e}"))?;
            Ok(Some(blanked))
        });
        match reparsed {
            Ok(Some(blanked)) => {
                self.blanked.insert(file.to_path_buf(), blanked);
            }
            Ok(None) => {}
            Err(e) => self.problems.push(format!(
                "{}: blanking its code compiled only for tests: {e}",
                file.display()
            )),
        }
    }

    fn mark(&mut self, file: &Path, kind: Kind) {
        self.blanked.remove(file);
        let kinds = self.reached.entry(file.to_path_buf()).or_default();
        kinds.clear();
        kinds.insert(kind);
    }

    /// Returns `relative` resolved against `dir`, or names `what` in a problem of `file` when the
    /// result leaves the member or is no `.rs` file.
    fn target(&mut self, file: &Path, what: &str, dir: &Path, relative: &str) -> Option<PathBuf> {
        let resolved = repo::join(dir, relative).filter(|path| path.starts_with(&self.member));
        match resolved {
            Some(path) if path.extension().is_some_and(|e| e == "rs") => Some(path),
            Some(path) => {
                self.problems.push(format!(
                    "{}: {what} names {}, which is no .rs file: name a Rust source",
                    file.display(),
                    path.display()
                ));
                None
            }
            None => {
                self.problems.push(format!(
                    "{}: {what} names {relative:?}, outside {}: name a source of the member",
                    file.display(),
                    self.member.display()
                ));
                None
            }
        }
    }
}

/// The items of one source, read with the module the walk is in.
struct Items<'w, 'a> {
    walk: &'w mut Walk<'a>,
    file: &'w Path,
    dir: PathBuf,
    relative: Option<String>,
    kind: Kind,
    sites: BTreeMap<String, u64>,
}

impl Items<'_, '_> {
    fn site(&mut self, what: impl std::fmt::Display) {
        let site = format!("{}: {what}", self.file.display());
        *self.sites.entry(site).or_default() += 1;
    }

    fn problem(&mut self, what: impl std::fmt::Display) {
        self.walk
            .problems
            .push(format!("{}: {what}", self.file.display()));
    }

    fn queue(&mut self, file: PathBuf, dir: PathBuf, relative: Option<String>, kind: Kind) {
        self.walk.queue.push(Entry {
            file,
            dir,
            relative,
            kind,
            included: false,
        });
    }

    /// Queue the file of the module `name` declared without a body.
    fn module_file(&mut self, name: &str, path: Option<String>, kind: Kind) {
        if let Some(path) = path {
            let what = format!("#[path] of mod {name}");
            let dir = self.dir.clone();
            if let Some(file) = self.walk.target(self.file, &what, &dir, &path) {
                let dir = file.parent().unwrap_or(Path::new("")).to_path_buf();
                self.queue(file, dir, None, kind);
            }
            return;
        }
        let base = match &self.relative {
            Some(relative) => self.dir.join(relative),
            None => self.dir.clone(),
        };
        let flat = base.join(format!("{name}.rs"));
        let nested = base.join(name).join("mod.rs");
        let exists = |path: &Path| self.walk.root.join(path).is_file();
        match (exists(&flat), exists(&nested)) {
            (true, false) => self.queue(flat, base, Some(name.to_owned()), kind),
            (false, true) => self.queue(nested, base.join(name), None, kind),
            (true, true) => self.problem(format_args!(
                "mod {name} names both {} and {}",
                flat.display(),
                nested.display()
            )),
            (false, false) => self.problem(format_args!(
                "mod {name} names neither {} nor {}",
                flat.display(),
                nested.display()
            )),
        }
    }

    fn include(&mut self, mac: &syn::Macro) {
        if let Ok(path) = mac.parse_body::<LitStr>() {
            let dir = self.file.parent().unwrap_or(Path::new("")).to_path_buf();
            if let Some(file) = self.walk.target(self.file, "include!", &dir, &path.value()) {
                self.walk.queue.push(Entry {
                    file,
                    dir: self.dir.clone(),
                    relative: self.relative.clone(),
                    kind: self.kind,
                    included: true,
                });
            }
        } else {
            self.site(format_args!("include!({})", mac.tokens));
        }
    }

    /// Note a site named `label` when the tokens of `mac` hold any of `words`.
    fn holding(&mut self, label: &str, mac: &syn::Macro, words: &[&str]) {
        let mut found = BTreeSet::new();
        idents(&mac.tokens, words, &mut found);
        if !found.is_empty() {
            let found: Vec<_> = found.into_iter().collect();
            self.site(format_args!("{label} holds {}", found.join(", ")));
        }
    }
}

impl<'ast> Visit<'ast> for Items<'_, '_> {
    fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
        let name = module.ident.to_string();
        let conditional = module.attrs.iter().any(|attr| {
            attr.path().is_ident("cfg_attr")
                && match &attr.meta {
                    Meta::List(list) => {
                        let mut found = BTreeSet::new();
                        idents(&list.tokens, &["path"], &mut found);
                        !found.is_empty()
                    }
                    _ => true,
                }
        });
        if conditional {
            self.site(format_args!("mod {name} with a path under cfg_attr"));
            return;
        }
        let kind = if gated(&module.attrs) {
            Kind::Test
        } else {
            self.kind
        };
        let path = match path_attr(&module.attrs) {
            Ok(path) => path,
            Err(e) => {
                self.problem(format_args!("mod {name}: {e}"));
                return;
            }
        };
        let Some((_, items)) = &module.content else {
            self.module_file(&name, path, kind);
            return;
        };
        let dir = match path {
            Some(path) => match repo::join(&self.dir, &path)
                .filter(|dir| dir.starts_with(&self.walk.member))
                .ok_or(path)
            {
                Ok(dir) => dir,
                Err(path) => {
                    let member = self.walk.member.display().to_string();
                    self.problem(format_args!(
                        "#[path] of mod {name} names {path:?}, outside {member}: name a directory of the member"
                    ));
                    return;
                }
            },
            None => {
                let mut dir = self.dir.clone();
                if let Some(relative) = &self.relative {
                    dir.push(relative);
                }
                dir.push(&name);
                dir
            }
        };
        let outer = (
            std::mem::replace(&mut self.dir, dir),
            self.relative.take(),
            std::mem::replace(&mut self.kind, kind),
        );
        for item in items {
            self.visit_item(item);
        }
        (self.dir, self.relative, self.kind) = outer;
    }

    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        match &item.ident {
            Some(name) if item.mac.path.is_ident("macro_rules") => {
                self.holding(&format!("macro_rules! {name}"), &item.mac, RULE_WORDS);
            }
            _ => self.visit_macro(&item.mac),
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let name = mac
            .path
            .segments
            .last()
            .map(|segment| segment.ident.unraw().to_string())
            .unwrap_or_default();
        match name.as_str() {
            "include" => self.include(mac),
            "macro_rules" => self.holding("macro_rules!", mac, RULE_WORDS),
            _ => self.holding(&format!("{name}!"), mac, CODE_WORDS),
        }
    }

    fn visit_use_name(&mut self, used: &'ast syn::UseName) {
        if used.ident.unraw() == "include" {
            self.site("use of include");
        }
    }

    fn visit_use_rename(&mut self, used: &'ast syn::UseRename) {
        if used.ident.unraw() == "include" {
            self.site(format_args!("use of include as {}", used.rename));
        }
    }
}

/// The identifiers whose presence in a macro's tokens can declare a module or read a file the
/// stage does not follow.
const CODE_WORDS: &[&str] = &["mod", "include"];

/// The identifiers a `macro_rules!` body may not hold.
const RULE_WORDS: &[&str] = &["mod", "include", "include_str", "include_bytes", "path"];

/// Add each of `words` that `tokens` holds as an identifier, raw or not, at any depth, to `found`.
fn idents(tokens: &TokenStream, words: &[&str], found: &mut BTreeSet<String>) {
    for tree in tokens.clone() {
        match tree {
            TokenTree::Group(group) => idents(&group.stream(), words, found),
            TokenTree::Ident(ident) => {
                let word = ident.unraw().to_string();
                if words.contains(&word.as_str()) {
                    found.insert(word);
                }
            }
            TokenTree::Punct(_) | TokenTree::Literal(_) => {}
        }
    }
}

/// Returns the path a `#[path = ".."]` among `attrs` names.
fn path_attr(attrs: &[Attribute]) -> Result<Option<String>, String> {
    let mut found = None;
    for attr in attrs {
        if !attr.path().is_ident("path") {
            continue;
        }
        let Meta::NameValue(pair) = &attr.meta else {
            return Err("a #[path] that names no string".to_owned());
        };
        let Expr::Lit(ExprLit {
            lit: Lit::Str(path),
            ..
        }) = &pair.value
        else {
            return Err("a #[path] that names no string".to_owned());
        };
        if found.replace(path.value()).is_some() {
            return Err("two #[path] attributes".to_owned());
        }
    }
    Ok(found)
}

/// Returns each Rust source in the checkout at `root` that git tracks or would track, which jj
/// tracks: those its index lists and those its ignore rules leave, without the ones the working
/// copy deleted.
fn tracked(root: &Path) -> Result<Vec<PathBuf>, String> {
    let listed = step::output(
        STEP,
        Command::new("git").arg("-C").arg(root).args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            "*.rs",
        ]),
    )?;
    Ok(listed
        .split(|&byte| byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| PathBuf::from(OsStr::from_bytes(path)))
        .filter(|path| root.join(path).is_file())
        .collect())
}

/// Returns the walk of each module tree of `member`.
fn walk<'a>(root: &'a Path, member: &Member) -> Walk<'a> {
    let mut walk = Walk {
        root,
        member: member.dir.clone(),
        reached: BTreeMap::new(),
        sites: BTreeMap::new(),
        blanked: BTreeMap::new(),
        queue: Vec::new(),
        problems: Vec::new(),
    };
    for (file, kind) in &member.roots {
        let dir = file.parent().unwrap_or(Path::new("")).to_path_buf();
        walk.queue.push(Entry {
            file: file.clone(),
            dir,
            relative: None,
            kind: *kind,
            included: false,
        });
    }
    walk.run();
    walk
}

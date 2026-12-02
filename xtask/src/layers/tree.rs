//! The module tree of one crate, read with syn from its root source: each module's items, its
//! imports and its glob imports, without the items compiled only for tests.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use syn::punctuated::Punctuated;
use syn::visit::Visit;
use syn::{Attribute, Item, Meta, Token, UseTree};

use crate::repo;

/// The index of a module in `Crate::modules`; the crate root is 0.
pub(super) type ModId = usize;

/// The crate root's index.
pub(super) const ROOT: ModId = 0;

/// What a name of a module stands for.
#[derive(Clone, Copy, Debug)]
pub(super) enum Def {
    Module(ModId),
    /// An item the module defines; `local` when only its own code can name it, as an item in a
    /// function body.
    Item {
        local: bool,
    },
    /// A `macro_rules!` the module defines, `local` as for an item.
    Macro {
        local: bool,
    },
}

impl Def {
    pub(super) fn local(self) -> bool {
        match self {
            Self::Module(_) => false,
            Self::Item { local } | Self::Macro { local } => local,
        }
    }
}

/// A path a `use` names, from the module it is written in. A path starting `::` holds `"::"` first.
#[derive(Clone, Debug)]
pub(super) struct Import {
    pub(super) origin: ModId,
    pub(super) path: Vec<String>,
    /// Written in a function body, so only its own module's code sees it.
    pub(super) local: bool,
}

/// One leaf of a `use` tree: the name it binds, none for `_` or a glob, and the path it names.
pub(super) struct Leaf {
    pub(super) binding: Option<String>,
    pub(super) path: Vec<String>,
    pub(super) glob: bool,
}

#[derive(Default)]
pub(super) struct Module {
    pub(super) parent: Option<ModId>,
    /// The top-level module it lies in, none for the crate root.
    pub(super) top: Option<String>,
    pub(super) defs: BTreeMap<String, Vec<Def>>,
    pub(super) imports: BTreeMap<String, Vec<Import>>,
    pub(super) globs: Vec<Import>,
    /// Declared `#[macro_use]`, so its `macro_rules!` stay in scope past it in its parent.
    pub(super) macro_use: bool,
}

/// The source of one file of a module.
pub(super) struct Body {
    pub(super) module: ModId,
    pub(super) file: PathBuf,
    pub(super) parsed: syn::File,
}

/// A crate's modules, the parsed source of each module read from a file, and a line for each
/// source the stage cannot follow.
#[derive(Default)]
pub(super) struct Crate {
    pub(super) modules: Vec<Module>,
    pub(super) bodies: Vec<Body>,
    /// The names an `extern crate` in the crate root binds in every module, with the path each
    /// stands for.
    pub(super) prelude: BTreeMap<String, Vec<String>>,
    pub(super) problems: Vec<String>,
}

impl Crate {
    /// Returns the crate whose root source is `file` under `root`.
    pub(super) fn load(root: &Path, file: &Path) -> Self {
        let mut krate = Self {
            modules: vec![Module::default()],
            ..Self::default()
        };
        let dir = file.parent().unwrap_or(Path::new("")).to_path_buf();
        krate.file(root, ROOT, file, dir);
        krate
    }

    /// Returns each top-level module by name.
    pub(super) fn tops(&self) -> BTreeMap<String, ModId> {
        self.modules[ROOT]
            .defs
            .iter()
            .flat_map(|(name, defs)| {
                defs.iter().filter_map(move |def| match def {
                    Def::Module(id) => Some((name.clone(), *id)),
                    Def::Item { .. } | Def::Macro { .. } => None,
                })
            })
            .collect()
    }

    /// Returns the child module `name` of `module`.
    pub(super) fn child(&self, module: ModId, name: &str) -> Option<ModId> {
        self.modules[module]
            .defs
            .get(name)?
            .iter()
            .find_map(|def| match def {
                Def::Module(id) => Some(*id),
                Def::Item { .. } | Def::Macro { .. } => None,
            })
    }

    /// Returns each module whose `macro_rules!` named `name` a bare call in `module` reaches by
    /// textual scope: those of the nearest of `module` and its ancestors that holds one, itself or
    /// through its `#[macro_use]` modules.
    pub(super) fn textual(&self, module: ModId, name: &str) -> Vec<ModId> {
        let mut level = Some(module);
        while let Some(at) = level {
            let mut found = Vec::new();
            self.macro_use(at, name, &mut found);
            if !found.is_empty() {
                return found;
            }
            level = self.modules[at].parent;
        }
        Vec::new()
    }

    fn macro_use(&self, module: ModId, name: &str, found: &mut Vec<ModId>) {
        let data = &self.modules[module];
        if data
            .defs
            .get(name)
            .is_some_and(|defs| defs.iter().any(|d| matches!(d, Def::Macro { .. })))
        {
            found.push(module);
        }
        for defs in data.defs.values() {
            for def in defs {
                if let Def::Module(child) = *def
                    && self.modules[child].macro_use
                {
                    self.macro_use(child, name, found);
                }
            }
        }
    }

    fn file(&mut self, root: &Path, module: ModId, file: &Path, dir: PathBuf) {
        let shown = file.display();
        let text = match std::fs::read_to_string(root.join(file)) {
            Ok(text) => text,
            Err(e) => return self.problems.push(format!("{shown}: reading it: {e}")),
        };
        let parsed = match syn::parse_file(&text) {
            Ok(parsed) => parsed,
            Err(e) => {
                return self
                    .problems
                    .push(format!("{shown}: the layers stage cannot parse it: {e}"));
            }
        };
        if gated(&parsed.attrs) {
            return;
        }
        let place = Place {
            file,
            dir,
            inline: false,
        };
        self.items(root, module, &place, &parsed.items);
        self.bodies.push(Body {
            module,
            file: file.to_path_buf(),
            parsed,
        });
    }

    fn items(&mut self, root: &Path, module: ModId, place: &Place, items: &[Item]) {
        for item in items.iter().filter(|item| !gated(attrs(item))) {
            match item {
                Item::Mod(inner) => self.module(root, module, place, inner),
                Item::Use(used) => {
                    let mut leaves = Vec::new();
                    leaves_of(&used.tree, &prefix(used), &mut leaves);
                    self.import(module, leaves, false);
                }
                Item::ExternCrate(krate) => self.extern_crate(module, krate),
                _ => {
                    if let Some((name, def)) = defined(item, false) {
                        self.export(module, item, &name);
                        self.define(module, name, def);
                    }
                    let mut locals = Locals::default();
                    syn::visit::visit_item(&mut locals, item);
                    self.locals(module, place.file, locals);
                }
            }
        }
    }

    fn module(&mut self, root: &Path, parent: ModId, place: &Place, inner: &syn::ItemMod) {
        let name = inner.ident.to_string();
        let file = place.file;
        let path = match path_attr(&inner.attrs) {
            Ok(path) => path,
            Err(e) => {
                return self
                    .problems
                    .push(format!("{}: mod {name}: {e}", file.display()));
            }
        };
        if path.is_some() && (place.inline || inner.content.is_some()) {
            return self.problems.push(format!(
                "{}: mod {name} has a #[path] on or inside an inline module, which the layers stage does not follow: move the module to a file",
                file.display()
            ));
        }
        let top = self.modules[parent]
            .top
            .clone()
            .or_else(|| Some(name.clone()));
        let id = self.modules.len();
        self.modules.push(Module {
            parent: Some(parent),
            top,
            macro_use: inner.attrs.iter().any(|a| a.path().is_ident("macro_use")),
            ..Module::default()
        });
        self.define(parent, name.clone(), Def::Module(id));
        let below = place.dir.join(&name);
        if let Some((_, items)) = &inner.content {
            let place = Place {
                file,
                dir: below,
                inline: true,
            };
            return self.items(root, id, &place, items);
        }
        if let Some(path) = path {
            let here = file.parent().unwrap_or(Path::new(""));
            return match repo::join(here, &path).filter(|p| root.join(p).is_file()) {
                Some(target) => {
                    let dir = target.parent().unwrap_or(Path::new("")).to_path_buf();
                    self.file(root, id, &target, dir);
                }
                None => self.problems.push(format!(
                    "{}: the #[path] of mod {name} names {path:?}, which is no file",
                    file.display()
                )),
            };
        }
        let flat = place.dir.join(format!("{name}.rs"));
        let nested = below.join("mod.rs");
        match (root.join(&flat).is_file(), root.join(&nested).is_file()) {
            (true, false) => self.file(root, id, &flat, below),
            (false, true) => self.file(root, id, &nested, below),
            (both, _) => self.problems.push(format!(
                "{}: mod {name} names {} {} and {}",
                file.display(),
                if both { "both" } else { "neither" },
                flat.display(),
                nested.display()
            )),
        }
    }

    fn define(&mut self, module: ModId, name: String, def: Def) {
        self.modules[module].defs.entry(name).or_default().push(def);
    }

    /// Bind `item`, when it is a `#[macro_export]` macro named `name` of `module`, in the crate
    /// root.
    fn export(&mut self, module: ModId, item: &Item, name: &str) {
        if exported(item) {
            self.export_name(module, name);
        }
    }

    fn export_name(&mut self, module: ModId, name: &str) {
        if module != ROOT {
            let import = Import {
                origin: module,
                path: vec![name.to_owned()],
                local: false,
            };
            let imports = &mut self.modules[ROOT].imports;
            imports.entry(name.to_owned()).or_default().push(import);
        }
    }

    /// Bind the name an `extern crate` gives in `module`, and in every module when `module` is
    /// the root.
    fn extern_crate(&mut self, module: ModId, krate: &syn::ItemExternCrate) {
        let Some(leaf) = extern_leaf(krate) else {
            return;
        };
        if module == ROOT
            && let Some(binding) = &leaf.binding
        {
            self.prelude.insert(binding.clone(), leaf.path.clone());
        }
        self.import(module, vec![leaf], false);
    }

    fn import(&mut self, module: ModId, leaves: Vec<Leaf>, local: bool) {
        for leaf in leaves {
            let import = Import {
                origin: module,
                path: leaf.path,
                local,
            };
            if leaf.glob {
                self.modules[module].globs.push(import);
            } else if let Some(binding) = leaf.binding {
                let imports = &mut self.modules[module].imports;
                imports.entry(binding).or_default().push(import);
            }
        }
    }

    fn locals(&mut self, module: ModId, file: &Path, locals: Locals) {
        for (name, def) in locals.defs {
            self.define(module, name, def);
        }
        for name in &locals.exported {
            self.export_name(module, name);
        }
        self.import(module, locals.leaves, true);
        for name in locals.modules {
            self.problems.push(format!(
                "{}: mod {name} inside a block, which the layers stage does not follow: move it to the module",
                file.display()
            ));
        }
    }
}

/// Where a module's items are read: the file holding them, the directory a `mod` without a body
/// looks for its file in, and whether they lie in an inline module.
struct Place<'a> {
    file: &'a Path,
    dir: PathBuf,
    inline: bool,
}

/// Returns the path a `#[path = ".."]` among `attrs` names.
fn path_attr(attrs: &[Attribute]) -> Result<Option<String>, String> {
    let mut found = None;
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("path")) {
        let Meta::NameValue(pair) = &attr.meta else {
            return Err("a #[path] that names no string".to_owned());
        };
        let syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(path),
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

/// The items and imports written in the bodies of one module-level item.
#[derive(Default)]
struct Locals {
    defs: Vec<(String, Def)>,
    exported: Vec<String>,
    leaves: Vec<Leaf>,
    modules: Vec<String>,
}

impl<'ast> Visit<'ast> for Locals {
    fn visit_item(&mut self, item: &'ast Item) {
        if gated(attrs(item)) {
            return;
        }
        match item {
            Item::Use(used) => leaves_of(&used.tree, &prefix(used), &mut self.leaves),
            Item::Mod(inner) => self.modules.push(inner.ident.to_string()),
            Item::ExternCrate(krate) => self.leaves.extend(extern_leaf(krate)),
            _ => {
                if let Some((name, def)) = defined(item, true) {
                    if exported(item) {
                        self.exported.push(name.clone());
                    }
                    self.defs.push((name, def));
                }
                syn::visit::visit_item(self, item);
            }
        }
    }
}

fn prefix(used: &syn::ItemUse) -> Vec<String> {
    if used.leading_colon.is_some() {
        vec!["::".to_owned()]
    } else {
        Vec::new()
    }
}

/// Add each leaf of `tree` under the path `prefix` to `out`.
pub(super) fn leaves_of(tree: &UseTree, prefix: &[String], out: &mut Vec<Leaf>) {
    let path = |name: &str| {
        let mut path = prefix.to_vec();
        if name != "self" {
            path.push(name.to_owned());
        }
        path
    };
    let bound = |name: &str| {
        if name == "self" {
            prefix.last().cloned()
        } else {
            Some(name.to_owned())
        }
    };
    match tree {
        UseTree::Path(inner) => leaves_of(&inner.tree, &path(&inner.ident.to_string()), out),
        UseTree::Name(name) => {
            let name = name.ident.to_string();
            out.push(Leaf {
                binding: bound(&name),
                path: path(&name),
                glob: false,
            });
        }
        UseTree::Rename(renamed) => {
            let name = renamed.ident.to_string();
            let rename = renamed.rename.to_string();
            out.push(Leaf {
                binding: (rename != "_").then_some(rename),
                path: path(&name),
                glob: false,
            });
        }
        UseTree::Glob(_) => out.push(Leaf {
            binding: None,
            path: prefix.to_vec(),
            glob: true,
        }),
        UseTree::Group(group) => {
            for tree in &group.items {
                leaves_of(tree, prefix, out);
            }
        }
    }
}

/// Returns the leaf an `extern crate` binds: `crate` for `self`, the crate outside for any other,
/// none for `as _`.
fn extern_leaf(krate: &syn::ItemExternCrate) -> Option<Leaf> {
    let named = krate.ident.to_string();
    let binding = match &krate.rename {
        Some((_, rename)) => rename.to_string(),
        None => named.clone(),
    };
    let path = if named == "self" {
        vec!["crate".to_owned()]
    } else {
        vec!["::".to_owned(), named]
    };
    (binding != "_").then_some(Leaf {
        binding: Some(binding),
        path,
        glob: false,
    })
}

fn exported(item: &Item) -> bool {
    matches!(item, Item::Macro(_))
        && attrs(item)
            .iter()
            .any(|a| a.path().is_ident("macro_export"))
}

/// Returns the name `item` defines in its module's namespaces and what it stands for, none for a
/// module, an import, an impl or a macro call.
fn defined(item: &Item, local: bool) -> Option<(String, Def)> {
    if let Item::Macro(mac) = item {
        let name = mac.ident.as_ref()?;
        return mac
            .mac
            .path
            .is_ident("macro_rules")
            .then(|| (name.to_string(), Def::Macro { local }));
    }
    let ident = match item {
        Item::Const(i) => &i.ident,
        Item::Enum(i) => &i.ident,
        Item::Fn(i) => &i.sig.ident,
        Item::Static(i) => &i.ident,
        Item::Struct(i) => &i.ident,
        Item::Trait(i) => &i.ident,
        Item::TraitAlias(i) => &i.ident,
        Item::Type(i) => &i.ident,
        Item::Union(i) => &i.ident,
        _ => return None,
    };
    Some((ident.to_string(), Def::Item { local }))
}

pub(super) fn attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

/// Returns whether `attrs` compile the item only for tests: a `cfg` that implies `test` or the
/// feature `testing`.
pub(super) fn gated(attrs: &[Attribute]) -> bool {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"))
        .filter_map(|attr| attr.parse_args::<Meta>().ok())
        .any(|meta| for_tests(&meta))
}

fn for_tests(meta: &Meta) -> bool {
    let arms = |list: &syn::MetaList| {
        list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .map(|arms| arms.into_iter().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    match meta {
        Meta::Path(path) => path.is_ident("test"),
        Meta::NameValue(pair) => {
            pair.path.is_ident("feature")
                && matches!(&pair.value, syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) if s.value() == "testing")
        }
        Meta::List(list) if list.path.is_ident("all") => arms(list).iter().any(for_tests),
        Meta::List(list) if list.path.is_ident("any") => {
            let arms = arms(list);
            !arms.is_empty() && arms.iter().all(for_tests)
        }
        Meta::List(_) => false,
    }
}

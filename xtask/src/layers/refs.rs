//! The references of a crate's code to the items of its modules, each path resolved through the
//! crate's imports to the module that defines what it names.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use proc_macro2::{Spacing, TokenStream, TokenTree};
use syn::ext::IdentExt;
use syn::visit::Visit;
use syn::{ImplItem, Item, TraitItem};

use super::tree::{Body, Crate, Def, Import, Leaf, ModId, ROOT, attrs, gated, leaves_of};

/// The name of the crate root's own items as a layer, above every top-level module. No module can
/// be named `crate`.
pub(super) const ROOT_LAYER: &str = "crate";

/// The crates a path may start with outside any manifest.
const BUILTIN_CRATES: [&str; 5] = ["std", "core", "alloc", "proc_macro", "test"];

/// The macros the standard prelude brings into every module.
const STD_MACROS: &[&str] = &[
    "assert",
    "assert_eq",
    "assert_ne",
    "cfg",
    "column",
    "compile_error",
    "concat",
    "dbg",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "env",
    "eprint",
    "eprintln",
    "file",
    "format",
    "format_args",
    "include",
    "include_bytes",
    "include_str",
    "line",
    "macro_rules",
    "matches",
    "module_path",
    "option_env",
    "panic",
    "print",
    "println",
    "stringify",
    "thread_local",
    "todo",
    "unimplemented",
    "unreachable",
    "vec",
    "write",
    "writeln",
];

/// What a path names: a module, an item by the module defining it and its name, or something
/// outside the crate.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Found {
    Module(ModId),
    Item(ModId, String),
    Outside,
}

/// Per pair of layers, the distinct items of the second that the modules in the first name.
pub(super) type Pairs = BTreeMap<(String, String), u64>;

/// What the code of a crate names, and what the stage cannot follow in it.
pub(super) struct Scan {
    /// Per pair of distinct layers, how many distinct pairs of a module in the first and an item
    /// or module in the second the first's code names. A layer is a top-level module or
    /// `ROOT_LAYER`.
    pub(super) pairs: Pairs,
    /// A line for each macro the stage cannot place.
    pub(super) problems: Vec<String>,
    /// Each `include!` and each `use` of `include`, keyed as the size stage keys them.
    pub(super) includes: BTreeSet<String>,
}

/// Returns what the code of `krate` names. `externs` holds the names of the crates outside it
/// that its code may start a path with.
pub(super) fn scan(krate: &Crate, externs: &BTreeSet<String>) -> Scan {
    let mut refs = Refs {
        krate,
        externs,
        module: ROOT,
        file: Path::new(""),
        found: BTreeSet::new(),
        problems: Vec::new(),
        includes: BTreeSet::new(),
    };
    for Body {
        module,
        file,
        parsed,
    } in &krate.bodies
    {
        refs.module = *module;
        refs.file = file;
        for item in &parsed.items {
            refs.visit_item(item);
        }
    }
    let layer = |module: ModId| {
        krate.modules[module]
            .top
            .clone()
            .unwrap_or_else(|| ROOT_LAYER.to_owned())
    };
    let mut pairs = Pairs::new();
    for (from, (defining, _)) in refs.found {
        let (from, to) = (layer(from), layer(defining));
        if from != to {
            *pairs.entry((from, to)).or_default() += 1;
        }
    }
    Scan {
        pairs,
        problems: refs.problems,
        includes: refs.includes,
    }
}

struct Refs<'c> {
    krate: &'c Crate,
    externs: &'c BTreeSet<String>,
    module: ModId,
    file: &'c Path,
    /// Each module that names something, with the module defining it and its name, empty for a
    /// module itself.
    found: BTreeSet<(ModId, (ModId, String))>,
    problems: Vec<String>,
    includes: BTreeSet<String>,
}

impl Refs<'_> {
    /// Record what `found` names. The crate root as a module counts only through a glob: a path
    /// through it names what it reaches.
    fn record(&mut self, found: Vec<Found>, glob: bool) {
        for found in found {
            let target = match found {
                Found::Module(ROOT) if !glob => continue,
                Found::Module(id) => (id, String::new()),
                Found::Item(id, name) => (id, name),
                Found::Outside => continue,
            };
            self.found.insert((self.module, target));
        }
    }

    fn resolve(&mut self, path: &[String]) {
        let found = Resolver::new(self.krate).path(self.module, path);
        self.record(found, false);
    }

    /// Record the macro `path` names, called with `tokens`, or a problem when it names none the
    /// stage can place.
    fn call(&mut self, path: &[String], tokens: &TokenStream) {
        let Some(found) = Resolver::new(self.krate).macro_path(self.module, path, self.externs)
        else {
            return self.problems.push(format!(
                "{}: {}! names no macro the layers stage can place: define it with macro_rules! in the crate, or import it from a dependency",
                self.file.display(),
                path.join("::")
            ));
        };
        let outside = found.iter().all(|f| *f == Found::Outside);
        if outside && path.last().is_some_and(|name| name == "include") {
            self.includes
                .insert(format!("{}: include!({tokens})", self.file.display()));
        }
        self.record(found, false);
    }

    /// Resolve each path written in `tokens`, which no parser reads as code. A name after `.` is
    /// a field or a method, and a name after `$` a macro's variable.
    fn tokens(&mut self, tokens: &TokenStream) {
        let trees: Vec<TokenTree> = tokens.clone().into_iter().collect();
        let mut at = 0;
        while let Some(tree) = trees.get(at) {
            at += 1;
            match tree {
                TokenTree::Group(group) => self.tokens(&group.stream()),
                TokenTree::Ident(ident) => {
                    let before = at.checked_sub(2).and_then(|b| trees.get(b));
                    let after_dollar = before.is_some_and(|b| is_punct(b, '$', None));
                    let after_dot = before.is_some_and(|b| is_punct(b, '.', None));
                    let mut path = vec![ident.to_string()];
                    while trees
                        .get(at)
                        .is_some_and(|t| is_punct(t, ':', Some(Spacing::Joint)))
                        && trees.get(at + 1).is_some_and(|t| is_punct(t, ':', None))
                        && let Some(TokenTree::Ident(next)) = trees.get(at + 2)
                    {
                        path.push(next.to_string());
                        at += 3;
                    }
                    if after_dot || (after_dollar && path[0] != "crate") {
                        continue;
                    }
                    let called = trees
                        .get(at)
                        .is_some_and(|t| is_punct(t, '!', None))
                        .then(|| trees.get(at + 1))
                        .flatten();
                    match called {
                        Some(TokenTree::Group(group)) => self.call(&path, &group.stream()),
                        _ => self.resolve(&path),
                    }
                }
                TokenTree::Punct(_) | TokenTree::Literal(_) => {}
            }
        }
    }
}

fn is_punct(tree: &TokenTree, ch: char, spacing: Option<Spacing>) -> bool {
    matches!(tree, TokenTree::Punct(p) if p.as_char() == ch && spacing.is_none_or(|s| p.spacing() == s))
}

impl<'ast> Visit<'ast> for Refs<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        if gated(attrs(item)) {
            return;
        }
        match item {
            Item::Mod(inner) => {
                let Some((_, items)) = &inner.content else {
                    return;
                };
                let Some(child) = self.krate.child(self.module, &inner.ident.to_string()) else {
                    return;
                };
                let outer = std::mem::replace(&mut self.module, child);
                for item in items {
                    self.visit_item(item);
                }
                self.module = outer;
            }
            Item::Use(used) => {
                let mut leaves = Vec::new();
                let start = if used.leading_colon.is_some() {
                    vec!["::".to_owned()]
                } else {
                    Vec::new()
                };
                leaves_of(&used.tree, &start, &mut leaves);
                for leaf in leaves {
                    self.leaf(&leaf);
                }
                syn::visit::visit_item_use(self, used);
            }
            _ => syn::visit::visit_item(self, item),
        }
    }

    fn visit_impl_item(&mut self, item: &'ast ImplItem) {
        let attrs = match item {
            ImplItem::Const(i) => &i.attrs,
            ImplItem::Fn(i) => &i.attrs,
            ImplItem::Type(i) => &i.attrs,
            ImplItem::Macro(i) => &i.attrs,
            _ => return syn::visit::visit_impl_item(self, item),
        };
        if !gated(attrs) {
            syn::visit::visit_impl_item(self, item);
        }
    }

    fn visit_trait_item(&mut self, item: &'ast TraitItem) {
        let attrs = match item {
            TraitItem::Const(i) => &i.attrs,
            TraitItem::Fn(i) => &i.attrs,
            TraitItem::Type(i) => &i.attrs,
            TraitItem::Macro(i) => &i.attrs,
            _ => return syn::visit::visit_trait_item(self, item),
        };
        if !gated(attrs) {
            syn::visit::visit_trait_item(self, item);
        }
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        self.resolve(&segments(path));
        syn::visit::visit_path(self, path);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.call(&segments(&mac.path), &mac.tokens);
        syn::visit::visit_path(self, &mac.path);
        self.tokens(&mac.tokens);
    }

    fn visit_use_name(&mut self, used: &'ast syn::UseName) {
        if used.ident.unraw() == "include" {
            let file = self.file.display();
            self.includes.insert(format!("{file}: use of include"));
        }
    }

    fn visit_use_rename(&mut self, used: &'ast syn::UseRename) {
        if used.ident.unraw() == "include" {
            let file = self.file.display();
            let rename = &used.rename;
            self.includes
                .insert(format!("{file}: use of include as {rename}"));
        }
    }

    fn visit_expr(&mut self, expr: &'ast syn::Expr) {
        if !gated(expr_attrs(expr)) {
            syn::visit::visit_expr(self, expr);
        }
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if !gated(&local.attrs) {
            syn::visit::visit_local(self, local);
        }
    }

    fn visit_stmt_macro(&mut self, mac: &'ast syn::StmtMacro) {
        if !gated(&mac.attrs) {
            syn::visit::visit_stmt_macro(self, mac);
        }
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        if !gated(&field.attrs) {
            syn::visit::visit_field(self, field);
        }
    }

    fn visit_field_value(&mut self, field: &'ast syn::FieldValue) {
        if !gated(&field.attrs) {
            syn::visit::visit_field_value(self, field);
        }
    }

    fn visit_variant(&mut self, variant: &'ast syn::Variant) {
        if !gated(&variant.attrs) {
            syn::visit::visit_variant(self, variant);
        }
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if !gated(&arm.attrs) {
            syn::visit::visit_arm(self, arm);
        }
    }

    fn visit_attribute(&mut self, _: &'ast syn::Attribute) {}

    fn visit_vis_restricted(&mut self, _: &'ast syn::VisRestricted) {}
}

/// Returns the attributes of `expr`, none for a kind of expression without them.
fn expr_attrs(expr: &syn::Expr) -> &[syn::Attribute] {
    macro_rules! attrs_of {
        ($($kind:ident),*) => {
            match expr {
                $(syn::Expr::$kind(e) => &e.attrs,)*
                _ => &[],
            }
        };
    }
    attrs_of!(
        Array, Assign, Async, Await, Binary, Block, Break, Call, Cast, Closure, Const, Continue,
        Field, ForLoop, Group, If, Index, Infer, Let, Lit, Loop, Macro, Match, MethodCall, Paren,
        Path, Range, RawAddr, Reference, Repeat, Return, Struct, Try, TryBlock, Tuple, Unary,
        Unsafe, While, Yield
    )
}

fn segments(path: &syn::Path) -> Vec<String> {
    let mut segments: Vec<String> = Vec::new();
    if path.leading_colon.is_some() {
        segments.push("::".to_owned());
    }
    segments.extend(path.segments.iter().map(|s| s.ident.to_string()));
    segments
}

impl Refs<'_> {
    /// Record what a `use` leaf names. A glob names the module or item it reaches into, besides
    /// each name the code takes through it where it is used.
    fn leaf(&mut self, leaf: &Leaf) {
        let found = Resolver::new(self.krate).path(self.module, &leaf.path);
        self.record(found, leaf.glob);
    }
}

/// Name lookup over a crate's modules, cutting a cycle of imports.
struct Resolver<'c> {
    krate: &'c Crate,
    open: Vec<(ModId, String)>,
    /// Set when a path names something a module of the crate lacks.
    unplaced: bool,
}

impl<'c> Resolver<'c> {
    fn new(krate: &'c Crate) -> Self {
        Self {
            krate,
            open: Vec::new(),
            unplaced: false,
        }
    }

    /// Returns what the macro `path`, called in `module`, names, none when the crate defines no
    /// such macro and it is no standard macro or path into a crate of `externs`. A bare name
    /// takes the `macro_rules!` its textual scope reaches before any import.
    fn macro_path(
        &mut self,
        module: ModId,
        path: &[String],
        externs: &BTreeSet<String>,
    ) -> Option<Vec<Found>> {
        let (first, rest) = path.split_first()?;
        if rest.is_empty() {
            let textual = self.krate.textual(module, first);
            if !textual.is_empty() {
                return Some(
                    textual
                        .into_iter()
                        .map(|m| Found::Item(m, first.clone()))
                        .collect(),
                );
            }
            let found = self.name(module, first, true);
            if !found.is_empty() {
                return Some(found);
            }
            return STD_MACROS
                .contains(&first.as_str())
                .then(|| vec![Found::Outside]);
        }
        let scoped = matches!(first.as_str(), "::" | "crate" | "self" | "super" | "Self")
            || self.krate.prelude.contains_key(first)
            || !self.name(module, first, true).is_empty();
        if !scoped {
            let outside = externs.contains(first) || BUILTIN_CRATES.contains(&first.as_str());
            return outside.then(|| vec![Found::Outside]);
        }
        let found = self.path(module, path);
        (!self.unplaced && !found.is_empty()).then_some(found)
    }

    /// Returns what `path`, written in `module`, names. A path whose first name is in no scope of
    /// the crate and no `extern crate` alias of its root names something outside it. A name a module of the crate lacks, as one a macro
    /// defines, is taken as an item of that module.
    fn path(&mut self, module: ModId, path: &[String]) -> Vec<Found> {
        let Some((first, rest)) = path.split_first() else {
            return Vec::new();
        };
        let mut found = match first.as_str() {
            "::" | "Self" => vec![Found::Outside],
            "crate" => vec![Found::Module(ROOT)],
            "self" => vec![Found::Module(module)],
            "super" => self.parent(module),
            name => {
                let found = self.name(module, name, true);
                let krate = self.krate;
                match krate.prelude.get(name) {
                    _ if !found.is_empty() => found,
                    Some(path) => self.path(ROOT, path),
                    None => vec![Found::Outside],
                }
            }
        };
        for name in rest {
            let modules: Vec<ModId> = found
                .iter()
                .filter_map(|f| match f {
                    Found::Module(id) => Some(*id),
                    _ => None,
                })
                .collect();
            if modules.is_empty() {
                break;
            }
            let mut next = Vec::new();
            for id in modules {
                let named = if name == "super" {
                    self.parent(id)
                } else {
                    self.name(id, name, false)
                };
                if named.is_empty() {
                    self.unplaced = true;
                    next.push(Found::Item(id, name.clone()));
                }
                next.extend(named);
            }
            found = next;
        }
        found.sort();
        found.dedup();
        found
    }

    fn parent(&self, module: ModId) -> Vec<Found> {
        self.krate.modules[module]
            .parent
            .map(Found::Module)
            .into_iter()
            .collect()
    }

    /// Returns what `name` stands for in `module`: its items and imports, or failing those what
    /// its glob imports bring. With `inside`, also the items and imports of its function bodies.
    fn name(&mut self, module: ModId, name: &str, inside: bool) -> Vec<Found> {
        let key = (module, name.to_owned());
        if self.open.contains(&key) {
            return Vec::new();
        }
        self.open.push(key);
        let data = &self.krate.modules[module];
        let mut found: Vec<Found> = data
            .defs
            .get(name)
            .into_iter()
            .flatten()
            .filter_map(|def| match *def {
                Def::Module(id) => Some(Found::Module(id)),
                Def::Item { .. } | Def::Macro { .. } => {
                    (inside || !def.local()).then(|| Found::Item(module, name.to_owned()))
                }
            })
            .collect();
        let imports: Vec<&Import> = data
            .imports
            .get(name)
            .into_iter()
            .flatten()
            .filter(|import| inside || !import.local)
            .collect();
        for import in imports {
            found.extend(self.path(import.origin, &import.path));
        }
        if found.is_empty() {
            let globs: Vec<&Import> = data.globs.iter().filter(|g| inside || !g.local).collect();
            for glob in globs {
                let targets = self.path(glob.origin, &glob.path);
                for target in targets {
                    if let Found::Module(id) = target {
                        found.extend(self.name(id, name, false));
                    }
                }
            }
        }
        self.open.pop();
        found
    }
}

//! The references of a crate's code to the items of its modules, each path resolved through the
//! crate's imports to the module that defines what it names.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use proc_macro2::{Spacing, TokenStream, TokenTree};
use syn::ext::IdentExt;
use syn::visit::Visit;
use syn::{ImplItem, Item, TraitItem};

use super::tree::{Body, Crate, Def, Import, Kind, Leaf, ModId, ROOT, defined, leaves_of, prefix};
use crate::cfg::{expr_attrs, gated, impl_item_attrs, item_attrs, trait_item_attrs};

/// The name of the crate root's own items as a layer, above every top-level module. No module can
/// be named `crate`.
const ROOT_LAYER: &str = "crate";

/// The name of a gated module's own items as a layer, below each of its children. No module can
/// be named `self`.
const OWN_LAYER: &str = "self";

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

/// What a path names: a module, an item or a `macro_rules!` by the module defining it and its
/// name, or something outside the crate.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Found {
    Module(ModId),
    Item(ModId, String),
    Macro(ModId, String),
    Outside,
}

/// A module that names something.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Naming {
    module: ModId,
    /// The module defining it and its name, empty for a module itself.
    named: (ModId, String),
    /// Whether a `use` with a visibility re-exports it there.
    reexported: bool,
}

type Named = BTreeSet<Naming>;

/// What the code of a crate names, and what the stage cannot follow in it.
pub(super) struct Scan {
    found: Named,
    /// A line for each macro the stage cannot place.
    pub(super) problems: Vec<String>,
    /// Each `include!` and each `use` of `include`, keyed as the size stage keys them.
    pub(super) includes: BTreeSet<String>,
}

impl Scan {
    /// Returns, keyed `FROM to TO` for each pair of layers with TO above FROM, how many distinct
    /// pairs of a module in FROM and an item or module in TO the first names. The layers are the
    /// child modules of the module `gate` names from the crate root in `order`, lowest first,
    /// each module below a child counted in it, and the gate's own items: `ROOT_LAYER` above every
    /// child for the crate root, else `OWN_LAYER` below every child, where a re-export counts
    /// nothing.
    pub(super) fn upward(
        &self,
        krate: &Crate,
        gate: &[String],
        order: &[String],
    ) -> BTreeMap<String, u64> {
        let mut layers = order.to_vec();
        let own = if gate.is_empty() {
            layers.push(ROOT_LAYER.to_owned());
            ROOT_LAYER
        } else {
            layers.insert(0, OWN_LAYER.to_owned());
            OWN_LAYER
        };
        let layer = |module: ModId| {
            let path = krate.modules[module].path.strip_prefix(gate)?;
            let name = path.first().map_or(own, String::as_str);
            layers.iter().position(|l| l == name)
        };
        let counted: BTreeSet<_> = self
            .found
            .iter()
            .filter(
                |Naming {
                     module: from,
                     reexported: export,
                     ..
                 }| !export || krate.modules[*from].path != gate,
            )
            .map(
                |Naming {
                     module: from,
                     named: to,
                     ..
                 }| (from, to),
            )
            .collect();
        let mut upward = BTreeMap::new();
        for (from, (defining, _)) in counted {
            if let (Some(f), Some(t)) = (layer(*from), layer(*defining))
                && f < t
            {
                *upward
                    .entry(format!("{} to {}", layers[f], layers[t]))
                    .or_default() += 1;
            }
        }
        upward
    }
}

/// Returns what the code of `krate` names. `externs` holds the names of the crates outside it
/// that its code may start a path with.
pub(super) fn scan(krate: &Crate, externs: &BTreeSet<String>) -> Scan {
    let mut refs = Refs {
        krate,
        externs,
        module: ROOT,
        file: Path::new(""),
        found: Named::new(),
        problems: Vec::new(),
        includes: BTreeSet::new(),
        scopes: Vec::new(),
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
    Scan {
        found: refs.found,
        problems: refs.problems,
        includes: refs.includes,
    }
}

struct Refs<'c> {
    krate: &'c Crate,
    externs: &'c BTreeSet<String>,
    module: ModId,
    file: &'c Path,
    found: Named,
    problems: Vec<String>,
    includes: BTreeSet<String>,
    /// Each enclosing local scope, innermost last.
    scopes: Vec<Scope>,
}

/// A local scope: the names its bindings bind, and the names its block's items and imports
/// declare and the paths of its block's glob imports, which shadow the bindings of every scope
/// around it.
#[derive(Default)]
struct Scope {
    bound: BTreeSet<String>,
    declared: BTreeSet<String>,
    globs: Vec<Vec<String>>,
}

impl Refs<'_> {
    /// Run `visit` in a new local scope.
    fn scoped(&mut self, visit: impl FnOnce(&mut Self)) {
        self.scopes.push(Scope::default());
        visit(self);
        self.scopes.pop();
    }

    /// Returns whether `path` is one name a local binding in scope binds, with no item or import
    /// of a block inside that binding's scope declaring it.
    fn bound(&self, path: &[String]) -> bool {
        let [name] = path else {
            return false;
        };
        let mut resolver = Resolver::new(self.krate);
        for scope in self.scopes.iter().rev() {
            if scope.bound.contains(name) {
                return true;
            }
            if scope.declared.contains(name)
                || scope
                    .globs
                    .iter()
                    .any(|glob| !resolver.glob(self.module, glob, name).is_empty())
            {
                return false;
            }
        }
        false
    }

    /// Record what `found` names, as a re-export when `export`. The crate root as a module counts
    /// only through a glob: a path through it names what it reaches.
    fn record(&mut self, found: Vec<Found>, glob: bool, export: bool) {
        for found in found {
            let target = match found {
                Found::Module(ROOT) if !glob => continue,
                Found::Module(id) => (id, String::new()),
                Found::Item(id, name) | Found::Macro(id, name) => (id, name),
                Found::Outside => continue,
            };
            self.found.insert(Naming {
                module: self.module,
                named: target,
                reexported: export,
            });
        }
    }

    /// Record each item the bare name `path` names whose kind `keep` accepts for that name, or
    /// whose kind the stage does not know. Returns whether it recorded one.
    fn resolve_as(&mut self, path: &[String], keep: fn(&Kind, &str) -> bool) -> bool {
        let mut found = Resolver::new(self.krate).path(self.module, path);
        found.retain(|f| {
            let kinds = kinds(self.krate, f);
            matches!(f, Found::Item(..))
                && (kinds.is_empty() || kinds.iter().any(|k| keep(k, &path[0])))
        });
        let any = !found.is_empty();
        self.record(found, false, false);
        any
    }

    /// Record what the path `path`, written in code or in a macro's tokens and not called as a
    /// macro, names: a bare name only an item, a longer path no macro.
    fn resolve(&mut self, path: &[String]) {
        let mut found = Resolver::new(self.krate).path(self.module, path);
        if path.len() == 1 {
            found.retain(|f| matches!(f, Found::Item(..)));
        } else {
            found.retain(|f| !matches!(f, Found::Macro(..)));
        }
        self.record(found, false, false);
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
        self.record(found, false, false);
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
                        _ if self.bound(&path) => {
                            self.resolve_as(&path, |k, _| {
                                matches!(k, Kind::Struct | Kind::Enum(_) | Kind::Type)
                            });
                        }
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
        if gated(item_attrs(item)) {
            return;
        }
        let scopes = std::mem::replace(&mut self.scopes, vec![Scope::default()]);
        match item {
            Item::Mod(inner) => {
                if let Some((_, items)) = &inner.content
                    && let Some(child) = self.krate.child(self.module, &inner.ident.to_string())
                {
                    let outer = std::mem::replace(&mut self.module, child);
                    for item in items {
                        self.visit_item(item);
                    }
                    self.module = outer;
                }
            }
            Item::Use(used) => {
                let mut leaves = Vec::new();
                leaves_of(&used.tree, &prefix(used), &mut leaves);
                let export = !matches!(used.vis, syn::Visibility::Inherited);
                for leaf in leaves {
                    self.leaf(&leaf, export);
                }
                syn::visit::visit_item_use(self, used);
            }
            _ => syn::visit::visit_item(self, item),
        }
        self.scopes = scopes;
    }

    fn visit_impl_item(&mut self, item: &'ast ImplItem) {
        if !gated(impl_item_attrs(item)) {
            self.scoped(|refs| syn::visit::visit_impl_item(refs, item));
        }
    }

    fn visit_trait_item(&mut self, item: &'ast TraitItem) {
        if !gated(trait_item_attrs(item)) {
            self.scoped(|refs| syn::visit::visit_trait_item(refs, item));
        }
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        let mut scope = Scope::default();
        for stmt in &block.stmts {
            let syn::Stmt::Item(item) = stmt else {
                continue;
            };
            if gated(item_attrs(item)) {
                continue;
            }
            if let Item::Use(used) = item {
                let mut leaves = Vec::new();
                leaves_of(&used.tree, &prefix(used), &mut leaves);
                for leaf in leaves {
                    if leaf.glob {
                        scope.globs.push(leaf.path);
                    } else if let Some(name) = leaf.binding {
                        scope.declared.insert(name);
                    }
                }
            } else if let Some((name, Def::Item { .. })) = defined(item, true) {
                scope.declared.insert(name);
            }
        }
        self.scopes.push(scope);
        syn::visit::visit_block(self, block);
        self.scopes.pop();
    }

    fn visit_expr_closure(&mut self, closure: &'ast syn::ExprClosure) {
        self.scoped(|refs| syn::visit::visit_expr_closure(refs, closure));
    }

    fn visit_expr_if(&mut self, expr: &'ast syn::ExprIf) {
        self.scoped(|refs| {
            refs.visit_expr(&expr.cond);
            refs.visit_block(&expr.then_branch);
        });
        if let Some((_, other)) = &expr.else_branch {
            self.visit_expr(other);
        }
    }

    fn visit_expr_while(&mut self, expr: &'ast syn::ExprWhile) {
        self.scoped(|refs| syn::visit::visit_expr_while(refs, expr));
    }

    fn visit_expr_for_loop(&mut self, expr: &'ast syn::ExprForLoop) {
        self.visit_expr(&expr.expr);
        self.scoped(|refs| {
            refs.visit_pat(&expr.pat);
            refs.visit_block(&expr.body);
        });
    }

    fn visit_expr_let(&mut self, expr: &'ast syn::ExprLet) {
        self.visit_expr(&expr.expr);
        self.visit_pat(&expr.pat);
    }

    /// Record a bare name that no local binding shadows and that names a constant, a static, a
    /// unit or tuple struct or a variant as a reference to it; bind any other in the innermost
    /// scope.
    fn visit_pat_ident(&mut self, pat: &'ast syn::PatIdent) {
        let path = [pat.ident.to_string()];
        if pat.by_ref.is_none()
            && pat.mutability.is_none()
            && pat.subpat.is_none()
            && !self.bound(&path)
        {
            let compared = self.resolve_as(&path, |k, name| match k {
                Kind::Value | Kind::Struct => true,
                Kind::Enum(variants) => variants.contains(name),
                Kind::Fn | Kind::Type => false,
            });
            if compared {
                return;
            }
        }
        let [name] = path;
        if let Some(scope) = self.scopes.last_mut() {
            scope.bound.insert(name);
        }
        syn::visit::visit_pat_ident(self, pat);
    }

    fn visit_expr_path(&mut self, expr: &'ast syn::ExprPath) {
        if expr.qself.is_some() || !self.bound(&segments(&expr.path)) {
            syn::visit::visit_expr_path(self, expr);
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
            if let Some(init) = &local.init {
                self.visit_local_init(init);
            }
            self.visit_pat(&local.pat);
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
            self.scoped(|refs| syn::visit::visit_arm(refs, arm));
        }
    }

    fn visit_attribute(&mut self, _: &'ast syn::Attribute) {}

    fn visit_vis_restricted(&mut self, _: &'ast syn::VisRestricted) {}
}

/// Returns the kind of each item `found` names, none for a module, a macro, something outside
/// the crate or a name no item of its module defines.
fn kinds<'k>(krate: &'k Crate, found: &Found) -> Vec<&'k Kind> {
    let Found::Item(id, name) = found else {
        return Vec::new();
    };
    let defs = krate.modules[*id].defs.get(name).into_iter().flatten();
    defs.filter_map(|def| match def {
        Def::Item { kind, .. } => Some(kind),
        Def::Module(_) | Def::Macro { .. } => None,
    })
    .collect()
}

/// Returns whether `found`, an item through which the bare name `name` resolves, is an enum of a
/// variant `name`.
fn variant(krate: &Crate, found: &Found, name: &str) -> bool {
    kinds(krate, found)
        .iter()
        .any(|k| matches!(k, Kind::Enum(variants) if variants.contains(name)))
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
    fn leaf(&mut self, leaf: &Leaf, export: bool) {
        let found = Resolver::new(self.krate).path(self.module, &leaf.path);
        self.record(found, leaf.glob, export);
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
    /// such macro and it is no standard macro or path into a crate of `externs`. The path names
    /// only macros, and a bare name takes the `macro_rules!` its textual scope reaches before any
    /// import.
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
                        .map(|m| Found::Macro(m, first.clone()))
                        .collect(),
                );
            }
            let mut found = self.name(module, first, true);
            found.retain(|f| matches!(f, Found::Macro(..) | Found::Outside));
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
        let mut found = self.path(module, path);
        found.retain(|f| matches!(f, Found::Macro(..) | Found::Outside));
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
                Def::Item { local, .. } => {
                    (inside || !local).then(|| Found::Item(module, name.to_owned()))
                }
                Def::Macro { local } => {
                    (inside || !local).then(|| Found::Macro(module, name.to_owned()))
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
                found.extend(self.glob(glob.origin, &glob.path, name));
            }
        }
        self.open.pop();
        found
    }

    /// Returns what `name` stands for through a glob import of `path` written in `origin`: what
    /// the modules it reaches hold under it, or the enum it reaches when that has a variant
    /// `name`.
    fn glob(&mut self, origin: ModId, path: &[String], name: &str) -> Vec<Found> {
        let mut found = Vec::new();
        for target in self.path(origin, path) {
            match target {
                Found::Module(id) => found.extend(self.name(id, name, false)),
                Found::Item(..) if variant(self.krate, &target, name) => found.push(target),
                _ => {}
            }
        }
        found
    }
}

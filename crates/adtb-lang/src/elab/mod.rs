//! Type check programs, ad hoc commands and transactions, elaborating them to kernel terms.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use crate::ast;
use crate::ast::TwoBinders;
use crate::capability::{RootKind, Volatile};
use crate::kernel::{
    Build, CaseArm, Frees, IndexField, IndexFieldAt, Kind, PathStep, Terms, Tm, Var,
};
use crate::limit::{self, Pass};
use crate::resolve::{Scope, Visible};
use crate::schema::{
    self, Committed, CtorField, DefaultValue, FN_RELATION, FN_TYPE_ARGUMENT, FieldRef, FnTypes,
    PRELUDE, Schema, Seg, TypeDefKind, TypeMode, TypeName, TypeScope, Uniqueness, ValueDef, ctor,
    ctor_fields, ctor_names, ctor_path, elem, held_fields, join, occurs_in_field, restrict,
    subtype,
};
use crate::span::{Diag, DiagKind, FileDiag, FileId, Span};
use crate::types::*;

mod adhoc;
mod bodies;
mod body;
mod call;
mod compiled;
mod expr;
mod fields;
mod judge;
pub(crate) use judge::Judge;
mod names;
mod pat;
mod placed;
use placed::SlotBuild;
mod prelude;
use crate::kernel::{Bounds, fixed_operands, prim_ty};
mod query;
mod record;
mod rel;
mod row_body;
mod rows;
mod sums;
mod txn;
mod write;

#[cfg(test)]
pub(crate) mod tests;

use bodies::Demand;
pub(crate) use bodies::bodies;
use rows::RowOrigin;

pub use crate::schema::Ref;
pub use adhoc::{AdhocCommand, Bundles, Command, Explained, RestorePoint};
pub(crate) use adhoc::{adhoc_in, script};
pub use body::ProgramBody;
pub use compiled::{AsCommitted, AsSchema, Compiled};
pub(crate) use query::past_in;
pub(crate) use row_body::view_element_refs;
pub use row_body::{RowBody, check_row, element_refs, row_query, scope_refs};
pub use txn::Txn;
pub(crate) use txn::txn_in;

type R<T> = Result<T, Diag>;

/// The fields of one constructor of a sum type at its arguments, header first.
fn fields_of_ctor(schema: &Schema, ty: &Ty, c: u32) -> Vec<CtorField> {
    match ty {
        Ty::Data { def, args, .. } => ctor_fields(schema, *def, args, c),
        Ty::Sum { ctors, .. } => ctors[c as usize]
            .1
            .iter()
            .map(|(n, t)| CtorField {
                name: n.clone(),
                ty: t.clone(),
                header: false,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// An `at` block of a text, pinned at `pins`, by an instant or by a point, with each variable in
/// scope at it, named and typed at the version being checked.
#[derive(Clone, Copy, Debug)]
pub struct AtBlock<'a> {
    pub instant: bool,
    pub pins: &'a ast::Version,
    pub body: &'a ast::Expr,
    pub enclosing: &'a [(String, Ty)],
}

/// The body of an `at` block typed at the version it pins and kept apart, its type at the version
/// being checked, and the position among the enclosing variables of each it reads, in the order
/// of its args.
#[derive(Debug)]
pub struct BodyApart {
    pub body: crate::kernel::Apart,
    pub ty: Ty,
    pub read: Vec<usize>,
}

/// The `at` blocks of a text that pin a version before the one it is checked at.
pub trait Pasts {
    /// Returns the body of `block` typed at the version it pins and kept apart, `None` when that
    /// is the version being checked, which the checker types itself.
    fn apart(&self, block: &AtBlock<'_>) -> R<Option<BodyApart>>;
}

/// The pasts that type every `at` block in the scope being checked, for text checked with no log.
#[derive(Debug)]
pub struct InScope;

impl Pasts for InScope {
    fn apart(&self, _: &AtBlock<'_>) -> R<Option<BodyApart>> {
        Ok(None)
    }
}

/// The pasts of text whose version is not known where it is checked: refuse every `at` block
/// that pins a version, naming `.0`, where the text is.
#[derive(Debug)]
pub(crate) struct NotYet(&'static str);

impl NotYet {
    pub(crate) const SCHEMA: NotYet = NotYet("a schema declaration");
    pub(crate) const SCRIPT: NotYet = NotYet("a migration script");
    pub(crate) const PAST: NotYet = NotYet("the body of another `at` block");
}

impl Pasts for NotYet {
    fn apart(&self, block: &AtBlock<'_>) -> R<Option<BodyApart>> {
        let AtBlock { pins, body, .. } = *block;
        Err(diag(
            body.span,
            format!(
                "an `at` block pinned at version {} is not yet supported in {}",
                pins.number, self.0
            ),
        ))
    }
}

/// A checked expression: its kernel term and type, and the relation whose rows it holds.
#[derive(Clone, Debug)]
pub struct Out {
    pub tm: Tm,
    pub ty: Ty,
    /// For a row, the relation it is a row of; for a set, the relation its elements are rows of.
    pub rows: Option<RelId>,
    provenance: Provenance,
}

/// Where a value came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Provenance {
    /// Rows read from the statement's snapshot.
    Snapshot,
    /// Rows a write proposes, or a value built from them.
    Proposed,
    /// Rows a delete names, as the snapshot holds them, or a value built from them. No other write
    /// ranges over them.
    Deleted,
    /// A reference field's value read from a row of the snapshot, which names a row.
    Reference,
    /// Any other value.
    Built,
}

impl Provenance {
    /// Returns the provenance of a value that is either `self` or `other`.
    fn join(self, other: Self) -> Self {
        match (self, other) {
            (a, b) if a == b => a,
            (Self::Proposed, _) | (_, Self::Proposed) => Self::Proposed,
            (Self::Deleted, _) | (_, Self::Deleted) => Self::Deleted,
            _ => Self::Built,
        }
    }
}

impl Out {
    fn of(tm: Tm, ty: Ty) -> Out {
        Out {
            tm,
            ty,
            rows: None,
            provenance: Provenance::Built,
        }
    }
}

/// The kernel terms of every body a schema declares.
#[derive(Debug)]
pub struct Program {
    terms: Terms,
    /// Each function's term, a `Lam` over its parameters; `None` for Wasm and host functions.
    functions: Vec<Option<Tm>>,
    constraints: BTreeMap<ConstraintIdx, Tm>,
    checks: BTreeMap<CheckIdx, Tm>,
    /// Each newtype's domain predicate over its `self` variable.
    domains: BTreeMap<TypeId, (Var, Tm)>,
    /// Each relation's `on delete retag` new value, a `Lam` over the referrer's row.
    retags: BTreeMap<RelId, Tm>,
    /// Each default expression, keyed by relation and position among its defaults.
    defaults: BTreeMap<(RelId, usize), Tm>,
    /// Each computed field's expression over its `self` variable, keyed by relation and position.
    computed: BTreeMap<(RelId, usize), (Var, Tm)>,
    /// Each index field, its value a `Lam` over the row, keyed by relation, index position and field position.
    index_fields: BTreeMap<IndexFieldAt<RelId>, IndexField>,
    /// Each index field of a stored view, its value a `Lam` over the row, keyed by function,
    /// index position and field position.
    view_index_fields: BTreeMap<IndexFieldAt<FnId>, IndexField>,
    /// Each user-defined aggregate's parts, by position among `Schema::aggregates`.
    aggregates: Vec<Option<AggregateTerms>>,
    /// The relation whose rows each function returns, for `key` over a view's rows.
    fn_rows: Vec<Option<RelId>>,
    volatile: Volatile,
}

impl Program {
    pub(crate) fn volatile(&self) -> &Volatile {
        &self.volatile
    }

    /// Returns the body of function `f`; `None` for a Wasm or host function.
    ///
    /// Preconditions:
    /// - `f` names a function of the schema this program was checked against; panics otherwise.
    pub fn function_source(&self, f: FnId) -> Option<Source<'_>> {
        let body = self
            .functions
            .get(f.0 as usize)
            .unwrap_or_else(|| panic!("{f:?} names no function of this program"));
        body.map(|body| Source::new(&self.terms, body))
    }

    /// Returns each user-defined aggregate's init, step, merge and finish bodies; `None` for one
    /// that did not check.
    pub fn aggregate_parts(&self) -> impl Iterator<Item = Option<[Tm; 4]>> + '_ {
        self.aggregates
            .iter()
            .map(|a| a.as_ref().map(|a| [a.init, a.step, a.merge, a.finish]))
    }

    /// Returns the term of constraint `c`, a denial query; `None` when it did not check.
    pub fn constraint(&self, c: ConstraintIdx) -> Option<Tm> {
        self.constraints.get(&c).copied()
    }

    /// Returns the term of row check `c`, a denial query; `None` when it did not check.
    pub fn check(&self, c: CheckIdx) -> Option<Tm> {
        self.checks.get(&c).copied()
    }

    /// Returns the term of constraint `c` as checked; `None` when it did not check.
    pub fn constraint_source(&self, c: ConstraintIdx) -> Option<Source<'_>> {
        self.constraint(c).map(|t| Source::new(&self.terms, t))
    }

    /// Returns the term of row check `c` as checked; `None` when it did not check.
    pub fn check_source(&self, c: CheckIdx) -> Option<Source<'_>> {
        self.check(c).map(|t| Source::new(&self.terms, t))
    }

    /// Returns the predicate of row check `c` as checked, a term over the row the check's `for`
    /// binds, free in it; `None` when the check did not check.
    pub fn check_predicate(&self, c: CheckIdx) -> Option<Source<'_>> {
        let t = self.check(c)?;
        let Kind::For(_, _, body) = self.terms.kind(t) else {
            panic!("a row check is a `for` over its rows");
        };
        let Kind::If(p, _, _) = self.terms.kind(*body) else {
            panic!("a row check's `for` yields by an `if` on its predicate");
        };
        Some(Source::new(&self.terms, *p))
    }

    /// Returns the expression of the default at position `i` among the defaults of `rel` as
    /// checked; `None` when it has none.
    pub fn default_source(&self, rel: RelId, i: usize) -> Option<Source<'_>> {
        self.defaults
            .get(&(rel, i))
            .map(|&t| Source::new(&self.terms, t))
    }

    pub fn constraints(&self) -> impl Iterator<Item = (ConstraintIdx, Tm)> + '_ {
        self.constraints.iter().map(|(&c, &t)| (c, t))
    }

    pub fn checks(&self) -> impl Iterator<Item = (CheckIdx, Tm)> + '_ {
        self.checks.iter().map(|(&c, &t)| (c, t))
    }
}

/// The parts of a user-defined aggregate: `init` a state, `step` a `Lam` over the state and an
/// input, `merge` a `Lam` over two states, `finish` a `Lam` over a state.
#[derive(Clone, Copy, Debug)]
pub struct AggregateTerms {
    pub init: Tm,
    pub step: Tm,
    pub merge: Tm,
    pub finish: Tm,
}

/// What a body may refer to besides its locals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Context {
    /// A body a schema declares or a bundle registers.
    Schema,
    /// Ad hoc text: `_` covers a sum's remaining constructors.
    Adhoc,
}

#[derive(Clone, Debug)]
struct Local {
    var: Var,
    ty: Ty,
    rows: Option<RelId>,
    provenance: Provenance,
    /// How many `at` bodies its binder stands in.
    at: u32,
    group: Option<Rc<GroupInfo>>,
}

/// What a group binder `g` stands for after `into`.
#[derive(Debug)]
struct GroupInfo {
    /// The function from a row of the group to its grouped value, or where `shared` the rows, each
    /// a record of the row and its value.
    value: Var,
    shared: bool,
    value_ty: Ty,
    value_rows: Option<RelId>,
    value_provenance: Provenance,
    /// The type of what a read of the group ranges over.
    rows_ty: Ty,
}

/// A field of a row of type `def`, of the constructors `ctors`, `None` for every one.
#[derive(Clone)]
struct RowField {
    def: TypeId,
    ctors: Option<CtorSet>,
    name: String,
}

pub struct Checker<'a> {
    pub schema: &'a Schema,
    /// The `fix` expressions around the expression being checked.
    fixes: u32,
    pub terms: Terms,
    /// The free variables of terms of `terms`.
    frees: Frees,
    vis: Visible,
    ctx: Context,
    scope: Scope<Local>,
    /// Type parameters of the function being checked, with their bounds.
    tparams: Vec<(String, Vec<Bound>)>,
    /// Relations whose rows each checked function returns, for `key` over a view's rows.
    fn_rows: Vec<Option<RelId>>,
    volatile: Volatile,
    /// The functions and aggregates of the schema being checked whose checks began.
    demand: Option<Rc<Demand>>,
    /// Ad hoc parameters, typed by their descriptors.
    params: BTreeMap<String, (Var, Ty)>,
    /// Whether `reject` may appear: in the source query of an insert.
    reject_ok: bool,
    /// Per enclosing write, the rows its nested `key (insert ...)` insert.
    hoist: Vec<Vec<write::Nested>>,
    /// Whether a nested `key (insert ...)` here is evaluated once per statement.
    once: bool,
    empty_row_terms: BTreeSet<Tm>,
    empty_row_vars: BTreeSet<Var>,
    read_only: bool,
    /// The names this checker resolves.
    refs: names::Refs,
    /// Whether a match that misses a constructor is refused.
    coverage: bool,
    /// A row whose header fields a constructor of its type built here takes when it omits them.
    carry: Option<(Var, TypeId)>,
    /// The locals that stand for a field of a row, which a bare field name in an index or check binds.
    row_fields: BTreeMap<Var, RowField>,
    /// The temp relations of ad hoc text not yet declared at the item being checked.
    hidden: BTreeSet<RelId>,
    /// The checked schema, which ad hoc text names the index fields of.
    program: Option<&'a Program>,
    /// The registered queries ad hoc text may explain.
    bundles: &'a Bundles,
    /// The writer, `script`, `fill` or `routing`, that refuses a value given or matched where a key type
    /// with a late selection is expected.
    late_writer: Option<&'static str>,
    /// The `at` bodies around the expression being checked.
    at_bodies: u32,
    pasts: &'a dyn Pasts,
    /// The variables an `at` block's body cannot read, with why.
    unpassed: BTreeMap<Var, String>,
    sums: sums::Sums,
    /// The arguments of the calls being solved already elaborated, each taken by its check.
    solved_parts: std::collections::HashMap<*const ast::Expr, Out>,
}

impl std::fmt::Debug for Checker<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Checker").field("ctx", &self.ctx).finish()
    }
}

fn diag(span: Span, msg: impl Into<String>) -> Diag {
    Diag::new(span, msg)
}

/// The most levels the type of an expression may have, within any thread's default stack.
const MAX_TYPE_HEIGHT: u32 = 64;

fn too_large(span: Span) -> Diag {
    diag(span, "the type of this expression is too large")
}

impl<'a> Checker<'a> {
    /// Returns a checker of ad hoc text against `schema`.
    pub fn of_adhoc(schema: &'a Schema, vis: Visible) -> Self {
        Checker::with_rows(
            schema,
            vis,
            Context::Adhoc,
            vec![None; schema.functions.len()],
        )
    }

    /// Returns a checker that knows `fn_rows`, the relation whose rows each function returns.
    fn with_rows(
        schema: &'a Schema,
        vis: Visible,
        ctx: Context,
        fn_rows: Vec<Option<RelId>>,
    ) -> Self {
        Checker {
            fixes: 0,
            schema,
            terms: Terms::default(),
            frees: Frees::default(),
            vis,
            ctx,
            scope: Scope::default(),
            tparams: Vec::new(),
            fn_rows,
            volatile: Volatile::default(),
            demand: None,
            params: BTreeMap::new(),
            reject_ok: false,
            hoist: Vec::new(),
            once: true,
            empty_row_terms: BTreeSet::new(),
            empty_row_vars: BTreeSet::new(),
            read_only: false,
            refs: names::Refs::default(),
            coverage: true,
            carry: None,
            row_fields: BTreeMap::new(),
            hidden: BTreeSet::new(),
            program: None,
            bundles: &adhoc::NO_BUNDLES,
            late_writer: None,
            at_bodies: 0,
            pasts: &NotYet::SCHEMA,
            unpassed: BTreeMap::new(),
            sums: sums::Sums::default(),
            solved_parts: std::collections::HashMap::new(),
        }
    }

    /// Returns a checker of a body against `c`.
    fn of_program(
        c: &'a Compiled<impl AsSchema>,
        vis: Visible,
        ctx: Context,
        bundles: &'a Bundles,
        late_writer: Option<&'static str>,
        hidden: BTreeSet<RelId>,
    ) -> Self {
        let program = c.program();
        let mut c = Checker::with_rows(c.schema(), vis, ctx, program.fn_rows.clone());
        c.volatile = program.volatile.clone();
        c.program = Some(program);
        c.bundles = bundles;
        c.late_writer = late_writer;
        c.hidden = hidden;
        c
    }

    /// Returns a checker of a registered query or transaction against `c`.
    fn registered(c: &'a Compiled<impl AsSchema>, vis: Visible) -> Self {
        Checker::of_program(
            c,
            vis,
            Context::Schema,
            &adhoc::NO_BUNDLES,
            None,
            BTreeSet::new(),
        )
    }

    fn module(&self) -> ModuleId {
        self.vis.first()
    }

    fn adhoc(&self) -> bool {
        self.ctx == Context::Adhoc
    }

    fn b(&mut self) -> SlotBuild<'_> {
        SlotBuild::new(
            Build::new(self.schema, &mut self.terms)
                .charging()
                .typing(self.sums.inferring()),
        )
    }

    /// Returns `tm` at the type of its node.
    fn out(&self, tm: Tm) -> Out {
        Out::of(tm, self.terms.ty(tm).clone())
    }

    /// Returns `p` over `args` at the type the primitive's signature gives, `target` naming the
    /// result where its operands do not.
    fn prim(
        &mut self,
        p: crate::kernel::Prim,
        args: Vec<Tm>,
        target: Option<Ty>,
        span: Span,
    ) -> R<Out> {
        let bounds = Bounds::Declared(&self.tparams);
        let ty = prim_ty(self.schema, &self.terms, bounds, &p, &args, target.as_ref())
            .map_err(|m| diag(span, m))?;
        let tm = self.b().prim(p, args, ty);
        Ok(self.out(tm))
    }

    fn constant(&mut self, c: crate::kernel::Const, ty: Ty) -> Out {
        let tm = self.b().constant(c, ty);
        self.out(tm)
    }

    fn show(&self, ty: &Ty) -> String {
        let names: Vec<String> = self.tparams.iter().map(|(n, _)| n.clone()).collect();
        self.schema.show_ty_with(ty, &names)
    }

    /// Bind `name` in the innermost scope. Returns its variable.
    fn bind(&mut self, name: &str, ty: Ty, rows: Option<RelId>, provenance: Provenance) -> Var {
        // The checker meets a refusal at its next charge, which names this pass.
        limit::charge(Pass::Check, ty.nodes()).ok();
        let var = self.terms.var(name, ty.clone());
        self.scope.bind(
            name,
            Local {
                var,
                ty,
                rows,
                provenance,
                at: self.at_bodies,
                group: None,
            },
        );
        var
    }

    /// Returns the relation whose snapshot row `o` is, so that its key names a row of its
    /// constructors there: that of its type where the rows of several origins met, since a type
    /// with a key of its own is the element type of one relation.
    fn held(&self, o: &Out) -> Option<RelId> {
        if !matches!(o.provenance, Provenance::Snapshot | Provenance::Deleted) {
            return None;
        }
        o.rows.or_else(|| match &o.ty {
            Ty::Data { def, .. } => self.self_key(*def),
            _ => None,
        })
    }

    /// Returns `from`, where a value bound in `at` nested `at` bodies came from, as this place sees
    /// it: a body reads another snapshot than the binders around it.
    fn seen_here(&self, at: u32, from: Provenance) -> Provenance {
        if at == self.at_bodies {
            from
        } else {
            Provenance::Built
        }
    }

    fn fresh(&mut self, ty: Ty) -> Var {
        self.terms.var("ξ", ty)
    }

    fn var_tm(&mut self, v: Var) -> Tm {
        let tm = self.b().var(v);
        if self.empty_row_vars.contains(&v) {
            self.empty_row_terms.insert(tm);
        }
        tm
    }

    fn bool_ty(&self) -> Ty {
        Ty::Data {
            def: self.schema.prelude().bool(),
            args: Vec::new(),
            ctors: None,
        }
    }

    fn bool_tm(&mut self, value: bool) -> Tm {
        let ty = self.bool_ty();
        self.b().ctor(ctor::bool(value), Vec::new(), ty)
    }

    fn option_ty(&self, t: Ty) -> Ty {
        Ty::Data {
            def: self.schema.prelude().option(),
            args: vec![t],
            ctors: None,
        }
    }

    /// Returns whether more than one visible module declares a value named `name`.
    fn ambiguous(&self, name: &str) -> bool {
        let declaring = self.vis.modules.iter();
        declaring
            .filter(|&&m| self.vis.value_in(self.schema, m, name).is_some())
            .count()
            > 1
    }

    /// Every declared sum in scope with a constructor of this name, with its index.
    fn ctors_named(&self, name: &str) -> Vec<(TypeId, u32)> {
        let mut modules = self.vis.modules.clone();
        modules.push(PRELUDE);
        let mut out: Vec<(TypeId, u32)> = Vec::new();
        let mut push = |t: TypeId| {
            if let Some(i) = self.schema.ty(t).ctor_index(name)
                && !out.contains(&(t, i))
            {
                out.push((t, i));
            }
        };
        for m in modules {
            for (_, t) in self.vis.types_of(self.schema, m) {
                if t != self.schema.prelude().principal() {
                    push(t);
                }
            }
        }
        push(self.schema.principal);
        out
    }

    fn is_num(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Base(b) => b.is_num(),
            Ty::Param(i) => self.param_has(*i, Bound::Num),
            _ => false,
        }
    }

    fn param_has(&self, i: u32, b: Bound) -> bool {
        self.tparams
            .get(i as usize)
            .is_some_and(|(_, bs)| bs.contains(&b))
    }

    /// Returns whether `ty` is ordered, refused at `span` when the answer needs a relation a later
    /// operator of the migration adds.
    pub fn ordered(&self, ty: &Ty, span: Span) -> R<bool> {
        self.schema
            .is_ordered_with(ty, &|i| self.param_has(i, Bound::Ord))
            .map_err(|e| diag(span, e))
    }
}

/// What a walk of a schema's bodies does with the uniques and indexes of the engine's own
/// relation variables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EngineIndexes {
    Checked,
    /// Charges the text being compiled what checking them does, and checks none.
    Charged,
}

/// Where whether two uniques or two indexes of a relation variable are one is judged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Judged {
    /// By this check of the declarations.
    Here,
    /// By the migration whose intermediate declarations these are.
    ByMigration,
}

/// A schema object a name of a file names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRef {
    pub file: FileId,
    pub span: Span,
    pub to: Ref,
}

/// Returns every schema object the bodies of a schema name, by file and span, with each `match` the bodies hold.
/// Leaves out what the uniques and indexes of the engine's own relation variables name, none of
/// which another file declares, and charges the text being compiled for them all the same.
///
/// A body that does not check contributes the names resolved before its first error; a match that misses
/// constructors is not an error here.
pub fn schema_refs(schema: &Schema) -> Vec<FileRef> {
    let mut refs = Vec::new();
    bodies(
        schema,
        Some(&mut refs),
        Judged::Here,
        EngineIndexes::Charged,
        None,
    );
    refs
}

/// Returns every schema object the bodies file `file` declares name, as [`schema_refs`] does.
pub(crate) fn refs_in(schema: &Schema, file: FileId) -> Vec<FileRef> {
    let (engine, mut refs) = (EngineIndexes::Charged, Vec::new());
    bodies(schema, Some(&mut refs), Judged::Here, engine, Some(file));
    refs.retain(|r| r.file == file);
    refs
}

/// Checked ad hoc text: one kernel term per statement and one checked form per command.
#[derive(Debug)]
pub struct Adhoc {
    terms: Terms,
    /// The term of each query, write and `transact` block, in the order of the text.
    items: Vec<Tm>,
    /// Each command, in the order of the text.
    commands: Vec<AdhocCommand>,
    params: BTreeMap<String, Var>,
    /// The schema the terms were checked against when the text declares temp relations: the given
    /// schema with each temp relation appended to its relations in the temp module.
    temps: Option<Committed>,
    kind: RootKind,
}

impl Adhoc {
    /// Returns the kind of the text: ad hoc text or a migration script.
    pub fn kind(&self) -> RootKind {
        self.kind
    }

    /// Returns each item and each term of a command, its parameters free in it.
    pub fn roots(&self) -> Vec<(Tm, Vec<Var>)> {
        let free: Vec<Var> = self.params.values().copied().collect();
        self.items
            .iter()
            .copied()
            .chain(self.commands.iter().flat_map(|c| c.command.terms()))
            .map(|t| (t, free.clone()))
            .collect()
    }

    /// Returns each item and each term of a command as checked, in the order of [`Adhoc::roots`].
    pub fn sources(&self) -> Vec<Source<'_>> {
        self.roots()
            .into_iter()
            .map(|(t, _)| Source::new(&self.terms, t))
            .collect()
    }

    /// Returns the schema the terms name declarations of, `given` being the one the text was checked against.
    pub fn schema<'a>(&'a self, given: &'a Committed) -> &'a Committed {
        self.temps.as_ref().unwrap_or(given)
    }
}

/// A checked registered query: its term, a `Lam` over its parameters.
#[derive(Debug)]
pub struct Query {
    terms: Terms,
    term: Tm,
}

impl Query {
    pub fn source(&self) -> Source<'_> {
        Source::new(&self.terms, self.term)
    }

    pub fn terms(&self) -> &Terms {
        &self.terms
    }

    pub fn term(&self) -> Tm {
        self.term
    }
}

/// A term the checker returned, not normalised.
#[derive(Clone, Copy, Debug)]
pub struct Source<'a> {
    terms: &'a Terms,
    root: Tm,
}

impl<'a> Source<'a> {
    fn new(terms: &'a Terms, root: Tm) -> Self {
        Source { terms, root }
    }

    pub(crate) fn terms(self) -> &'a Terms {
        self.terms
    }

    pub(crate) fn root(self) -> Tm {
        self.root
    }

    /// Returns the arm for constructor `ctor` of the `match` on its parameter that this source,
    /// a function of one row, begins with, directly or under a `let` binding the parameter to
    /// another variable; `None` when it begins with no such `match` or the `match` has no arm
    /// for `ctor`.
    pub fn branch(self, ctor: u32) -> Option<Source<'a>> {
        let (row, body) = self.terms.lambda(self.root)?;
        let (row, body) = match self.terms.kind(body).as_let() {
            Some((x, e, k)) if self.terms.kind(e).as_var() == Some(row) => (x, k),
            _ => (row, body),
        };
        let Kind::Case { scrutinee, arms } = self.terms.kind(body) else {
            return None;
        };
        if self.terms.kind(*scrutinee).as_var() != Some(row) {
            return None;
        }
        arms.iter()
            .find(|&&CaseArm { ctor: c, .. }| c == ctor)
            .map(|a| Source::new(self.terms, a.body))
    }
}

/// Type checks a registered query of a bundle that reads the modules of `vis` against `c`.
pub(crate) fn query_in(
    c: &Compiled<impl AsSchema>,
    vis: Visible,
    pasts: &dyn Pasts,
    q: &ast::QueryDecl,
) -> Result<Query, Diag> {
    let mut c = Checker::registered(c, vis);
    c.pasts = pasts;
    let term = c.query(q)?;
    Ok(Query {
        terms: c.terms,
        term,
    })
}

/// Returns the relation variable a feed of a bundle of `module` names and the constructors it streams.
///
/// Fail when the relation does not resolve, a selected name is no constructor or named set of it,
/// or the relation is volatile.
pub fn check_feed(
    schema: &Schema,
    module: ModuleId,
    f: &ast::FeedDecl,
) -> Result<(RelId, CtorSet), Diag> {
    check_feed_in(schema, Visible::module(module), f)
}

/// Returns the relation variable a feed of a bundle that reads the modules of `vis` names, as
/// [`check_feed`] does.
fn check_feed_in(
    schema: &Schema,
    vis: Visible,
    f: &ast::FeedDecl,
) -> Result<(RelId, CtorSet), Diag> {
    let of = &f.of;
    let rel =
        crate::resolve::lookup_relation(schema, &vis, &of.relation).map_err(|e| e.at(of.span))?;
    if schema.relation(rel).volatile {
        return Err(Diag::new(
            of.span,
            "a feed must not name a volatile relation",
        ));
    }
    let ctors = match &of.sel {
        None => schema.selected(schema.relation(rel).elem_def, &None),
        Some(sel) => schema
            .relation_sel(rel, sel)
            .map_err(|e| Diag::new(of.span, e))?,
    };
    Ok((rel, ctors))
}

impl Checker<'_> {
    fn query(&mut self, q: &ast::QueryDecl) -> R<Tm> {
        if let Some(l) = &q.limit {
            self.check(l, &Ty::Base(Base::Duration))?;
        }
        let result = self.resolve_type(
            &q.result,
            FnTypes::Refused("a registered query never returns a function"),
        )?;
        self.scope.push();
        let mut vars = Vec::new();
        for p in &q.params {
            let pty = self.resolve_type(
                &p.ty,
                FnTypes::Refused("a parameter of a registered query never has a function type"),
            )?;
            vars.push(self.bind(&p.name.text, pty, None, Provenance::Built));
        }
        let body = self.top_query(&q.body, Some(&result));
        self.scope.pop();
        let body = body?;
        Ok(self.lams(vars, body.tm, result))
    }

    /// Wrap `body`, of type `result`, in one `Lam` per variable of `vars`, or one over unit when there are none.
    fn lams(&mut self, mut vars: Vec<Var>, body: Tm, result: Ty) -> Tm {
        if vars.is_empty() {
            vars.push(self.terms.var("ξ", Ty::Unit));
        }
        let mut tm = body;
        let mut ty = result;
        for v in vars.into_iter().rev() {
            let pty = self.terms.var_info(v).ty.clone();
            ty = Ty::Fn(Box::new(pty), Box::new(ty));
            tm = self.b().lam(v, tm, ty.clone());
        }
        tm
    }

    fn function(&mut self, def: &schema::FunctionDef, body: &ast::Expr) -> R<(Tm, Option<RelId>)> {
        self.tparams = def.type_params.clone();
        self.scope.push();
        let mut vars = Vec::new();
        for (name, ty) in &def.params {
            vars.push(self.bind(name, ty.clone(), None, Provenance::Built));
        }
        let out = self.check(body, &def.result)?;
        self.scope.pop();
        let rows = out
            .rows
            .filter(|_| matches!(def.result, Ty::Set(_) | Ty::NonEmpty(_)));
        Ok((self.lams(vars, out.tm, def.result.clone()), rows))
    }

    fn aggregate_decl(&mut self, def: &schema::AggregateDef) -> R<AggregateTerms> {
        let a = &def.decl;
        let [(_, input)] = def.params.as_slice() else {
            return Err(diag(
                a.span,
                "an aggregate takes exactly one parameter; pass several values as one record",
            ));
        };
        let state = &def.state;
        let init = self.check(&a.init, state)?.tm;
        let TwoBinders {
            first: s,
            second: x,
            body: e,
        } = &a.step;
        let step = self.lam_over(&[(s, state), (x, input)], e, state)?;
        let TwoBinders {
            first: l,
            second: r,
            body: e,
        } = &a.merge;
        let merge = self.lam_over(&[(l, state), (r, state)], e, state)?;
        let (f, e) = &a.finish;
        let finish = self.lam_over(&[(f, state)], e, &def.result)?;
        Ok(AggregateTerms {
            init,
            step,
            merge,
            finish,
        })
    }

    /// Check `body` against `ty` with `binds` in scope. Returns it as a `Lam` over them.
    fn lam_over(&mut self, binds: &[(&ast::Ident, &Ty)], body: &ast::Expr, ty: &Ty) -> R<Tm> {
        self.scope.push();
        let vars: Vec<Var> = binds
            .iter()
            .map(|(x, t)| self.bind(&x.text, (*t).clone(), None, Provenance::Built))
            .collect();
        let out = self.check(body, ty);
        self.scope.pop();
        Ok(self.lams(vars, out?.tm, ty.clone()))
    }

    /// Check a top-level query of ad hoc text, where `order by` is allowed.
    pub fn statement(&mut self, e: &ast::Expr) -> R<Out> {
        self.top_query(e, None)
    }

    fn constraint(&mut self, q: &ast::Expr) -> R<Tm> {
        let out = self.synth(q)?;
        if !matches!(out.ty, Ty::Set(_) | Ty::NonEmpty(_)) {
            return Err(diag(
                q.span,
                format!(
                    "a constraint is a query returning a set, here of type {}",
                    self.show(&out.ty)
                ),
            ));
        }
        Ok(out.tm)
    }

    /// Check `f` with `self` and each field of a row of `elem` bound by name, wrapping its term in those bindings.
    fn in_row(
        &mut self,
        elem: &Ty,
        rel: RelId,
        f: &mut dyn FnMut(&mut Self) -> R<Out>,
    ) -> R<(Var, Out)> {
        let fields = self.fields_of(elem);
        self.in_row_with(elem, fields, Some(rel), f)
    }

    /// Check `f` as [`Self::in_row`] does, binding `fields` in place of the fields of `elem`; a
    /// row of no relation variable binds neither `self` nor a computed field.
    fn in_row_with(
        &mut self,
        elem: &Ty,
        fields: Vec<(String, Ty)>,
        rel: Option<RelId>,
        f: &mut dyn FnMut(&mut Self) -> R<Out>,
    ) -> R<(Var, Out)> {
        self.scope.push();
        let x = match rel {
            Some(rel) => self.bind("self", elem.clone(), Some(rel), Provenance::Snapshot),
            None => self.fresh(elem.clone()),
        };
        let mut lets = Vec::new();
        for (name, fty) in &fields {
            let v = self.bind(name, fty.clone(), None, Provenance::Built);
            if let Ty::Data { def, ctors, .. } = elem {
                self.row_fields.insert(
                    v,
                    RowField {
                        def: *def,
                        ctors: ctors.clone(),
                        name: name.clone(),
                    },
                );
            }
            let xt = self.var_tm(x);
            let ft = self.b().field(xt, name.clone());
            lets.push((v, ft));
        }
        let computed = rel.map(|r| self.schema.relation(r).computed.clone());
        for c in computed.unwrap_or_default() {
            if fields.iter().any(|(n, _)| *n == c.name) {
                continue;
            }
            let xt = self.var_tm(x);
            let row = Out {
                tm: xt,
                ty: elem.clone(),
                rows: rel,
                provenance: Provenance::Snapshot,
            };
            let name = ast::Ident {
                text: c.name.clone(),
                span: Span::default(),
            };
            let o = match self.field_of(row, &name) {
                Ok(o) => o,
                Err(e) => {
                    self.scope.pop();
                    return Err(e);
                }
            };
            let v = self.bind(&c.name, o.ty.clone(), None, Provenance::Built);
            lets.push((v, o.tm));
        }
        let r = f(self);
        self.scope.pop();
        let mut out = r?;
        for (v, ft) in lets.into_iter().rev() {
            if self.frees.of(&self.terms, out.tm).contains(&v) {
                out.tm = self.b().let_(v, ft, out.tm, out.ty.clone());
            }
        }
        Ok((x, out))
    }

    /// `for x in R do if p then {} else {x}`.
    fn check_clause(&mut self, rel: RelId, ctors: Option<CtorSet>, p: &ast::Expr) -> R<Tm> {
        let source = self.rel_out(rel, ctors);
        let elem = self.elem_ty(&source.ty).expect("a relation is a set");
        let b = self.bool_ty();
        let (x, pred) = self.in_row(&elem, rel, &mut |c| c.check(p, &b))?;
        let set_ty = Ty::Set(Box::new(elem));
        let empty = self.b().empty_set(set_ty.clone());
        let xt = self.var_tm(x);
        let one = self.singleton_checked(xt, set_ty.clone());
        let body = self.b().if_(pred.tm, empty, one, set_ty.clone());
        Ok(self.b().for_(x, source.tm, body, set_ty))
    }

    fn default_clause(&mut self, rel: RelId, field: FieldRef, e: &ast::Expr) -> R<Tm> {
        let r = self.schema.relation(rel);
        let fty = self
            .schema
            .ty(r.elem_def)
            .field_def(field)
            .ty
            .subst(r.elem_args());
        Ok(self.check(e, &fty)?.tm)
    }

    /// Returns the term of index element `e` and its type, over the rows of type `row` that
    /// `scope` reaches, every one when `None`, of relation variable `rel` when `Some`.
    fn index_field(
        &mut self,
        row: &Ty,
        rel: Option<RelId>,
        scope: Option<CtorSet>,
        e: &ast::Expr,
    ) -> R<(IndexField, Ty)> {
        let elem = scope.map_or_else(|| row.clone(), |cs| restrict(self.schema, row, cs));
        self.declared_by_every_member(&elem, e)?;
        let fields = held_fields(self.schema, &elem);
        let segs = ctor_path(e).filter(|(root, _)| fields.iter().any(|(n, _)| *n == root.text));
        let Some((root, segs)) = segs else {
            let (x, out) = self.in_row_with(&elem, fields, rel, &mut |c| c.synth(e))?;
            let value = self.lams(vec![x], out.tm, out.ty.clone());
            let field = IndexField {
                value,
                path: Vec::new(),
            };
            return Ok((field, out.ty));
        };
        let mut path = Vec::new();
        let x = self.fresh(elem.clone());
        let xt = self.var_tm(x);
        let row = Out {
            tm: xt,
            ty: elem,
            rows: None,
            provenance: Provenance::Built,
        };
        let out = self.along(row, &[Seg::Field(root)], &mut path)?;
        let out = self.along(out, &segs, &mut path)?;
        let value = self.lams(vec![x], out.tm, out.ty.clone());
        Ok((IndexField { value, path }, out.ty))
    }

    /// Refuse index element `e` when its root names a field some constructor of `elem` declares
    /// and another lacks or declares at another type than the first, naming that constructor.
    fn declared_by_every_member(&self, elem: &Ty, e: &ast::Expr) -> R<()> {
        let (Some(root), Ty::Data { def, args, ctors }) = (path_root(e), elem) else {
            return Ok(());
        };
        if held_fields(self.schema, elem)
            .iter()
            .any(|(n, _)| *n == root.text)
        {
            return Ok(());
        }
        let t = self.schema.ty(*def);
        let set = self.schema.selected(*def, ctors);
        let declared: Vec<(u32, Option<Ty>)> = set
            .iter()
            .map(|&c| (c, t.field_named(c, &root.text).map(|f| f.ty.subst(args))))
            .collect();
        let Some(first) = declared.iter().find_map(|(_, ty)| ty.clone()) else {
            return Ok(());
        };
        let Some((c, ty)) = declared.iter().find(|(_, ty)| {
            !ty.as_ref()
                .is_some_and(|ty| ty.alike_in(self.schema, &first))
        }) else {
            return Ok(());
        };
        let (ctor, u) = (&t.ctors()[*c as usize].name, &root.text);
        let why = match ty {
            Some(ty) => format!(
                "member `{ctor}` declares `{u}` as `{}`, not `{}`",
                self.show(ty),
                self.show(&first)
            ),
            None => format!("member `{ctor}` of `{}` has no field `{u}`", t.name),
        };
        Err(diag(root.span, why))
    }

    /// Refuse element `k` of index `ix` of `owner`, of type `ty`, when the type has no key form,
    /// or is a set and `ix` is a unique or interval index, or `k` is the last element of an
    /// interval index and the type is no `Span` of an ordered type.
    fn keyable(&self, owner: &str, ix: &schema::IndexDef, k: usize, ty: &Ty) -> R<()> {
        let refused = |why: String| {
            let (e, ty) = (ix.text(k), self.show(ty));
            let message = format!("index element `{e}` of `{owner}` has type {ty}, {why}");
            Err(diag(ix.fields[k].span, message))
        };
        let why = match ty.key_form() {
            Some(KeyForm::Value) if ix.interval && k + 1 == ix.fields.len() => {
                return match self.span_of_ordered(ty) {
                    Ok(true) => Ok(()),
                    Ok(false) => refused(
                        "which is no `Span` of an ordered type: an interval index ends in one"
                            .into(),
                    ),
                    Err(why) => refused(format!("whose order is unknown: {why}")),
                };
            }
            Some(KeyForm::Value) => return Ok(()),
            Some(KeyForm::Entries) if ix.unique == Uniqueness::Plain && !ix.interval => {
                return Ok(());
            }
            Some(KeyForm::Entries) => "a unique or interval index element is not a set",
            None => "its type contains a set or function type",
        };
        refused(format!("which has no key form: {why}"))
    }

    /// Returns whether `ty` is a `Span` of an ordered type, else the refusal when the answer
    /// needs a relation a later operator of the migration adds.
    fn span_of_ordered(&self, ty: &Ty) -> Result<bool, String> {
        match ty {
            Ty::Data { def, args, .. } if *def == self.schema.prelude().span() => match &args[..] {
                [a] => self.schema.is_ordered(a),
                _ => Ok(false),
            },
            _ => Ok(false),
        }
    }

    /// Follow `segs` from `o`, recording each step in `path`; a constructor step is a `case` whose other arms are unreachable.
    fn along(&mut self, o: Out, segs: &[Seg], path: &mut Vec<PathStep>) -> R<Out> {
        let Some((seg, rest)) = segs.split_first() else {
            return Ok(o);
        };
        match seg {
            Seg::Field(f) => {
                let fty = self
                    .fields_of(&o.ty)
                    .into_iter()
                    .find(|(n, _)| *n == f.text)
                    .map(|(_, t)| t)
                    .ok_or_else(|| {
                        diag(
                            f.span,
                            format!("{} has no field `{}`", self.show(&o.ty), f.text),
                        )
                    })?;
                if let Ty::Data { def, ctors, .. } = &o.ty {
                    self.field_named(f.span, *def, ctors.as_deref(), &f.text, false);
                }
                path.push(PathStep::Field(f.text.clone()));
                let next = Out::of(self.b().field(o.tm, f.text.clone()), fty);
                self.along(next, rest, path)
            }
            Seg::Ctor(c) => {
                let sig = ctor_names(self.schema, &o.ty)
                    .filter(|_| matches!(o.ty, Ty::Data { .. } | Ty::Sum { .. }))
                    .ok_or_else(|| {
                        diag(
                            c.span,
                            format!("{} has no constructors to select", self.show(&o.ty)),
                        )
                    })?;
                let Some(&(want, _)) = sig.iter().find(|(_, n)| *n == c.text) else {
                    return Err(diag(
                        c.span,
                        format!("`{}` is not a constructor of {}", c.text, self.show(&o.ty)),
                    ));
                };
                if let Ty::Data { def, .. } = &o.ty {
                    self.declared_ctor(c.span, *def, &c.text);
                }
                path.push(PathStep::Ctor(want));
                let row = restrict(self.schema, &o.ty, vec![want]);
                let y = self.fresh(row.clone());
                let yt = self.var_tm(y);
                let body = self.along(
                    Out {
                        tm: yt,
                        ty: row,
                        rows: None,
                        provenance: Provenance::Built,
                    },
                    rest,
                    path,
                )?;
                let mut arms = Vec::with_capacity(sig.len());
                for (d, _) in sig {
                    if d == want {
                        arms.push(CaseArm {
                            ctor: d,
                            var: y,
                            body: body.tm,
                        });
                    } else {
                        let z = self.fresh(restrict(self.schema, &o.ty, vec![d]));
                        let none = self.b().unreachable(body.ty.clone());
                        arms.push(CaseArm {
                            ctor: d,
                            var: z,
                            body: none,
                        });
                    }
                }
                let tm = self.b().case(o.tm, arms, body.ty.clone());
                Ok(Out::of(tm, body.ty))
            }
        }
    }
}

/// Returns the name a path of field and constructor steps starts from.
fn path_root(e: &ast::Expr) -> Option<&ast::Ident> {
    match &e.kind {
        ast::ExprKind::Field(x, _) | ast::ExprKind::Select(x, ast::CtorSel::One(_)) => path_root(x),
        ast::ExprKind::Name(q) if q.module.is_none() => Some(&q.name),
        _ => None,
    }
}

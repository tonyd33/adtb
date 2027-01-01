//! Apply and check schema migrations: state, renames, row maps, grants and reverts.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

use crate::ast::{
    self, CtorOperator, CtorSel, Decl, Expr, Fill, MigrationFile, Operator, OperatorKind, QName,
    RelationClause,
};
use crate::canon::Names;
use crate::check::{self, Compiled, Ref};
use crate::ids::{CatCtorId, CatFieldId, CatFunctionId, CatRelId, CatSetId, Obj};
use crate::lex::{Tok, lex};
use crate::parse::{Options, parse_schema};
use crate::schema::{self, Committed, ObjectKey, Schema, TypeDefKind, ValueDef};
use crate::span::{Diag, FileDiag, FileId, Span};
use crate::types::*;

pub(crate) const ELEMENT_REFS: schema::ElementRefs =
    (check::element_refs, check::view_element_refs);

mod call_ids;
mod carry;
mod ctor;
mod cx;
mod expected;
mod field;
mod grant;
mod grant_text;
mod ids;
mod logged;
#[cfg(test)]
pub(crate) mod meaning;
#[macro_use]
mod memo;
mod model;
mod names;
mod recorded;
mod resolved;
mod rowmap;
mod source;
mod text;

#[cfg(test)]
mod tests;

pub use crate::privilege::{Capability, Privilege};
pub use crate::schema::{Adder, Stage};
pub use call_ids::Ids;
pub use expected::Expected;
pub use grant::{
    Ascending, CallSignatures, CtorPair, DeployedGrant, DeploymentGrant, DeploymentRevoke,
    GrantFields, GrantRow, GrantSel, GrantTarget, Granted, LogGrant, NoCalls, OWNER_ROLE,
    RowTarget, Stated, closes_option_cycle, deployment_grant, deployment_revoke, family_query,
    target_covers,
};
pub use grant_text::GrantNames;
pub use logged::Logged;
pub use recorded::{Migrated, Recorded};
pub use resolved::{
    ArmTarget, Clause, Code, Function, IndexKind, Place, Resolved, ResolvedBody, ResolvedCtor,
    ResolvedField, ResolvedOp, Target,
};
pub(crate) use resolved::{Does, Reached};
pub use rowmap::{After, CopiedField, FieldTaken, Merged, OpSteps, RowFn, RowMap, Step, Unnested};

/// Returns the operator a fault the end of a migration finds is blamed on: the last operator after
/// which the fault holds in every later state, `holds(k)` saying whether it holds in the state
/// after operator `k` of `ops`. Returns `None` when it does not hold after the last.
pub fn blamed(ops: usize, holds: impl Fn(usize) -> bool) -> Option<usize> {
    (0..ops).rev().take_while(|&k| holds(k)).last()
}

/// A stage and the version whose migration set it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    pub stage: Stage,
    pub since: u64,
}

/// One declaration of a module, as source text without the module header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceDecl {
    pub module: String,
    pub text: String,
}

impl SourceDecl {
    /// Returns the text of the file the declaration makes, module header included.
    fn file_text(&self) -> String {
        format!("{}{}", header(&self.module), self.text)
    }
}

/// Why a source gives no committed schema.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Uncommitted {
    /// The source does not build.
    Unbuilt(Vec<FileDiag>),
    /// The source's schema takes a relation as added later, resolves a selection late, or
    /// leaves an object without a catalog id.
    Unsettled,
}

impl std::fmt::Display for Uncommitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Uncommitted::Unbuilt(ds) => {
                let ms: Vec<&str> = ds.iter().map(|d| d.diag.message.as_str()).collect();
                f.write_str(&ms.join("\n"))
            }
            Uncommitted::Unsettled => {
                f.write_str("the source is mid-migration or leaves an object without a catalog id")
            }
        }
    }
}

/// A schema as the fold of its log: the declarations of every user module, the write states of
/// constructors, and the log itself.
///
/// Declaration `i` is file `FileId(i)` of [`Source::files`].
#[derive(Clone, Debug, Default)]
pub struct Source {
    decls: Vec<SourceDecl>,
    /// Every user module, those that hold nothing included.
    pub modules: BTreeSet<String>,
    /// The modules `install` created.
    pub installed: BTreeSet<String>,
    /// The declarations of each extension package `install` may read, by the file it names, as
    /// the text of a module file without its `module` line.
    pub packages: BTreeMap<String, String>,
    /// The privileges the log's `grant` and `revoke` operators leave each role holding, in the
    /// order they were first granted.
    pub grants: Vec<LogGrant>,
    /// The write state of each constructor relation, by the ids of the relation variable and the
    /// constructor.
    pub states: BTreeMap<(CatRelId, CatCtorId), State>,
    /// The write state of each value-level constructor, by its id.
    pub value_states: BTreeMap<CatCtorId, State>,
    /// The constraint, check, unique or newtype of each rule the version enforces and does not
    /// promise.
    deprecated: BTreeSet<Obj>,
    version: u64,
    log: Vec<Logged>,
    /// The catalog id of each object of the user modules, by its key.
    ids: BTreeMap<ObjectKey, u64>,
    /// The catalog ids the model's build of the declarations gave.
    placed: Placed,
    /// The next id of each space.
    next: BTreeMap<crate::ids::Space, u64>,
    /// The relation variables, by module and name, that the operators of the migration being
    /// applied add.
    pub ahead: Vec<Expected>,
    memo: memo::BuiltMemo,
    parsed: memo::ParsedMemo,
    /// The declarations as the model of the migration that left them gave them.
    lifted: Option<Arc<model::Declared>>,
}

impl Source {
    /// Returns the number of the last migration of the log, 0 before the first.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Returns the declarations, declaration `i` file `FileId(i)` of [`Source::files`].
    pub fn decls(&self) -> &[SourceDecl] {
        &self.decls
    }

    /// Returns declaration `file`, which file `file` of [`Source::files`] holds.
    pub fn decl(&self, file: FileId) -> &SourceDecl {
        &self.decls[file.get() as usize]
    }

    /// Returns the log, each migration with the source before it.
    pub fn log(&self) -> &[Logged] {
        &self.log
    }

    /// Returns the source of version `v` of the log, `None` for version 0 and for a version the
    /// log does not hold.
    pub fn at_version(&self, v: u64) -> Option<Source> {
        if v == 0 || v > self.version {
            return None;
        }
        if v == self.version {
            return Some(self.clone());
        }
        let after = self.log.iter().find(|l| l.number() == v + 1)?;
        Some((*after.before()).clone())
    }

    /// Returns the catalog id of each object of the user modules, by its key.
    pub fn ids(&self) -> &BTreeMap<ObjectKey, u64> {
        &self.ids
    }
}

/// The catalog id a build of the model gave each object of its user modules, by its slot, in
/// creation order, or why the build failed.
#[derive(Clone, Debug)]
struct Placed(Result<Arc<[PlacedId]>, String>);

/// An object of a build, by its slot, with the catalog id the build gave it.
type PlacedId = (crate::ids::Slot, Option<u64>);

impl Default for Placed {
    fn default() -> Placed {
        Placed(Ok(Arc::new([])))
    }
}

/// Text an operator writes into a declaration, with the ranges of the migration's text it copies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Written {
    text: String,
    /// Each copy's offset in `text`, and the range of the migration's text it copies.
    copies: Vec<(usize, Range<usize>)>,
}

impl Written {
    fn push(&mut self, s: &str) {
        self.text.push_str(s);
    }

    fn append(&mut self, w: Written) {
        let at = self.text.len();
        self.text.push_str(&w.text);
        self.copies
            .extend(w.copies.into_iter().map(|(o, r)| (at + o, r)));
    }

    /// Returns `parts` with `sep` between each two.
    fn joined(parts: impl IntoIterator<Item = Written>, sep: &str) -> Written {
        let mut out = Written::default();
        for (k, p) in parts.into_iter().enumerate() {
            if k > 0 {
                out.push(sep);
            }
            out.append(p);
        }
        out
    }

    /// Returns `pieces` concatenated.
    fn concat(pieces: impl IntoIterator<Item = Written>) -> Written {
        Written::joined(pieces, "")
    }
}

impl From<String> for Written {
    fn from(text: String) -> Written {
        Written {
            text,
            copies: Vec::new(),
        }
    }
}

impl From<&str> for Written {
    fn from(text: &str) -> Written {
        text.to_string().into()
    }
}

/// Why a migration is refused: the operators that do not apply, at their spans in the migration's text,
/// and the schema objects of the result that do not check, in the files of the result.
#[derive(Clone, Debug)]
pub struct Refusal {
    pub operators: Vec<Diag>,
    pub recheck: Vec<FileDiag>,
    blame: Vec<usize>,
    /// The result, whose files `recheck` points into.
    pub result: Option<Box<Source>>,
    blamed: usize,
}

impl Refusal {
    /// Returns the refusal naming operator `blamed`, blaming each of `operators` on the operator
    /// `blame` gives it, in order, with no failing recheck.
    fn new(operators: Vec<Diag>, blame: Vec<usize>, blamed: usize) -> Refusal {
        Refusal {
            operators,
            recheck: Vec::new(),
            blame,
            result: None,
            blamed,
        }
    }

    /// Returns, for each of `operators` then each of `recheck`, in order, the index of the
    /// operator it is blamed on.
    pub fn blame(&self) -> &[usize] {
        &self.blame
    }

    /// Returns the index of the operator the refusal names: the one whose steps over the rows
    /// fail, else the one the first failure is blamed on.
    pub fn blamed(&self) -> usize {
        self.blamed
    }
}

/// Why a migration, or a migration of the log applied again, does not apply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failed<R = Refusal> {
    Refused(R),
    /// The migration model fails on the migration: an internal error.
    Broken(Diag),
}

impl<R> Failed<R> {
    /// Returns this failure with `f` applied to its refusal.
    pub fn map_refused<S>(self, f: impl FnOnce(R) -> S) -> Failed<S> {
        match self {
            Failed::Refused(r) => Failed::Refused(f(r)),
            Failed::Broken(d) => Failed::Broken(d),
        }
    }
}

impl From<String> for Failed<String> {
    fn from(why: String) -> Failed<String> {
        Failed::Refused(why)
    }
}

impl From<Vec<Diag>> for Failed<Vec<Diag>> {
    fn from(ds: Vec<Diag>) -> Failed<Vec<Diag>> {
        Failed::Refused(ds)
    }
}

/// The result of applying a migration of the log again, or of what reads it.
pub type Replaying<T> = Result<T, Failed<Vec<Diag>>>;

fn header(module: &str) -> String {
    format!("module {module}\n")
}

fn key_of(d: &Decl) -> (&'static str, String) {
    match d {
        Decl::Type(t) => ("type", t.name.text.clone()),
        Decl::Relation(r) => ("relation", r.name.name.text.clone()),
        Decl::Set(s) => ("set", format!("{}.{}", s.relation.text, s.name.text)),
        Decl::Fn(f) => ("fn", f.name.text.clone()),
        Decl::Constraint(c) => ("constraint", c.name.text.clone()),
        Decl::Check(c) => ("check", c.name.text.clone()),
        Decl::Store(s) => ("store", s.written()),
        Decl::Aggregate(a) => ("aggregate", a.name.text.clone()),
    }
}

/// The tokens of `text` with their byte ranges, the end of text left out.
fn tokens(text: &str) -> Vec<(Tok, Range<usize>)> {
    lex(text)
        .0
        .into_iter()
        .filter(|t| t.tok != Tok::Eof)
        .map(|t| (t.tok, t.span.range()))
        .collect()
}

/// Call `f` on `t` and every type expression nested in it.
fn walk_type<'a>(t: &'a ast::Type, f: &mut dyn FnMut(&'a ast::Type)) {
    f(t);
    match &t.kind {
        ast::TypeKind::Named { args, .. } => {
            for a in args {
                if let ast::TypeArg::Type(t) = a {
                    walk_type(t, f);
                }
            }
        }
        ast::TypeKind::Record(fs) => fs.iter().for_each(|x| walk_type(&x.ty, f)),
        ast::TypeKind::Sum(cs) => cs
            .iter()
            .flat_map(|c| c.record.iter().flatten())
            .for_each(|x| walk_type(&x.ty, f)),
        ast::TypeKind::Fn(a, b) => {
            walk_type(a, f);
            walk_type(b, f);
        }
        ast::TypeKind::Var(_) | ast::TypeKind::Key(..) | ast::TypeKind::Unit => {}
    }
}

/// Call `f` on every type expression of a declaration.
fn each_type<'a>(d: &'a Decl, f: &mut dyn FnMut(&'a ast::Type)) {
    match d {
        Decl::Type(t) => {
            for x in t.header.iter().flatten() {
                walk_type(&x.ty, f);
            }
            match &t.body {
                ast::TypeBody::New(base, _) => walk_type(base, f),
                ast::TypeBody::Record(fs) => fs.iter().for_each(|x| walk_type(&x.ty, f)),
                ast::TypeBody::Ctors(cs) => cs
                    .iter()
                    .flat_map(|c| c.record.iter().flatten())
                    .for_each(|x| walk_type(&x.ty, f)),
            }
        }
        Decl::Relation(r) => {
            walk_type(&r.ty, f);
            for c in &r.clauses {
                if let RelationClause::Computed(_, t, _) = c {
                    walk_type(t, f);
                }
            }
        }
        Decl::Fn(fd) => {
            fd.params.iter().for_each(|p| walk_type(&p.ty, f));
            walk_type(&fd.result, f);
        }
        Decl::Aggregate(a) => {
            a.params.iter().for_each(|p| walk_type(&p.ty, f));
            walk_type(&a.result, f);
            a.state.iter().for_each(|x| walk_type(&x.ty, f));
        }
        Decl::Set(_) | Decl::Constraint(_) | Decl::Check(_) | Decl::Store(_) => {}
    }
}

/// A `revert` whose inverse is being computed: the source it applies to, its migration's module
/// and text, and its span there.
struct Cx<'a> {
    src: &'a mut Source,
    module: String,
    text: &'a str,
    span: Span,
    /// Whether the text it copies into the inverse is recorded as copies of `text`.
    copying: bool,
    /// Whether the revert is among the operators of a logged migration an inverse applies again;
    /// it then applies without its dependency gate, and leaves out a fill no inverse takes.
    replaying: bool,
}

type R<T> = Result<T, Vec<Diag>>;

/// Returns the name of a field of type `def` whose delete action retags into constructor `c`.
fn retag_into(schema: &Schema, def: TypeId, c: u32) -> Option<String> {
    let t = schema.ty(def);
    t.header()
        .iter()
        .chain(t.ctors().iter().flat_map(|x| &x.fields))
        .find(|f| matches!(f.on_delete, schema::OnDelete::Retag(k, _) if k == c))
        .map(|f| f.name.clone())
}

fn mentions_def(t: &Ty, def: TypeId) -> bool {
    t.mentions(&|x| matches!(x, Ty::Data { def: d, .. } if *d == def))
}

fn mentions_rel(t: &Ty, rel: RelId) -> bool {
    t.mentions(&|x| matches!(x, Ty::Key { rel: r, .. } if *r == RelRef::Declared(rel)))
}

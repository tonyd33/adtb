use super::run::Run;
use super::*;
use std::borrow::Cow;
use std::cell::RefCell;
use std::ops::Range;

use crate::ast::{
    self, CtorOperator, CtorPlace, CtorSel, CtorTarget, Expr, FieldOperator, OperatorKind, QName,
};
use crate::canon::Names;
use crate::ids::{PRINCIPAL, TYPES, is_prelude_type};
use crate::lex::{Tok, lex};
use crate::schema::Stage;
use crate::span::{Diag, DiagKind, FileDiag, Span};

/// The kind of a declaration, as `add` and `drop` operators name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    Type,
    Relation,
    Set,
    Fn,
    Aggregate,
    Constraint,
    Check,
    Store,
}

impl Kind {
    pub(super) fn word(self) -> &'static str {
        match self {
            Kind::Type => "type",
            Kind::Relation => "relation",
            Kind::Set => "set",
            Kind::Fn => "fn",
            Kind::Aggregate => "aggregate",
            Kind::Constraint => "constraint",
            Kind::Check => "check",
            Kind::Store => "store",
        }
    }

    pub(super) fn of(item: Item) -> Kind {
        match item {
            Item::Type(_) => Kind::Type,
            Item::Relation(_) => Kind::Relation,
            Item::Set(_) => Kind::Set,
            Item::Fn(_) => Kind::Fn,
            Item::Aggregate(_) => Kind::Aggregate,
            Item::Constraint(_) => Kind::Constraint,
            Item::Check(_) => Kind::Check,
            Item::Store(_) => Kind::Store,
            Item::Held(kind, _) => kind,
        }
    }
}

/// The write state an `enable`, `disable` or `deprecate` moves: of a constructor relation, by
/// relation variable and constructor, or of a value-level constructor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StateKey {
    Relation(u64, u64),
    Value(u64),
}

impl StateKey {
    /// Returns the key with each id replaced by the one `id` maps it to.
    pub(super) fn mapped(self, id: &impl Fn(u64) -> u64) -> StateKey {
        match self {
            StateKey::Relation(r, c) => StateKey::Relation(id(r), id(c)),
            StateKey::Value(c) => StateKey::Value(id(c)),
        }
    }
}

/// The fields of a type a field path reaches: those of constructor `ctor`, `None` for the header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RecordPart {
    pub(super) ty: u64,
    pub(super) ctor: Option<u64>,
}

/// An operator with every name it writes resolved to the object it names in the model it
/// applies to. Text it adds is a term; a part the operator reads by its structure stays as
/// parsed, at its span of the text of the run applying it.
#[derive(Clone, Debug)]
pub(super) enum Op {
    AddModule(ast::Ident),
    DropModule(ast::Ident),
    /// A declaration `decl` of kind `kind` named `name`, written at `span`.
    Add {
        kind: Kind,
        name: String,
        span: Span,
        decl: Term,
    },
    /// Function `function` given the text after its name.
    RedefineFn {
        function: u64,
        rest: Term,
        /// The range of the migration's text the definition copies, and of the name it declares.
        from: Range<usize>,
        name: Range<usize>,
    },
    Drop(Item),
    Rename {
        obj: Obj,
        to: ast::Ident,
    },
    Ctor(CtorOp),
    Field(FieldOp),
    AddIndex {
        kind: IndexKind,
        relation: u64,
        elems: Term,
        on: ast::RelationRef,
    },
    DropIndex {
        kind: IndexKind,
        relation: u64,
        fields: Vec<Expr>,
        on: ast::RelationRef,
    },
    Rekey {
        relation: u64,
        key: Vec<ast::Ident>,
        carry: Vec<ast::FieldPath>,
    },
    Grant(ast::Grant),
    Revoke(ast::Revoke),
    Script(Box<ast::Write>),
    Install {
        name: ast::Ident,
        version: String,
        from: String,
    },
    Uninstall(ast::Ident),
    AdoptTzdb {
        release: String,
        from: String,
    },
    Mark {
        marking: ast::Marking,
        of: RuleOf,
    },
    Revert {
        migration: String,
        fills: Vec<(ast::FieldPath, ast::Fill)>,
    },
}

/// The rule a mark is set on: a constraint, a check or a newtype, or a unique its clause names.
#[derive(Clone, Debug)]
pub(super) enum RuleOf {
    Object(Obj),
    Unique {
        relation: u64,
        fields: Vec<Expr>,
        on: ast::RelationRef,
    },
}

/// An [`Op`] on the constructors of a type or relation.
#[derive(Clone, Debug)]
pub(super) enum CtorOp {
    Stage {
        key: StateKey,
        to: Stage,
        verb: &'static str,
        shown: String,
    },
    /// A constructor `path` names added to type `ty`.
    Add {
        ty: u64,
        path: ast::CtorPath,
        record: Option<Vec<ast::FieldType>>,
        place: Option<CtorPlace>,
        joins: Vec<ast::RelationRef>,
        arms: Vec<ast::ArmClause>,
    },
    Remove {
        ty: u64,
        ctor: u64,
    },
    Split {
        ty: u64,
        ctor: u64,
        into: Vec<ast::CtorDef>,
        arms: Vec<ast::Arm>,
        clauses: Vec<ast::SplitClause>,
    },
    Merge {
        ty: u64,
        sel: CtorSel,
        into: ast::CtorDef,
        arms: Option<Vec<ast::Arm>>,
        clauses: Vec<ast::ArmClause>,
    },
    Nest {
        ty: u64,
        sel: CtorSel,
        into: ast::CtorDef,
        clauses: Vec<ast::ArmClause>,
    },
    Unnest {
        ty: u64,
        ctor: u64,
        path: ast::CtorPath,
        clauses: Vec<ast::ArmClause>,
    },
}

/// An [`Op`] on the fields of a type, or on the defaults and computed fields of a relation.
#[derive(Clone, Debug)]
pub(super) enum FieldOp {
    /// A field `name` added to `part`, with its type and delete action.
    Add {
        part: RecordPart,
        name: ast::Ident,
        ty: Term,
        action: Option<Term>,
        fill: ast::Fill,
        /// The range of the migration's text the field copies.
        from: Range<usize>,
    },
    Drop(u64),
    /// Field `field` of `part`, named `name`, given the delete action `action`.
    Alter {
        field: u64,
        part: RecordPart,
        name: String,
        action: Term,
    },
    AddDefault {
        relation: u64,
        ctor: Option<ast::Ident>,
        field: ast::Ident,
        value: Term,
    },
    DropDefault {
        relation: u64,
        ctor: Option<ast::Ident>,
        field: ast::Ident,
    },
    AddComputed {
        relation: u64,
        field: ast::Ident,
        ty: Term,
        expr: Term,
    },
    RedefineComputed {
        relation: u64,
        field: ast::Ident,
        ty: Term,
        expr: Term,
    },
    DropComputed {
        relation: u64,
        field: ast::Ident,
    },
    /// Field `field` of `part`, as `path` names it, moved to the constructors `sel` selects, or
    /// to the header.
    Move {
        field: u64,
        part: RecordPart,
        path: ast::FieldPath,
        sel: Option<CtorSel>,
        fill: Option<ast::Fill>,
    },
}

/// Why an operator does not apply, and the span of the migration's text the refusal is at, when
/// the model names one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Refused {
    why: String,
    at: Option<Span>,
    /// False for a refusal that reports nothing: a name a refused operator poisoned stands
    /// behind every failure.
    reported: bool,
    /// The operator's further failures, each with the span of the migration's text it names,
    /// if it names one.
    more: Vec<(Option<Span>, String)>,
    /// The kind of the diagnostic `why` reports.
    kind: DiagKind,
    /// The failure of a declaration the operators before this one left that `why` reports.
    repeats: Option<String>,
}

impl Refused {
    pub(super) fn new(why: String) -> Refused {
        Refused {
            why,
            at: None,
            reported: true,
            more: Vec::new(),
            kind: DiagKind::Invalid,
            repeats: None,
        }
    }

    /// Returns the refusal `why` at `at`.
    pub(super) fn at(at: Span, why: String) -> Refused {
        Refused {
            why,
            at: Some(at),
            reported: true,
            more: Vec::new(),
            kind: DiagKind::Invalid,
            repeats: None,
        }
    }

    /// Returns a refusal that reports nothing.
    pub(super) fn poisoned() -> Refused {
        Refused {
            why: String::new(),
            at: None,
            reported: false,
            more: Vec::new(),
            kind: DiagKind::Invalid,
            repeats: None,
        }
    }

    /// Returns the failure of a declaration the operators before this one left that the
    /// refusal reports, else its reason.
    pub(super) fn repeated(&self) -> &str {
        self.repeats.as_deref().unwrap_or(&self.why)
    }

    pub(super) fn reported(&self) -> bool {
        self.reported
    }

    pub(super) fn why(&self) -> &str {
        &self.why
    }

    /// Returns the refusal at its own span, else at `operator`, the span of its operator.
    pub(super) fn or_at(self, operator: Span) -> Refused {
        Refused {
            at: Some(self.at.unwrap_or(operator)),
            ..self
        }
    }

    pub(super) fn into_why(self) -> String {
        self.why
    }

    /// Returns the operator's further failures, each with the span it names, if it names one.
    pub(super) fn more(&self) -> &[(Option<Span>, String)] {
        &self.more
    }

    /// Returns the span the refusal names, if it names one.
    pub(super) fn span(&self) -> Option<Span> {
        self.at
    }

    /// Returns the diagnostic of the refusal at `operator` when it names no span.
    pub(super) fn diag(&self, operator: Span) -> Diag {
        Diag {
            span: self.span().unwrap_or(operator),
            message: self.why.clone(),
            kind: self.kind.clone(),
        }
    }
}

/// Why a model gives no result for an operator.
#[derive(Clone, Debug)]
pub(super) enum Fail {
    /// The operator does not apply.
    Refused(Refused),
    /// The model fails to apply the operator, for this reason.
    Broken(String),
}

pub(super) type Res<T> = Result<T, Fail>;

pub(super) fn refuse<T>(why: impl Into<String>) -> Res<T> {
    Err(Fail::Refused(Refused::new(why.into())))
}

/// Refuse the operator with the message and kind of `d`.
pub(super) fn refuse_diag<T>(d: &Diag) -> Res<T> {
    Err(Fail::Refused(Refused {
        kind: d.kind.clone(),
        ..Refused::new(d.message.clone())
    }))
}

/// Refuse the operator for each of `ds` that reports, at its span, reporting nothing when none
/// does.
pub(super) fn refuse_diags<T>(ds: &[Diag]) -> Res<T> {
    let mut reported = ds.iter().filter(|d| d.kind != DiagKind::Poisoned);
    match reported.next() {
        Some(d) => Err(Fail::Refused(Refused {
            more: reported
                .map(|d| (Some(d.span), d.message.clone()))
                .collect(),
            kind: d.kind.clone(),
            ..Refused::at(d.span, d.message.clone())
        })),
        None => Err(Fail::Refused(Refused::poisoned())),
    }
}

/// Refuse the operator for the first of `ds` that reports, `why` writing its message, reporting
/// nothing when none does.
pub(super) fn refuse_first<T>(ds: &[FileDiag], why: impl Fn(&str) -> String) -> Res<T> {
    match ds.iter().find(|d| d.diag.kind != DiagKind::Poisoned) {
        Some(d) => Err(Fail::Refused(Refused {
            kind: d.diag.kind.clone(),
            ..Refused::new(why(&d.diag.message))
        })),
        None => Err(Fail::Refused(Refused::poisoned())),
    }
}

/// Refuse the operator for each of `ds` that reports, reporting nothing when none does.
pub(super) fn refuse_each<T>(ds: &[FileDiag]) -> Res<T> {
    let mut reported = ds.iter().filter(|d| d.diag.kind != DiagKind::Poisoned);
    match reported.next() {
        Some(d) => Err(Fail::Refused(Refused {
            more: reported.map(|d| (None, d.diag.message.clone())).collect(),
            kind: d.diag.kind.clone(),
            ..Refused::new(d.diag.message.clone())
        })),
        None => Err(Fail::Refused(Refused::poisoned())),
    }
}

/// Refuse an operator that checks against the schema the operators before it produce, which
/// fails with `ds`, by the first failure.
pub(super) fn unchecked<T>(ds: &[FileDiag]) -> Res<T> {
    match ds.iter().find(|d| d.diag.kind != DiagKind::Poisoned) {
        Some(d) => Err(Fail::Refused(Refused {
            kind: d.diag.kind.clone(),
            repeats: Some(d.diag.message.clone()),
            ..Refused::new(format!(
                "the operator checks against the schema the operators before it produce, which \
                 does not check: {}",
                d.diag.message
            ))
        })),
        None => Err(Fail::Refused(Refused::poisoned())),
    }
}

/// Refuse the operator for `why`, at `at` of the migration's text.
pub(super) fn refuse_at<T>(at: Span, why: impl Into<String>) -> Res<T> {
    Err(Fail::Refused(Refused::at(at, why.into())))
}

impl Fail {
    /// Returns the reason the failure gives.
    pub(super) fn reason(self) -> String {
        match self {
            Fail::Refused(r) => r.why,
            Fail::Broken(why) => why,
        }
    }
}

pub(super) fn broken<T>(why: impl Into<String>) -> Res<T> {
    Err(Fail::Broken(why.into()))
}

impl Model {
    /// Refuse by the declarations' first failure when module `m` holds a declaration of kind
    /// `kind` named `name` added while they do not build.
    pub(super) fn unheld(&self, m: &str, kind: Kind, name: &str) -> Res<()> {
        if !matches!(self.find(m, kind, name), Some(Item::Held(..))) {
            return Ok(());
        }
        match self.built(&[], &self.ahead_inputs()) {
            Err(ds) => unchecked(&ds),
            Ok(_) => broken("a held declaration in declarations that build"),
        }
    }

    /// Returns the declaration of kind `kind` named `name` in module `module`; a set's name is
    /// `relation.set`.
    pub(super) fn find(&self, module: &str, kind: Kind, name: &str) -> Option<Item> {
        self.decls
            .iter()
            .filter(|d| d.module == module && Kind::of(d.item) == kind)
            .map(|d| d.item)
            .find(|&item| self.decl_name(item) == name)
    }

    /// Returns the part of type `t` a field path names, `ctor` or the header, as a refusal names
    /// it: `T.C`, or `T` for the header or the constructor of a record.
    pub(super) fn shown_part(&self, t: u64, ctor: Option<u64>) -> String {
        let ty = &self.types[&t].name;
        match ctor.map(|c| &self.ctors[&c].name) {
            Some(c) if c != ty => format!("{ty}.{c}"),
            _ => ty.clone(),
        }
    }

    /// Returns declaration `i` as a refusal names it: its kind and name.
    pub(super) fn shown_decl(&self, i: usize) -> String {
        let item = self.decls[i].item;
        format!("{} `{}`", Kind::of(item).word(), self.decl_name(item))
    }

    /// Returns the name a declaration is found by: a set's as `relation.set`.
    pub(super) fn decl_name(&self, item: Item) -> Cow<'_, str> {
        match item {
            Item::Type(t) => self.types[&t].name.as_str().into(),
            Item::Relation(r) => self.relations[&r].name.as_str().into(),
            Item::Set(s) => {
                let set = &self.sets[&s];
                format!("{}.{}", self.relations[&set.relation].name, set.name).into()
            }
            Item::Fn(f) | Item::Aggregate(f) => self.functions[&f].name.as_str().into(),
            Item::Constraint(c) | Item::Check(c) => self.denials[&c].name.as_str().into(),
            Item::Store(v) => self.store_name(v).into(),
            Item::Held(_, k) => self.held[&k].name.as_str().into(),
        }
    }

    pub(super) fn type_named(&self, module: &str, name: &str) -> Option<u64> {
        match self.find(module, Kind::Type, name)? {
            Item::Type(t) => Some(t),
            _ => None,
        }
    }

    pub(super) fn relation_named(&self, module: &str, name: &str) -> Option<u64> {
        match self.find(module, Kind::Relation, name)? {
            Item::Relation(r) => Some(r),
            _ => None,
        }
    }

    /// Returns the type of the rows of relation variable `r`.
    pub(super) fn relation_type(&self, r: u64) -> Option<u64> {
        self.relations[&r]
            .ty
            .objects()
            .find(|o| o.space == Space::Shared && self.types.contains_key(&o.id))
            .map(|o| o.id)
    }

    pub(super) fn ctor_named(&self, ty: u64, name: &str) -> Option<u64> {
        self.ctors_of(ty)
            .into_iter()
            .find(|c| self.ctors[c].name == name)
    }

    /// Returns the named sets of relation variable `r`.
    pub(super) fn sets_of(&self, r: u64) -> Vec<u64> {
        self.sets
            .iter()
            .filter(|(_, s)| s.relation == r)
            .map(|(&id, _)| id)
            .collect()
    }

    /// Returns the relation variables whose rows are of type `t`.
    pub(super) fn relations_of(&self, t: u64) -> Vec<u64> {
        self.relations
            .keys()
            .copied()
            .filter(|&r| self.relation_type(r) == Some(t))
            .collect()
    }

    /// Returns the fields of `ty` a path names: of the header, or of constructor `ctor`.
    pub(super) fn own_fields(&self, ty: u64, ctor: Option<u64>) -> Vec<u64> {
        match ctor {
            None => self.types[&ty].header.clone().unwrap_or_default(),
            Some(c) => self.ctors[&c].fields.clone().unwrap_or_default(),
        }
    }
}

/// The names of one operator of a migration of `module`, to resolve against `model`.
pub(super) struct Resolving<'a> {
    model: &'a Model,
    module: &'a str,
    /// The migration's text.
    text: &'a str,
    /// The ranges of the text the operator copies into the declarations.
    copied: RefCell<Vec<Range<usize>>>,
    /// The object each name resolved so far names, by its span.
    ties: RefCell<Names>,
}

/// A type and a constructor of it, by id.
struct TypeCtor {
    ty: u64,
    ctor: u64,
}

impl<'a> Resolving<'a> {
    pub(super) fn new(model: &'a Model, module: &'a str) -> Resolving<'a> {
        Resolving {
            model,
            module,
            text: "",
            copied: RefCell::default(),
            ties: RefCell::default(),
        }
    }

    /// Returns the resolving of the operators of `run`.
    pub(super) fn of(model: &'a Model, run: &Run<'a>) -> Resolving<'a> {
        Resolving {
            model,
            module: run.module(),
            text: run.text(),
            copied: RefCell::default(),
            ties: RefCell::default(),
        }
    }

    /// Returns the object each name resolved names, by its span.
    pub(super) fn into_ties(self) -> Names {
        self.ties.into_inner()
    }

    /// Returns the ranges of the text the operator copies into the declarations.
    pub(super) fn take_copied(&self) -> Vec<Range<usize>> {
        self.copied.take()
    }

    /// Returns `span`, noting it as a range of the text the operator copies into the
    /// declarations.
    fn copy(&self, span: Span) -> Range<usize> {
        self.copied.borrow_mut().push(span.range());
        span.range()
    }

    fn tie(&self, span: Span, space: Space, id: u64) {
        self.ties.borrow_mut().tie(span, space, id);
    }

    /// Returns `id`, tying the name at `span` to it in `space`.
    fn tied(&self, span: Span, space: Space, id: u64) -> u64 {
        self.tie(span, space, id);
        id
    }

    pub(super) fn module_of(&self, q: &QName) -> String {
        q.module
            .as_ref()
            .map_or_else(|| self.module.to_string(), |m| m.text.clone())
    }

    pub(super) fn ty(&self, q: &QName) -> Res<u64> {
        let m = self.module_of(q);
        match self.model.type_named(&m, &q.name.text) {
            Some(t) => Ok(self.tied(q.name.span, Space::Shared, t)),
            None => {
                self.model.unheld(&m, Kind::Type, &q.name.text)?;
                self.no_type(q, &m)
            }
        }
    }

    /// Refuse a name of a type module `m` does not declare, as `q` writes it.
    fn no_type<T>(&self, q: &QName, m: &str) -> Res<T> {
        let name = &q.name.text;
        let shown = q
            .module
            .as_ref()
            .map_or(name.clone(), |_| format!("{m}::{name}"));
        let engine = match &q.module {
            Some(_) => TYPES.iter().any(|t| (t.0, t.1) == (m, name.as_str())),
            None => is_prelude_type(name) && !(name == PRINCIPAL && self.model.names_principal()),
        };
        refuse_at(
            q.span(),
            if engine {
                format!("type `{shown}` is the engine's, which no migration changes")
            } else {
                format!("module `{m}` declares no type `{name}`")
            },
        )
    }

    pub(super) fn relation(&self, q: &QName) -> Res<u64> {
        let m = self.module_of(q);
        match self.model.relation_named(&m, &q.name.text) {
            Some(r) => Ok(self.tied(q.name.span, Space::Shared, r)),
            None => {
                self.model.unheld(&m, Kind::Relation, &q.name.text)?;
                refuse_at(
                    q.span(),
                    format!("module `{m}` declares no relation `{}`", q.name.text),
                )
            }
        }
    }

    fn decl(&self, kind: Kind, q: &QName) -> Res<Item> {
        let m = self.module_of(q);
        match self.model.find(&m, kind, &q.name.text) {
            Some(item) => {
                if let Some(Obj { space, id }) = self.model.named_obj(item) {
                    self.tie(q.name.span, space, id);
                }
                Ok(item)
            }
            None if kind == Kind::Type => self.no_type(q, &m),
            None => refuse_at(
                q.span(),
                format!("module `{m}` declares no {} `{}`", kind.word(), q.name.text),
            ),
        }
    }

    pub(super) fn set(&self, name: &ast::Ident, rel: &QName) -> Res<u64> {
        let m = self.module_of(rel);
        if let Some(r) = self.model.relation_named(&m, &rel.name.text) {
            self.tie(rel.name.span, Space::Shared, r);
        }
        match self
            .model
            .find(&m, Kind::Set, &format!("{}.{}", rel.name.text, name.text))
        {
            Some(Item::Set(s)) => Ok(self.tied(name.span, Space::Set, s)),
            _ => {
                let set = format!("{}.{}", rel.name.text, name.text);
                self.model.unheld(&m, Kind::Set, &set)?;
                refuse_at(
                    name.span,
                    format!("`{}` declares no named set `{}`", rel.name.text, name.text),
                )
            }
        }
    }

    fn ctor(&self, path: &ast::CtorPath) -> Res<TypeCtor> {
        let t = self.ty(&path.ty)?;
        match self.model.ctor_named(t, &path.ctor.text) {
            Some(c) => Ok(TypeCtor {
                ty: t,
                ctor: self.tied(path.ctor.span, Space::Shared, c),
            }),
            None => refuse_at(
                path.ctor.span,
                format!(
                    "`{}` is not a constructor of `{}`",
                    path.ctor.text, path.ty.name.text
                ),
            ),
        }
    }

    /// Returns the part of a type a field path names.
    pub(super) fn part(&self, path: &ast::FieldPath) -> Res<RecordPart> {
        let t = self.ty(&path.ty)?;
        let ty = &self.model.types[&t];
        match (&ty.body, &path.ctor) {
            (TypeBody::New { .. }, _) => refuse(format!("newtype `{}` has no fields", ty.name)),
            (TypeBody::Record { ctor }, None) => Ok(RecordPart {
                ty: t,
                ctor: Some(*ctor),
            }),
            (TypeBody::Record { ctor }, Some(c)) if c.text == ty.name => Ok(RecordPart {
                ty: t,
                ctor: Some(self.tied(c.span, Space::Shared, *ctor)),
            }),
            (TypeBody::Ctors(_), None) => Ok(RecordPart { ty: t, ctor: None }),
            (TypeBody::Ctors(_), Some(c)) => match self.model.ctor_named(t, &c.text) {
                Some(k) => Ok(RecordPart {
                    ty: t,
                    ctor: Some(self.tied(c.span, Space::Shared, k)),
                }),
                None => refuse_at(
                    c.span,
                    format!("`{}` is not a constructor of `{}`", c.text, ty.name),
                ),
            },
            (TypeBody::Record { .. }, Some(c)) => refuse_at(
                c.span,
                format!("`{}` is not a constructor of `{}`", c.text, ty.name),
            ),
        }
    }

    fn field(&self, path: &ast::FieldPath) -> Res<u64> {
        let part = self.part(path)?;
        let RecordPart { ty: t, ctor: c } = part;
        let found = self
            .model
            .own_fields(t, c)
            .into_iter()
            .find(|f| self.model.fields[f].name == path.field.text);
        match found {
            Some(f) => Ok(self.tied(path.field.span, Space::Field, f)),
            None => refuse_at(
                path.field.span,
                format!(
                    "`{}` has no field `{}`",
                    self.model.shown_part(t, c),
                    path.field.text
                ),
            ),
        }
    }

    fn state_key(&self, t: &CtorTarget) -> Res<(StateKey, String)> {
        match t {
            CtorTarget::Relation(rr) => {
                let r = self.relation(&rr.relation)?;
                let malformed = "a lifecycle operator names one constructor: `r.C` or `T.C`";
                let Some(CtorSel::One(c)) = &rr.sel else {
                    return refuse_at(rr.span, malformed);
                };
                let found = self.model.row_ctor(r, &c.text)?;
                let Some(k) = found else {
                    let mut sets = self.model.sets_of(r).into_iter();
                    if sets.any(|s| self.model.sets[&s].name == c.text) {
                        return refuse_at(rr.span, malformed);
                    }
                    let why = format!(
                        "the rows of `{}` have no constructor `{}`",
                        self.model.relations[&r].name, c.text
                    );
                    return refuse_at(c.span, why);
                };
                self.tie(c.span, Space::Shared, k);
                Ok((
                    StateKey::Relation(r, k),
                    format!("{}.{}", self.model.relations[&r].name, c.text),
                ))
            }
            CtorTarget::Type(p) => {
                let TypeCtor { ty: t, ctor: c } = self.ctor(p)?;
                Ok((
                    StateKey::Value(c),
                    format!("{}.{}", self.model.types[&t].name, p.ctor.text),
                ))
            }
        }
    }

    /// Returns the type and constructor a field path names and the field of them it names.
    fn field_at(&self, path: &ast::FieldPath) -> Res<(RecordPart, u64)> {
        let part = self.part(path)?;
        let RecordPart { ty: t, ctor: c } = part;
        match self.model.field_of(t, c, &path.field.text) {
            Some(f) => Ok((part, self.tied(path.field.span, Space::Field, f))),
            None => refuse_at(
                path.field.span,
                format!(
                    "`{}` has no field `{}`",
                    self.model.shown_part(t, c),
                    path.field.text
                ),
            ),
        }
    }

    /// Returns the text of the migration at `span` as a term.
    fn written(&self, span: Span) -> Term {
        Term::verbatim(&self.text[span.range()], Some(self.copy(span).start))
    }

    /// Returns the rule `target` names.
    fn rule(&self, target: &ast::RuleTarget) -> Res<RuleOf> {
        let declared = |kind: Kind, q: &QName| {
            let held = self.model.named_obj(self.decl(kind, q)?);
            held.map_or_else(
                || broken("a declared rule has no id"),
                |o| Ok(RuleOf::Object(o)),
            )
        };
        match target {
            ast::RuleTarget::Constraint(q) => declared(Kind::Constraint, q),
            ast::RuleTarget::Check(q) => declared(Kind::Check, q),
            ast::RuleTarget::Unique(fields, on) => Ok(RuleOf::Unique {
                relation: self.relation(&on.relation)?,
                fields: fields.clone(),
                on: on.clone(),
            }),
            ast::RuleTarget::Domain(q) => {
                let t = self.ty(q)?;
                match &self.model.types[&t].body {
                    TypeBody::New {
                        domain: Some(_), ..
                    } => Ok(RuleOf::Object(Space::Shared.obj(t))),
                    _ => refuse_at(q.span(), format!("type `{}` has no domain", q.name.text)),
                }
            }
        }
    }

    /// Returns `op` with the names it writes resolved, or why it does not apply.
    pub(super) fn op(&self, op: &OperatorKind) -> Res<Op> {
        let add = |kind: Kind, name: &str, span: Span| {
            Ok(Op::Add {
                kind,
                name: name.to_string(),
                span,
                decl: self.written(span),
            })
        };
        match op {
            OperatorKind::AddModule(m) => Ok(Op::AddModule(m.clone())),
            OperatorKind::DropModule(m) => Ok(Op::DropModule(m.clone())),
            OperatorKind::AddType(t) => add(Kind::Type, &t.name.text, t.span),
            OperatorKind::AddRelation(r) => {
                if r.name.module.is_some() {
                    return refuse_at(
                        r.name.span(),
                        "a relation name is qualified only in the engine's own declarations",
                    );
                }
                add(Kind::Relation, &r.name.name.text, r.span)
            }
            OperatorKind::AddSet(s) => add(
                Kind::Set,
                &format!("{}.{}", s.relation.text, s.name.text),
                s.span,
            ),
            OperatorKind::DefineFn(f) => add(Kind::Fn, &f.name.text, f.span),
            OperatorKind::DefineAggregate(a) => add(Kind::Aggregate, &a.name.text, a.span),
            OperatorKind::AddConstraint(c) => add(Kind::Constraint, &c.name.text, c.span),
            OperatorKind::AddCheck(c) => add(Kind::Check, &c.name.text, c.span),
            OperatorKind::Store(s) => match s.function() {
                Ok(f) => add(Kind::Store, &f.text, s.span),
                Err(why) => refuse_at(s.operand_span(), why),
            },
            OperatorKind::RedefineFn(f) => {
                match self.model.find(self.module, Kind::Fn, &f.name.text) {
                    Some(Item::Fn(function)) => Ok(Op::RedefineFn {
                        function,
                        rest: Term::verbatim(
                            &self.text[f.name.span.end as usize..f.span.end as usize],
                            Some(f.name.span.end as usize),
                        ),
                        from: self.copy(f.span),
                        name: f.name.span.range(),
                    }),
                    _ => {
                        self.model.unheld(self.module, Kind::Fn, &f.name.text)?;
                        refuse_at(
                            f.name.span,
                            format!("module `{}` declares no fn `{}`", self.module, f.name.text),
                        )
                    }
                }
            }
            OperatorKind::DropType(q) => Ok(Op::Drop(self.decl(Kind::Type, q)?)),
            OperatorKind::DropRelation(q) => Ok(Op::Drop(self.decl(Kind::Relation, q)?)),
            OperatorKind::DropFn(q) => Ok(Op::Drop(self.decl(Kind::Fn, q)?)),
            OperatorKind::DropAggregate(q) => Ok(Op::Drop(self.decl(Kind::Aggregate, q)?)),
            OperatorKind::DropConstraint(q) => Ok(Op::Drop(self.decl(Kind::Constraint, q)?)),
            OperatorKind::DropCheck(q) => Ok(Op::Drop(self.decl(Kind::Check, q)?)),
            OperatorKind::Unstore(q) => match ast::stored_function("unstore", q) {
                Ok(_) => Ok(Op::Drop(self.decl(Kind::Store, q)?)),
                Err(why) => refuse_at(q.span(), why),
            },
            OperatorKind::DropSet(s, r) => Ok(Op::Drop(Item::Set(self.set(s, r)?))),
            OperatorKind::RenameType(q, to) => rename(Space::Shared.obj(self.ty(q)?), to),
            OperatorKind::RenameRelation(q, to) => rename(Space::Shared.obj(self.relation(q)?), to),
            OperatorKind::RenameSet(s, r, to) => rename(Space::Set.obj(self.set(s, r)?), to),
            OperatorKind::Ctor(op) => self.ctor_op(op),
            OperatorKind::Field(op) => self.field_op(op),
            OperatorKind::AddUnique(fields, on) => self.add_index(IndexKind::Unique, fields, on),
            OperatorKind::AddIndex {
                interval,
                fields,
                on,
            } => self.add_index(index_kind(*interval), fields, on),
            OperatorKind::Mark(marking, target) => Ok(Op::Mark {
                marking: *marking,
                of: self.rule(target)?,
            }),
            OperatorKind::DropUnique(fields, on) => Ok(Op::DropIndex {
                kind: IndexKind::Unique,
                relation: self.relation(&on.relation)?,
                fields: fields.clone(),
                on: on.clone(),
            }),
            OperatorKind::DropIndex {
                interval,
                fields,
                on,
            } => Ok(Op::DropIndex {
                kind: index_kind(*interval),
                relation: self.relation(&on.relation)?,
                fields: fields.clone(),
                on: on.clone(),
            }),
            OperatorKind::Rekey {
                relation,
                key,
                carry,
            } => Ok(Op::Rekey {
                relation: self.relation(relation)?,
                key: key.clone(),
                carry: carry.clone(),
            }),
            OperatorKind::Grant(g) => Ok(Op::Grant(g.clone())),
            OperatorKind::Revoke(r) => Ok(Op::Revoke(r.clone())),
            OperatorKind::Script(w) => Ok(Op::Script(w.clone())),
            OperatorKind::Install {
                name,
                version,
                from,
            } => Ok(Op::Install {
                name: name.clone(),
                version: version.clone(),
                from: from.clone(),
            }),
            OperatorKind::Uninstall(m) => Ok(Op::Uninstall(m.clone())),
            OperatorKind::AdoptTzdb { release, from } => Ok(Op::AdoptTzdb {
                release: release.clone(),
                from: from.clone(),
            }),
            OperatorKind::Revert { migration, fills } => Ok(Op::Revert {
                migration: migration.clone(),
                fills: fills.clone(),
            }),
        }
    }

    fn ctor_op(&self, op: &CtorOperator) -> Res<Op> {
        match op {
            CtorOperator::Rename(p, to) => {
                let TypeCtor { ty: t, ctor: c } = self.ctor(p)?;
                if let TypeBody::Record { .. } = self.model.types[&t].body {
                    return refuse_at(
                        p.ctor.span,
                        format!(
                            "`{}` is a record, whose one constructor takes its name",
                            p.ty.name.text
                        ),
                    );
                }
                rename(Space::Shared.obj(c), to)
            }
            CtorOperator::Enable(t) => self.stage(t, "enable", Stage::Enabled),
            CtorOperator::Disable(t) => self.stage(t, "disable", Stage::Declared),
            CtorOperator::Deprecate(t) => self.stage(t, "deprecate", Stage::Deprecated),
            CtorOperator::Add {
                path,
                record,
                place,
                joins,
                arms,
            } => Ok(Op::Ctor(CtorOp::Add {
                ty: self.ty(&path.ty)?,
                path: path.clone(),
                record: record.clone(),
                place: place.clone(),
                joins: joins.clone(),
                arms: arms.clone(),
            })),
            CtorOperator::Remove(path) => {
                let t = self.ty(&path.ty)?;
                match self.model.ctor_named(t, &path.ctor.text) {
                    Some(ctor) => Ok(Op::Ctor(CtorOp::Remove { ty: t, ctor })),
                    None => refuse(format!(
                        "`{}` is not a constructor of `{}`",
                        path.ctor.text, self.model.types[&t].name
                    )),
                }
            }
            CtorOperator::Split {
                path,
                into,
                arms,
                clauses,
            } => {
                let TypeCtor { ty, ctor } = self.ctor(path)?;
                Ok(Op::Ctor(CtorOp::Split {
                    ty,
                    ctor,
                    into: into.clone(),
                    arms: arms.clone(),
                    clauses: clauses.clone(),
                }))
            }
            CtorOperator::Merge {
                ty,
                sel,
                into,
                arms,
                clauses,
            } => Ok(Op::Ctor(CtorOp::Merge {
                ty: self.ty(ty)?,
                sel: sel.clone(),
                into: into.clone(),
                arms: arms.clone(),
                clauses: clauses.clone(),
            })),
            CtorOperator::Nest {
                ty,
                sel,
                into,
                clauses,
            } => Ok(Op::Ctor(CtorOp::Nest {
                ty: self.ty(ty)?,
                sel: sel.clone(),
                into: into.clone(),
                clauses: clauses.clone(),
            })),
            CtorOperator::Unnest(path, clauses) => {
                let t = self.ty(&path.ty)?;
                match self.model.ctor_named(t, &path.ctor.text) {
                    Some(ctor) => Ok(Op::Ctor(CtorOp::Unnest {
                        ty: t,
                        ctor,
                        path: path.clone(),
                        clauses: clauses.clone(),
                    })),
                    None => refuse(format!(
                        "`{}` is not a constructor of `{}`",
                        path.ctor.text, self.model.types[&t].name
                    )),
                }
            }
        }
    }

    fn field_op(&self, op: &FieldOperator) -> Res<Op> {
        match op {
            FieldOperator::Rename(p, to) => rename(Space::Field.obj(self.field(p)?), to),
            FieldOperator::Add {
                path,
                ty,
                on_delete,
                decl,
                fill,
            } => Ok(Op::Field(FieldOp::Add {
                part: self.part(path)?,
                name: path.field.clone(),
                ty: Term::verbatim(&self.text[ty.span.range()], Some(ty.span.start as usize)),
                action: on_delete.as_ref().map(|_| {
                    let span = action_span(self.text, ty.span, *decl);
                    Term::verbatim(&self.text[span.range()], Some(span.start as usize))
                }),
                fill: fill.clone(),
                from: self.copy(*decl),
            })),
            FieldOperator::Drop(path) => Ok(Op::Field(FieldOp::Drop(self.field_at(path)?.1))),
            FieldOperator::Alter { path, span, .. } => {
                let (part, field) = self.field_at(path)?;
                Ok(Op::Field(FieldOp::Alter {
                    field,
                    part,
                    name: path.field.text.clone(),
                    action: self.written(*span),
                }))
            }
            FieldOperator::AddDefault {
                relation,
                ctor,
                field,
                value,
            } => Ok(Op::Field(FieldOp::AddDefault {
                relation: self.relation(relation)?,
                ctor: ctor.clone(),
                field: field.clone(),
                value: match value {
                    ast::DefaultValue::Generate(g) => Term::text(&format!("generate {}", g.text)),
                    ast::DefaultValue::Expr(e) => self.written(e.span),
                },
            })),
            FieldOperator::DropDefault {
                relation,
                ctor,
                field,
            } => Ok(Op::Field(FieldOp::DropDefault {
                relation: self.relation(relation)?,
                ctor: ctor.clone(),
                field: field.clone(),
            })),
            FieldOperator::AddComputed {
                relation,
                field,
                ty,
                expr,
            } => Ok(Op::Field(FieldOp::AddComputed {
                relation: self.relation(relation)?,
                field: field.clone(),
                ty: self.written(ty.span),
                expr: self.written(expr.span),
            })),
            FieldOperator::RedefineComputed {
                relation,
                field,
                ty,
                expr,
            } => Ok(Op::Field(FieldOp::RedefineComputed {
                relation: self.relation(relation)?,
                field: field.clone(),
                ty: self.written(ty.span),
                expr: self.written(expr.span),
            })),
            FieldOperator::DropComputed(relation, field) => Ok(Op::Field(FieldOp::DropComputed {
                relation: self.relation(relation)?,
                field: field.clone(),
            })),
            FieldOperator::Move {
                path,
                to,
                sel,
                fill,
            } => {
                self.ty(&path.ty)?;
                if to.name.text != path.ty.name.text
                    || self.module_of(to) != self.module_of(&path.ty)
                {
                    return refuse_at(to.span(), "a field moves within its own type");
                }
                let (part, field) = self.field_at(path)?;
                Ok(Op::Field(FieldOp::Move {
                    field,
                    part,
                    path: path.clone(),
                    sel: sel.clone(),
                    fill: fill.clone(),
                }))
            }
        }
    }

    fn stage(&self, t: &CtorTarget, verb: &'static str, to: Stage) -> Res<Op> {
        let (key, shown) = self.state_key(t)?;
        Ok(Op::Ctor(CtorOp::Stage {
            key,
            to,
            verb,
            shown,
        }))
    }

    fn add_index(&self, kind: IndexKind, fields: &[Expr], on: &ast::RelationRef) -> Res<Op> {
        let relation = self.relation(&on.relation)?;
        let (Some(first), Some(last)) = (fields.first(), fields.last()) else {
            return broken("an index of no field");
        };
        Ok(Op::AddIndex {
            kind,
            relation,
            elems: self.written(first.span.to(last.span)),
            on: on.clone(),
        })
    }
}

impl Model {
    /// Returns the object a declaration names, for a name that names it.
    pub(super) fn named_obj(&self, item: Item) -> Option<Obj> {
        match item {
            Item::Type(x) | Item::Relation(x) => Some(Space::Shared.obj(x)),
            Item::Set(x) => Some(Space::Set.obj(x)),
            Item::Fn(x) | Item::Aggregate(x) => Some(Space::Function.obj(x)),
            Item::Constraint(x) | Item::Check(x) => Some(Space::Constraint.obj(x)),
            Item::Store(v) => self.stores[&v].function().map(|f| Space::Function.obj(f)),
            Item::Held(..) => None,
        }
    }
}

fn rename(obj: Obj, to: &ast::Ident) -> Res<Op> {
    Ok(Op::Rename {
        obj,
        to: to.clone(),
    })
}

impl Resolving<'_> {
    fn found(&self, span: Span, obj: Option<Obj>) -> Option<u64> {
        let Obj { space, id } = obj?;
        Some(self.tied(span, space, id))
    }

    fn found_ty(&self, q: &QName) -> Option<u64> {
        let t = self.model.type_named(&self.module_of(q), &q.name.text);
        self.found(q.name.span, t.map(|t| Space::Shared.obj(t)))
    }

    fn found_relation(&self, q: &QName) -> Option<u64> {
        let r = self.model.relation_named(&self.module_of(q), &q.name.text);
        self.found(q.name.span, r.map(|r| Space::Shared.obj(r)))
    }

    fn found_ctor(&self, ty: Option<u64>, c: &ast::Ident) -> Option<u64> {
        let k = self.model.ctor_named(ty?, &c.text);
        self.found(c.span, k.map(|k| Space::Shared.obj(k)))
    }

    /// Ties each of `names`, a constructor of type `ty` or a named set of relation variable `rel`.
    fn found_sel(&self, rel: Option<u64>, ty: Option<u64>, names: &[ast::Ident]) {
        for n in names {
            if self.found_ctor(ty, n).is_some() {
                continue;
            }
            let set = rel.and_then(|r| {
                self.model
                    .sets_of(r)
                    .into_iter()
                    .find(|s| self.model.sets[s].name == n.text)
            });
            self.found(n.span, set.map(|s| Space::Set.obj(s)));
        }
    }

    fn found_relation_ref(&self, r: &ast::RelationRef) {
        let rel = self.found_relation(&r.relation);
        let ty = rel.and_then(|r| self.model.relation_type(r));
        if let Some(sel) = &r.sel {
            self.found_sel(rel, ty, sel.idents());
        }
    }

    /// Ties field `f` of constructor `ctor` of type `ty`, else of its header, else of the
    /// constructor a record type names after itself.
    fn found_field(&self, ty: Option<u64>, ctor: Option<u64>, f: &ast::Ident) {
        let Some(t) = ty else { return };
        let field = match ctor {
            Some(c) => self.model.field_of(t, Some(c), &f.text),
            None => self.model.field_of(t, None, &f.text).or_else(|| {
                let record = self.model.ctor_named(t, &self.model.types[&t].name)?;
                self.model.field_of(t, Some(record), &f.text)
            }),
        };
        self.found(f.span, field.map(|x| Space::Field.obj(x)));
    }

    fn found_path(&self, p: &ast::FieldPath) {
        let ty = self.found_ty(&p.ty);
        let ctor = p.ctor.as_ref().and_then(|c| self.found_ctor(ty, c));
        self.found_field(ty, ctor, &p.field);
    }

    /// Ties field `f` of the rows of relation variable `q`, of constructor `ctor` when named.
    fn found_row_field(&self, q: &QName, ctor: Option<&ast::Ident>, f: &ast::Ident) {
        let ty = self
            .model
            .relation_named(&self.module_of(q), &q.name.text)
            .and_then(|r| self.model.relation_type(r));
        let ctor = ctor.and_then(|c| self.found_ctor(ty, c));
        self.found_field(ty, ctor, f);
    }

    fn found_computed(&self, rel: Option<u64>, f: &ast::Ident) {
        let id = rel.and_then(|r| {
            self.model.relations[&r]
                .clauses
                .iter()
                .find_map(|c| match c {
                    ClauseM::Computed { id, name, .. } if *name == f.text => *id,
                    _ => None,
                })
        });
        self.found(f.span, id.map(|x| Space::Computed.obj(x)));
    }

    fn found_decl(&self, q: &QName, kinds: &[Kind]) {
        let m = self.module_of(q);
        let item = kinds
            .iter()
            .find_map(|&k| self.model.find(&m, k, &q.name.text));
        self.found(q.name.span, item.and_then(|i| self.model.named_obj(i)));
    }

    fn found_arm_targets<'x>(&self, arms: impl IntoIterator<Item = &'x ast::ArmClause>) {
        for a in arms {
            if let Some(f) = &a.field {
                let rel = self.found_relation(&a.target);
                self.found_computed(rel, f);
            } else {
                self.found_decl(&a.target, &[Kind::Fn, Kind::Constraint, Kind::Check]);
            }
        }
    }

    /// Tie each name of `op` that names an object of the model and that resolving it leaves
    /// untied. Refuse nothing.
    pub(super) fn tie_rest(&self, op: &OperatorKind) {
        match op {
            OperatorKind::Ctor(CtorOperator::Add {
                path, place, joins, ..
            }) => {
                let ty = self.found_ty(&path.ty);
                if let Some(CtorPlace::Before(c) | CtorPlace::After(c)) = place {
                    self.found_ctor(ty, c);
                }
                for j in joins {
                    self.found_relation_ref(j);
                }
                self.found_arm_targets(op.arm_clauses());
            }
            OperatorKind::Ctor(CtorOperator::Remove(p) | CtorOperator::Unnest(p, _)) => {
                let ty = self.found_ty(&p.ty);
                self.found_ctor(ty, &p.ctor);
                self.found_arm_targets(op.arm_clauses());
            }
            OperatorKind::Ctor(CtorOperator::Split { .. }) => {
                self.found_arm_targets(op.arm_clauses());
            }
            OperatorKind::Ctor(
                CtorOperator::Merge { ty, sel, .. } | CtorOperator::Nest { ty, sel, .. },
            ) => {
                let t = self.found_ty(ty);
                self.found_sel(None, t, sel.idents());
                self.found_arm_targets(op.arm_clauses());
            }
            OperatorKind::Field(FieldOperator::Move { to, sel, .. }) => {
                let ty = self.found_ty(to);
                if let Some(sel) = sel {
                    self.found_sel(None, ty, sel.idents());
                }
            }
            OperatorKind::AddUnique(_, on)
            | OperatorKind::DropUnique(_, on)
            | OperatorKind::Mark(_, ast::RuleTarget::Unique(_, on))
            | OperatorKind::AddIndex { on, .. }
            | OperatorKind::DropIndex { on, .. } => self.found_relation_ref(on),
            OperatorKind::Rekey {
                relation,
                key,
                carry,
            } => {
                for k in key {
                    self.found_row_field(relation, None, k);
                }
                for p in carry {
                    self.found_path(p);
                }
            }
            OperatorKind::Field(
                FieldOperator::AddDefault {
                    relation,
                    ctor,
                    field,
                    ..
                }
                | FieldOperator::DropDefault {
                    relation,
                    ctor,
                    field,
                },
            ) => self.found_row_field(relation, ctor.as_ref(), field),
            OperatorKind::RedefineFn(f) => {
                let q = QName {
                    module: None,
                    name: f.name.clone(),
                };
                self.found_decl(&q, &[Kind::Fn]);
            }
            OperatorKind::Field(
                FieldOperator::RedefineComputed {
                    relation, field, ..
                }
                | FieldOperator::DropComputed(relation, field),
            ) => {
                let rel = self.found_relation(relation);
                self.found_computed(rel, field);
            }
            OperatorKind::Ctor(
                CtorOperator::Enable(CtorTarget::Relation(r))
                | CtorOperator::Disable(CtorTarget::Relation(r))
                | CtorOperator::Deprecate(CtorTarget::Relation(r)),
            ) => self.found_relation_ref(r),
            OperatorKind::Revert { fills, .. } => {
                for (p, _) in fills {
                    self.found_path(p);
                }
            }
            OperatorKind::AddModule(_)
            | OperatorKind::DropModule(_)
            | OperatorKind::AddType(_)
            | OperatorKind::DropType(_)
            | OperatorKind::RenameType(..)
            | OperatorKind::AddRelation(_)
            | OperatorKind::DropRelation(_)
            | OperatorKind::RenameRelation(..)
            | OperatorKind::AddSet(_)
            | OperatorKind::DropSet(..)
            | OperatorKind::RenameSet(..)
            | OperatorKind::Ctor(
                CtorOperator::Rename(..)
                | CtorOperator::Enable(CtorTarget::Type(_))
                | CtorOperator::Disable(CtorTarget::Type(_))
                | CtorOperator::Deprecate(CtorTarget::Type(_)),
            )
            | OperatorKind::Field(
                FieldOperator::Add { .. }
                | FieldOperator::Alter { .. }
                | FieldOperator::Drop(_)
                | FieldOperator::Rename(..)
                | FieldOperator::AddComputed { .. },
            )
            | OperatorKind::DefineFn(_)
            | OperatorKind::DropFn(_)
            | OperatorKind::AddConstraint(_)
            | OperatorKind::DropConstraint(_)
            | OperatorKind::AddCheck(_)
            | OperatorKind::DropCheck(_)
            | OperatorKind::Mark(..)
            | OperatorKind::Store(_)
            | OperatorKind::Unstore(_)
            | OperatorKind::DefineAggregate(_)
            | OperatorKind::DropAggregate(_)
            | OperatorKind::Script(_)
            | OperatorKind::Install { .. }
            | OperatorKind::Uninstall(_)
            | OperatorKind::AdoptTzdb { .. }
            | OperatorKind::Grant(_)
            | OperatorKind::Revoke(_) => {}
        }
    }

    /// Tie the name of the field an `add field` or `add computed` declares, this model being the
    /// one after it.
    pub(super) fn tie_declared(&self, op: &OperatorKind) {
        match op {
            OperatorKind::Field(FieldOperator::Add { path, .. }) => self.found_path(path),
            OperatorKind::Field(FieldOperator::AddComputed {
                relation, field, ..
            }) => {
                let rel = self.found_relation(relation);
                self.found_computed(rel, field);
            }
            OperatorKind::AddModule(_)
            | OperatorKind::DropModule(_)
            | OperatorKind::AddType(_)
            | OperatorKind::DropType(_)
            | OperatorKind::RenameType(..)
            | OperatorKind::AddRelation(_)
            | OperatorKind::DropRelation(_)
            | OperatorKind::RenameRelation(..)
            | OperatorKind::AddSet(_)
            | OperatorKind::DropSet(..)
            | OperatorKind::RenameSet(..)
            | OperatorKind::Ctor(
                CtorOperator::Add { .. }
                | CtorOperator::Remove(_)
                | CtorOperator::Rename(..)
                | CtorOperator::Split { .. }
                | CtorOperator::Merge { .. }
                | CtorOperator::Nest { .. }
                | CtorOperator::Unnest(..)
                | CtorOperator::Enable(_)
                | CtorOperator::Disable(_)
                | CtorOperator::Deprecate(_),
            )
            | OperatorKind::Field(
                FieldOperator::Alter { .. }
                | FieldOperator::Drop(_)
                | FieldOperator::Rename(..)
                | FieldOperator::Move { .. }
                | FieldOperator::AddDefault { .. }
                | FieldOperator::DropDefault { .. }
                | FieldOperator::RedefineComputed { .. }
                | FieldOperator::DropComputed(..),
            )
            | OperatorKind::AddUnique(..)
            | OperatorKind::DropUnique(..)
            | OperatorKind::AddIndex { .. }
            | OperatorKind::DropIndex { .. }
            | OperatorKind::Rekey { .. }
            | OperatorKind::DefineFn(_)
            | OperatorKind::RedefineFn(_)
            | OperatorKind::DropFn(_)
            | OperatorKind::AddConstraint(_)
            | OperatorKind::DropConstraint(_)
            | OperatorKind::AddCheck(_)
            | OperatorKind::DropCheck(_)
            | OperatorKind::Mark(..)
            | OperatorKind::Store(_)
            | OperatorKind::Unstore(_)
            | OperatorKind::DefineAggregate(_)
            | OperatorKind::DropAggregate(_)
            | OperatorKind::Revert { .. }
            | OperatorKind::Script(_)
            | OperatorKind::Install { .. }
            | OperatorKind::Uninstall(_)
            | OperatorKind::AdoptTzdb { .. }
            | OperatorKind::Grant(_)
            | OperatorKind::Revoke(_) => {}
        }
    }
}

fn index_kind(interval: bool) -> IndexKind {
    if interval {
        IndexKind::Interval
    } else {
        IndexKind::Plain
    }
}

/// Returns the span of a field's delete action, after its type at `ty` within its declaration
/// `decl` of `text`.
fn action_span(text: &str, ty: Span, decl: Span) -> Span {
    let from = ty.end as usize;
    let toks: Vec<_> = lex(&text[from..decl.end as usize])
        .0
        .into_iter()
        .filter(|t| t.tok != Tok::Eof)
        .collect();
    let start = toks
        .get(2)
        .map_or(decl.end as usize, |t| from + t.span.start as usize);
    Span::new(start, decl.end as usize)
}

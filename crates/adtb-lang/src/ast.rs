//! Define the syntax tree of schemas, queries and writes.

use crate::calendar::MICROS_PER_DAY;
use crate::span::Span;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ident {
    pub text: String,
    pub span: Span,
}

/// A name with an optional module qualifier: `auth::identities`, `User`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QName {
    pub module: Option<Ident>,
    pub name: Ident,
}

impl QName {
    pub fn span(&self) -> Span {
        match &self.module {
            Some(m) => m.span.to(self.name.span),
            None => self.name.span,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CtorSel {
    One(Ident),
    Many(Vec<Ident>),
}

impl CtorSel {
    /// Returns the names the selection lists.
    pub fn idents(&self) -> &[Ident] {
        match self {
            CtorSel::One(c) => std::slice::from_ref(c),
            CtorSel::Many(cs) => cs,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelationRef {
    pub relation: QName,
    pub sel: Option<CtorSel>,
    pub span: Span,
}

/// `Type.Ctor`, with an optional module qualifier on the type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CtorPath {
    pub ty: QName,
    pub ctor: Ident,
}

/// A version written `12 (c41e...)`. `hash` is `None` where an example elides it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub number: u64,
    pub hash: Option<String>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleName {
    pub family: String,
    pub version: String,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Type {
    pub kind: TypeKind,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeKind {
    Named {
        name: QName,
        sel: Option<CtorSel>,
        args: Vec<TypeArg>,
    },
    Var(Ident),
    /// `Key r`, with the span of the word `Key`.
    Key(Span, RelationRef),
    Unit,
    Record(Vec<FieldType>),
    Sum(Vec<AnonCtor>),
    Fn(Box<Type>, Box<Type>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeArg {
    Type(Type),
    Int(u64, Span),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnonCtor {
    pub name: Ident,
    pub record: Option<Vec<FieldType>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldType {
    pub name: Ident,
    pub ty: Type,
    pub on_delete: Option<FieldAction>,
}

/// A field's delete action, with the span of its text after `on delete`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldAction {
    pub action: RefAction,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefAction {
    Restrict,
    Cascade,
    Clear,
    Retag(Ident, Option<RecordExpr>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
    Key,
    Try,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Union,
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Concat,
    Mul,
    Div,
    Rem,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lit {
    Int(String),
    Decimal(String),
    Float(String),
    Text(String),
    Duration { amount: u64, unit: String },
    Bool(bool),
}

/// Returns the microseconds one `unit` of a duration literal stands for, `None` for a word that
/// is no duration unit.
pub fn duration_unit(unit: &str) -> Option<i64> {
    match unit {
        "us" => Some(1),
        "ms" => Some(1_000),
        "s" => Some(1_000_000),
        "min" => Some(60_000_000),
        "h" => Some(3_600_000_000),
        "d" => Some(MICROS_PER_DAY),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExprKind {
    Lit(Lit),
    Name(QName),
    Call {
        callee: QName,
        args: CallArgs,
        pins: Option<Version>,
    },
    TypeCall {
        ty: Type,
        func: Ident,
        args: CallArgs,
    },
    Ctor {
        path: QName,
        ctor: Option<Ident>,
        record: Option<RecordExpr>,
    },
    Record(RecordExpr),
    Set(Vec<Expr>),
    Unit,
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Field(Box<Expr>, Ident),
    Select(Box<Expr>, CtorSel),
    Backlink(Box<Expr>, RelationRef, Ident),
    KeyCall(Box<Expr>, KeyArgs),
    Comprehension(Box<Comprehension>),
    Match(Option<Box<Expr>>, Vec<Arm>),
    Fix(Vec<(Ident, Expr)>, Box<Expr>),
    Lambda(LambdaParams, Box<Expr>),
    Exists(Vec<Generator>, Option<Box<Expr>>),
    Top {
        count: Box<Expr>,
        keys: Vec<OrderKey>,
        body: Box<Comprehension>,
    },
    If(Box<Expr>, Box<Expr>, Box<Expr>),
    At {
        instant: bool,
        point: Box<Expr>,
        pins: Option<Version>,
        body: Box<Expr>,
    },
    Reject(Box<Expr>),
    Write(Box<Write>),
    /// `{..}` or `...` where an example leaves something out.
    Elided,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallArgs {
    List(Vec<Expr>),
    Aggregate {
        expr: Box<Expr>,
        generators: Vec<Generator>,
        filter: Option<Box<Expr>>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyArgs {
    Value(Box<Expr>),
    Named(Vec<(Ident, Expr)>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordExpr {
    Fields(Vec<(Ident, Expr)>, Span),
    With(Box<Expr>, Vec<(Ident, Expr)>, Span),
    Elided(Span),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LambdaParams {
    One(Ident),
    List(Vec<Param>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Param {
    pub name: Ident,
    pub ty: Type,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Generator {
    pub binder: Ident,
    pub source: Expr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Clause {
    From(Vec<Generator>),
    Where(Expr),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub value: Expr,
    pub by: Expr,
    pub into: Ident,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Comprehension {
    pub clauses: Vec<Clause>,
    pub group: Option<(Group, Vec<Clause>)>,
    pub select: Expr,
    pub order: Option<OrderClause>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderKey {
    pub expr: Expr,
    pub desc: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderClause {
    pub keys: Vec<OrderKey>,
    pub take: Option<Expr>,
    pub after: Option<Expr>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Arm {
    pub patterns: Vec<Pattern>,
    pub guard: Option<Expr>,
    pub body: Expr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pattern {
    pub kind: PatternKind,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatternKind {
    Wildcard,
    Bind(Ident),
    Ctor {
        path: QName,
        ctor: Option<Ident>,
        payload: Option<Payload>,
    },
    Lit {
        neg: bool,
        lit: Lit,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Payload {
    Wildcard,
    Bind(Ident),
    Record(Vec<FieldPat>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldPat {
    pub field: Ident,
    pub pattern: Option<Pattern>,
}

/// What a field's subpattern in a record pattern does with the field.
#[derive(Clone, Copy, Debug)]
pub enum FieldUse<'a> {
    /// A pun or a variable, bound to the field whole.
    Binds(&'a Ident),
    /// A pattern matching exactly one value.
    Fixes(&'a Pattern),
    /// Any other pattern.
    Constrains,
    /// `_`, matching every value and binding nothing.
    Ignores,
}

impl FieldPat {
    pub fn usage(&self) -> FieldUse<'_> {
        match &self.pattern {
            None => FieldUse::Binds(&self.field),
            Some(Pattern {
                kind: PatternKind::Bind(x),
                ..
            }) => FieldUse::Binds(x),
            Some(Pattern {
                kind: PatternKind::Wildcard,
                ..
            }) => FieldUse::Ignores,
            Some(
                p @ Pattern {
                    kind: PatternKind::Lit { .. } | PatternKind::Ctor { payload: None, .. },
                    ..
                },
            ) => FieldUse::Fixes(p),
            Some(
                p @ Pattern {
                    kind:
                        PatternKind::Ctor {
                            payload: Some(Payload::Record(fs)),
                            ..
                        },
                    ..
                },
            ) if fs.iter().all(|f| matches!(f.usage(), FieldUse::Fixes(_))) => FieldUse::Fixes(p),
            Some(_) => FieldUse::Constrains,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Write {
    pub kind: WriteKind,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(
    clippy::large_enum_variant,
    reason = "every variant is common; goes if `Expr` itself is a pointer"
)]
pub enum WriteKind {
    Insert {
        target: RelationRef,
        from: bool,
        source: Expr,
        upsert: Option<Upsert>,
        rejects: Option<QName>,
    },
    Update {
        binder: Ident,
        source: Option<Expr>,
        filter: Option<Expr>,
        value: Expr,
    },
    Delete {
        binder: Ident,
        source: Option<Expr>,
        filter: Option<Expr>,
    },
    Fail(Expr),
    Skip,
    Seq(Vec<Write>),
    If(Expr, Box<Write>, Box<Write>),
    Match(Expr, Vec<WriteArm>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteArm {
    pub patterns: Vec<Pattern>,
    pub guard: Option<Expr>,
    pub body: Write,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConflictTarget {
    Key,
    Fields(Vec<Expr>, Option<CtorScope>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upsert {
    pub on: ConflictTarget,
    pub otherwise: Box<Write>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TxnOption {
    Retry(u64),
    ReadOnly { deferrable: bool },
    Durability { quorum: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransactBlock {
    pub options: Vec<TxnOption>,
    pub items: Vec<BlockItem>,
    pub ret: Option<Expr>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockItem {
    Let(Ident, LetValue),
    Write(Box<Write>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LetValue {
    Expr(Box<Expr>),
    Write(Box<Write>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CtorScope {
    One(Ident),
    Many(Vec<Ident>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeDecl {
    pub name: Ident,
    pub params: Vec<Ident>,
    pub ordered: bool,
    pub header: Option<Vec<FieldType>>,
    pub body: TypeBody,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeBody {
    New(Type, Option<Box<Expr>>),
    Record(Vec<FieldType>),
    Ctors(Vec<CtorDef>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CtorDef {
    pub name: Ident,
    pub record: Option<Vec<FieldType>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelationDecl {
    pub name: QName,
    pub ty: Type,
    pub clauses: Clauses,
    pub span: Span,
}

/// The clauses of a relation declaration, each with its span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clauses {
    clauses: Vec<RelationClause>,
    spans: Vec<Span>,
}

impl Clauses {
    pub fn new(written: Vec<(RelationClause, Span)>) -> Clauses {
        let (clauses, spans) = written.into_iter().unzip();
        Clauses { clauses, spans }
    }

    pub fn spans(&self) -> &[Span] {
        &self.spans
    }
}

impl<'a> IntoIterator for &'a Clauses {
    type Item = &'a RelationClause;
    type IntoIter = std::slice::Iter<'a, RelationClause>;

    fn into_iter(self) -> Self::IntoIter {
        self.clauses.iter()
    }
}

impl std::ops::Deref for Clauses {
    type Target = [RelationClause];

    fn deref(&self) -> &[RelationClause] {
        &self.clauses
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelationClause {
    Key(Vec<Ident>, Option<Ident>),
    Volatile,
    /// The fields, their scope, and each field's tokens joined by spaces.
    Unique(Vec<Expr>, Option<CtorScope>, Vec<String>),
    Index {
        interval: bool,
        fields: Vec<Expr>,
        /// Each field's tokens joined by spaces.
        texts: Vec<String>,
        scope: Option<CtorScope>,
    },
    Default {
        ctor: Option<Ident>,
        field: Ident,
        value: DefaultValue,
    },
    Computed(Ident, Type, Expr),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DefaultValue {
    Generate(Ident),
    Expr(Expr),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetDecl {
    pub name: Ident,
    pub relation: Ident,
    pub members: Vec<Ident>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeParam {
    pub name: Ident,
    pub bounds: Vec<Ident>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FnDecl {
    pub name: Ident,
    pub type_params: Vec<TypeParam>,
    pub params: Vec<Param>,
    pub result: Type,
    pub body: FnBody,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FnBody {
    Expr(Expr),
    Wasm {
        module: String,
        export: String,
    },
    Host {
        name: String,
        version: String,
        deterministic: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryDecl {
    pub name: Ident,
    pub params: Vec<Param>,
    pub limit: Option<Expr>,
    pub result: Type,
    pub body: Expr,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxnDecl {
    pub name: Ident,
    pub params: Vec<Param>,
    pub limit: Option<Expr>,
    pub result: Type,
    pub body: TransactBlock,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConstraintDecl {
    pub name: Ident,
    pub query: Expr,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckDecl {
    pub name: Ident,
    pub on: RelationRef,
    pub predicate: Expr,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreDecl {
    view: QName,
    pub clauses: Vec<RelationClause>,
    pub span: Span,
}

impl StoreDecl {
    pub(crate) fn new(view: QName, clauses: Vec<RelationClause>, span: Span) -> StoreDecl {
        StoreDecl {
            view,
            clauses,
            span,
        }
    }

    /// Returns the function of the declaring module the stored view names, or the refusal of
    /// an operand naming a module.
    pub fn function(&self) -> Result<&Ident, String> {
        stored_function("store", &self.view)
    }

    /// Returns the span of the operand.
    pub fn operand_span(&self) -> Span {
        self.view.span()
    }

    /// Returns the operand as written.
    pub fn written(&self) -> String {
        match &self.view.module {
            None => self.view.name.text.clone(),
            Some(m) => format!("{}::{}", m.text, self.view.name.text),
        }
    }
}

/// Returns the function of the declaring module that operand `q` of a `verb` names, or the
/// refusal of an operand naming a module.
pub fn stored_function<'a>(verb: &str, q: &'a QName) -> Result<&'a Ident, String> {
    match &q.module {
        None => Ok(&q.name),
        Some(m) => Err(format!(
            "`{verb} {}::{}` is refused: a stored view names a function of its own module, unqualified",
            m.text, q.name.text
        )),
    }
}

/// An expression over two variables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TwoBinders {
    pub first: Ident,
    pub second: Ident,
    pub body: Expr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AggregateDecl {
    pub name: Ident,
    pub params: Vec<Param>,
    pub result: Type,
    pub state: Vec<FieldType>,
    pub init: Expr,
    pub step: TwoBinders,
    pub merge: TwoBinders,
    pub finish: (Ident, Expr),
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decl {
    Type(TypeDecl),
    Relation(RelationDecl),
    Set(SetDecl),
    Fn(FnDecl),
    Constraint(ConstraintDecl),
    Check(CheckDecl),
    Store(StoreDecl),
    Aggregate(Box<AggregateDecl>),
}

impl Decl {
    pub fn span(&self) -> Span {
        match self {
            Decl::Type(d) => d.span,
            Decl::Relation(d) => d.span,
            Decl::Set(d) => d.span,
            Decl::Fn(d) => d.span,
            Decl::Constraint(d) => d.span,
            Decl::Check(d) => d.span,
            Decl::Store(d) => d.span,
            Decl::Aggregate(d) => d.span,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Operator {
    pub kind: OperatorKind,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldPath {
    pub ty: QName,
    pub ctor: Option<Ident>,
    pub field: Ident,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArmClause {
    pub target: QName,
    pub field: Option<Ident>,
    pub pattern: Pattern,
    pub body: Expr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SplitClause {
    Unique(Vec<Expr>, CtorScope),
    Index {
        interval: bool,
        fields: Vec<Expr>,
        scope: CtorScope,
    },
    Arm(Box<ArmClause>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fill {
    Match(Vec<Arm>),
    Expr(Expr),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CtorTarget {
    Relation(RelationRef),
    Type(CtorPath),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CtorPlace {
    Before(Ident),
    After(Ident),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OperatorKind {
    AddModule(Ident),
    DropModule(Ident),
    AddType(TypeDecl),
    DropType(QName),
    RenameType(QName, Ident),
    AddRelation(RelationDecl),
    DropRelation(QName),
    RenameRelation(QName, Ident),
    AddSet(SetDecl),
    DropSet(Ident, QName),
    RenameSet(Ident, QName, Ident),
    Ctor(CtorOperator),
    Field(FieldOperator),
    AddUnique(Vec<Expr>, RelationRef),
    DropUnique(Vec<Expr>, RelationRef),
    AddIndex {
        interval: bool,
        fields: Vec<Expr>,
        on: RelationRef,
    },
    DropIndex {
        interval: bool,
        fields: Vec<Expr>,
        on: RelationRef,
    },
    Rekey {
        relation: QName,
        key: Vec<Ident>,
        carry: Vec<FieldPath>,
    },
    DefineFn(FnDecl),
    RedefineFn(FnDecl),
    DropFn(QName),
    AddConstraint(ConstraintDecl),
    DropConstraint(QName),
    AddCheck(CheckDecl),
    DropCheck(QName),
    Store(StoreDecl),
    Unstore(QName),
    DefineAggregate(Box<AggregateDecl>),
    DropAggregate(QName),
    Revert {
        migration: String,
        fills: Vec<(FieldPath, Fill)>,
    },
    Script(Box<Write>),
    Install {
        name: Ident,
        version: String,
        from: String,
    },
    Uninstall(Ident),
    AdoptTzdb {
        release: String,
        from: String,
    },
    Grant(Grant),
    Revoke(Revoke),
}

impl OperatorKind {
    /// Returns whether the operator does nothing but add a declaration or a clause: its step moves no
    /// row, and every object of the schema before it is in the one after it as it was, but for the
    /// clauses of a relation variable that holds one more.
    pub fn only_adds(&self) -> bool {
        match self {
            Self::AddModule(_)
            | Self::AddType(_)
            | Self::AddRelation(_)
            | Self::AddSet(_)
            | Self::AddUnique(..)
            | Self::AddIndex { .. }
            | Self::DefineFn(_)
            | Self::DefineAggregate(_)
            | Self::AddConstraint(_)
            | Self::AddCheck(_)
            | Self::Store(_)
            | Self::Grant(_) => true,
            Self::DropModule(_)
            | Self::DropType(_)
            | Self::RenameType(..)
            | Self::DropRelation(_)
            | Self::RenameRelation(..)
            | Self::DropSet(..)
            | Self::RenameSet(..)
            | Self::Ctor(_)
            | Self::Field(_)
            | Self::DropUnique(..)
            | Self::DropIndex { .. }
            | Self::Rekey { .. }
            | Self::RedefineFn(_)
            | Self::DropFn(_)
            | Self::DropConstraint(_)
            | Self::DropCheck(_)
            | Self::Unstore(_)
            | Self::DropAggregate(_)
            | Self::Revert { .. }
            | Self::Script(_)
            | Self::Install { .. }
            | Self::Uninstall(_)
            | Self::AdoptTzdb { .. }
            | Self::Revoke(_) => false,
        }
    }
}

/// An operator on the constructors of a type or relation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CtorOperator {
    Add {
        path: CtorPath,
        record: Option<Vec<FieldType>>,
        place: Option<CtorPlace>,
        joins: Vec<RelationRef>,
        arms: Vec<ArmClause>,
    },
    Remove(CtorPath),
    Rename(CtorPath, Ident),
    Split {
        path: CtorPath,
        into: Vec<CtorDef>,
        arms: Vec<Arm>,
        clauses: Vec<SplitClause>,
    },
    Merge {
        ty: QName,
        sel: CtorSel,
        into: CtorDef,
        arms: Option<Vec<Arm>>,
        clauses: Vec<ArmClause>,
    },
    Nest {
        ty: QName,
        sel: CtorSel,
        into: CtorDef,
        clauses: Vec<ArmClause>,
    },
    Unnest(CtorPath, Vec<ArmClause>),
    Enable(CtorTarget),
    Disable(CtorTarget),
    Deprecate(CtorTarget),
}

/// An operator on the fields of a type, or on the defaults and computed fields of a relation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldOperator {
    Add {
        path: FieldPath,
        ty: Type,
        on_delete: Option<RefAction>,
        /// The field's name through its type and delete action.
        decl: Span,
        fill: Fill,
    },
    /// `alter field T.C.f on delete a`, with the span of `a`.
    Alter {
        path: FieldPath,
        action: RefAction,
        span: Span,
    },
    Drop(FieldPath),
    Rename(FieldPath, Ident),
    Move {
        path: FieldPath,
        to: QName,
        sel: Option<CtorSel>,
        fill: Option<Fill>,
    },
    AddDefault {
        relation: QName,
        ctor: Option<Ident>,
        field: Ident,
        value: DefaultValue,
    },
    DropDefault {
        relation: QName,
        ctor: Option<Ident>,
        field: Ident,
    },
    AddComputed {
        relation: QName,
        field: Ident,
        ty: Type,
        expr: Expr,
    },
    RedefineComputed {
        relation: QName,
        field: Ident,
        ty: Type,
        expr: Expr,
    },
    DropComputed(QName, Ident),
}

impl OperatorKind {
    /// Returns the `arm` clauses of the operator.
    pub fn arm_clauses(&self) -> Vec<&ArmClause> {
        match self {
            OperatorKind::Ctor(CtorOperator::Add { arms, .. }) => arms.iter().collect(),
            OperatorKind::Ctor(CtorOperator::Split { clauses, .. }) => clauses
                .iter()
                .filter_map(|c| match c {
                    SplitClause::Arm(a) => Some(&**a),
                    _ => None,
                })
                .collect(),
            OperatorKind::Ctor(
                CtorOperator::Merge { clauses, .. }
                | CtorOperator::Nest { clauses, .. }
                | CtorOperator::Unnest(_, clauses),
            ) => clauses.iter().collect(),
            _ => Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallTarget {
    Bundle(BundleName),
    Family(String, Span),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Privilege {
    Read(RelationRef, Option<GrantFieldList>),
    Insert(RelationRef),
    Update(RelationRef, Option<GrantFieldList>),
    Delete(RelationRef),
    Retag(RelationRef, RelationRef, Option<Excepted>),
    Call(CallTarget, Option<Ident>),
    /// A family call target written with its signature: `call web::q at 41 (x: I64) -> Text`.
    CallAt(CallSignature),
    CallFn(QName),
    Capability(crate::privilege::Capability, Span),
}

/// The field list of a `read` or `update` privilege.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantFieldList {
    pub frozen: bool,
    pub fields: Vec<GrantField>,
    pub span: Span,
}

/// A listed field: `f`, or `C.f` with `ctor` naming `C`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantField {
    pub ctor: Option<Ident>,
    pub name: Ident,
}

/// A retag from one constructor to another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExceptedPair {
    pub from: Ident,
    pub to: Ident,
}

/// The `except` pairs of a `retag` privilege, in written order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Excepted {
    pub pairs: Vec<ExceptedPair>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallSignature {
    pub family: String,
    pub query: Ident,
    pub at: u64,
    pub params: Vec<Param>,
    pub result: Type,
    /// From the family name through the result type.
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub privileges: Vec<Privilege>,
    pub to: Ident,
    pub grant_option: bool,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revoke {
    pub privileges: Vec<Privilege>,
    pub from: Ident,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeaderClause {
    Lease(Expr),
    Priority(Ident),
    Budget(RecordExpr),
    HideNewConstructors,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleHeader {
    pub name: BundleName,
    pub pins: Version,
    pub catalog: Option<Version>,
    pub edition: String,
    pub clauses: Vec<HeaderClause>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Import {
    Module(Ident),
    Fn(QName),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedDecl {
    pub name: Ident,
    pub of: RelationRef,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BundleItem {
    Fn(FnDecl),
    Query(QueryDecl),
    Txn(TxnDecl),
    Feed(FeedDecl),
    Aggregate(Box<AggregateDecl>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaFile {
    pub module: Ident,
    pub decls: Vec<Decl>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationFile {
    pub module: Ident,
    pub operators: Vec<Operator>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleFile {
    pub header: BundleHeader,
    pub imports: Vec<Import>,
    pub items: Vec<BundleItem>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoleStmt {
    Create(Ident),
    AlterPassword(Ident, Box<Expr>),
    Drop(Ident),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerStmt {
    Map {
        pattern: String,
        listener: Ident,
        role: Ident,
    },
    Unmap {
        ordinal: u64,
        listener: Ident,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TempDecl {
    pub name: Ident,
    pub ty: Type,
    pub key: Option<(Vec<Ident>, Option<Ident>)>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExplainTarget {
    Registered {
        bundle: BundleName,
        query: Ident,
        args: CallArgs,
    },
    Expr(Expr),
    Write(Box<Write>),
    Transact(TransactBlock),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestorePoint {
    BeforeVersion(u64),
    AtInstant(Expr),
    AtPosition(Expr),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Explain {
        analyze: bool,
        target: ExplainTarget,
    },
    PinPlan(Expr),
    UnpinPlan(Expr),
    CancelCall(Expr),
    TerminateSession(Expr),
    Vacuum(QName),
    Verify(Option<QName>),
    Reindex {
        relation: QName,
        index: Option<(Vec<Expr>, Option<CtorScope>)>,
        online: Option<bool>,
    },
    /// `path` names the new file.
    Compact(String),
    FinalizeUpgrade,
    RetireBundle(BundleName),
    SupersedeBundle(BundleName, BundleName),
    SetSetting(Ident, Expr),
    Export {
        source: Expr,
        path: String,
        sums_text: bool,
    },
    RegisterBundle(String),
    ApplyMigrations(Vec<String>),
    PrintSchema,
    ArchiveAudit {
        through: Expr,
        path: String,
    },
    LedgerDigest,
    RotateKek(String),
    RotateDek,
    DestroyDek(u64),
    Dump {
        path: String,
        encrypt: Option<Expr>,
    },
    Restore {
        from: String,
        to: String,
        decrypt: Option<Box<Expr>>,
        point: Option<RestorePoint>,
    },
    Backup {
        path: String,
        incremental: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdhocItem {
    Expr(Expr),
    Write(Box<Write>),
    Transact(TransactBlock),
    Command(Command, Span),
    Grant(Grant),
    Revoke(Revoke),
    Role(RoleStmt, Span),
    Peer(PeerStmt, Span),
    Temp(TempDecl),
}

/// One item of a documentation example, which may mix every kind of file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExampleItem {
    Module(Ident),
    Decl(Decl),
    Operator(Operator),
    BundleHeader(BundleHeader),
    Import(Import),
    BundleItem(BundleItem),
    Adhoc(AdhocItem),
}

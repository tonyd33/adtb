//! Hold a resolved schema: modules, types, relations and functions, and the built-in sources.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use crate::ast;
use crate::ids::{
    CatConstraintId, CatCtorId, CatRelId, CatalogIds, Obj, PRINCIPAL, Space, TempRelId,
    is_prelude_type,
};
use crate::span::{Diag, FileDiag, FileId, Span};
use crate::types::*;

/// The declarations of the prelude module.
pub const PRELUDE_SRC: &str = include_str!("../prelude.adt");

/// The engine's declarations of its `catalog` and `sys` modules.
pub const ENGINE_SRC: &str = include_str!("../catalog.adt");

/// The modules the prelude and the engine declare, which no user file may name.
const RESERVED_MODULES: [&str; 3] = ["prelude", "catalog", "sys"];

/// Returns whether no user module may be named `name`.
pub fn reserved_module(name: &str) -> bool {
    RESERVED_MODULES.contains(&name)
}

#[cfg(test)]
mod tests;

mod names;
pub(crate) use names::{Seg, ctor_path};
pub use names::{canonical_unique_name, field_path};

mod ahead;
pub use ahead::{Adder, AheadKind, AheadState};
mod build;
mod built_in;
use built_in::{BUILT_IN, BuiltIn};
mod committed;
pub use committed::Committed;
mod engine;
mod extend;
mod ids;
mod inputs;
mod prelude;
mod relation;
mod same;
mod scope;
mod temps;
mod ty;
mod types;

pub use crate::refs::{CtorRef, FieldPart, FieldRef, Ref};
pub(crate) use build::type_name_taken;
pub use engine::EngineCtors;
pub(crate) use ids::{ElementRefs, objects};
pub use ids::{
    KeyKind, Object, ObjectKey, Owner, anonymous_row, is_named, keyed, named_ids, placing,
};
use ids::{besides, declared, engine};
pub use inputs::{States, build_with};
pub use names::RuleName;
pub use prelude::{Prelude, ctor};
pub(crate) use same::{
    Atom, IndexShape, Place, Said, Tree, UniqueShape, each_expr, one_refusal, placed_tree,
    same_index, same_unique, tree,
};
pub(crate) use scope::HeldInScope;
pub use scope::{Scope, Unbound};
pub(crate) use temps::{TEMP_MODULE, Temp, TempRow};
pub(crate) use ty::{
    CtorField, ctor_fields, ctor_names, elem, fields, held_field, held_fields, meet,
    occurs_in_field, restrict, sum_sel, sum_selected,
};
pub(crate) use ty::{fits, same_keys, wide};
pub use ty::{join, key_field_ty, key_names, key_ty, key_value_ty, subtype};

pub(crate) use types::{
    FN_AGGREGATE, FN_FIELD, FN_QUERY_RESULT, FN_RELATION, FN_SET_ELEMENT, FN_TYPE_ARGUMENT,
};
pub use types::{FnTypes, resolve_type};

#[derive(Clone, Debug, PartialEq)]
pub struct ModuleDef {
    pub name: String,
    /// Whether the engine declares the module: the prelude, `catalog` or `sys`.
    pub engine: bool,
    pub types: BTreeMap<Arc<str>, TypeId>,
    pub values: BTreeMap<Arc<str>, ValueDef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueDef {
    Relation(RelId),
    Function(FnId),
    Constraint(u32),
    Check(u32),
    Aggregate(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub struct FieldDef {
    pub name: String,
    pub ty: Ty,
    pub on_delete: OnDelete,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub enum OnDelete {
    Restrict,
    Cascade,
    Clear,
    Retag(u32, Option<ast::RecordExpr>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CtorDef {
    pub name: String,
    pub fields: Vec<FieldDef>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TypeDefKind {
    /// A sum; a record is one with a single constructor named after the type.
    Sum {
        header: Vec<FieldDef>,
        ctors: Vec<CtorDef>,
        record: bool,
    },
    Newtype {
        base: Ty,
        domain: Option<Box<ast::Expr>>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct TypeDef {
    /// The type's position among `SchemaDefs::types`.
    id: TypeId,
    pub name: String,
    pub module: ModuleId,
    pub params: Vec<String>,
    pub ordered: bool,
    pub kind: TypeDefKind,
    pub file: FileId,
    pub span: Span,
}

impl TypeDef {
    pub fn header(&self) -> &[FieldDef] {
        match &self.kind {
            TypeDefKind::Sum { header, .. } => header,
            TypeDefKind::Newtype { .. } => &[],
        }
    }

    pub fn ctors(&self) -> &[CtorDef] {
        match &self.kind {
            TypeDefKind::Sum { ctors, .. } => ctors,
            TypeDefKind::Newtype { .. } => &[],
        }
    }

    pub fn id(&self) -> TypeId {
        self.id
    }

    pub fn ctor_index(&self, name: &str) -> Option<u32> {
        self.ctors()
            .iter()
            .position(|c| c.name == name)
            .map(|i| i as u32)
    }

    pub fn ctor_named(&self, name: &str) -> Option<CtorRef> {
        self.ctor_index(name).map(|c| CtorRef::new(self.id, c))
    }

    /// Returns the constructor at position `at`; a newtype's one constructor is position 0.
    pub fn ctor_at(&self, at: u32) -> Option<CtorRef> {
        let held = match self.kind {
            TypeDefKind::Sum { .. } => (at as usize) < self.ctors().len(),
            TypeDefKind::Newtype { .. } => at == 0,
        };
        held.then(|| CtorRef::new(self.id, at))
    }

    /// Returns each constructor in declaration order; a newtype's one constructor included.
    pub fn ctor_refs(&self) -> impl Iterator<Item = CtorRef> + '_ {
        let n = match self.kind {
            TypeDefKind::Sum { .. } => self.ctors().len() as u32,
            TypeDefKind::Newtype { .. } => 1,
        };
        (0..n).map(|c| CtorRef::new(self.id, c))
    }

    /// Preconditions: `c` is a constructor of this type, not a newtype's.
    pub fn ctor_def(&self, c: CtorRef) -> &CtorDef {
        assert_eq!(c.def(), self.id, "a constructor of this type");
        &self.ctors()[c.index() as usize]
    }

    /// Returns the field `name` of constructor `ctor`, `None` naming the header alone; a header
    /// field is found whichever constructor is named.
    pub fn field(&self, ctor: Option<CtorRef>, name: &str) -> Option<FieldRef> {
        if let Some(at) = self.header().iter().position(|f| f.name == name) {
            return Some(FieldRef::new(self.id, FieldPart::Header, at as u32));
        }
        let c = ctor?;
        assert_eq!(c.def(), self.id, "a constructor of this type");
        let at = self
            .ctors()
            .get(c.index() as usize)?
            .fields
            .iter()
            .position(|f| f.name == name)?;
        Some(FieldRef::new(
            self.id,
            FieldPart::Ctor(c.index()),
            at as u32,
        ))
    }

    /// Returns the definition of field `name` of the constructor at position `ctor`, header
    /// fields included.
    pub fn field_named(&self, ctor: u32, name: &str) -> Option<&FieldDef> {
        self.field(self.ctor_at(ctor), name)
            .map(|f| self.field_def(f))
    }

    /// Preconditions: `f` is a field of this type.
    pub fn field_def(&self, f: FieldRef) -> &FieldDef {
        assert_eq!(f.def(), self.id, "a field of this type");
        match f.part() {
            FieldPart::Header => &self.header()[f.pos() as usize],
            FieldPart::Ctor(c) => &self.ctors()[c as usize].fields[f.pos() as usize],
        }
    }

    /// Returns each field, the header's first, then each constructor's own in declaration order.
    pub fn field_refs(&self) -> impl Iterator<Item = (FieldRef, &FieldDef)> + '_ {
        let header = self
            .header()
            .iter()
            .enumerate()
            .map(|(at, f)| (FieldRef::new(self.id, FieldPart::Header, at as u32), f));
        let own = self.ctors().iter().enumerate().flat_map(move |(c, d)| {
            d.fields.iter().enumerate().map(move |(at, f)| {
                let part = FieldPart::Ctor(c as u32);
                (FieldRef::new(self.id, part, at as u32), f)
            })
        });
        header.chain(own)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Generator {
    Sequence,
    Uuidv7,
    Clock,
}

/// A constructor or named set an `in` scope names: a constructor by its index in the element
/// type, a set by its position among the relation's sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ScopePart {
    Ctor(u32),
    Set(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub struct IndexDef {
    pub fields: Vec<ast::Expr>,
    /// Whether each of `fields` is the bare name of a stored field.
    stored: Vec<bool>,
    texts: Vec<String>,
    pub scope: Option<CtorSet>,
    written: Option<Vec<ScopePart>>,
    pub interval: bool,
    pub unique: Uniqueness,
}

/// Whether two rows may hold one value of an index, and whether its version promises they do not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Uniqueness {
    Plain,
    Promised,
    /// Enforced, and no fact of a text.
    Deprecated,
}

impl IndexDef {
    /// Returns what the `in` scope names, sorted; `None` without `in`.
    pub fn written(&self) -> Option<&[ScopePart]> {
        self.written.as_deref()
    }

    /// Returns the stored field element `k` is; `None` when it is a computed field, a path or
    /// another expression.
    pub fn stored_field(&self, k: usize) -> Option<&str> {
        match &self.fields.get(k)?.kind {
            ast::ExprKind::Name(q) if self.stored[k] => Some(&q.name.text),
            _ => None,
        }
    }

    /// Returns whether element `k` is a path through a constructor of a value-level sum. A row
    /// that does not hold each constructor such a path names has no entry in the index.
    pub fn through_ctor(&self, k: usize) -> bool {
        self.fields.get(k).is_some_and(|e| ctor_path(e).is_some())
    }

    /// Returns the tokens of field `k`, joined by spaces.
    pub fn text(&self, k: usize) -> &str {
        &self.texts[k]
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum DefaultValue {
    Generate(Generator),
    Expr(Box<ast::Expr>),
}

/// The default of one field of a relation.
#[derive(Clone, Debug, PartialEq)]
pub struct DefaultDef {
    pub field: FieldRef,
    pub value: DefaultValue,
    /// The span of the value in the relation's file.
    pub written: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ComputedDef {
    pub name: String,
    pub ty: Ty,
    pub expr: ast::Expr,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NamedSet {
    pub name: String,
    pub ctors: CtorSet,
    file: FileId,
    span: Span,
}

impl NamedSet {
    /// Returns the file and span of the set's declaration.
    pub fn declared_at(&self) -> (FileId, Span) {
        (self.file, self.span)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RelationDef {
    pub name: String,
    pub module: ModuleId,
    /// The element type, always a declared sum at concrete arguments.
    pub elem: Ty,
    pub elem_def: TypeId,
    pub key: Vec<String>,
    pub generate: Option<Generator>,
    pub indexes: Vec<IndexDef>,
    pub defaults: Vec<DefaultDef>,
    pub computed: Vec<ComputedDef>,
    pub sets: Vec<NamedSet>,
    pub volatile: bool,
    pub file: FileId,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FunctionDef {
    pub name: String,
    pub module: ModuleId,
    pub type_params: Vec<(String, Vec<Bound>)>,
    pub params: Vec<(String, Ty)>,
    written: Vec<ast::Type>,
    pub result: Ty,
    pub body: ast::FnBody,
    pub stored: Option<(FileId, ast::StoreDecl)>,
    indexes: Vec<IndexDef>,
    pub file: FileId,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ConstraintDef {
    pub name: String,
    pub module: ModuleId,
    pub query: ast::Expr,
    pub file: FileId,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CheckDef {
    pub name: String,
    pub module: ModuleId,
    pub relation: RelId,
    pub scope: CheckScope,
    pub predicate: ast::Expr,
    pub file: FileId,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AggregateDef {
    pub name: String,
    pub module: ModuleId,
    pub decl: ast::AggregateDecl,
    pub params: Vec<(String, Ty)>,
    pub result: Ty,
    /// The state record, its fields sorted by name.
    pub state: Ty,
    pub file: FileId,
}

/// A type name as resolution finds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeName {
    Decl(TypeId),
    Base(Base),
    Decimal,
    Set,
    Group,
    Tag,
}

impl TypeName {
    /// Returns the scalar or built-in type former `name` names.
    pub fn built_in(name: &str) -> Option<TypeName> {
        if let Some(b) = Base::from_name(name) {
            return Some(TypeName::Base(b));
        }
        Some(match name {
            "Decimal" => TypeName::Decimal,
            "Set" => TypeName::Set,
            "Group" => TypeName::Group,
            "Tag" => TypeName::Tag,
            _ => return None,
        })
    }
}

/// A schema's declarations, shared between its copies until one of them changes.
#[derive(Clone, Debug, PartialEq)]
pub struct Schema {
    defs: Arc<SchemaDefs>,
    ids: Arc<CatalogIds>,
    /// The write state of each constructor relation that is not enabled.
    stages: BTreeMap<(RelId, u32), Stage>,
    /// The write state of each value-level constructor that is not enabled.
    value_stages: BTreeMap<(TypeId, u32), Stage>,
    /// The constraints, checks, uniques and newtypes of each rule the version enforces and does not
    /// promise.
    deprecated: BTreeSet<Obj>,
    /// The id of each temp relation of ad hoc text.
    temps: BTreeMap<RelId, TempRelId>,
}

impl std::ops::Deref for Schema {
    type Target = SchemaDefs;

    fn deref(&self) -> &SchemaDefs {
        &self.defs
    }
}

/// A relation variable a later operator adds.
#[derive(Clone, Debug, PartialEq)]
pub struct AheadRelation {
    pub module: ModuleId,
    pub name: Arc<str>,
    pub by: Adder,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SchemaDefs {
    pub modules: Vec<Arc<ModuleDef>>,
    pub types: Vec<Arc<TypeDef>>,
    pub relations: Vec<Arc<RelationDef>>,
    pub functions: Vec<Arc<FunctionDef>>,
    pub constraints: Vec<Arc<ConstraintDef>>,
    pub checks: Vec<Arc<CheckDef>>,
    pub aggregates: Vec<Arc<AggregateDef>>,
    /// The `Principal` every module resolves: the schema's own, else the prelude's.
    pub principal: TypeId,
    /// The relation variables a later operator of the migration being applied adds, by module and
    /// name, with what adds each.
    pub ahead: Vec<AheadRelation>,
    /// The relation variables the migration being applied adds with their type: a reference
    /// type's selection of their constructors resolves when it ends.
    pub late_sels: Vec<RelRef>,
    /// The names, by module, of the relation variables and functions a refused operator of the
    /// migration being applied would have declared.
    poisoned: BTreeSet<(ModuleId, String)>,
    /// The names, by module, of the types a refused operator of the migration being applied
    /// would have declared.
    poisoned_types: BTreeSet<(ModuleId, String)>,
    /// `None` until the builder collects the declarations.
    prelude: Option<Prelude>,
    /// `None` until the schema builds.
    engine_ctors: Option<EngineCtors>,
    /// The fixed ids of the engine's objects. `None` until the schema builds.
    engine_ids: Option<Arc<CatalogIds>>,
}

impl SchemaDefs {
    pub fn prelude(&self) -> Prelude {
        self.prelude
            .expect("a schema past collection holds the prelude's types")
    }

    /// Append a record type `name` of `module`, its one constructor named after it, declared at
    /// `ctor_span` within `span`; returns its id.
    fn push_record(
        &mut self,
        name: &str,
        module: ModuleId,
        fields: Vec<FieldDef>,
        ctor_span: Span,
        span: Span,
    ) -> TypeId {
        let id = TypeId(self.types.len() as u32);
        self.types.push(Arc::new(TypeDef {
            id,
            name: name.to_string(),
            module,
            params: Vec::new(),
            ordered: false,
            kind: TypeDefKind::Sum {
                header: Vec::new(),
                ctors: vec![CtorDef {
                    name: name.to_string(),
                    fields,
                    span: ctor_span,
                }],
                record: true,
            },
            file: FileId::FIRST,
            span,
        }));
        id
    }
}

/// The write state of a constructor in a relation variable, or of a value-level constructor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Declared,
    Enabled,
    Deprecated,
}

impl Stage {
    pub fn name(self) -> &'static str {
        match self {
            Stage::Declared => "declared",
            Stage::Enabled => "enabled",
            Stage::Deprecated => "deprecated",
        }
    }
}

pub const PRELUDE: ModuleId = ModuleId(0);

/// What fields sort by: type, then constructor, the header first, then name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FieldOrder<'a> {
    pub def: TypeId,
    pub ctor: Option<u32>,
    pub name: &'a str,
}

impl Schema {
    fn defs_mut(&mut self) -> &mut SchemaDefs {
        Arc::make_mut(&mut self.defs)
    }

    pub fn ids(&self) -> &CatalogIds {
        &self.ids
    }

    /// Returns the id of `rel` when it is a temp relation of ad hoc text.
    pub fn temp_id(&self, rel: RelId) -> Option<TempRelId> {
        self.temps.get(&rel).copied()
    }

    /// Returns whether every constructor, in every relation variable and as a value, is enabled.
    pub fn all_enabled(&self) -> bool {
        self.stages.is_empty() && self.value_stages.is_empty()
    }

    pub fn module(&self, id: ModuleId) -> &ModuleDef {
        &self.modules[id.0 as usize]
    }

    /// Returns the write state of constructor `c` in relation variable `r`.
    pub fn stage(&self, r: RelId, c: u32) -> Stage {
        self.stages.get(&(r, c)).copied().unwrap_or(Stage::Enabled)
    }

    /// Returns the write state of constructor `c` of `t` as a value stored in a field.
    pub fn value_stage(&self, t: TypeId, c: u32) -> Stage {
        self.value_stages
            .get(&(t, c))
            .copied()
            .unwrap_or(Stage::Enabled)
    }

    pub fn module_named(&self, name: &str) -> Option<ModuleId> {
        self.module_named_in(name, None)
    }

    pub fn ty(&self, id: TypeId) -> &TypeDef {
        &self.types[id.0 as usize]
    }

    pub fn relation(&self, id: RelId) -> &RelationDef {
        self.relations
            .get(id.0 as usize)
            .unwrap_or_else(|| panic!("{id:?} is not a relation of this schema"))
    }

    /// Returns whether a reference type's selection of the constructors of `id` resolves when the
    /// migration being applied ends.
    pub fn selects_late(&self, id: RelRef) -> bool {
        self.late_sels.contains(&id)
    }

    /// Returns the module and name of the relation variable a later operator of the migration adds.
    pub fn ahead_relation(&self, by: Adder) -> (ModuleId, &str) {
        let AheadRelation { module, name, .. } = (self.ahead.iter())
            .find(|a| a.by == by)
            .expect("a key names a relation variable the schema expects");
        (*module, name)
    }

    /// Returns the declared relation `rel` names, else the refusal of a read through a key of a
    /// relation a later operator of the migration adds.
    pub fn relation_of(&self, rel: RelRef) -> Result<RelId, String> {
        match rel {
            RelRef::Declared(id) => Ok(id),
            RelRef::Ahead(a) => Err(self.added_later(a)),
        }
    }

    /// Returns the refusal of a read through a key of relation `a`.
    fn added_later(&self, a: Adder) -> String {
        let (_, name) = self.ahead_relation(a);
        format!("`{name}` is added by a later operator of this migration")
    }

    pub fn function(&self, id: FnId) -> &FunctionDef {
        &self.functions[id.0 as usize]
    }

    pub fn constraint(&self, c: ConstraintIdx) -> &ConstraintDef {
        &self.constraints[c.index()]
    }

    pub fn check(&self, c: CheckIdx) -> &CheckDef {
        &self.checks[c.index()]
    }

    /// Returns every constraint with its index, in declaration order.
    pub fn constraint_defs(&self) -> impl Iterator<Item = (ConstraintIdx, &ConstraintDef)> {
        self.constraints
            .iter()
            .enumerate()
            .map(|(i, c)| (ConstraintIdx::at(i), &**c))
    }

    /// Returns every row check with its index, in declaration order.
    pub fn check_defs(&self) -> impl Iterator<Item = (CheckIdx, &CheckDef)> {
        self.checks
            .iter()
            .enumerate()
            .map(|(i, c)| (CheckIdx::at(i), &**c))
    }

    /// Returns what `f` sorts by among fields.
    pub fn field_order(&self, f: FieldRef) -> FieldOrder<'_> {
        FieldOrder {
            def: f.def(),
            ctor: f.ctor(),
            name: &self.ty(f.def()).field_def(f).name,
        }
    }

    pub fn engine_ctors(&self) -> EngineCtors {
        self.engine_ctors
            .expect("a built schema holds the engine's constructors")
    }

    /// Resolve unqualified `Principal` from the root, and other type names from the module, prelude or built-ins.
    pub fn lookup_type(&self, module: ModuleId, name: &ast::QName) -> Result<TypeName, String> {
        self.lookup_type_in(module, name, None)
    }

    /// Returns the type `name` names as [`Schema::lookup_type`] does, finding only what `scope`
    /// lets it.
    pub(crate) fn lookup_type_in(
        &self,
        module: ModuleId,
        name: &ast::QName,
        scope: Option<&Scope>,
    ) -> Result<TypeName, String> {
        let text = name.name.text.as_str();
        if let Some(m) = &name.module {
            let mid = self
                .module_named_in(&m.text, scope)
                .ok_or_else(|| format!("no module `{}`", m.text))?;
            return self
                .type_in(mid, text, scope)
                .map(TypeName::Decl)
                .ok_or_else(|| format!("module `{}` declares no type `{text}`", m.text));
        }
        if text == PRINCIPAL {
            return Ok(TypeName::Decl(self.principal));
        }
        if let Some(t) = self.type_in(module, text, scope) {
            return Ok(TypeName::Decl(t));
        }
        if let Some(&t) = self.module(PRELUDE).types.get(text) {
            return Ok(TypeName::Decl(t));
        }
        TypeName::built_in(text).ok_or_else(|| no_type(text))
    }

    /// Returns the value the operand of stored view `s` of module `module` names, or why it names
    /// none.
    pub fn stored_view(&self, module: ModuleId, s: &ast::StoreDecl) -> Result<ValueDef, String> {
        let name = s.function()?.clone();
        self.lookup_value(module, &ast::QName { module: None, name })
    }

    /// Resolve a lowercase schema name seen from `module`.
    pub fn lookup_value(&self, module: ModuleId, name: &ast::QName) -> Result<ValueDef, String> {
        self.lookup_value_in(module, name, None)
    }

    /// Returns the value `name` names as [`Schema::lookup_value`] does, finding only what `scope`
    /// lets it.
    pub(crate) fn lookup_value_in(
        &self,
        module: ModuleId,
        name: &ast::QName,
        scope: Option<&Scope>,
    ) -> Result<ValueDef, String> {
        let text = name.name.text.as_str();
        let mid = match &name.module {
            Some(m) => self
                .module_named_in(&m.text, scope)
                .ok_or_else(|| format!("no module `{}`", m.text))?,
            None => module,
        };
        self.value_in(mid, text, scope)
            .ok_or_else(|| match &name.module {
                Some(m) => format!("module `{}` declares no `{text}`", m.text),
                None => format!("no `{text}` in scope"),
            })
    }

    /// Returns the relation variable `name` names among those a later operator adds.
    fn relation_ahead(&self, module: ModuleId, name: &ast::QName) -> Option<Adder> {
        let m = match &name.module {
            Some(m) => self.module_named(&m.text)?,
            None => module,
        };
        self.ahead
            .iter()
            .find(
                |AheadRelation {
                     module: am,
                     name: n,
                     ..
                 }| *am == m && **n == *name.name.text,
            )
            .map(|a| a.by)
    }

    pub fn lookup_relation(&self, module: ModuleId, name: &ast::QName) -> Result<RelId, String> {
        self.lookup_relation_in(module, name, None)
    }

    /// Returns the relation `name` names as [`Schema::lookup_relation`] does, finding only what
    /// `scope` lets it.
    fn lookup_relation_in(
        &self,
        module: ModuleId,
        name: &ast::QName,
        scope: Option<&Scope>,
    ) -> Result<RelId, String> {
        match self.lookup_value_in(module, name, scope)? {
            ValueDef::Relation(r) => Ok(r),
            _ => Err(format!("`{}` is not a relation", name.name.text)),
        }
    }

    /// Resolve the constructor selection after a relation: constructors of its element type or one named set.
    pub fn relation_sel(&self, rel: RelId, sel: &ast::CtorSel) -> Result<CtorSet, String> {
        Ok(self.scope_ctors(rel, self.relation_scope(rel, sel)?))
    }

    /// Returns the named set `name` a selection over type `def` names, the first a relation
    /// variable of `def` declares, with that relation variable.
    pub fn type_set(&self, def: TypeId, name: &str) -> Option<(RelId, &NamedSet)> {
        self.relations.iter().enumerate().find_map(|(i, r)| {
            let s = r
                .sets
                .iter()
                .find(|s| s.name == name && r.elem_def == def)?;
            Some((RelId(i as u32), s))
        })
    }

    /// Resolve a constructor selection at the type level, where a named set is any relation's set of that name.
    pub fn type_sel(&self, def: TypeId, sel: &ast::CtorSel) -> Result<CtorSet, String> {
        let t = self.ty(def);
        match sel {
            ast::CtorSel::One(c) => {
                if let Some(i) = t.ctor_index(&c.text) {
                    return Ok(vec![i]);
                }
                self.type_set(def, &c.text)
                    .map(|(_, s)| s.ctors.clone())
                    .ok_or_else(|| {
                        format!(
                            "`{}` is neither a constructor nor a named set of `{}`",
                            c.text, t.name
                        )
                    })
            }
            ast::CtorSel::Many(cs) => {
                let mut out = BTreeSet::new();
                for c in cs {
                    let i = t.ctor_index(&c.text).ok_or_else(|| {
                        format!("`{}` is not a constructor of `{}`", c.text, t.name)
                    })?;
                    if !out.insert(i) {
                        return Err(format!("`{}` is listed twice", c.text));
                    }
                }
                Ok(out.into_iter().collect())
            }
        }
    }

    /// Returns whether `set` holds every constructor of `rel`.
    pub fn covers(&self, rel: RelRef, set: &CtorSet) -> bool {
        let RelRef::Declared(rel) = rel else {
            return false;
        };
        set.len() == self.ty(self.relation(rel).elem_def).ctors().len()
    }

    /// Returns the constructors `sel` selects of `def`, every one for the type as named.
    pub fn selected(&self, def: TypeId, sel: &Option<CtorSet>) -> CtorSet {
        let every = || (0..self.ty(def).ctors().len() as u32).collect();
        sel.clone().unwrap_or_else(every)
    }

    /// Returns whether a value of `ty` can hold a value of declared type `def`.
    pub fn reaches(&self, ty: &Ty, def: TypeId) -> bool {
        let mut defs = BTreeSet::new();
        self.reached(ty, &mut defs, &mut BTreeSet::new());
        defs.contains(&def)
    }

    /// Add to `defs` each declared type a value of `ty` can hold or tag, through its type
    /// arguments, its structure, the fields of the types it names or the key fields of the
    /// relations its keys name, and to `rels` each relation a key it holds names. A tag holds no
    /// field of its type. A key of a relation a later operator of the migration adds reaches
    /// nothing: that relation holds no rows yet.
    pub fn reached(&self, ty: &Ty, defs: &mut BTreeSet<TypeId>, rels: &mut BTreeSet<RelId>) {
        self.reach(ty, defs, rels, &mut BTreeSet::new());
    }

    fn reach(&self, ty: &Ty, defs: &mut Defs, rels: &mut BTreeSet<RelId>, walked: &mut Defs) {
        match ty {
            Ty::Data { def, args, .. } => {
                for a in args {
                    self.reach(a, defs, rels, walked);
                }
                defs.insert(*def);
                if !walked.insert(*def) {
                    return;
                }
                match &self.ty(*def).kind {
                    TypeDefKind::Sum { header, ctors, .. } => header
                        .iter()
                        .chain(ctors.iter().flat_map(|c| &c.fields))
                        .for_each(|f| self.reach(&f.ty, defs, rels, walked)),
                    TypeDefKind::Newtype { base, .. } => self.reach(base, defs, rels, walked),
                }
            }
            Ty::Key {
                rel: RelRef::Declared(rel),
                ..
            } => {
                if !rels.insert(*rel) {
                    return;
                }
                let r = self.relation(*rel);
                let Ty::Data { args, .. } = &r.elem else {
                    unreachable!("a relation's element type is a declared sum");
                };
                for name in &r.key {
                    let f = self
                        .ty(r.elem_def)
                        .field_named(0, name)
                        .expect("a relation's key fields are fields of its row type");
                    self.reach(&f.ty.subst(args), defs, rels, walked);
                }
            }
            Ty::Record(fs) => fs
                .iter()
                .for_each(|(_, t)| self.reach(t, defs, rels, walked)),
            Ty::Sum { ctors, .. } => ctors
                .iter()
                .flat_map(|(_, fs)| fs)
                .for_each(|(_, t)| self.reach(t, defs, rels, walked)),
            Ty::Set(t) | Ty::NonEmpty(t) => self.reach(t, defs, rels, walked),
            Ty::Tag(t) => {
                if let Ty::Data { def, .. } = &**t {
                    defs.insert(*def);
                }
            }
            Ty::Group(a, b) | Ty::Fn(a, b) => {
                self.reach(a, defs, rels, walked);
                self.reach(b, defs, rels, walked);
            }
            Ty::Key {
                rel: RelRef::Ahead(_),
                ..
            }
            | Ty::Base(_)
            | Ty::Param(_)
            | Ty::Unit
            | Ty::Change => {}
            Ty::Open(open) => open.escaped(),
        }
    }

    /// Returns whether `ty` is ordered, taking every type parameter as ordered, else the refusal
    /// when the answer needs a relation a later operator of the migration adds.
    pub fn is_ordered(&self, ty: &Ty) -> Result<bool, String> {
        self.is_ordered_with(ty, &|_| true)
    }

    /// Returns whether `ty` is ordered, where `param` says whether type parameter `i` is, else
    /// the refusal when the answer needs a relation a later operator of the migration adds.
    pub fn is_ordered_with(&self, ty: &Ty, param: &dyn Fn(u32) -> bool) -> Result<bool, String> {
        let mut order = Order {
            schema: self,
            definitions: BTreeMap::new(),
            keys: BTreeMap::new(),
            active_definitions: BTreeSet::new(),
            active_keys: BTreeSet::new(),
            later: None,
        };
        let required = order.parameters(ty);
        match order.later {
            Some(e) => Err(e),
            None => Ok(required.is_some_and(|required| required.into_iter().all(param))),
        }
    }

    pub fn show_ty(&self, ty: &Ty) -> String {
        self.show_ty_with(ty, &[])
    }

    pub fn show_ty_with(&self, ty: &Ty, params: &[String]) -> String {
        self.shown(ty, params, false)
    }

    /// Returns `ty` as a signature writes it, each schema type and relation as `module::name`.
    pub fn show_ty_qualified(&self, ty: &Ty) -> String {
        self.shown(ty, &[], true)
    }

    fn shown(&self, ty: &Ty, params: &[String], qualified: bool) -> String {
        let atom = |t: &Ty| {
            let s = self.shown(t, params, qualified);
            let simple = match t {
                Ty::Data { args, .. } => args.is_empty(),
                Ty::Base(Base::Decimal(_))
                | Ty::Key { .. }
                | Ty::Set(_)
                | Ty::NonEmpty(_)
                | Ty::Tag(_)
                | Ty::Group(..)
                | Ty::Fn(..)
                | Ty::Sum { .. } => false,
                _ => true,
            };
            if simple { s } else { format!("({s})") }
        };
        let sel = |def: TypeId, ctors: &Option<CtorSet>| match ctors {
            None => String::new(),
            Some(cs) if cs.len() == self.ty(def).ctors().len() => String::new(),
            Some(cs) => {
                let names: Vec<&str> = cs
                    .iter()
                    .map(|&i| self.ty(def).ctors()[i as usize].name.as_str())
                    .collect();
                if names.len() == 1 {
                    format!(".{}", names[0])
                } else {
                    format!(".({})", names.join(" | "))
                }
            }
        };
        let qualifier = |m: ModuleId| {
            if m != PRELUDE && (qualified || self.module(m).engine) {
                format!("{}::", self.module(m).name)
            } else {
                String::new()
            }
        };
        match ty {
            Ty::Base(Base::Decimal(s)) => format!("Decimal {s}"),
            Ty::Base(b) => format!("{b:?}"),
            Ty::Data { def, args, ctors } => {
                let t = self.ty(*def);
                let mut s = format!("{}{}{}", qualifier(t.module), t.name, sel(*def, ctors));
                for a in args {
                    s.push(' ');
                    s.push_str(&atom(a));
                }
                s
            }
            Ty::Param(i) => params
                .get(*i as usize)
                .cloned()
                .unwrap_or_else(|| format!("t{i}")),
            Ty::Key { rel, ctors } => {
                let (m, name) = match *rel {
                    RelRef::Ahead(a) => self.ahead_relation(a),
                    RelRef::Declared(rel) => {
                        let r = self.relation(rel);
                        (r.module, r.name.as_str())
                    }
                };
                let selected = match (ctors, *rel) {
                    (KeyCtors::All, _) | (KeyCtors::Only(_), RelRef::Ahead(_)) => String::new(),
                    (KeyCtors::Only(cs), RelRef::Declared(rel)) => {
                        sel(self.relation(rel).elem_def, &Some(cs.clone()))
                    }
                    (KeyCtors::Late(s), _) => format!(".{s}"),
                };
                format!("Key {}{name}{selected}", qualifier(m))
            }
            Ty::Set(t) | Ty::NonEmpty(t) => format!("Set {}", atom(t)),
            Ty::Group(k, t) => format!("Group {} {}", atom(k), atom(t)),
            Ty::Tag(t) => format!("Tag {}", atom(t)),
            Ty::Record(fs) => {
                let fs: Vec<String> = fs
                    .iter()
                    .map(|(n, t)| format!("{n}: {}", self.shown(t, params, qualified)))
                    .collect();
                format!("{{ {} }}", fs.join(", "))
            }
            Ty::Sum { ctors, sel } => {
                let cs: Vec<String> = ctors
                    .iter()
                    .map(|(c, fs)| {
                        if fs.is_empty() {
                            c.clone()
                        } else {
                            let fs: Vec<String> = fs
                                .iter()
                                .map(|(n, t)| format!("{n}: {}", self.shown(t, params, qualified)))
                                .collect();
                            format!("{c} {{ {} }}", fs.join(", "))
                        }
                    })
                    .collect();
                let whole = cs.join(" | ");
                match sel {
                    None => whole,
                    Some(set) => {
                        let names: Vec<&str> =
                            set.iter().map(|&i| ctors[i as usize].0.as_str()).collect();
                        if names.len() == 1 {
                            format!("({whole}).{}", names[0])
                        } else {
                            format!("({whole}).({})", names.join(" | "))
                        }
                    }
                }
            }
            Ty::Fn(a, b) => format!("{} -> {}", atom(a), self.shown(b, params, qualified)),
            Ty::Unit => "()".to_string(),
            Ty::Change => "a write".to_string(),
            Ty::Open(open) => open.names.join(" | "),
        }
    }
}

type OrderParams = BTreeSet<u32>;
type Defs = BTreeSet<TypeId>;

struct Order<'s> {
    schema: &'s Schema,
    definitions: BTreeMap<TypeId, Option<OrderParams>>,
    keys: BTreeMap<RelId, Option<OrderParams>>,
    active_definitions: BTreeSet<TypeId>,
    active_keys: BTreeSet<RelId>,
    /// The refusal for the first key met of a relation a later operator adds.
    later: Option<String>,
}

impl Order<'_> {
    fn parameters(&mut self, ty: &Ty) -> Option<OrderParams> {
        match ty {
            Ty::Base(base) => base.is_ordered().then(OrderParams::new),
            Ty::Param(index) => Some([*index].into()),
            Ty::Data { def, args, .. } => self.definition(*def)?.into_iter().try_fold(
                OrderParams::new(),
                |mut required, index| {
                    required.extend(self.parameters(args.get(index as usize)?)?);
                    Some(required)
                },
            ),
            Ty::Key { rel, .. } => match self.schema.relation_of(*rel) {
                Ok(rel) => self.key(rel),
                Err(e) => {
                    self.later.get_or_insert(e);
                    None
                }
            },
            Ty::Tag(ty) => match ty.as_ref() {
                Ty::Data { def, .. } => self.schema.ty(*def).ordered.then(OrderParams::new),
                _ => None,
            },
            Ty::Set(_)
            | Ty::NonEmpty(_)
            | Ty::Group(..)
            | Ty::Record(_)
            | Ty::Sum { .. }
            | Ty::Fn(..)
            | Ty::Unit
            | Ty::Change
            | Ty::Open(_) => None,
        }
    }

    fn definition(&mut self, def: TypeId) -> Option<OrderParams> {
        if let Some(required) = self.definitions.get(&def) {
            return required.clone();
        }
        if !self.active_definitions.insert(def) {
            return None;
        }
        let declaration = self.schema.ty(def);
        let required = match &declaration.kind {
            TypeDefKind::Newtype { base, .. } => self.parameters(base),
            TypeDefKind::Sum { header, ctors, .. } if declaration.ordered => header
                .iter()
                .chain(ctors.iter().flat_map(|ctor| &ctor.fields))
                .try_fold(OrderParams::new(), |mut required, field| {
                    required.extend(self.parameters(&field.ty)?);
                    Some(required)
                }),
            TypeDefKind::Sum { .. } => None,
        };
        assert!(
            self.active_definitions.remove(&def),
            "an ordering declaration remains active until its requirements are complete"
        );
        self.definitions.insert(def, required.clone());
        required
    }

    fn key(&mut self, rel: RelId) -> Option<OrderParams> {
        if let Some(required) = self.keys.get(&rel) {
            return required.clone();
        }
        if !self.active_keys.insert(rel) {
            return None;
        }
        let relation = self.schema.relation(rel);
        let definition = self.schema.ty(relation.elem_def);
        let required = relation
            .key
            .iter()
            .try_fold(OrderParams::new(), |mut required, name| {
                let field = definition.field_named(0, name)?;
                if !self.schema.self_key(rel, name) {
                    required.extend(self.parameters(&field.ty.subst(relation.elem_args()))?);
                }
                Some(required)
            });
        assert!(
            self.active_keys.remove(&rel),
            "an ordering key remains active until its requirements are complete"
        );
        self.keys.insert(rel, required.clone());
        required
    }
}

impl RelationDef {
    pub fn elem_args(&self) -> &[Ty] {
        match &self.elem {
            Ty::Data { args, .. } => args,
            _ => &[],
        }
    }
}

/// The index a reference field of a relation variable implies.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ImpliedIndex {
    /// The constructor whose own field it is; `None` for a header field.
    pub ctor: Option<u32>,
    pub field: String,
    field_ref: FieldRef,
    /// The constructors that hold the field.
    pub ctors: CtorSet,
}

impl ImpliedIndex {
    pub fn field_ref(&self) -> FieldRef {
        self.field_ref
    }
}

/// A field of a relation variable's sum holding a reference: a key of another relation
/// variable, or of its own outside its key, or an `Option` of one.
#[derive(Clone, Debug, PartialEq)]
pub struct ReferenceField {
    /// The constructor whose own field it is; `None` for a header field.
    pub ctor: Option<u32>,
    pub field: String,
    field_ref: FieldRef,
    /// Its position in a row of each constructor that holds it.
    pub at: usize,
    /// The constructors that hold the field.
    pub ctors: CtorSet,
    pub target: RelRef,
    /// The constructors of `target` it may name; `None` for every one.
    pub target_ctors: Option<CtorSet>,
    /// The field is an `Option` of the key.
    pub optional: bool,
    pub on_delete: OnDelete,
    pub index: ReferenceIndex,
}

/// The index of a relation variable that leads with a reference field and holds an entry for every
/// row that has the field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceIndex {
    Key,
    /// The declared index at this position among the relation's indexes.
    Declared(usize),
    /// The field's implied index, where no declared one leads with the field over every constructor
    /// holding it.
    Implied,
    /// The field's implied index, where each declared one that does has a path through a
    /// constructor. It takes no id of the count.
    Beside,
}

impl ReferenceField {
    pub fn field_ref(&self) -> FieldRef {
        self.field_ref
    }
}

/// The reference a field holds.
struct ReferenceOf {
    target: RelRef,
    /// The constructors of the target selected.
    ctors: Option<CtorSet>,
    optional: bool,
}

impl Schema {
    /// Returns each reference field of `rel`, header fields first, then each constructor's own
    /// in declaration order.
    pub fn reference_fields(&self, rel: RelId) -> Vec<ReferenceField> {
        let r = self.relation(rel);
        let def = self.ty(r.elem_def);
        let all: CtorSet = (0..def.ctors().len() as u32).collect();
        def.field_refs()
            .filter_map(|(field_ref, f)| {
                let ReferenceOf {
                    target,
                    ctors: target_ctors,
                    optional,
                } = self.reference(rel, f)?;
                let ctor = field_ref.ctor();
                let at = match ctor {
                    None => field_ref.pos() as usize,
                    Some(_) => def.header().len() + field_ref.pos() as usize,
                };
                let ctors = ctor.map_or_else(|| all.clone(), |c| vec![c]);
                let index = self.leading(rel, &f.name, &ctors);
                Some(ReferenceField {
                    ctor,
                    field: f.name.clone(),
                    field_ref,
                    at,
                    ctors,
                    target,
                    target_ctors,
                    optional,
                    on_delete: f.on_delete.clone(),
                    index,
                })
            })
            .collect()
    }

    /// Returns the index each reference field of `rel` implies, header fields first, then each
    /// constructor's own in declaration order, but those of [`ReferenceIndex::Beside`]; a field
    /// whose constructors a declared key, unique or index leading with it covers implies none.
    pub fn implied_indexes(&self, rel: RelId) -> Vec<ImpliedIndex> {
        self.reference_fields(rel)
            .into_iter()
            .filter(|f| f.index == ReferenceIndex::Implied)
            .map(|f| ImpliedIndex {
                ctor: f.ctor,
                field: f.field,
                field_ref: f.field_ref,
                ctors: f.ctors,
            })
            .collect()
    }

    /// Returns whether `f` is a key field of `rel` whose type is a `Key` of `rel` itself.
    pub fn self_key(&self, rel: RelId, f: &str) -> bool {
        let r = self.relation(rel);
        r.key.iter().any(|k| k == f)
            && matches!(
                self.ty(r.elem_def).field_named(0, f).map(|d| &d.ty),
                Some(Ty::Key { rel: own, .. }) if *own == RelRef::Declared(rel)
            )
    }

    /// Returns the type of the value `rel`'s generator draws for a key field of `rel` itself,
    /// `None` when it has no generator to draw one.
    pub fn generated_key_ty(&self, rel: RelId) -> Option<Ty> {
        let r = self.relation(rel);
        match r.generate {
            Some(Generator::Sequence) => Some(Ty::Base(Base::I64)),
            None if self.is_engine(rel) => Some(Ty::Base(Base::I64)),
            Some(Generator::Uuidv7) => Some(Ty::Data {
                def: self.prelude().uuid(),
                args: Vec::new(),
                ctors: None,
            }),
            None | Some(Generator::Clock) => None,
        }
    }

    /// Returns the target, its constructor selection and whether the field is optional, if
    /// field `f` of `rel`'s sum holds a reference.
    fn reference(&self, rel: RelId, f: &FieldDef) -> Option<ReferenceOf> {
        let r = self.relation(rel);
        let option = self.prelude().option();
        let (key, optional) = match f.ty.subst(r.elem_args()) {
            k @ Ty::Key { .. } => (k, false),
            Ty::Data { def, mut args, .. } if def == option && args.len() == 1 => {
                (args.pop()?, true)
            }
            _ => return None,
        };
        match key {
            Ty::Key { rel: target, ctors }
                if !(target == RelRef::Declared(rel) && self.self_key(rel, &f.name)) =>
            {
                let ctors = ctors.listed();
                Some(ReferenceOf {
                    target,
                    ctors,
                    optional,
                })
            }
            _ => None,
        }
    }

    /// Returns the key, else the first declared unique or index of `rel` that has `field` as its
    /// leading field and an entry for every row of `ctors`, else the implied index.
    fn leading(&self, rel: RelId, field: &str, ctors: &CtorSet) -> ReferenceIndex {
        let r = self.relation(rel);
        if r.key.first().is_some_and(|k| k == field) {
            return ReferenceIndex::Key;
        }
        let leading = r.indexes.iter().enumerate().filter(|(_, ix)| {
            let leads = ix.stored_field(0) == Some(field);
            let covers = ix
                .scope
                .as_ref()
                .is_none_or(|s| ctors.iter().all(|c| s.contains(c)));
            leads && covers
        });
        let mut out = ReferenceIndex::Implied;
        for (i, ix) in leading {
            if !(0..ix.fields.len()).any(|k| ix.through_ctor(k)) {
                return ReferenceIndex::Declared(i);
            }
            out = ReferenceIndex::Beside;
        }
        out
    }
}

/// Where a type expression is written, which decides the forms it may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeMode {
    /// The type of a field of a declared type: named types, type variables and `Key` types only.
    Field,
    /// A signature, where anonymous records and sums, sets and functions are allowed.
    Signature,
}

#[derive(Debug)]
pub struct TypeScope<'a> {
    pub module: ModuleId,
    pub params: &'a [String],
    pub mode: TypeMode,
    /// `None` lets a name find every declaration.
    names: Option<&'a Scope>,
}

impl<'a> TypeScope<'a> {
    pub(crate) fn new(module: ModuleId, params: &'a [String], mode: TypeMode) -> TypeScope<'a> {
        TypeScope {
            module,
            params,
            mode,
            names: None,
        }
    }

    /// Returns the scope with names finding only what `names` holds when given.
    #[must_use]
    pub(crate) fn naming(self, names: Option<&'a Scope>) -> TypeScope<'a> {
        TypeScope { names, ..self }
    }
}

/// The argument of a `Span a`, which must be ordered.
#[derive(Clone, Debug)]
pub struct OrderedArg {
    pub ty: Ty,
    pub file: FileId,
    pub span: Span,
}

struct Builder<'a> {
    schema: Schema,
    /// What the schema held, checked, before this builder.
    before: Before,
    diags: Vec<FileDiag>,
    files: &'a [File],
    /// Files of the schema before this builder whose declarations take the place of the ones it
    /// built from them.
    again: &'a [File],
    /// Spans of `Span a` uses whose argument must be ordered, checked once every type is known.
    ordered_args: Vec<OrderedArg>,
    ahead: &'a [Ahead],
}

/// How many types, relations and aggregates a schema holds.
#[derive(Clone, Copy, Debug, Default)]
struct Before {
    types: usize,
    relations: usize,
    aggregates: usize,
}

/// A module file, shared by every schema built from it.
pub type File = (FileId, Arc<ast::SchemaFile>);

fn shared(files: &[(FileId, ast::SchemaFile)]) -> Vec<File> {
    let shared = |(id, f): &(FileId, ast::SchemaFile)| (*id, Arc::new(f.clone()));
    files.iter().map(shared).collect()
}

/// Build the schema the given module files declare, over the prelude.
pub fn build(files: &[(FileId, ast::SchemaFile)]) -> Result<Committed, Vec<FileDiag>> {
    Committed::new(build_ahead(files, &[])?).ok_or_else(|| {
        vec![FileDiag {
            file: FileId::ENGINE,
            diag: Diag::internal(
                Span::default(),
                "a built schema leaves an object without a catalog id",
            ),
        }]
    })
}

/// A relation variable a later operator of the migration being applied adds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ahead {
    module: Arc<str>,
    relation: Arc<str>,
    /// Whether the migration also adds the relation variable's type.
    typed: bool,
    state: AheadState,
    by: Adder,
    kind: AheadKind,
}

/// Build the schema as `build` does, where a `Key r` type may also name each relation variable
/// `ahead` lists that the files do not declare, and select the constructors of one whose type the
/// migration adds before they resolve.
pub fn build_ahead(
    files: &[(FileId, ast::SchemaFile)],
    ahead: &[Ahead],
) -> Result<Schema, Vec<FileDiag>> {
    build_shared(&shared(files), ahead)
}

/// Build the schema as [`build_ahead`] does.
pub(crate) fn build_shared(files: &[File], ahead: &[Ahead]) -> Result<Schema, Vec<FileDiag>> {
    build_over(&BUILT_IN, files, ahead)
}

/// Returns the schema `build` returns for no files, the engine's declarations read from `engine`
/// in place of the ones the engine holds.
#[cfg(feature = "testing")]
pub fn build_engine_from(engine: &str) -> Result<Schema, Vec<FileDiag>> {
    build_over(&BuiltIn::new(PRELUDE_SRC, engine), &[], &[])
}

/// Returns the schema `build` returns for no files, the prelude read from `prelude` in place of
/// the one the engine holds.
#[cfg(feature = "testing")]
pub fn build_prelude_from(prelude: &str) -> Result<Schema, Vec<FileDiag>> {
    build_over(&BuiltIn::new(prelude, ENGINE_SRC), &[], &[])
}

fn build_over(
    built_in: &BuiltIn,
    files: &[File],
    ahead: &[Ahead],
) -> Result<Schema, Vec<FileDiag>> {
    let mut b = Builder::over(built_in.defs()?, files, ahead);
    b.run();
    if !b.diags.is_empty() {
        return Err(b.diags);
    }
    b.schema.defs_mut().engine_ctors = Some(EngineCtors::of(&b.schema));
    let ids = declared(&b.schema, files);
    b.schema.ids = Arc::new(besides(&b.schema, ids));
    Ok(b.schema)
}

/// Returns the error for type name `text`, naming the prelude type that another language's
/// spelling `text` usually means.
fn no_type(text: &str) -> String {
    let meant = match text {
        "Int" | "Integer" | "Long" | "BigInt" | "Int64" => "I64",
        "Int32" => "I32",
        "Float" | "Double" => "F64",
        "String" | "Str" | "Varchar" => "Text",
        "Boolean" => "Bool",
        "Blob" => "Bytes",
        "Timestamp" => "Instant",
        _ => return format!("no type `{text}`"),
    };
    format!("no type `{text}`; did you mean `{meant}`?")
}

/// Returns whether `ty` names a type parameter.
pub fn has_param(ty: &Ty) -> bool {
    ty.mentions(&|t| matches!(t, Ty::Param(_)))
}

fn mentions_key(ty: &Ty) -> bool {
    ty.mentions(&|t| matches!(t, Ty::Key { .. }))
}

fn collect_defs(ty: &Ty, out: &mut Vec<TypeId>) {
    if let Ty::Data { def, args, .. } = ty {
        out.push(*def);
        for a in args {
            collect_defs(a, out);
        }
    }
}

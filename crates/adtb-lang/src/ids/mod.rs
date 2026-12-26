//! Catalog id kinds, the engine's fixed ids, and the catalog ids of a schema's objects by handle.

use std::collections::BTreeMap;
use std::ops::{Bound, RangeInclusive};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::refs::{CtorRef, FieldRef};
use crate::types::*;

#[cfg(test)]
mod tests;

mod fixed;
pub(crate) use fixed::{ADDED_FIELDS, FIRST_ADDED_CTOR};
pub use fixed::{
    EngineRel, FixedType, PRINCIPAL, RELATIONS, TYPES, engine_ctor, engine_field, engine_rel,
    engine_type, is_prelude_type, same_text,
};

/// A catalog id of one kind.
pub trait CatalogId: Copy {
    /// Returns the id a column of this kind stores.
    fn stored(column: Stored<Self>) -> Self;
}

/// The value of a column that stores catalog ids of kind `K`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stored<K> {
    raw: u64,
    kind: std::marker::PhantomData<K>,
}

impl<K: CatalogId> Stored<K> {
    /// Returns the value `raw` of a column storing ids of kind `K`.
    pub const fn new(raw: u64) -> Stored<K> {
        Stored {
            raw,
            kind: std::marker::PhantomData,
        }
    }

    /// Returns the id the column holds.
    pub fn id(self) -> K {
        K::stored(self)
    }
}

macro_rules! catalog_id {
    ($($(#[$doc:meta])* $name:ident),* $(,)?) => {$(
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(u64);

        impl $name {
            /// Returns the id after this one in its space.
            pub const fn next(self) -> Self {
                Self(self.0 + 1)
            }

            /// Returns the id's stored form.
            pub const fn raw(self) -> u64 {
                self.0
            }
        }

        impl CatalogId for $name {
            fn stored(column: Stored<Self>) -> Self {
                Self(column.raw)
            }
        }

        impl From<$name> for u64 {
            fn from(id: $name) -> u64 {
                id.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(f)
            }
        }
    )*};
}

catalog_id!(
    /// The catalog id of a type.
    CatTypeId,
    /// The catalog id of a constructor.
    CatCtorId,
    /// The catalog id of a relation variable, a stored view's included.
    CatRelId,
    /// The catalog id of a field.
    CatFieldId,
    /// The catalog id of a named constructor set.
    CatSetId,
    /// The catalog id of a key index, a unique or an index.
    CatIndexId,
    /// The catalog id of a default.
    CatDefaultId,
    /// The catalog id of a computed field.
    CatComputedId,
    /// The catalog id of a function or an aggregate.
    CatFunctionId,
    /// The catalog id of a constraint or a check.
    CatConstraintId,
);

macro_rules! from_raw {
    ($($name:ident),* $(,)?) => {$(
        impl $name {
            /// Returns the id whose stored form is `raw`.
            pub(crate) const fn from_raw(raw: u64) -> Self {
                Self(raw)
            }
        }
    )*};
}

from_raw!(
    CatTypeId,
    CatCtorId,
    CatRelId,
    CatFieldId,
    CatSetId,
    CatFunctionId,
);

#[cfg(test)]
from_raw!(CatIndexId, CatConstraintId);

/// The id of one declaration of a temp relation of ad hoc text, from a space of its own: never
/// stored, never a catalog id, and shared by no two declarations of the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TempRelId(u64);

impl TempRelId {
    /// Returns an id no declaration has.
    pub(crate) fn fresh() -> TempRelId {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        TempRelId(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// The catalog ids of a schema's objects, by the handle of each in the schema.
///
/// Every object of a user module has an id, and every object of an engine module its fixed id.
#[derive(Clone, Debug, Default)]
pub struct CatalogIds {
    /// The fixed ids, which every schema built over the same engine modules shares.
    engine: Arc<Layer>,
    /// The other ids. No object and no id is in both layers.
    own: Layer,
}

impl PartialEq for CatalogIds {
    fn eq(&self, other: &CatalogIds) -> bool {
        let layers = |ids: &CatalogIds| [ids.engine.held.len(), ids.own.held.len()];
        if self.engine == other.engine {
            return self.own == other.own;
        }
        layers(self).iter().sum::<usize>() == layers(other).iter().sum()
            && (self.engine.held.iter().chain(&self.own.held))
                .all(|(obj, slot)| other.holder(obj.space, obj.id) == Some(slot))
    }
}

impl Eq for CatalogIds {}

/// Ids of some objects of a schema.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Layer {
    types: BTreeMap<TypeId, CatTypeId>,
    ctors: BTreeMap<CtorRef, CatCtorId>,
    relations: BTreeMap<RelId, CatRelId>,
    fields: BTreeMap<FieldRef, CatFieldId>,
    sets: BTreeMap<(RelId, String), CatSetId>,
    /// The index of each relation's key.
    keys: BTreeMap<RelId, CatIndexId>,
    /// Uniques and indexes, by relation and position among `RelationDef::indexes`.
    indexes: BTreeMap<(RelId, usize), CatIndexId>,
    /// The index each reference field implies, by relation and field.
    implied: BTreeMap<(RelId, FieldRef), CatIndexId>,
    /// The default a key's `generate` gives.
    generated: BTreeMap<RelId, CatDefaultId>,
    /// Defaults, by relation and the field each fills.
    defaults: BTreeMap<(RelId, FieldRef), CatDefaultId>,
    /// Computed fields, by relation and position among `RelationDef::computed`.
    computed: BTreeMap<(RelId, usize), CatComputedId>,
    functions: BTreeMap<FnId, CatFunctionId>,
    /// Aggregates, by position among `Schema::aggregates`.
    aggregates: BTreeMap<usize, CatFunctionId>,
    /// Constraints, by position among `Schema::constraints`.
    constraints: BTreeMap<usize, CatConstraintId>,
    /// Schema checks, by position among `Schema::checks`.
    checks: BTreeMap<usize, CatConstraintId>,
    /// The constraints the schema generates.
    rules: BTreeMap<Rule, CatConstraintId>,
    /// The relation variable of each stored view.
    views: BTreeMap<FnId, CatRelId>,
    /// The key index of each stored view.
    view_keys: BTreeMap<FnId, CatIndexId>,
    /// A stored view's uniques and indexes, by position among its clauses of those kinds.
    view_indexes: BTreeMap<(FnId, usize), CatIndexId>,
    /// The type of each stored view's rows, for a view whose element type is not a declared type.
    view_types: BTreeMap<FnId, CatTypeId>,
    /// The one constructor of each stored view's row type.
    view_ctors: BTreeMap<FnId, CatCtorId>,
    /// The fields of a stored view's row constructor, by view and name.
    view_fields: BTreeMap<(FnId, String), CatFieldId>,
    /// The object holding each id of each space.
    held: BTreeMap<Obj, Slot>,
}

/// An id space of catalog objects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Space {
    /// Types, constructors and relation variables.
    Shared,
    Field,
    Set,
    Index,
    Constraint,
    Function,
    Default,
    Computed,
}

impl Space {
    /// Returns the object of id `id` in this space.
    pub fn obj(self, id: u64) -> Obj {
        Obj { space: self, id }
    }
}

/// A catalog object by its id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Obj {
    pub space: Space,
    pub id: u64,
}

/// Where an object's id goes in [`CatalogIds`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Slot {
    Type(TypeId),
    Ctor(CtorRef),
    Relation(RelId),
    Field(FieldRef),
    Set(RelId, String),
    Key(RelId),
    Index(RelId, usize),
    Implied(RelId, FieldRef),
    Generated(RelId),
    Default(RelId, FieldRef),
    Computed(RelId, usize),
    Function(FnId),
    Aggregate(usize),
    Constraint(usize),
    Check(usize),
    View(FnId),
    ViewKey(FnId),
    ViewIndex(FnId, usize),
    ViewType(FnId),
    ViewCtor(FnId),
    ViewField(FnId, String),
    Rule(Rule),
}

/// A constraint the schema generates for a key, a unique, a reference or a domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rule {
    /// The key of a relation variable.
    Key(RelId),
    /// The unique at a position among `RelationDef::indexes`.
    Unique(RelId, usize),
    /// The reference a field of a relation variable holds.
    Reference(RelId, FieldRef),
    /// The domain of a newtype.
    Domain(TypeId),
}

impl Slot {
    pub fn space(&self) -> Space {
        match self {
            Slot::Type(_)
            | Slot::Ctor(_)
            | Slot::Relation(_)
            | Slot::View(_)
            | Slot::ViewType(_)
            | Slot::ViewCtor(_) => Space::Shared,
            Slot::Field(_) | Slot::ViewField(..) => Space::Field,
            Slot::Set(..) => Space::Set,
            Slot::Key(_)
            | Slot::Index(..)
            | Slot::Implied(..)
            | Slot::ViewKey(_)
            | Slot::ViewIndex(..) => Space::Index,
            Slot::Generated(_) | Slot::Default(..) => Space::Default,
            Slot::Computed(..) => Space::Computed,
            Slot::Function(_) | Slot::Aggregate(_) => Space::Function,
            Slot::Constraint(_) | Slot::Check(_) | Slot::Rule(_) => Space::Constraint,
        }
    }
}

/// Returns the id a lookup found for a type, constructor, field, relation variable, relation key
/// or index of a committed schema.
///
/// Preconditions: the object is outside the temp module. On a schema that is not committed the
/// precondition is unchecked: a lookup that found no id panics.
#[track_caller]
pub fn held_id<T>(id: Option<T>) -> T {
    id.expect("every such object of a committed schema outside the temp module has a catalog id")
}

/// A named set of a relation variable, with its catalog id.
#[derive(Clone, Copy, Debug)]
pub struct SetId<'a> {
    pub rel: RelId,
    pub name: &'a str,
    pub id: CatSetId,
}

/// An index a relation variable's reference field implies, with its catalog id.
#[derive(Clone, Copy, Debug)]
pub struct ImpliedId {
    pub rel: RelId,
    pub field: FieldRef,
    pub id: CatIndexId,
}

impl CatalogIds {
    /// Returns these ids as the ones the engine's modules hold, which a clone shares.
    pub(crate) fn of_engine(self) -> CatalogIds {
        assert!(
            self.engine.held.is_empty(),
            "the engine's ids are given once"
        );
        CatalogIds {
            engine: Arc::new(self.own),
            own: Layer::default(),
        }
    }

    /// Returns the ids of the objects outside the engine's modules.
    pub fn declared(&self) -> CatalogIds {
        CatalogIds {
            engine: Arc::default(),
            own: self.own.clone(),
        }
    }

    fn get<K: Ord, V: Copy>(&self, map: fn(&Layer) -> &BTreeMap<K, V>, key: &K) -> Option<V> {
        (map(&self.own)
            .get(key)
            .or_else(|| map(&self.engine).get(key)))
        .copied()
    }

    /// Returns the entries of a map of each layer, by key: the engine's modules are built first,
    /// so its handles are below every other.
    fn each<'a, K: Ord + 'a, V: 'a>(
        &'a self,
        map: fn(&Layer) -> &BTreeMap<K, V>,
    ) -> impl Iterator<Item = (&'a K, &'a V)> {
        let (engine, own) = (map(&self.engine), map(&self.own));
        if let (Some((last, _)), Some((first, _))) =
            (engine.last_key_value(), own.first_key_value())
        {
            assert!(
                last < first,
                "the handles of the engine's objects come before every other"
            );
        }
        engine.iter().chain(own)
    }

    /// Returns the entries of a map of each layer in `keys`, which are of one layer.
    fn range<'a, K: Ord + 'a, V: 'a>(
        &'a self,
        map: fn(&Layer) -> &BTreeMap<K, V>,
        keys: RangeInclusive<K>,
    ) -> impl Iterator<Item = (&'a K, &'a V)> {
        (map(&self.engine).range((Bound::Included(keys.start()), Bound::Included(keys.end()))))
            .chain(map(&self.own).range(keys))
    }

    pub fn type_id(&self, def: TypeId) -> Option<CatTypeId> {
        self.get(|l| &l.types, &def)
    }

    pub fn ctor_id(&self, c: CtorRef) -> Option<CatCtorId> {
        self.get(|l| &l.ctors, &c)
    }

    pub fn relation_id(&self, rel: RelId) -> Option<CatRelId> {
        self.get(|l| &l.relations, &rel)
    }

    pub fn field_id(&self, f: FieldRef) -> Option<CatFieldId> {
        self.get(|l| &l.fields, &f)
    }

    pub fn set_id(&self, rel: RelId, name: &str) -> Option<CatSetId> {
        self.get(|l| &l.sets, &(rel, name.to_string()))
    }

    pub fn key_id(&self, rel: RelId) -> Option<CatIndexId> {
        self.get(|l| &l.keys, &rel)
    }

    /// Returns the id of the unique or index at position `at` of `RelationDef::indexes`.
    pub fn index_id(&self, rel: RelId, at: usize) -> Option<CatIndexId> {
        self.get(|l| &l.indexes, &(rel, at))
    }

    /// Returns the id of the index reference field `f` of `rel` implies.
    pub fn implied_id(&self, rel: RelId, f: FieldRef) -> Option<CatIndexId> {
        self.get(|l| &l.implied, &(rel, f))
    }

    pub fn generated_id(&self, rel: RelId) -> Option<CatDefaultId> {
        self.get(|l| &l.generated, &rel)
    }

    /// Returns the id of the default of field `f` of `rel`.
    pub fn default_id(&self, rel: RelId, f: FieldRef) -> Option<CatDefaultId> {
        self.get(|l| &l.defaults, &(rel, f))
    }

    pub fn computed_id(&self, rel: RelId, at: usize) -> Option<CatComputedId> {
        self.get(|l| &l.computed, &(rel, at))
    }

    pub fn function_id(&self, f: FnId) -> Option<CatFunctionId> {
        self.get(|l| &l.functions, &f)
    }

    /// Returns the id of the aggregate at position `at` of `Schema::aggregates`.
    pub fn aggregate_id(&self, at: usize) -> Option<CatFunctionId> {
        self.get(|l| &l.aggregates, &at)
    }

    pub fn constraint_id(&self, c: ConstraintIdx) -> Option<CatConstraintId> {
        self.get(|l| &l.constraints, &c.index())
    }

    pub fn check_id(&self, c: CheckIdx) -> Option<CatConstraintId> {
        self.get(|l| &l.checks, &c.index())
    }

    /// Returns the id of the relation variable stored view `f` holds.
    pub fn view_id(&self, f: FnId) -> Option<CatRelId> {
        self.get(|l| &l.views, &f)
    }

    /// Returns the id of the row type of stored view `f`, a view whose element type is not a
    /// declared type.
    pub fn view_type_id(&self, f: FnId) -> Option<CatTypeId> {
        self.get(|l| &l.view_types, &f)
    }

    pub fn view_key_id(&self, f: FnId) -> Option<CatIndexId> {
        self.get(|l| &l.view_keys, &f)
    }

    /// Returns the id of the unique or index at position `at` among stored view `f`'s.
    pub fn view_index_id(&self, f: FnId, at: usize) -> Option<CatIndexId> {
        self.get(|l| &l.view_indexes, &(f, at))
    }

    /// Returns the id of the one constructor of the row type of stored view `f`.
    pub fn view_ctor_id(&self, f: FnId) -> Option<CatCtorId> {
        self.get(|l| &l.view_ctors, &f)
    }

    /// Returns the id of field `name` of the row constructor of stored view `f`.
    pub fn view_field_id(&self, f: FnId, name: &str) -> Option<CatFieldId> {
        self.get(|l| &l.view_fields, &(f, name.to_string()))
    }

    /// Returns the object of `space` whose id is `id`.
    fn holder(&self, space: Space, id: u64) -> Option<&Slot> {
        let obj = Obj { space, id };
        (self.own.held.get(&obj)).or_else(|| self.engine.held.get(&obj))
    }

    /// Returns whether an object of `space` has id `id`.
    pub fn holds(&self, space: Space, id: u64) -> bool {
        self.holder(space, id).is_some()
    }

    /// Returns the type whose id is `id`.
    pub fn type_of(&self, id: CatTypeId) -> Option<TypeId> {
        match self.holder(Space::Shared, id.0)? {
            Slot::Type(t) => Some(*t),
            _ => None,
        }
    }

    /// Returns the constructor whose id is `id`.
    pub fn ctor_of(&self, id: CatCtorId) -> Option<CtorRef> {
        match self.holder(Space::Shared, id.0)? {
            Slot::Ctor(c) => Some(*c),
            _ => None,
        }
    }

    /// Returns the relation variable whose id is `id`.
    pub fn relation_of(&self, id: CatRelId) -> Option<RelId> {
        match self.holder(Space::Shared, id.0)? {
            Slot::Relation(r) => Some(*r),
            _ => None,
        }
    }

    /// Returns the field whose id is `id`.
    pub fn field_of(&self, id: CatFieldId) -> Option<FieldRef> {
        match self.holder(Space::Field, id.0)? {
            Slot::Field(f) => Some(*f),
            _ => None,
        }
    }

    /// Returns the named set, as relation and name, whose id is `id`.
    pub fn set_of(&self, id: CatSetId) -> Option<(RelId, &str)> {
        match self.holder(Space::Set, id.0)? {
            Slot::Set(r, n) => Some((*r, n.as_str())),
            _ => None,
        }
    }

    /// Returns the function whose id is `id`.
    pub fn function_of(&self, id: CatFunctionId) -> Option<FnId> {
        match self.holder(Space::Function, id.0)? {
            Slot::Function(f) => Some(*f),
            _ => None,
        }
    }

    /// Returns the unique or index, as relation and position among `RelationDef::indexes`, whose
    /// id is `id`.
    pub fn index_of(&self, id: CatIndexId) -> Option<(RelId, usize)> {
        match self.holder(Space::Index, id.0)? {
            Slot::Index(r, at) => Some((*r, *at)),
            _ => None,
        }
    }

    /// Returns the unique or index of a stored view, as function and position among
    /// `FunctionDef::indexes`, whose id is `id`.
    pub fn view_index_of(&self, id: CatIndexId) -> Option<(FnId, usize)> {
        match self.holder(Space::Index, id.0)? {
            Slot::ViewIndex(f, at) => Some((*f, *at)),
            _ => None,
        }
    }

    /// Returns the constraint or check whose id is `id`.
    pub fn denial_of(&self, id: CatConstraintId) -> Option<DenialIdx> {
        match self.holder(Space::Constraint, id.0)? {
            Slot::Constraint(at) => Some(DenialIdx::Constraint(ConstraintIdx::at(*at))),
            Slot::Check(at) => Some(DenialIdx::Check(CheckIdx::at(*at))),
            _ => None,
        }
    }

    /// Returns the generated constraint whose id is `id`.
    pub fn rule_of(&self, id: CatConstraintId) -> Option<Rule> {
        match self.holder(Space::Constraint, id.0)? {
            Slot::Rule(r) => Some(*r),
            _ => None,
        }
    }

    pub fn rule_id(&self, r: Rule) -> Option<CatConstraintId> {
        self.get(|l| &l.rules, &r)
    }

    pub fn rule_ids(&self) -> impl Iterator<Item = (Rule, CatConstraintId)> + '_ {
        self.each(|l| &l.rules).map(|(&r, &id)| (r, id))
    }

    /// Returns the aggregate, as position among `Schema::aggregates`, whose id is `id`.
    pub fn aggregate_of(&self, id: CatFunctionId) -> Option<usize> {
        match self.holder(Space::Function, id.0)? {
            Slot::Aggregate(at) => Some(*at),
            _ => None,
        }
    }

    pub fn type_ids(&self) -> impl Iterator<Item = (TypeId, CatTypeId)> + '_ {
        self.each(|l| &l.types).map(|(&t, &id)| (t, id))
    }

    pub fn ctor_ids(&self) -> impl Iterator<Item = (CtorRef, CatCtorId)> + '_ {
        self.each(|l| &l.ctors).map(|(&c, &id)| (c, id))
    }

    /// Returns each constructor of `def` by index.
    pub fn type_ctor_ids(&self, def: TypeId) -> impl Iterator<Item = (CtorRef, CatCtorId)> + '_ {
        self.range(|l| &l.ctors, CtorRef::all_of(def))
            .map(|(&c, &id)| (c, id))
    }

    /// Returns each field of `def`, the header's first, then each constructor's own by position.
    pub fn type_field_ids(&self, def: TypeId) -> impl Iterator<Item = (FieldRef, CatFieldId)> + '_ {
        self.range(|l| &l.fields, FieldRef::all_of(def))
            .map(|(&f, &id)| (f, id))
    }

    pub fn relation_ids(&self) -> impl Iterator<Item = (RelId, CatRelId)> + '_ {
        self.each(|l| &l.relations).map(|(&r, &id)| (r, id))
    }

    pub fn field_ids(&self) -> impl Iterator<Item = (FieldRef, CatFieldId)> + '_ {
        self.each(|l| &l.fields).map(|(&f, &id)| (f, id))
    }

    pub fn set_ids(&self) -> impl Iterator<Item = SetId<'_>> {
        self.each(|l| &l.sets).map(|((r, n), &id)| SetId {
            rel: *r,
            name: n,
            id,
        })
    }

    pub fn key_ids(&self) -> impl Iterator<Item = (RelId, CatIndexId)> + '_ {
        self.each(|l| &l.keys).map(|(&r, &id)| (r, id))
    }

    /// Returns each unique and index by relation and position among `RelationDef::indexes`.
    pub fn index_ids(&self) -> impl Iterator<Item = ((RelId, usize), CatIndexId)> + '_ {
        self.each(|l| &l.indexes).map(|(&i, &id)| (i, id))
    }

    /// Returns each unique and index of `rel` by position among `RelationDef::indexes`.
    pub fn relation_index_ids(&self, rel: RelId) -> impl Iterator<Item = (usize, CatIndexId)> + '_ {
        self.range(|l| &l.indexes, (rel, 0)..=(rel, usize::MAX))
            .map(|(&(_, at), &id)| (at, id))
    }

    pub fn implied_ids(&self) -> impl Iterator<Item = ImpliedId> + '_ {
        self.each(|l| &l.implied)
            .map(|(&(rel, field), &id)| ImpliedId { rel, field, id })
    }

    pub fn generated_ids(&self) -> impl Iterator<Item = (RelId, CatDefaultId)> + '_ {
        self.each(|l| &l.generated).map(|(&r, &id)| (r, id))
    }

    /// Returns each default by relation and the field it fills.
    pub fn default_ids(&self) -> impl Iterator<Item = ((RelId, FieldRef), CatDefaultId)> + '_ {
        self.each(|l| &l.defaults).map(|(&d, &id)| (d, id))
    }

    pub fn computed_ids(&self) -> impl Iterator<Item = ((RelId, usize), CatComputedId)> + '_ {
        self.each(|l| &l.computed).map(|(&c, &id)| (c, id))
    }

    pub fn function_ids(&self) -> impl Iterator<Item = (FnId, CatFunctionId)> + '_ {
        self.each(|l| &l.functions).map(|(&f, &id)| (f, id))
    }

    pub fn aggregate_ids(&self) -> impl Iterator<Item = (usize, CatFunctionId)> + '_ {
        self.each(|l| &l.aggregates).map(|(&i, &id)| (i, id))
    }

    pub fn constraint_ids(&self) -> impl Iterator<Item = (ConstraintIdx, CatConstraintId)> + '_ {
        self.each(|l| &l.constraints)
            .map(|(&i, &id)| (ConstraintIdx::at(i), id))
    }

    pub fn check_ids(&self) -> impl Iterator<Item = (CheckIdx, CatConstraintId)> + '_ {
        self.each(|l| &l.checks)
            .map(|(&i, &id)| (CheckIdx::at(i), id))
    }

    pub fn view_ids(&self) -> impl Iterator<Item = (FnId, CatRelId)> + '_ {
        self.each(|l| &l.views).map(|(&f, &id)| (f, id))
    }

    /// Give the object at `slot` the id whose stored form is `id`.
    ///
    /// Preconditions: no other object of `slot`'s space holds `id`.
    pub fn set(&mut self, slot: &Slot, id: u64) {
        self.forget(slot);
        if let Some(other) = self.holder(slot.space(), id) {
            panic!(
                "no two objects of a schema share a catalog id: {other:?} and {slot:?} hold {id}"
            );
        }
        self.own.set(slot, id);
    }

    /// Returns the stored form of the id of the object at `slot`.
    pub fn slot_id(&self, slot: &Slot) -> Option<u64> {
        self.own.slot_id(slot).or_else(|| self.engine.slot_id(slot))
    }

    /// Remove the id of the object at `slot`.
    pub fn forget(&mut self, slot: &Slot) {
        self.own.forget(slot);
        if self.engine.slot_id(slot).is_some() {
            Arc::make_mut(&mut self.engine).forget(slot);
        }
    }
}

impl Layer {
    /// Give the object at `slot`, which has no id, the id whose stored form is `id`.
    fn set(&mut self, slot: &Slot, id: u64) {
        self.held.insert(slot.space().obj(id), slot.clone());
        match slot.clone() {
            Slot::Type(t) => drop(self.types.insert(t, CatTypeId(id))),
            Slot::Ctor(c) => drop(self.ctors.insert(c, CatCtorId(id))),
            Slot::Relation(r) => drop(self.relations.insert(r, CatRelId(id))),
            Slot::Field(f) => drop(self.fields.insert(f, CatFieldId(id))),
            Slot::Set(r, s) => drop(self.sets.insert((r, s), CatSetId(id))),
            Slot::Function(f) => drop(self.functions.insert(f, CatFunctionId(id))),
            Slot::Key(r) => drop(self.keys.insert(r, CatIndexId(id))),
            Slot::Index(r, i) => drop(self.indexes.insert((r, i), CatIndexId(id))),
            Slot::Implied(r, f) => drop(self.implied.insert((r, f), CatIndexId(id))),
            Slot::Generated(r) => drop(self.generated.insert(r, CatDefaultId(id))),
            Slot::Default(r, f) => drop(self.defaults.insert((r, f), CatDefaultId(id))),
            Slot::Computed(r, i) => drop(self.computed.insert((r, i), CatComputedId(id))),
            Slot::Aggregate(i) => drop(self.aggregates.insert(i, CatFunctionId(id))),
            Slot::Constraint(i) => drop(self.constraints.insert(i, CatConstraintId(id))),
            Slot::Check(i) => drop(self.checks.insert(i, CatConstraintId(id))),
            Slot::View(f) => drop(self.views.insert(f, CatRelId(id))),
            Slot::ViewKey(f) => drop(self.view_keys.insert(f, CatIndexId(id))),
            Slot::ViewIndex(f, i) => drop(self.view_indexes.insert((f, i), CatIndexId(id))),
            Slot::ViewType(f) => drop(self.view_types.insert(f, CatTypeId(id))),
            Slot::ViewCtor(f) => drop(self.view_ctors.insert(f, CatCtorId(id))),
            Slot::ViewField(f, n) => drop(self.view_fields.insert((f, n), CatFieldId(id))),
            Slot::Rule(r) => drop(self.rules.insert(r, CatConstraintId(id))),
        }
    }

    fn slot_id(&self, slot: &Slot) -> Option<u64> {
        match slot.clone() {
            Slot::Type(t) => self.types.get(&t).map(|x| x.0),
            Slot::Ctor(c) => self.ctors.get(&c).map(|x| x.0),
            Slot::Relation(r) => self.relations.get(&r).map(|x| x.0),
            Slot::Field(f) => self.fields.get(&f).map(|x| x.0),
            Slot::Set(r, s) => self.sets.get(&(r, s)).map(|x| x.0),
            Slot::Function(f) => self.functions.get(&f).map(|x| x.0),
            Slot::Key(r) => self.keys.get(&r).map(|x| x.0),
            Slot::Index(r, i) => self.indexes.get(&(r, i)).map(|x| x.0),
            Slot::Implied(r, f) => self.implied.get(&(r, f)).map(|x| x.0),
            Slot::Generated(r) => self.generated.get(&r).map(|x| x.0),
            Slot::Default(r, f) => self.defaults.get(&(r, f)).map(|x| x.0),
            Slot::Computed(r, i) => self.computed.get(&(r, i)).map(|x| x.0),
            Slot::Aggregate(i) => self.aggregates.get(&i).map(|x| x.0),
            Slot::Constraint(i) => self.constraints.get(&i).map(|x| x.0),
            Slot::Check(i) => self.checks.get(&i).map(|x| x.0),
            Slot::View(f) => self.views.get(&f).map(|x| x.0),
            Slot::ViewKey(f) => self.view_keys.get(&f).map(|x| x.0),
            Slot::ViewIndex(f, i) => self.view_indexes.get(&(f, i)).map(|x| x.0),
            Slot::ViewType(f) => self.view_types.get(&f).map(|x| x.0),
            Slot::ViewCtor(f) => self.view_ctors.get(&f).map(|x| x.0),
            Slot::ViewField(f, n) => self.view_fields.get(&(f, n)).map(|x| x.0),
            Slot::Rule(r) => self.rules.get(&r).map(|x| x.0),
        }
    }

    fn forget(&mut self, slot: &Slot) {
        let old = match slot.clone() {
            Slot::Type(t) => self.types.remove(&t).map(u64::from),
            Slot::Ctor(c) => self.ctors.remove(&c).map(u64::from),
            Slot::Relation(r) => self.relations.remove(&r).map(u64::from),
            Slot::Field(f) => self.fields.remove(&f).map(u64::from),
            Slot::Set(r, s) => self.sets.remove(&(r, s)).map(u64::from),
            Slot::Function(f) => self.functions.remove(&f).map(u64::from),
            Slot::Key(r) => self.keys.remove(&r).map(u64::from),
            Slot::Index(r, i) => self.indexes.remove(&(r, i)).map(u64::from),
            Slot::Implied(r, f) => self.implied.remove(&(r, f)).map(u64::from),
            Slot::Generated(r) => self.generated.remove(&r).map(u64::from),
            Slot::Default(r, f) => self.defaults.remove(&(r, f)).map(u64::from),
            Slot::Computed(r, i) => self.computed.remove(&(r, i)).map(u64::from),
            Slot::Aggregate(i) => self.aggregates.remove(&i).map(u64::from),
            Slot::Constraint(i) => self.constraints.remove(&i).map(u64::from),
            Slot::Check(i) => self.checks.remove(&i).map(u64::from),
            Slot::View(f) => self.views.remove(&f).map(u64::from),
            Slot::ViewKey(f) => self.view_keys.remove(&f).map(u64::from),
            Slot::ViewIndex(f, i) => self.view_indexes.remove(&(f, i)).map(u64::from),
            Slot::ViewType(f) => self.view_types.remove(&f).map(u64::from),
            Slot::ViewCtor(f) => self.view_ctors.remove(&f).map(u64::from),
            Slot::ViewField(f, n) => self.view_fields.remove(&(f, n)).map(u64::from),
            Slot::Rule(r) => self.rules.remove(&r).map(u64::from),
        };
        if let Some(old) = old {
            self.held.remove(&slot.space().obj(old));
        }
    }
}

/// The first id the log gives in every space.
pub const FIRST_LOG_ID: u64 = 1024;

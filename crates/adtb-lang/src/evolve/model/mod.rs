//! Hold a source as declarations keyed by catalog id, and apply migration operators to it as
//! functions of that model.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::expected::ExpectedParts;
use super::{LogGrant, Source, State};
use crate::ast::{self, MigrationFile};
use crate::ids::{FIRST_LOG_ID, Obj, Space};
use crate::schema::{Adder, AheadKind, ObjectKey};

mod admin;
mod apply;
mod arms;
mod clause;
mod ctor;
mod decl;
mod defaults;
mod extend;
mod field;
mod indexes;
mod inverse;
mod lift;
mod moved;
mod naming;
mod op;
mod principal;
mod print;
mod reselect;
mod revert;
mod run;
mod slots;
mod source;
mod structural;
mod term;
#[cfg(test)]
mod tests;
mod undo;

pub(super) use apply::Migrated;
use decl::{cat_ctor, cat_field, cat_rel, cat_type};
use naming::Holder;
pub(super) use revert::{Replay, logged_file, replay};
pub(in crate::evolve) use term::Term;
use term::{Fine, Origin};

/// Objects by catalog id, each shared by every version of the map that holds it as it is.
#[derive(Debug)]
struct Shared<T>(Arc<BTreeMap<u64, Arc<T>>>);

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Shared<T> {
        Shared(self.0.clone())
    }
}

impl<T> Default for Shared<T> {
    fn default() -> Shared<T> {
        Shared(Arc::default())
    }
}

impl<T: Clone> Shared<T> {
    fn get(&self, id: &u64) -> Option<&T> {
        self.0.get(id).map(|x| &**x)
    }

    fn get_mut(&mut self, id: &u64) -> Option<&mut T> {
        self.0.contains_key(id).then_some(())?;
        Arc::make_mut(&mut self.0).get_mut(id).map(Arc::make_mut)
    }

    fn contains_key(&self, id: &u64) -> bool {
        self.0.contains_key(id)
    }

    fn insert(&mut self, id: u64, x: T) {
        Arc::make_mut(&mut self.0).insert(id, Arc::new(x));
    }

    fn remove(&mut self, id: &u64) {
        if self.0.contains_key(id) {
            Arc::make_mut(&mut self.0).remove(id);
        }
    }

    fn iter(&self) -> impl Iterator<Item = (&u64, &T)> {
        self.0.iter().map(|(id, x)| (id, &**x))
    }

    fn keys(&self) -> impl Iterator<Item = &u64> {
        self.0.keys()
    }

    fn values(&self) -> impl Iterator<Item = &T> {
        self.0.values().map(|x| &**x)
    }

    /// Returns, to change, each object `wanted` is true of.
    fn where_mut<'a>(
        &'a mut self,
        wanted: impl Fn(u64, &T) -> bool + 'a,
    ) -> impl Iterator<Item = (u64, &'a mut T)> + 'a {
        let any = self.iter().any(|(&id, x)| wanted(id, x));
        let entries = any.then(|| Arc::make_mut(&mut self.0).iter_mut());
        (entries.into_iter().flatten())
            .filter(move |(id, x)| wanted(**id, x))
            .map(|(&id, x)| (id, Arc::make_mut(x)))
    }

    /// Returns the id of each object this map holds and `before` does not hold as it is, `None` when
    /// `before` holds one this map does not.
    fn changed(&self, before: &Shared<T>) -> Option<Vec<u64>> {
        if Arc::ptr_eq(&self.0, &before.0) {
            return Some(Vec::new());
        }
        let mut was = before.0.iter().peekable();
        let mut out = Vec::new();
        for (id, x) in self.0.iter() {
            match was.next_if(|(w, _)| *w <= id) {
                Some((w, _)) if w < id => return None,
                Some((_, w)) if Arc::ptr_eq(w, x) => {}
                _ => out.push(*id),
            }
        }
        was.next().is_none().then_some(out)
    }
}

impl<T: Clone> std::ops::Index<&u64> for Shared<T> {
    type Output = T;

    fn index(&self, id: &u64) -> &T {
        self.get(id).expect("the map holds the object")
    }
}

/// A computed field of a relation variable, by id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ComputedOf {
    relation: u64,
    field: u64,
}

/// A constructor of the type a relation variable is over, by id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CtorOf {
    relation: u64,
    ctor: u64,
}

/// A source as a model: every declaration of the user modules, each object held by its catalog
/// id, with the write states, grants and id counters of the source.
///
/// A name written inside a declaration is held as the ids of the objects it resolves to, so a
/// declaration prints each name it writes as that object's name now.
#[derive(Clone, Debug, Default)]
pub(super) struct Model {
    /// The uniques and indexes added while the declarations did not build, and the first default
    /// of each `add default` applied then, by their space and id.
    unbuilt_clauses: BTreeSet<Obj>,
    /// The computed fields added or redefined while the declarations did not build, by their
    /// relation variable and id.
    computed_unbuilt: BTreeSet<ComputedOf>,
    /// The canonical form the first build after it gave each computed field added or redefined
    /// while the declarations did not build, by its id.
    gave_computed: BTreeMap<u64, Option<String>>,
    /// What the first build after it gave each unique, index or default added while the
    /// declarations did not build, by its space and id.
    gave_clauses: BTreeMap<Obj, run::Gave>,
    modules: BTreeSet<String>,
    installed: BTreeSet<String>,
    /// The declarations in source order; declaration `i` prints file `i`.
    decls: Vec<Arc<Decl>>,
    types: Shared<TypeM>,
    ctors: Shared<CtorM>,
    fields: Shared<FieldM>,
    relations: Shared<RelM>,
    sets: Shared<SetM>,
    /// Functions and aggregates.
    functions: Shared<Body>,
    /// Constraints and checks.
    denials: Shared<Body>,
    /// Stored views, by the id of the relation variable each holds.
    stores: Shared<StoreM>,
    states: Arc<BTreeMap<CtorOf, State>>,
    value_states: Arc<BTreeMap<u64, State>>,
    grants: Vec<LogGrant>,
    next: BTreeMap<Space, u64>,
    version: u64,
    /// The log: each migration's number, module, text and count of operators.
    log: Arc<Vec<LogM>>,
    /// Each relation variable an operator of the migration being applied adds.
    ahead: Vec<AheadM>,
    /// The packages and release data an `install` or `adopt tzdb` may name, by file.
    packages: Arc<BTreeMap<String, String>>,
    /// The grants a structural operator of the migration being applied could not carry, which
    /// a later grant of it must state.
    unstated: Vec<crate::evolve::carry::Unstated>,
    /// Each declaration an operator added while the declarations did not build, by its key in
    /// [`Item::Held`], until they build.
    held: BTreeMap<u64, HeldM>,
    /// The declarations whose terms an operator wrote as text while the declarations did not
    /// build, each lifted again once they build.
    unlifted: Vec<Item>,
    /// The declaration each held one became once the declarations built, by its key.
    lifted: BTreeMap<u64, Item>,
    /// The id of each named object a held declaration declares, by its key, given when the
    /// operator adding it applied.
    held_ids: BTreeMap<ObjectKey, u64>,
    /// The id of each constraint the schema generates, by its key, as the last build the model
    /// adopted gave it.
    rules: Arc<BTreeMap<ObjectKey, u64>>,
    /// Each unique and index the operator being applied gave a new id as the image of others,
    /// with their ids.
    images: BTreeMap<u64, Vec<u64>>,
    /// The log as the source the model was lifted from holds it, with the source before each
    /// migration.
    logged: Arc<Vec<super::Logged>>,
    /// While the operators being applied replay a logged migration as an inverse, the id each
    /// object the inverse created again takes, by the id it had.
    replaying: Option<inverse::Recreated>,
    /// The text each declaration takes within the step of the structural operator being applied
    /// as an inverse, set before that operator first builds.
    restating: Vec<(Item, String)>,
    /// The key the next arm an operator writes takes.
    next_arm: u64,
    /// The target of each arm an operator wrote while the declarations did not build, by its
    /// key, until they build.
    arms: BTreeMap<u64, Item>,
    /// The canonical form each arm of [`Model::arms`] took once the declarations built, `None`
    /// when its target no longer held it or a name of it did not resolve, or why it could not
    /// be read.
    arms_written: BTreeMap<u64, Result<Option<String>, String>>,
    /// The names of the text of the migration being applied that its operators copied.
    naming: Arc<naming::Naming>,
    parsed: super::memo::ParsedMemo,
    /// The last build of declarations each object of which had its id, or took it by it.
    last: extend::LastBuild,
}

/// A declaration held as its text: the name it is found by and its text without the module
/// header.
#[derive(Clone, Debug)]
struct HeldM {
    name: String,
    text: String,
    /// Whether it takes its first write states once it lifts.
    enabling: bool,
}

/// A relation variable an operator of the migration being applied adds: named `name` in module
/// `module`, `typed` when the migration also adds its type. Or a type or function a refused
/// operator of it would have declared, by `kind`.
#[derive(Clone, Debug)]
struct AheadM {
    module: Arc<str>,
    name: Arc<str>,
    typed: bool,
    by: Adder,
    added: Added,
    kind: AheadKind,
}

impl AheadM {
    /// Returns `e`, its adding operator not applied yet.
    fn of(e: &super::Expected) -> AheadM {
        let ExpectedParts {
            module,
            relation: name,
            typed,
            by,
        } = e.parts();
        AheadM {
            module: module.into(),
            name: name.into(),
            typed,
            by,
            added: Added::Not,
            kind: AheadKind::Relation,
        }
    }
}

/// Whether the operator adding an [`AheadM`] has applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Added {
    Not,
    Applying,
    /// It was refused: its name stays bound, poisoned, to the end of the migration.
    Refused,
    /// It has, adding the relation variable of this id.
    As(u64),
}

/// A migration of the log, as its number, module, text and count of operators.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LogM {
    number: u64,
    module: String,
    text: String,
    operators: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Decl {
    module: String,
    item: Item,
}

/// A declaration, by the id of the object it declares.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Item {
    Type(u64),
    Relation(u64),
    Set(u64),
    Fn(u64),
    Aggregate(u64),
    Constraint(u64),
    Check(u64),
    /// A stored view, by its relation variable.
    Store(u64),
    /// A declaration of this kind not lifted yet, by its key in [`Model::held`].
    Held(op::Kind, u64),
}

#[derive(Clone, Debug)]
struct TypeM {
    name: String,
    params: Vec<String>,
    ordered: bool,
    /// The header's fields; `None` when the declaration writes no header.
    header: Option<Vec<u64>>,
    body: TypeBody,
}

#[derive(Clone, Debug)]
enum TypeBody {
    /// A newtype over `base`, with its one constructor.
    New {
        ctor: u64,
        base: Term,
        domain: Option<Term>,
    },
    /// A record, its one constructor named after the type.
    Record {
        ctor: u64,
    },
    Ctors(Vec<u64>),
}

#[derive(Clone, Debug)]
struct CtorM {
    ty: u64,
    name: String,
    /// `None` for a constructor written without braces.
    fields: Option<Vec<u64>>,
}

#[derive(Clone, Debug)]
struct FieldM {
    /// The type, for a header field, or the constructor.
    owner: u64,
    name: String,
    ty: Term,
    action: Option<Term>,
}

#[derive(Clone, Debug)]
struct RelM {
    name: String,
    ty: Term,
    clauses: indexes::Clauses,
    defaults: defaults::Defaults,
    /// The index each reference field implies, by the field.
    implied: BTreeMap<Implied, u64>,
}

/// A reference field that implies an index: by its catalog id, or, for a field of a prelude or
/// engine type, which holds no catalog id, by the qualified type's and the field's names.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Implied {
    Field(u64),
    Builtin(String, String),
}

/// A clause of a relation variable. An id is `None` only inside the operator that made the
/// clause, until a build or the operator's end gives it the next id of its space.
#[derive(Clone, Debug)]
enum ClauseM {
    Key {
        id: Option<u64>,
        fields: Vec<Term>,
        /// Whether the fields are written in parentheses.
        listed: bool,
        generate: Option<(String, Option<u64>)>,
    },
    Volatile,
    Index(indexes::IndexRef),
    Computed {
        id: Option<u64>,
        name: String,
        ty: Term,
        expr: Term,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum IndexKind {
    Unique,
    Plain,
    Interval,
}

impl IndexKind {
    /// Returns how a unique or index of this kind is written.
    fn word(self) -> &'static str {
        match self {
            IndexKind::Unique => "unique",
            IndexKind::Plain => "index",
            IndexKind::Interval => "interval index",
        }
    }
}

#[derive(Clone, Debug)]
struct SetM {
    relation: u64,
    name: String,
    members: Vec<Term>,
}

/// A function, aggregate, constraint or check: its name and the text after it.
#[derive(Clone, Debug)]
struct Body {
    name: String,
    rest: Term,
}

/// A stored view: the function it stores, the text after the view's name, and the ids of the
/// objects it declares.
#[derive(Clone, Debug)]
struct StoreM {
    function: u64,
    /// The function's name as the declaration writes it.
    written: String,
    rest: Term,
    ids: BTreeMap<ViewSlot, u64>,
}

/// An object a stored view declares.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ViewSlot {
    Key,
    Index(usize),
    Type,
    Ctor,
    Field(String),
}

impl LogM {
    fn of(l: &super::Logged) -> LogM {
        LogM {
            number: l.number(),
            module: l.module().to_string(),
            text: l.text().to_string(),
            operators: l.operators().len(),
        }
    }
}

impl Model {
    /// Hold each relation variable an `add relation` of `m` adds as one its operator has not
    /// added yet.
    fn expecting(&mut self, m: &MigrationFile) {
        let adds = super::expected::adds(&m.module.text, &m.operators, Adder::Operator);
        self.ahead = adds.iter().map(AheadM::of).collect();
    }

    /// Set whether the operator `by` has added its relation variable.
    fn mark(&mut self, by: Adder, added: Added) {
        for e in self.ahead.iter_mut().filter(|e| e.by == by) {
            e.added = added;
        }
    }

    /// Refuse when an id taken so far, by an operator or a build, lies past its space's width:
    /// 32 bits for types, constructors, relation variables and indexes, 63 for the others.
    fn ids_fit(&self) -> op::Res<()> {
        for (&space, &next) in &self.next {
            let (bits, kind) = match space {
                Space::Shared => (32, "type, constructor and relation"),
                Space::Index => (32, "unique and index"),
                Space::Field => (63, "field"),
                Space::Set => (63, "named set"),
                Space::Constraint => (63, "constraint and check"),
                Space::Function => (63, "function"),
                Space::Default => (63, "default"),
                Space::Computed => (63, "computed field"),
            };
            if next.saturating_sub(1) >> bits != 0 {
                return op::refuse(format!("no {kind} id is left: those ids fit {bits} bits"));
            }
        }
        Ok(())
    }

    /// Give each key, generator, unique, index and computed field an operator made or changed
    /// without an id a fresh one, in the order of their relation variables' ids and their clauses.
    fn identify(&mut self) {
        let mut next = std::mem::take(&mut self.next);
        let images = &mut self.images;
        let mut fresh = |space: Space| {
            let n = next.entry(space).or_insert(FIRST_LOG_ID);
            *n += 1;
            *n - 1
        };
        for (_, rel) in self.relations.where_mut(|_, rel| rel.lacks_id()) {
            rel.identify(&mut fresh, images);
        }
        self.next = next;
    }

    /// Returns each unique and index the operator that left this model gave a new id as the image
    /// of others, with their ids.
    fn step_images(&self) -> BTreeMap<u64, Vec<u64>> {
        self.images.clone()
    }

    /// Returns the next id of `space`, taking it.
    fn fresh(&mut self, space: Space) -> u64 {
        let n = self.next.entry(space).or_insert(FIRST_LOG_ID);
        *n += 1;
        *n - 1
    }

    /// Returns the name the object of `obj` has now, `None` for an object the model does not
    /// hold or one without a name.
    fn name(&self, obj: Obj) -> Option<&str> {
        let Obj { space, id } = obj;
        match space {
            Space::Shared => self
                .types
                .get(&id)
                .map(|t| t.name.as_str())
                .or_else(|| self.ctors.get(&id).map(|c| c.name.as_str()))
                .or_else(|| self.relations.get(&id).map(|r| r.name.as_str())),
            Space::Field => self.fields.get(&id).map(|f| f.name.as_str()),
            Space::Set => self.sets.get(&id).map(|s| s.name.as_str()),
            Space::Function => self.functions.get(&id).map(|f| f.name.as_str()),
            Space::Constraint => self.denials.get(&id).map(|c| c.name.as_str()),
            Space::Computed => self.relations.values().find_map(|r| {
                r.clauses.iter().find_map(|c| match c {
                    ClauseM::Computed { id: x, name, .. } if *x == Some(id) => Some(name.as_str()),
                    _ => None,
                })
            }),
            Space::Index | Space::Default => None,
        }
    }

    /// Returns the module of the declaration declaring the object of `obj`.
    fn module_of(&self, obj: Obj) -> Option<&str> {
        let Obj { space, id } = obj;
        let item = match space {
            Space::Shared if self.types.contains_key(&id) => Item::Type(id),
            Space::Shared if self.relations.contains_key(&id) => Item::Relation(id),
            Space::Shared if self.stores.contains_key(&id) => Item::Store(id),
            Space::Shared => Item::Type(self.ctors.get(&id)?.ty),
            Space::Set => Item::Relation(self.sets.get(&id)?.relation),
            Space::Function => {
                return self
                    .decls
                    .iter()
                    .find(|d| matches!(d.item, Item::Fn(x) | Item::Aggregate(x) if x == id))
                    .map(|d| d.module.as_str());
            }
            Space::Constraint => {
                return self
                    .decls
                    .iter()
                    .find(|d| matches!(d.item, Item::Constraint(x) | Item::Check(x) if x == id))
                    .map(|d| d.module.as_str());
            }
            Space::Field | Space::Index | Space::Default | Space::Computed => return None,
        };
        self.decls
            .iter()
            .find(|d| d.item == item)
            .map(|d| d.module.as_str())
    }

    /// Returns the position of the declaration `item`.
    fn decl_at(&self, item: Item) -> Option<usize> {
        self.decls.iter().position(|d| d.item == item)
    }

    /// Returns the type a field belongs to.
    fn field_type(&self, field: u64) -> Option<u64> {
        let owner = self.fields.get(&field)?.owner;
        if self.types.contains_key(&owner) {
            Some(owner)
        } else {
            self.ctors.get(&owner).map(|c| c.ty)
        }
    }

    /// Returns whether a declaration holds a name of dropped objects no operator added again.
    fn dropped_names(&self) -> bool {
        let mut dropped = false;
        self.each_term(&mut |t| dropped |= t.dropped());
        dropped || self.relations.values().any(RelM::names_gone)
    }

    /// Hold each name of an object `before` held and this model does not by the object's key,
    /// and each such name whose key this model holds by the object of that key.
    fn rebind(&mut self, before: &Model) {
        let held = |o: Obj| o.id < FIRST_LOG_ID || self.holds(o);
        let loose = |t: &Term| t.dropped() || !t.objects().all(held);
        let mut any = false;
        self.each_term(&mut |t| any |= loose(t));
        if !any && !(self.relations.values()).any(|rel| rel.loose_scopes(&held)) {
            return;
        }
        let was: BTreeMap<Obj, ObjectKey> = before
            .named_keys()
            .into_iter()
            .map(|(k, id)| (k.kind().space().obj(id), k))
            .collect();
        let now: BTreeMap<ObjectKey, Obj> = self
            .named_keys()
            .into_iter()
            .map(|(k, id)| {
                let o = k.kind().space().obj(id);
                (k, o)
            })
            .collect();
        let live: BTreeSet<Obj> = now.values().copied().collect();
        let live = |o: Obj| live.contains(&o);
        let held = |o: Obj| o.id < FIRST_LOG_ID || live(o);
        self.terms_where(&|t| t.dropped() || !t.objects().all(held), &mut |t| {
            t.rebind(&was, &now, &live);
        });
        let reach = |o: Obj| match o {
            Obj {
                space: Space::Set,
                id: s,
            } => before.set_reach(s),
            Obj { id: c, .. } => vec![c],
        };
        for (_, rel) in (self.relations).where_mut(|_, rel| rel.loose_scopes(&held)) {
            rel.rebind_scopes(&was, &now, &live, &reach);
        }
    }

    /// Hold each name of the relation variable `by` adds by `relation`, its id.
    fn hold_added(&mut self, by: Adder, relation: u64) {
        self.terms_where(&|t| t.waits_for(by), &mut |t| t.added(by, relation));
    }

    /// Call `f` on every term of every declaration.
    fn each_term(&self, f: &mut dyn FnMut(&Term)) {
        fn each<T: Written + Clone>(of: &Shared<T>, f: &mut dyn FnMut(&Term)) {
            of.values().for_each(|x| x.terms(f));
        }
        each(&self.types, f);
        each(&self.fields, f);
        each(&self.relations, f);
        each(&self.sets, f);
        each(&self.functions, f);
        each(&self.denials, f);
        each(&self.stores, f);
    }

    /// Call `f` on every term of each declaration, constructor and field holding one `wanted` is
    /// true of.
    fn terms_where(&mut self, wanted: &dyn Fn(&Term) -> bool, f: &mut dyn FnMut(&mut Term)) {
        fn change<T: Written + Clone>(
            of: &mut Shared<T>,
            wanted: &dyn Fn(&Term) -> bool,
            f: &mut dyn FnMut(&mut Term),
        ) {
            (of.where_mut(|_, x| x.any(wanted))).for_each(|(_, x)| x.terms_mut(f));
        }
        change(&mut self.types, wanted, f);
        change(&mut self.fields, wanted, f);
        change(&mut self.relations, wanted, f);
        change(&mut self.sets, wanted, f);
        change(&mut self.functions, wanted, f);
        change(&mut self.denials, wanted, f);
        change(&mut self.stores, wanted, f);
    }

    /// Returns the name stored view `v` prints: its function's now, or as written once the
    /// function is gone.
    fn store_name(&self, v: u64) -> &str {
        let st = &self.stores[&v];
        self.functions
            .get(&st.function)
            .map_or(st.written.as_str(), |f| f.name.as_str())
    }

    /// Returns the constructors of type `t`, in declaration order.
    fn ctors_of(&self, t: u64) -> Vec<u64> {
        match self.types.get(&t).map(|t| &t.body) {
            Some(TypeBody::New { ctor, .. } | TypeBody::Record { ctor }) => vec![*ctor],
            Some(TypeBody::Ctors(cs)) => cs.clone(),
            None => Vec::new(),
        }
    }

    /// Returns every field of type `t`: the header's, then each constructor's.
    fn fields_of(&self, t: u64) -> Vec<u64> {
        let Some(ty) = self.types.get(&t) else {
            return Vec::new();
        };
        let mut out: Vec<u64> = ty.header.iter().flatten().copied().collect();
        for c in self.ctors_of(t) {
            out.extend(self.ctors[&c].fields.iter().flatten().copied());
        }
        out
    }
}

/// Returns the model of `src`, or why it has none.
pub(super) fn of(src: &Source) -> Result<Model, String> {
    lift::source(src)
}

/// Apply migration `m`, whose text is `text`, to the model of `src` as
/// [`Model::migrate_keeping`] does.
///
/// Fail with an internal diagnostic when `src` does not lift or the model fails on the migration.
pub(super) fn migrated(
    src: &Source,
    m: &MigrationFile,
    text: &str,
    kept: &[super::Kept],
    new_text: bool,
    naming: bool,
) -> Result<Migrated, crate::span::Diag> {
    of(src)
        .map_err(|e| fault(format!("the source does not lift: {e}")))?
        .migrate_keeping(m, text, kept, new_text, naming)
        .map_err(fault)
}

/// Returns the internal diagnostic of a failure `why` of the migration model.
pub(super) fn fault(why: String) -> crate::span::Diag {
    crate::span::Diag::internal(
        crate::span::Span::default(),
        format!("the migration model fails: {why}"),
    )
}

/// What a declaration, a constructor or a field holds as written.
trait Written {
    fn terms(&self, f: &mut dyn FnMut(&Term));

    /// Returns whether `wanted` is true of one of the terms.
    fn any(&self, wanted: &dyn Fn(&Term) -> bool) -> bool {
        let mut any = false;
        self.terms(&mut |t| any = any || wanted(t));
        any
    }

    /// Call `f` on each term [`Written::terms`] gives.
    ///
    /// Preconditions:
    /// - `f` changes only what the names it holds resolve to, never the term's pieces.
    fn terms_mut(&mut self, f: &mut dyn FnMut(&mut Term));
}

/// Implement [`Written`] for each type, `$x` one of it, by the iterators over its terms.
macro_rules! written {
    ($($of:ty: $x:ident => $terms:expr, $terms_mut:expr;)*) => {
        $(impl Written for $of {
            fn terms(&self, f: &mut dyn FnMut(&Term)) {
                let $x = self;
                $terms.for_each(f);
            }

            fn terms_mut(&mut self, f: &mut dyn FnMut(&mut Term)) {
                let $x = self;
                $terms_mut.for_each(f);
            }
        })*
    };
}

written! {
    FieldM: x => [&x.ty].into_iter().chain(&x.action), [&mut x.ty].into_iter().chain(&mut x.action);
    SetM: x => x.members.iter(), x.members.iter_mut();
    Body: x => [&x.rest].into_iter(), [&mut x.rest].into_iter();
    StoreM: x => [&x.rest].into_iter(), [&mut x.rest].into_iter();
}

impl Written for TypeM {
    fn terms(&self, f: &mut dyn FnMut(&Term)) {
        if let TypeBody::New { base, domain, .. } = &self.body {
            f(base);
            domain.iter().for_each(f);
        }
    }

    fn terms_mut(&mut self, f: &mut dyn FnMut(&mut Term)) {
        if let TypeBody::New { base, domain, .. } = &mut self.body {
            f(base);
            domain.iter_mut().for_each(f);
        }
    }
}

impl Written for RelM {
    fn terms(&self, f: &mut dyn FnMut(&Term)) {
        f(&self.ty);
        self.clause_terms(f);
        self.defaults.values().for_each(f);
    }

    fn terms_mut(&mut self, f: &mut dyn FnMut(&mut Term)) {
        f(&mut self.ty);
        self.clause_terms_mut(f);
        self.defaults.each_value_mut(f);
    }
}

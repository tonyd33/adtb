use std::collections::{BTreeMap, BTreeSet};

use crate::ast::{self, Decl, RelationClause};
use crate::ids::PRINCIPAL;
use crate::schema::{
    Atom, CtorRef, FieldRef, File, IndexDef, Ref, ReferenceIndex, Schema, ScopePart, Tree,
    TypeDefKind, Uniqueness, ValueDef, tree,
};
use crate::span::{FileId, Span};
use crate::types::*;

use super::key::{KeyKind, KeyName, ObjectKey, Owner, Part};
use super::named::anonymous_row;
use crate::ids::{
    ADDED_FIELDS, BESIDE, CatRelId, CatTypeId, CatalogIds, FIRST_ADDED_CTOR, FIRST_LOG_ID,
    RELATIONS, Rule, Slot, Space, TYPES,
};

/// What holds an object, before the ids of the objects are known.
#[derive(Clone, Debug)]
enum Holder {
    Module(String),
    Object(Slot),
}

/// A part of an object's key, before the ids of the objects it names are known.
#[derive(Clone, Debug)]
enum Named {
    Name(String),
    Token(String),
    Field(Slot),
    Ctor(Slot),
    Set(Slot),
    /// A field of an engine type, by its fixed id.
    FixedField(u64),
    /// A constructor of an engine type, by its fixed id.
    FixedCtor(u64),
    Element(Option<Tree<BTreeSet<ElementName>>>),
}

/// What a name of an index element resolves to, before the ids of the objects are known.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ElementName {
    Of(Slot),
    Fixed(Space, u64),
    Engine(String),
}

/// One object of a user module, with what its key names.
#[derive(Clone, Debug)]
pub struct Object {
    slot: Slot,
    kind: KeyKind,
    owner: Holder,
    parts: Vec<Named>,
}

impl Object {
    pub fn space(&self) -> Space {
        self.slot.space()
    }

    pub fn slot(&self) -> &Slot {
        &self.slot
    }

    /// Returns the round of [`placing`] that gives the object its id: after every object its key
    /// names. No key names an object of the last round.
    fn round(&self) -> u8 {
        if let Slot::Rule(_) = self.slot {
            return 3;
        }
        match self.space() {
            Space::Shared | Space::Field | Space::Function | Space::Constraint => 0,
            Space::Set | Space::Computed => 1,
            Space::Index | Space::Default => 2,
        }
    }

    /// Returns the object's key, `id` giving the id of each object it names.
    fn key(&self, id: &dyn Fn(&Slot) -> u64) -> ObjectKey {
        let owner = match &self.owner {
            Holder::Module(m) => Owner::Module(m.clone()),
            Holder::Object(s) => Owner::Object(s.space(), id(s)),
        };
        let name = |n: &ElementName| match n {
            ElementName::Of(s) => KeyName::Id(s.space(), id(s)),
            ElementName::Fixed(space, x) => KeyName::Id(*space, *x),
            ElementName::Engine(n) => KeyName::Engine(n.clone()),
        };
        let parts = self
            .parts
            .iter()
            .map(|p| match p {
                Named::Name(n) => Part::Name(n.clone()),
                Named::Token(t) => Part::Token(t.clone()),
                Named::Field(s) => Part::Field(id(s)),
                Named::Ctor(s) => Part::Ctor(id(s)),
                Named::Set(s) => Part::Set(id(s)),
                Named::FixedField(f) => Part::Field(*f),
                Named::FixedCtor(c) => Part::Ctor(*c),
                Named::Element(tree) => Part::Element(tree.as_ref().map(|t| {
                    t.iter()
                        .map(|a| match a {
                            Atom::Name(ns) => Atom::Name(ns.iter().map(name).collect()),
                            Atom::Bound(b) => Atom::Bound(*b),
                            Atom::Token(t) => Atom::Token(t.clone()),
                        })
                        .collect()
                })),
            })
            .collect();
        ObjectKey::new(self.kind, owner, parts)
    }
}

/// Returns the id of each of `objs`: the id `placed` gives its slot, else the id `known` holds
/// for its key, else the next id `next` gives its space.
///
/// Preconditions: `objs` are in creation order, and `outside` gives the id of each object a key of
/// theirs names that is none of them.
/// Postconditions: each space's new ids follow the order of `objs`.
pub fn placing(
    objs: &[Object],
    placed: &dyn Fn(&Slot) -> Option<u64>,
    outside: &dyn Fn(&Slot) -> Option<u64>,
    known: &BTreeMap<ObjectKey, u64>,
    next: &mut BTreeMap<Space, u64>,
) -> Vec<u64> {
    let mut ids: BTreeMap<Slot, u64> = BTreeMap::new();
    let mut seen: BTreeMap<ObjectKey, usize> = BTreeMap::new();
    let mut out = vec![0; objs.len()];
    let mut fresh = Vec::new();
    for round in 0..4 {
        for (at, o) in objs.iter().enumerate().filter(|(_, o)| o.round() == round) {
            let key = o.key(&|s| {
                (ids.get(s).copied().or_else(|| outside(s)))
                    .expect("an object a key names takes its id in an earlier round or before it")
            });
            let n = seen.entry(key.clone()).or_default();
            let key = key.nth(*n);
            *n += 1;
            let id = match placed(&o.slot).or_else(|| known.get(&key).copied()) {
                Some(id) => id,
                None => {
                    fresh.push(at);
                    UNPLACED - fresh.len() as u64
                }
            };
            ids.insert(o.slot.clone(), id);
            out[at] = id;
        }
    }
    fresh.sort_unstable();
    for at in fresh {
        let n = next.entry(objs[at].space()).or_insert(FIRST_LOG_ID);
        out[at] = *n;
        *n += 1;
    }
    out
}

/// The ids an object taking the next id of its space holds while the rounds of [`placing`] key
/// the objects after it, counting down: no catalog id, so no known key holds one.
const UNPLACED: u64 = u64::MAX;

/// Returns the key and the id of each of `objs`, each object taking the id `id` gives its slot,
/// `None` when `id` gives none for one of them.
///
/// Preconditions: `objs` are in creation order.
pub fn keyed(objs: &[Object], id: &dyn Fn(&Slot) -> Option<u64>) -> Option<Vec<(ObjectKey, u64)>> {
    let mut seen: BTreeMap<ObjectKey, usize> = BTreeMap::new();
    let mut out = Vec::with_capacity(objs.len());
    for o in objs {
        let held = id(&o.slot)?;
        let missing = std::cell::Cell::new(false);
        let key = o.key(&|s| {
            id(s).unwrap_or_else(|| {
                missing.set(true);
                0
            })
        });
        if missing.get() {
            return None;
        }
        let n = seen.entry(key.clone()).or_default();
        out.push((key.nth(*n), held));
        *n += 1;
    }
    Some(out)
}

/// The resolvers of the schema objects each element of a unique or index of a relation, then of a
/// view, names, by the span of each name.
pub(crate) type ElementRefs = (
    fn(&Schema, RelId, Option<&CtorSet>, &[ast::Expr]) -> (Vec<(Span, Ref)>, Vec<Span>),
    fn(&Schema, FnId, Option<&CtorSet>, &[ast::Expr]) -> (Vec<(Span, Ref)>, Vec<Span>),
);

/// The objects of a schema, in creation order.
struct Objects<'a> {
    schema: &'a Schema,
    /// The resolvers of elements when the keys of uniques and indexes hold their elements, which
    /// only a schema whose build ended can resolve.
    elements: Option<ElementRefs>,
    out: Vec<Object>,
}

impl Objects<'_> {
    fn push(&mut self, slot: Slot, kind: KeyKind, owner: Holder, parts: Vec<Named>) {
        self.out.push(Object {
            slot,
            kind,
            owner,
            parts,
        });
    }

    fn named(&mut self, slot: Slot, kind: KeyKind, owner: Holder, name: &str) {
        self.push(slot, kind, owner, vec![Named::Name(name.to_string())]);
    }
}

/// Returns where the id of each object the user modules of `files` declare goes, in creation
/// order.
fn slots(schema: &Schema, files: &[File]) -> Vec<Slot> {
    objects(schema, files, None, &|_| true)
        .into_iter()
        .map(|o| o.slot)
        .collect()
}

/// Every object the user modules of each file of `files` that `within` takes declare, in creation
/// order, each element of a unique or index keyed by what `elements` resolves its names to in
/// `schema`, and by nothing when `elements` is `None`.
pub(crate) fn objects(
    schema: &Schema,
    files: &[File],
    elements: Option<ElementRefs>,
    within: &dyn Fn(FileId) -> bool,
) -> Vec<Object> {
    let mut o = Objects {
        schema,
        elements,
        out: Vec::new(),
    };
    for (file, sf) in files {
        if file.is_engine() || !within(*file) {
            continue;
        }
        let Some(mid) = schema.module_named(&sf.module.text) else {
            continue;
        };
        let m = &sf.module.text;
        let module = || Holder::Module(m.clone());
        let values = &schema.module(mid).values;
        for d in &sf.decls {
            match d {
                Decl::Type(t) => o.type_objects(mid, m, t),
                Decl::Relation(r) => {
                    if let Some(&ValueDef::Relation(rel)) = values.get(&*r.name.name.text) {
                        o.relation_objects(m, rel, r);
                    }
                }
                Decl::Set(s) => {
                    if let Some(&ValueDef::Relation(rel)) = values.get(&*s.relation.text) {
                        o.named(
                            Slot::Set(rel, s.name.text.clone()),
                            KeyKind::Set,
                            Holder::Object(Slot::Relation(rel)),
                            &s.name.text,
                        );
                    }
                }
                Decl::Fn(f) => {
                    if let Some(&ValueDef::Function(id)) = values.get(&*f.name.text) {
                        o.named(
                            Slot::Function(id),
                            KeyKind::Function,
                            module(),
                            &f.name.text,
                        );
                    }
                }
                Decl::Aggregate(a) => {
                    if let Some(&ValueDef::Aggregate(i)) = values.get(&*a.name.text) {
                        o.named(
                            Slot::Aggregate(i as usize),
                            KeyKind::Function,
                            module(),
                            &a.name.text,
                        );
                    }
                }
                Decl::Constraint(c) => {
                    if let Some(&ValueDef::Constraint(i)) = values.get(&*c.name.text) {
                        o.named(
                            Slot::Constraint(i as usize),
                            KeyKind::Constraint,
                            module(),
                            &c.name.text,
                        );
                    }
                }
                Decl::Check(c) => {
                    if let Some(&ValueDef::Check(i)) = values.get(&*c.name.text) {
                        o.named(
                            Slot::Check(i as usize),
                            KeyKind::Constraint,
                            module(),
                            &c.name.text,
                        );
                    }
                }
                Decl::Store(s) => {
                    if let Ok(vn) = s.function()
                        && let Some(&ValueDef::Function(f)) = values.get(&*vn.text)
                    {
                        o.view_objects(files, m, f, s);
                    }
                }
            }
        }
    }
    o.out
}

impl Objects<'_> {
    fn type_objects(&mut self, mid: ModuleId, m: &str, t: &ast::TypeDecl) {
        let schema = self.schema;
        let def = if t.name.text == PRINCIPAL {
            Some(schema.principal)
        } else {
            schema.module(mid).types.get(&*t.name.text).copied()
        };
        let Some(def) = def else { return };
        let td = schema.ty(def);
        let tn = &td.name;
        self.named(
            Slot::Type(def),
            KeyKind::Type,
            Holder::Module(m.to_string()),
            tn,
        );
        let newtype = matches!(td.kind, TypeDefKind::Newtype { .. });
        for c in td.ctor_refs() {
            let cn = if newtype { tn } else { &td.ctor_def(c).name };
            self.named(
                Slot::Ctor(c),
                KeyKind::Ctor,
                Holder::Object(Slot::Type(def)),
                cn,
            );
        }
        for (f, d) in td.field_refs() {
            let owner = match f.ctor().and_then(|c| td.ctor_at(c)) {
                Some(c) => Slot::Ctor(c),
                None => Slot::Type(def),
            };
            self.named(
                Slot::Field(f),
                KeyKind::Field,
                Holder::Object(owner),
                &d.name,
            );
        }
        if let TypeDefKind::Newtype {
            domain: Some(_), ..
        } = td.kind
        {
            self.push(
                Slot::Rule(Rule::Domain(def)),
                KeyKind::Rule,
                Holder::Object(Slot::Type(def)),
                Vec::new(),
            );
        }
    }

    fn relation_objects(&mut self, m: &str, rel: RelId, r: &ast::RelationDecl) {
        self.named(
            Slot::Relation(rel),
            KeyKind::Relation,
            Holder::Module(m.to_string()),
            &r.name.name.text,
        );
        self.clause_objects(&r.clauses, Clauses::Relation(rel));
        for i in self.schema.implied_indexes(rel) {
            let field = self.element(Some(Slot::Field(i.field_ref())), &i.field);
            self.push(
                Slot::Implied(rel, i.field_ref()),
                KeyKind::Implied,
                Holder::Object(Slot::Relation(rel)),
                vec![field],
            );
        }
        self.rule_objects(rel);
    }

    /// The constraints of relation variable `rel`'s key, its uniques in clause order, then its
    /// reference fields in the order of [`Schema::reference_fields`].
    fn rule_objects(&mut self, rel: RelId) {
        let schema = self.schema;
        let r = schema.relation(rel);
        if self.out.iter().any(|o| o.slot == Slot::Key(rel)) {
            let owner = Holder::Object(Slot::Key(rel));
            self.push(Slot::Rule(Rule::Key(rel)), KeyKind::Rule, owner, Vec::new());
        }
        for (ix, def) in r.indexes.iter().enumerate() {
            if def.unique != Uniqueness::Plain {
                let owner = Holder::Object(Slot::Index(rel, ix));
                let rule = Slot::Rule(Rule::Unique(rel, ix));
                self.push(rule, KeyKind::Rule, owner, Vec::new());
            }
        }
        for f in schema.reference_fields(rel) {
            let field = self.element(Some(Slot::Field(f.field_ref())), &f.field);
            self.push(
                Slot::Rule(Rule::Reference(rel, f.field_ref())),
                KeyKind::Rule,
                Holder::Object(Slot::Relation(rel)),
                vec![field],
            );
        }
    }

    fn view_objects(&mut self, files: &[File], m: &str, f: FnId, s: &ast::StoreDecl) {
        let Ok(vn) = s.function().map(|v| &v.text) else {
            return;
        };
        self.named(
            Slot::View(f),
            KeyKind::Relation,
            Holder::Module(m.to_string()),
            vn,
        );
        if let Some(row) = view_row(files, m, vn) {
            self.named(
                Slot::ViewType(f),
                KeyKind::Type,
                Holder::Object(Slot::View(f)),
                vn,
            );
            self.named(
                Slot::ViewCtor(f),
                KeyKind::Ctor,
                Holder::Object(Slot::ViewType(f)),
                vn,
            );
            for name in row {
                self.named(
                    Slot::ViewField(f, name.clone()),
                    KeyKind::Field,
                    Holder::Object(Slot::ViewCtor(f)),
                    &name,
                );
            }
        }
        self.clause_objects(&s.clauses, Clauses::View(f));
    }

    /// The objects a relation's or a stored view's clauses create, in written order.
    fn clause_objects(&mut self, clauses: &[RelationClause], of: Clauses) {
        let owner = || Holder::Object(of.slot());
        let (mut ix, mut cx) = (0, 0);
        for c in clauses {
            match (c, of) {
                (RelationClause::Key(names, generate), _) => {
                    let key = match of {
                        Clauses::Relation(r) => Slot::Key(r),
                        Clauses::View(f) => Slot::ViewKey(f),
                    };
                    let parts = names.iter().map(|n| self.key_part(of, &n.text)).collect();
                    self.push(key, KeyKind::Key, owner(), parts);
                    if let (Some(_), Clauses::Relation(r)) = (generate, of) {
                        self.push(Slot::Generated(r), KeyKind::Generated, owner(), Vec::new());
                    }
                }
                (RelationClause::Unique(..) | RelationClause::Index { .. }, _) => {
                    let kind = match c {
                        RelationClause::Unique(..) => KeyKind::Unique,
                        RelationClause::Index { interval: true, .. } => KeyKind::IntervalIndex,
                        _ => KeyKind::Index,
                    };
                    let slot = match of {
                        Clauses::Relation(r) => Slot::Index(r, ix),
                        Clauses::View(f) => Slot::ViewIndex(f, ix),
                    };
                    let parts = self.index_parts(of, ix);
                    self.push(slot, kind, owner(), parts);
                    ix += 1;
                }
                (RelationClause::Default { ctor, field, .. }, Clauses::Relation(r)) => {
                    let td = self.schema.ty(self.schema.relation(r).elem_def);
                    for f in td.default_fields(ctor.as_ref().map(|c| c.text.as_str()), &field.text)
                    {
                        self.push(
                            Slot::Default(r, f),
                            KeyKind::Default,
                            owner(),
                            vec![self.element(Some(Slot::Field(f)), &field.text)],
                        );
                    }
                }
                (RelationClause::Computed(n, _, _), Clauses::Relation(r)) => {
                    self.named(Slot::Computed(r, cx), KeyKind::Computed, owner(), &n.text);
                    cx += 1;
                }
                _ => {}
            }
        }
    }

    /// Returns the part of the key of `of`'s key that its key field `name` gives: the fields of
    /// the rows that `name` names, the header's else each constructor's; a token when it names
    /// none.
    fn key_part(&self, of: Clauses, name: &str) -> Named {
        let schema = self.schema;
        let fields: BTreeSet<ElementName> = match self.row(of) {
            Row::Data(def) => {
                let td = schema.ty(def);
                match td.field(None, name) {
                    Some(f) => BTreeSet::from([self.field_name(f)]),
                    None => td
                        .ctor_refs()
                        .filter_map(|c| td.field(Some(c), name))
                        .map(|f| self.field_name(f))
                        .collect(),
                }
            }
            Row::Anonymous(f) if self.view_field(f, name) => {
                BTreeSet::from([ElementName::Of(Slot::ViewField(f, name.to_string()))])
            }
            Row::Anonymous(_) | Row::None => BTreeSet::new(),
        };
        if fields.is_empty() {
            return Named::Token(name.to_string());
        }
        Named::Element(Some(vec![Atom::Name(fields)]))
    }

    /// Returns the parts of the key of unique or index `ix` of `of`, none when the objects resolve no
    /// elements: each element as the tree the element resolvers `objects` was given resolve it to,
    /// then each constructor and named set its `in` names.
    fn index_parts(&self, of: Clauses, ix: usize) -> Vec<Named> {
        let Some((element_refs, view_element_refs)) = self.elements else {
            return Vec::new();
        };
        let schema = self.schema;
        let (def, refs): (&IndexDef, _) = match of {
            Clauses::Relation(r) => {
                let def = &schema.relation(r).indexes[ix];
                (
                    def,
                    element_refs(schema, r, def.scope.as_ref(), &def.fields),
                )
            }
            Clauses::View(f) => {
                let def = &schema.function(f).indexes()[ix];
                let refs = view_element_refs(schema, f, def.scope.as_ref(), &def.fields);
                (def, refs)
            }
        };
        let (refs, _) = refs;
        let mut out: Vec<Named> = def
            .fields
            .iter()
            .map(|e| Named::Element(tree(e, &mut |q| self.names_at(&refs, q.name.span))))
            .collect();
        if let (Some(written), Row::Data(row)) = (def.written(), self.row(of)) {
            let td = schema.ty(row);
            for part in written {
                out.push(match (*part, of) {
                    (ScopePart::Ctor(c), _) => {
                        let c = td
                            .ctor_at(c)
                            .expect("a written scope names constructors of the rows");
                        if self.engine_type(c.def()) {
                            Named::FixedCtor(self.fixed_ctor(c))
                        } else {
                            Named::Ctor(Slot::Ctor(c))
                        }
                    }
                    (ScopePart::Set(at), Clauses::Relation(r)) => {
                        Named::Set(Slot::Set(r, schema.relation(r).sets[at].name.clone()))
                    }
                    (ScopePart::Set(_), Clauses::View(_)) => {
                        panic!("a stored view has no named sets for a scope to name")
                    }
                });
            }
        }
        out
    }

    /// Returns what the checker resolved the name at `span` to among `refs`, `None` when it
    /// resolved to no schema object.
    fn names_at(&self, refs: &[(Span, Ref)], span: Span) -> Option<BTreeSet<ElementName>> {
        let out: BTreeSet<ElementName> = refs
            .iter()
            .filter(|(s, _)| *s == span)
            .filter_map(|(_, r)| self.ref_name(r))
            .collect();
        (!out.is_empty()).then_some(out)
    }

    /// Returns what checker reference `r` names, `None` for one that names no schema object.
    fn ref_name(&self, r: &Ref) -> Option<ElementName> {
        let schema = self.schema;
        let engine = |m: ModuleId| schema.module(m).engine;
        let qualified = |m: ModuleId, n: &str| format!("{}::{n}", schema.module(m).name);
        Some(match r {
            Ref::Type(d) => match schema.engine_ids().type_id(*d) {
                Some(id) => ElementName::Fixed(Space::Shared, id.raw()),
                None if engine(schema.ty(*d).module) => {
                    ElementName::Engine(qualified(schema.ty(*d).module, &schema.ty(*d).name))
                }
                None => ElementName::Of(Slot::Type(*d)),
            },
            Ref::Relation(x) => match schema.engine_ids().relation_id(*x) {
                Some(id) => ElementName::Fixed(Space::Shared, id.raw()),
                None => ElementName::Of(Slot::Relation(*x)),
            },
            Ref::Function(f) => {
                let d = schema.function(*f);
                if engine(d.module) {
                    ElementName::Engine(qualified(d.module, &d.name))
                } else {
                    ElementName::Of(Slot::Function(*f))
                }
            }
            Ref::Aggregate(a) => {
                let d = &schema.aggregates[*a as usize];
                if engine(d.module) {
                    ElementName::Engine(qualified(d.module, &d.name))
                } else {
                    ElementName::Of(Slot::Aggregate(*a as usize))
                }
            }
            Ref::Ctor(d, c) => {
                let c = schema
                    .ty(*d)
                    .ctor_at(*c)
                    .expect("a constructor the checker resolved is one of its type");
                if self.engine_type(*d) {
                    ElementName::Fixed(Space::Shared, self.fixed_ctor(c))
                } else {
                    ElementName::Of(Slot::Ctor(c))
                }
            }
            Ref::Set(x, n) => ElementName::Of(Slot::Set(*x, n.clone())),
            Ref::Field {
                def, ctor, name, ..
            } => {
                let td = schema.ty(*def);
                let f = td
                    .field(ctor.and_then(|c| td.ctor_at(c)), name)
                    .expect("a field the checker resolved is one of its type");
                self.field_name(f)
            }
            Ref::BuiltinType | Ref::Anonymous | Ref::Match(_) | Ref::Unresolved => return None,
        })
    }

    fn field_name(&self, f: FieldRef) -> ElementName {
        if self.engine_type(f.def()) {
            ElementName::Fixed(Space::Field, self.fixed_field(f))
        } else {
            ElementName::Of(Slot::Field(f))
        }
    }

    /// Returns whether the anonymous rows of stored view `f` have a field `name`.
    fn view_field(&self, f: FnId, name: &str) -> bool {
        match &self.schema.functions[f.0 as usize].result {
            Ty::Set(elem) => match &**elem {
                Ty::Record(fs) => fs.iter().any(|(n, _)| n == name),
                _ => false,
            },
            _ => false,
        }
    }

    /// Returns the row of the rows `of`'s clauses range over.
    fn row(&self, of: Clauses) -> Row {
        let schema = self.schema;
        let def = match of {
            Clauses::Relation(r) => schema.relation(r).elem_def,
            Clauses::View(f) => match &schema.functions[f.0 as usize].result {
                Ty::Set(elem) => match &**elem {
                    Ty::Data { def, .. } => *def,
                    _ => return Row::Anonymous(f),
                },
                _ => return Row::None,
            },
        };
        Row::Data(def)
    }

    /// Returns the key part of an element `name` that names `field`: the field, by its fixed id
    /// when an engine module declares it; the name when it names none.
    fn element(&self, field: Option<Slot>, name: &str) -> Named {
        match field {
            Some(Slot::Field(f)) if self.engine_type(f.def()) => {
                Named::FixedField(self.fixed_field(f))
            }
            Some(slot) => Named::Field(slot),
            None => Named::Token(name.to_string()),
        }
    }

    fn engine_type(&self, def: TypeId) -> bool {
        self.schema.module(self.schema.ty(def).module).engine
    }

    fn fixed_field(&self, f: FieldRef) -> u64 {
        self.schema
            .engine_ids()
            .field_id(f)
            .expect("every field of an engine type has a fixed id")
            .raw()
    }

    fn fixed_ctor(&self, c: CtorRef) -> u64 {
        self.schema
            .engine_ids()
            .ctor_id(c)
            .expect("every constructor of an engine type has a fixed id")
            .raw()
    }
}

/// Returns the fields of the rows of view `view` of module `module` when they are of no declared
/// type, as its result type writes them.
fn view_row(files: &[File], module: &str, view: &str) -> Option<Vec<String>> {
    files
        .iter()
        .filter(|(_, sf)| sf.module.text == module)
        .flat_map(|(_, sf)| &sf.decls)
        .find_map(|d| match d {
            Decl::Fn(f) if f.name.text == view => Some(&f.result),
            _ => None,
        })
        .and_then(anonymous_row)
}

/// The rows a run of clauses ranges over.
enum Row {
    /// Rows of a declared type.
    Data(TypeId),
    /// The anonymous rows of a stored view.
    Anonymous(FnId),
    None,
}

/// What declares a run of clauses.
#[derive(Clone, Copy)]
enum Clauses {
    Relation(RelId),
    View(FnId),
}

impl Clauses {
    fn slot(self) -> Slot {
        match self {
            Clauses::Relation(r) => Slot::Relation(r),
            Clauses::View(f) => Slot::View(f),
        }
    }
}

/// Returns the ids of a schema built from `files`: the engine's fixed ones, and for the user modules
/// those one migration declaring every declaration of `files` in order, as `add` operators, gives.
pub(crate) fn declared(schema: &Schema, files: &[File]) -> CatalogIds {
    let mut ids = schema.engine_ids().clone();
    let mut next: BTreeMap<Space, u64> = BTreeMap::new();
    for slot in slots(schema, files) {
        let n = next.entry(slot.space()).or_insert(FIRST_LOG_ID);
        ids.set(&slot, *n);
        *n += 1;
    }
    ids
}

/// Returns `ids`, the ids of `schema`, with that of the index of each reference field that
/// [`ReferenceIndex::Beside`] serves: [`BESIDE`] plus the id of the constraint of the reference.
pub(crate) fn besides(schema: &Schema, mut ids: CatalogIds) -> CatalogIds {
    let stale: Vec<Slot> = (ids.implied_ids())
        .filter(|i| i.id.raw() >= BESIDE)
        .map(|i| Slot::Implied(i.rel, i.field))
        .collect();
    stale.iter().for_each(|s| ids.forget(s));
    for at in 0..schema.relations.len() {
        let rel = RelId(at as u32);
        let of = |ix: &IndexDef| (0..ix.fields.len()).any(|k| ix.through_ctor(k));
        if !schema.relation(rel).indexes.iter().any(of) {
            continue;
        }
        for f in schema.reference_fields(rel) {
            let rule = ids.rule_id(Rule::Reference(rel, f.field_ref()));
            if let (ReferenceIndex::Beside, Some(rule)) = (f.index, rule) {
                ids.set(&Slot::Implied(rel, f.field_ref()), BESIDE + rule.raw());
            }
        }
    }
    ids
}

pub(crate) fn engine(schema: &Schema) -> CatalogIds {
    let mut ids = CatalogIds::default();
    for (i, t) in schema.types.iter().enumerate() {
        let m = &schema.module(t.module).name;
        if !schema.module(t.module).engine {
            continue;
        }
        let Some((_, _, id, ctors)) = TYPES.iter().find(|(tm, tn, _, _)| tm == m && *tn == t.name)
        else {
            continue;
        };
        let def = TypeId(i as u32);
        ids.set(&Slot::Type(def), *id);
        let newtype = matches!(t.kind, TypeDefKind::Newtype { .. });
        for (c, cid) in *ctors {
            let at = if newtype {
                t.ctor_at(0)
            } else {
                t.ctor_named(c)
            };
            if let Some(at) = at {
                ids.set(&Slot::Ctor(at), *cid);
            }
        }
    }
    for (i, r) in schema.relations.iter().enumerate() {
        let m = &schema.module(r.module).name;
        if !schema.module(r.module).engine {
            continue;
        }
        if let Some((_, _, id)) = RELATIONS
            .iter()
            .find(|(rm, rn, _)| rm == m && *rn == r.name)
        {
            ids.set(&Slot::Relation(RelId(i as u32)), *id);
        }
    }
    let mut types: Vec<(CatTypeId, TypeId)> = ids.type_ids().map(|(t, id)| (id, t)).collect();
    types.sort();
    let mut field = 0;
    let (mut added, mut appended) = (Vec::new(), Vec::new());
    for (_, def) in types {
        let td = schema.ty(def);
        for (f, d) in td.field_refs() {
            let ctor = f.ctor().and_then(|c| td.ctor_at(c)).map(|c| {
                ids.ctor_id(c)
                    .expect("every constructor of a fixed engine type has a fixed id")
            });
            if let Some(at) =
                (ADDED_FIELDS.iter()).position(|&(c, name)| Some(c) == ctor && name == d.name)
            {
                appended.push((at, Slot::Field(f)));
                continue;
            }
            if let Some(ctor) = ctor.filter(|ctor| *ctor >= FIRST_ADDED_CTOR) {
                added.push((ctor, Slot::Field(f)));
                continue;
            }
            ids.set(&Slot::Field(f), field);
            field += 1;
        }
    }
    added.sort_by_key(|(ctor, _)| *ctor);
    appended.sort_by_key(|(at, _)| *at);
    let appended = appended.into_iter().map(|(_, slot)| slot);
    for slot in added.into_iter().map(|(_, slot)| slot).chain(appended) {
        ids.set(&slot, field);
        field += 1;
    }
    let mut relations: Vec<(CatRelId, RelId)> = ids.relation_ids().map(|(r, id)| (id, r)).collect();
    relations.sort();
    let mut index = 0;
    for (_, r) in relations {
        ids.set(&Slot::Key(r), index);
        index += 1;
        for i in 0..schema.relation(r).indexes.len() {
            ids.set(&Slot::Index(r, i), index);
            index += 1;
        }
    }
    ids.of_engine()
}

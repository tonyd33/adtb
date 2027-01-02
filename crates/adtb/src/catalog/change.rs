use std::collections::{BTreeMap, BTreeSet};

use adtb_lang::evolve::RowMap;
use adtb_lang::norm::Root;
use adtb_lang::schema::{Schema, Stage};
use adtb_lang::textual::{key_field_ty, key_names};
use adtb_lang::types::{RelId, RelRef, Ty, TypeId};

use crate::heap::FieldType;
use crate::key::{CtorId, Value, catalog};
use crate::plan::repr;

use super::ids::{
    CatCtorId, CatFieldId, CatRelId, CatTypeId, ctor_id, ctor_index, field_id, rel_id, relation,
    stored, type_id,
};
use super::rows::IndexHead;
use super::{Broken, Error, ctor_relations, row_type, rows};
use crate::exec;

/// The rows of the relations a migration rewrites, by relation id and then constructor id, each
/// row in the layout of the schema the operators applied so far produce.
pub(super) type Data = BTreeMap<CatRelId, BTreeMap<CatCtorId, Vec<Vec<Value>>>>;

/// A field of a row: its catalog id and how a heap stores it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Field {
    pub id: Option<CatFieldId>,
    pub name: String,
    pub ty: FieldType,
}

/// Returns the fields of a row of constructor `c` of relation `r`, the header's first.
pub(super) fn fields(schema: &Schema, r: RelId, c: u32) -> Vec<Field> {
    let def = schema.relation(r).elem_def;
    exec::row(schema, r, c)
        .into_iter()
        .zip(row_type(schema, r, c))
        .map(|((name, _), ty)| Field {
            id: field_id(schema, def, c, &name),
            name,
            ty,
        })
        .collect()
}

/// How an index is stored.
#[derive(Debug, PartialEq, Eq)]
struct IndexShape {
    id: u64,
    unique: bool,
    ctors: Vec<CatCtorId>,
}

/// How a relation is stored: each constructor's id and fields, each index's id, whether it is
/// unique and its constructor ids, and the field ids, in stored order, of each value its fields
/// hold at any depth.
#[derive(Debug, PartialEq, Eq)]
struct Shape {
    ctors: Vec<(CatCtorId, Vec<Field>)>,
    indexes: Vec<IndexShape>,
    held: HeldIds,
}

/// Returns the key field ids of `rel`, in the order a value of `Key rel` holds them.
fn key_ids(schema: &Schema, rel: RelId) -> Vec<Option<CatFieldId>> {
    key_names(schema, rel)
        .iter()
        .map(|n| field_id(schema, schema.relation(rel).elem_def, 0, n))
        .collect()
}

/// What a row holds as a value: the key of a relation, or a value of a constructor of a declared
/// type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Holding {
    Key(CatRelId),
    Ctor(CtorId),
}

type HeldIds = BTreeMap<Holding, Vec<Option<CatFieldId>>>;

/// Add to `held` the field ids of each key and each constructor's value a value of type `ty` holds.
fn reached_ids(schema: &Schema, ty: &Ty, seen: &mut Vec<Ty>, held: &mut HeldIds) {
    let t = repr(schema, ty);
    if seen.contains(&t) {
        return;
    }
    seen.push(t.clone());
    match &t {
        Ty::Key {
            rel: RelRef::Declared(rel),
            ..
        } => {
            held.insert(Holding::Key(rel_id(schema, *rel)), key_ids(schema, *rel));
            for n in key_names(schema, *rel) {
                reached_ids(schema, &key_field_ty(schema, *rel, &n), seen, held);
            }
        }
        Ty::Data { def, .. } => {
            for (c, (id, fs)) in (0..).zip(exec::stored_ctors(schema, &t)) {
                let ids = fs.iter().map(|(n, _)| field_id(schema, *def, c, n));
                held.insert(Holding::Ctor(id), ids.collect());
                for (_, f) in &fs {
                    reached_ids(schema, f, seen, held);
                }
            }
        }
        _ => {}
    }
}

/// Returns the shape of each relation outside the engine's modules, whose own every schema
/// stores alike.
fn shapes(schema: &Schema) -> BTreeMap<CatRelId, Shape> {
    let mut out: BTreeMap<CatRelId, Shape> = BTreeMap::new();
    for (r, c) in ctor_relations(schema) {
        if schema.is_engine(r) {
            continue;
        }
        let rid = rel_id(schema, r);
        let shape = out.entry(rid).or_insert(Shape {
            ctors: Vec::new(),
            indexes: Vec::new(),
            held: BTreeMap::new(),
        });
        let mut seen = Vec::new();
        for (_, t) in exec::row(schema, r, c) {
            reached_ids(schema, &t, &mut seen, &mut shape.held);
        }
        shape
            .ctors
            .push((ctor_id(schema, r, c), fields(schema, r, c)));
    }
    for (
        id,
        IndexHead {
            rel: r,
            unique,
            ctors,
        },
    ) in rows::index_heads(schema)
    {
        let ctors = ctors.iter().map(|&c| ctor_id(schema, r, c)).collect();
        if let Some(shape) = out.get_mut(&rel_id(schema, r)) {
            shape.indexes.push(IndexShape { id, unique, ctors });
        }
    }
    out
}

/// Returns the ids of the relations that `old` and `new` store otherwise: those only one of them
/// has, those whose constructors, fields, indexes or held values' fields differ, and those with an index
/// element in `changed`, the roots [`adtb_lang::depends::changed`] finds changed from `old` to
/// `new`.
pub(super) fn rewritten(
    old: &Schema,
    new: &Schema,
    changed: &BTreeSet<Root>,
) -> BTreeSet<CatRelId> {
    let (a, b) = (shapes(old), shapes(new));
    let elements = changed.iter().filter_map(|root| match *root {
        Root::IndexField(r, ..) => Some(rel_id(new, r)),
        Root::ViewIndexField(..)
        | Root::Function(_)
        | Root::Constraint(_)
        | Root::Check(_)
        | Root::Domain(_)
        | Root::Retag(_)
        | Root::Default(..)
        | Root::Computed(..)
        | Root::Aggregate(_)
        | Root::Item(_)
        | Root::Command(_)
        | Root::Query => None,
    });
    a.keys()
        .chain(b.keys())
        .filter(|id| a.get(id) != b.get(id))
        .copied()
        .chain(elements)
        .collect()
}

/// Returns the relations of `schema` whose rows `map`, of a step that applies to it, may change: one
/// of the map's type, one with a field that holds a value of it, a rekeyed one and one with a field
/// that holds its key.
pub(super) fn mapped(schema: &Schema, map: &RowMap) -> BTreeSet<CatRelId> {
    let mut out = BTreeSet::new();
    for (r, c) in ctor_relations(schema) {
        let (mut defs, mut rels) = (
            BTreeSet::from([schema.relation(r).elem_def]),
            BTreeSet::from([r]),
        );
        for (_, t) in exec::row(schema, r, c) {
            schema.reached(&t, &mut defs, &mut rels);
        }
        let changes = match (map, map.def()) {
            (RowMap::Rekey { relation }, _) => rels.contains(relation),
            (_, def) => def.is_some_and(|d| defs.contains(&d)),
        };
        if changes && !schema.is_engine(r) {
            out.insert(rel_id(schema, r));
        }
    }
    out
}

/// A field of a constructor of a relation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct RowField {
    pub(super) rel: CatRelId,
    pub(super) ctor: CatCtorId,
    pub(super) field: CatFieldId,
}

/// A field of a constructor of a type held as a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ValueField {
    pub(super) ty: CatTypeId,
    pub(super) ctor: CatCtorId,
    pub(super) field: CatFieldId,
}

/// The constructors of types held as values that an operator may give no row, each with its name
/// and state: those enabled neither after the operator nor once its migration ends.
#[derive(Default)]
pub(super) struct Shut(Vec<(CtorId, String)>);

/// A constructor of a relation of a schema, with the type of each field of its rows.
pub(super) struct Rows<'s> {
    schema: &'s Schema,
    tys: Vec<(String, Ty)>,
}

impl<'s> Rows<'s> {
    pub(super) fn of(schema: &'s Schema, rel: RelId, ctor: u32) -> Self {
        let tys = exec::row(schema, rel, ctor);
        Rows { schema, tys }
    }

    fn hold(&self, row: &[Value], id: CtorId) -> bool {
        let mut fields = self.tys.iter().zip(row);
        fields.any(|((_, t), v)| holds_ctor(self.schema, t, v, id, false))
    }
}

impl Shut {
    /// Returns those of `b`, the schema after an operator of the migration that gives `end`.
    pub(super) fn after(b: &Schema, end: &Schema) -> Shut {
        let open = |s: &Schema, id| {
            let c = s.ids().ctor_of(id);
            c.is_some_and(|c| s.value_stage(c.def(), c.index()) == Stage::Enabled)
        };
        let ids = b.ids().declared();
        let shut = ids
            .ctor_ids()
            .filter(|&(_, id)| !open(b, id) && !open(end, id));
        let named = shut.map(|(c, id)| {
            let (t, stage) = (b.ty(c.def()), b.value_stage(c.def(), c.index()));
            let ctor = &t.ctors()[c.index() as usize].name;
            let shown = format!("`{}.{ctor}`, which is {}", t.name, stage.name());
            (stored(id), shown)
        });
        Shut(named.collect())
    }

    /// Refuse `made`, a row of `is` that the operator makes of `row`, one of `was`, when it holds a
    /// value of one of these and `row` holds none.
    fn admit(
        &self,
        was: &Rows<'_>,
        row: &[Value],
        is: &Rows<'_>,
        made: &[Value],
    ) -> Result<(), Failed> {
        let gains = |id| is.hold(made, id) && !was.hold(row, id);
        match self.0.iter().find(|(id, _)| gains(*id)) {
            Some((_, shown)) => Err(Failed::Refused(format!(
                "it gives a value of {shown}; enable it first"
            ))),
            None => Ok(()),
        }
    }
}

/// What one operator's data map gives beyond the fields and constructors it keeps.
#[derive(Default)]
pub(super) struct Moved {
    pub shut: Shut,
    /// The value of each field a kept constructor gains, from the row before the operator, by
    /// relation id, constructor id and field id.
    pub fills: BTreeMap<RowField, Box<Fill<'static>>>,
    /// The rows of the constructors the operator creates, by relation id and constructor id.
    routed: BTreeMap<(CatRelId, CatCtorId), Vec<Vec<Value>>>,
    /// The constructors, by relation id and constructor id, whose rows `routed` holds.
    pub consumed: BTreeSet<(CatRelId, CatCtorId)>,
    /// The route to the value of each field a constructor of a type held as a value gains, by type
    /// id, constructor id and field id.
    pub values: BTreeMap<ValueField, Box<Route>>,
    /// The route of each value of a constructor the operator replaces, of a type held as a
    /// value, by type id and constructor id.
    pub routes: BTreeMap<(CatTypeId, CatCtorId), Box<Route>>,
    /// The constructor after the operator that a tag of each constructor it replaces names, by
    /// type id and constructor id; `None` when the values of the constructor go to more than one.
    pub tags: BTreeMap<(CatTypeId, CatCtorId), Option<CatCtorId>>,
}

impl Moved {
    pub(super) fn under(shut: Shut) -> Moved {
        Moved {
            shut,
            ..Moved::default()
        }
    }

    /// Add `made` to the rows of constructor `ctor` of `rel` the operator creates, refused as [`Shut::admit`]
    /// refuses it.
    pub(super) fn give(
        &mut self,
        rel: CatRelId,
        ctor: CatCtorId,
        was: &Rows<'_>,
        row: &[Value],
        is: &Rows<'_>,
        made: Vec<Value>,
    ) -> Result<(), Failed> {
        self.shut.admit(was, row, is, &made)?;
        self.routed.entry((rel, ctor)).or_default().push(made);
        Ok(())
    }
}

/// The value of a field for a row, from the fields of the row before the operator.
pub(super) type Fill<'a> = dyn Fn(&[Field], &[Value]) -> Result<Value, Failed> + 'a;

/// Returns the value after an operator of a held value of a constructor it replaces, from the
/// value's fields, given the schemas before and after the operator and the arguments of the
/// value's type in each.
pub(super) type Route =
    dyn Fn(&Schema, &Schema, &[Ty], &[Ty]) -> Result<Box<Fill<'static>>, Failed>;

/// Why a data map gives no value.
#[derive(Debug)]
pub(super) enum Failed {
    /// The data refuses the operator; why.
    Refused(String),
    /// A stored value does not convert to the type its field stores after the operator; why.
    Unconverted(Unconverted),
    /// A guarantee of the checker or the executor does not hold; the one named.
    Internal(Box<Broken>),
    /// The map met damage, a page failure, or a call of a host function with no body bound at the
    /// version its declaration names.
    Aborted(Error),
}

/// Why a stored value does not convert to the type its field stores after an operator.
#[derive(Debug)]
pub(super) enum Unconverted {
    /// It is stored as the first type, which does not convert to the second.
    Types(FieldType, FieldType),
    /// It holds this constructor of a sum the type after lacks.
    Gone(CtorId),
}

impl Unconverted {
    /// Returns why, naming each constructor by its type and name in `a`, else in `b`.
    ///
    /// Fail with [`Broken::ForeignCtor`] when neither holds one.
    pub(super) fn shown(&self, a: &Schema, b: &Schema) -> Result<String, Error> {
        let name = |id: CtorId| {
            let id = catalog(id);
            let named = |s: &&Schema| {
                let c = s.ids().ctor_of(id)?;
                let t = s.ty(c.def());
                Some(format!("{}.{}", t.name, t.ctors()[c.index() as usize].name))
            };
            [a, b].iter().find_map(named).ok_or(id)
        };
        let shown = || -> Result<String, CatCtorId> {
            Ok(match self {
                Unconverted::Types(from, to) => format!(
                    "a value stored as {} does not convert to {}",
                    shown_type(from, &name)?,
                    shown_type(to, &name)?
                ),
                Unconverted::Gone(id) => format!(
                    "a stored value holds constructor {} of a sum that no longer has it",
                    name(*id)?
                ),
            })
        };
        shown().map_err(|id| Error::from(Broken::ForeignCtor(id)))
    }
}

/// Returns stored type `t` in words, each constructor of a sum as `name` names it.
fn shown_type(
    t: &FieldType,
    name: &dyn Fn(CtorId) -> Result<String, CatCtorId>,
) -> Result<String, CatCtorId> {
    Ok(match t {
        FieldType::Scalar(s) => s.to_string(),
        FieldType::Record(fs) => {
            let fs: Result<Vec<_>, _> = fs.iter().map(|f| shown_type(f, name)).collect();
            format!("a record of ({})", fs?.join(", "))
        }
        FieldType::Sum(cs) => {
            let cs: Result<Vec<_>, _> = cs.iter().map(|c| name(c.id)).collect();
            format!("a sum of constructors {}", cs?.join(" "))
        }
    })
}

/// Map `data` from schema `a` to schema `b`, the schemas before and after one operator.
///
/// A row of a constructor both schemas have takes each field `moved.fills` gives from it, and
/// keeps each other field both have, by field id. A constructor only `b` has holds the rows `moved.routed`
/// gives it. Fails naming each constructor relation that `b` lacks, `moved` does not consume and
/// that holds rows, each relation `b` lacks that holds rows, and each field a constructor with
/// rows gains and `moved` does not fill, as `Error::Refused`; or with `Error::Internal`.
pub(super) fn step(a: &Schema, b: &Schema, data: &mut Data, mut moved: Moved) -> Result<(), Error> {
    let mut why = Vec::new();
    let mut out = Data::new();
    let types = Types {
        a,
        b,
        values: &moved.values,
        routes: &moved.routes,
        tags: &moved.tags,
        shut: &moved.shut,
    };
    for (&rid, ctors) in data.iter() {
        let ra = relation(a, rid).expect("data holds relations of the schema before");
        let name = &a.relation(ra).name;
        let Some(rb) = relation(b, rid) else {
            if ctors.values().any(|rows| !rows.is_empty()) {
                why.push(format!("relation {name} is not empty"));
            }
            continue;
        };
        let mut next: BTreeMap<CatCtorId, Vec<Vec<Value>>> = BTreeMap::new();
        for cb in 0..b.ty(b.relation(rb).elem_def).ctors().len() as u32 {
            let cid = ctor_id(b, rb, cb);
            let rows = match ctor_index(a, ra, cid) {
                Some(ca) => {
                    let fill = |fid| {
                        moved.fills.get(&RowField {
                            rel: rid,
                            ctor: cid,
                            field: fid,
                        })
                    };
                    match carried(&types, ra, ca, rb, cb, &ctors[&cid], fill) {
                        Ok(rows) => rows,
                        Err(Failed::Refused(e)) => {
                            let e = format!("{name}: {e}");
                            if !why.contains(&e) {
                                why.push(e);
                            }
                            Vec::new()
                        }
                        Err(Failed::Unconverted(u)) => {
                            why.push(format!("{name}: {}", u.shown(a, b)?));
                            Vec::new()
                        }
                        Err(Failed::Internal(e)) => return Err(Error::Internal(e)),
                        Err(Failed::Aborted(e)) => return Err(e),
                    }
                }
                None => moved.routed.remove(&(rid, cid)).unwrap_or_default(),
            };
            next.insert(cid, rows);
        }
        for (cid, rows) in ctors {
            if next.contains_key(cid) || moved.consumed.contains(&(rid, *cid)) || rows.is_empty() {
                continue;
            }
            let c = ctor_index(a, ra, *cid).expect("a constructor of the schema before");
            let ctor = &a.ty(a.relation(ra).elem_def).ctors()[c as usize].name;
            why.push(format!("constructor relation {name}.{ctor} is not empty"));
        }
        out.insert(rid, next);
    }
    for (r, rid) in b.ids().relation_ids() {
        if relation(a, rid).is_none() {
            let ctors = (0..b.ty(b.relation(r).elem_def).ctors().len() as u32)
                .map(|c| {
                    let cid = ctor_id(b, r, c);
                    (cid, moved.routed.remove(&(rid, cid)).unwrap_or_default())
                })
                .collect();
            out.insert(rid, ctors);
        }
    }
    if !why.is_empty() {
        return Err(Error::Refused(why));
    }
    *data = out;
    Ok(())
}

/// The schemas `a` and `b` before and after one operator, and what it gives the values of types
/// held as values.
struct Types<'m> {
    a: &'m Schema,
    b: &'m Schema,
    values: &'m BTreeMap<ValueField, Box<Route>>,
    routes: &'m BTreeMap<(CatTypeId, CatCtorId), Box<Route>>,
    tags: &'m BTreeMap<(CatTypeId, CatCtorId), Option<CatCtorId>>,
    shut: &'m Shut,
}

/// How a stored value of a declared type of the schema before an operator becomes a value of a
/// declared type of the schema after it.
enum Plan<'m> {
    Copy,
    Convert(FieldType, FieldType),
    Refused(String),
    /// A value of a declared type, by its constructor before: the constructor after and its
    /// fields, or the route of a constructor the operator replaces.
    Held(Vec<Image<'m>>),
    /// A key of several fields, each field after.
    Key(Vec<Part<'m>>),
    /// A tag, by its constructor before: the constructor after.
    Tag(Vec<Result<u32, String>>),
}

enum Image<'m> {
    Kept(u32, Vec<Part<'m>>),
    Routed(Box<Fill<'static>>),
    Gone(String),
}

/// A field after an operator: its fill, with the plan of [`refilled`], or the field before at a
/// position and its plan.
enum Part<'m> {
    Filled(&'m Fill<'static>, Option<Plan<'m>>),
    Made(Box<Fill<'static>>, Option<Plan<'m>>),
    At(usize, Plan<'m>),
    Missing(String),
}

/// Returns `rows`, rows of constructor `from_ctor` of relation `from` of `types.a`, as rows of
/// constructor `to_ctor` of relation `to` of `types.b`: each field the fill `fill` gives for its id
/// from the row, each other field the row has by id converted.
fn carried<'m>(
    types: &Types<'m>,
    from: RelId,
    from_ctor: u32,
    to: RelId,
    to_ctor: u32,
    rows: &[Vec<Value>],
    fill: impl Fn(CatFieldId) -> Option<&'m Box<Fill<'static>>>,
) -> Result<Vec<Vec<Value>>, Failed> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let (a, b) = (types.a, types.b);
    let fields_a = fields(a, from, from_ctor);
    let (was, now) = (Rows::of(a, from, from_ctor), Rows::of(b, to, to_ctor));
    let (def, ctor) = (a.relation(from).elem_def, ctor_id(a, from, from_ctor));
    let parts = fields(b, to, to_ctor)
        .into_iter()
        .zip(&now.tys)
        .map(|(t, (_, tb))| {
            let id = t.id.ok_or_else(|| Broken::NoFieldId(t.name.clone()))?;
            if let Some(f) = fill(id) {
                let again = refilled(types, def, ctor, id, tb)?;
                return Ok(Part::Filled(f.as_ref(), again));
            }
            Ok(match fields_a.iter().position(|f| f.id == Some(id)) {
                Some(at) => Part::At(at, plan(types, &was.tys[at].1, tb)?),
                None => Part::Missing(format!("field `{}` has no value for existing rows", t.name)),
            })
        })
        .collect::<Result<Vec<_>, Failed>>()?;
    rows.iter()
        .map(|row| {
            let is = apply_parts(&parts, &fields_a, row)?;
            types.shut.admit(&was, row, &now, &is)?;
            Ok(is)
        })
        .collect()
}

/// Returns the type a fill of field of type `ty` of `b`, which a constructor of `def` gains, is
/// stored at: that of `a`, the schema before, when the value holds values of `def`, which have yet
/// to gain the field.
pub(super) fn filled_type(a: &Schema, b: &Schema, def: TypeId, ty: &Ty) -> FieldType {
    exec::field_type(if a.reaches(ty, def) { a } else { b }, ty)
}

/// Returns how the values of type `def` that a fill of a field of type `ty` holds gain the field
/// too, where it holds any: `field` the field and the constructor of `def` that gains it.
fn refilled<'m>(
    types: &Types<'m>,
    def: TypeId,
    ctor: CatCtorId,
    field: CatFieldId,
    ty: &Ty,
) -> Result<Option<Plan<'m>>, Failed> {
    let of = type_id(types.a, def).map(|ty| ValueField { ty, ctor, field });
    let fills = of.is_some_and(|of| types.values.contains_key(&of)) && types.a.reaches(ty, def);
    fills.then(|| plan(types, ty, ty)).transpose()
}

fn apply_parts(parts: &[Part<'_>], from: &[Field], vals: &[Value]) -> Result<Vec<Value>, Failed> {
    parts
        .iter()
        .map(|p| match p {
            Part::Filled(f, None) => f(from, vals),
            Part::Made(f, None) => f(from, vals),
            Part::Filled(f, Some(plan)) => apply(plan, &f(from, vals)?),
            Part::Made(f, Some(plan)) => apply(plan, &f(from, vals)?),
            Part::At(at, plan) => apply(plan, &vals[*at]),
            Part::Missing(why) => Err(Failed::Refused(why.clone())),
        })
        .collect()
}

fn apply(plan: &Plan<'_>, v: &Value) -> Result<Value, Failed> {
    let unshaped = || Failed::from(Broken::Unshaped(v.clone()));
    match plan {
        Plan::Copy => Ok(v.clone()),
        Plan::Convert(fa, fb) => convert(fa, fb, v).map_err(Failed::Unconverted),
        Plan::Refused(why) => Err(Failed::Refused(why.clone())),
        Plan::Held(images) => {
            let (ca, vs) = match v {
                Value::Record(vs) => (0, vs),
                Value::Sum { ctor, fields } => (*ctor, fields),
                _ => return Err(unshaped()),
            };
            match images.get(ca as usize).ok_or_else(unshaped)? {
                Image::Kept(cb, parts) => {
                    let fields = apply_parts(parts, &[], vs)?;
                    Ok(match v {
                        Value::Record(_) => Value::Record(fields),
                        _ => Value::Sum { ctor: *cb, fields },
                    })
                }
                Image::Routed(route) => route(&[], vs),
                Image::Gone(why) => Err(Failed::Refused(why.clone())),
            }
        }
        Plan::Key(parts) => match v {
            Value::Record(vs) => apply_parts(parts, &[], vs).map(Value::Record),
            _ => Err(unshaped()),
        },
        Plan::Tag(images) => match v {
            Value::Sum { ctor, .. } => match images.get(*ctor as usize).ok_or_else(unshaped)? {
                Ok(k) => Ok(Value::Sum {
                    ctor: *k,
                    fields: Vec::new(),
                }),
                Err(why) => Err(Failed::Refused(why.clone())),
            },
            _ => Err(unshaped()),
        },
    }
}

/// Returns how a value of declared type `ta` of `types.a` becomes a value of declared type `tb`
/// of `types.b`: the fields of a declared type and of a key matched by catalog id.
fn plan<'m>(types: &Types<'m>, ta: &Ty, tb: &Ty) -> Result<Plan<'m>, Failed> {
    let (a, b) = (types.a, types.b);
    let matched = match (repr(a, ta), repr(b, tb)) {
        (Ty::Base(x), Ty::Base(y)) if x == y => Some(Plan::Copy),
        (ra @ Ty::Data { .. }, rb @ Ty::Data { .. }) => held(types, &ra, &rb)?,
        (Ty::Key { rel: x, .. }, Ty::Key { rel: y, .. }) => keyed(types, x, y)?,
        (Ty::Tag(x), Ty::Tag(y)) => tagged(types, &x, &y),
        _ => None,
    };
    Ok(matched.unwrap_or_else(|| Plan::Convert(exec::field_type(a, ta), exec::field_type(b, tb))))
}

/// Returns how a stored value of `Key ra` of `types.a` becomes one of `Key rb` of `types.b`,
/// each key field matched by catalog id, refused when it holds no key field of `rb`. Returns
/// `None` when `ra` and `rb` are not one relation or one has a single key field and the other
/// several.
fn keyed<'m>(types: &Types<'m>, ra: RelRef, rb: RelRef) -> Result<Option<Plan<'m>>, Failed> {
    let (a, b) = (types.a, types.b);
    let (RelRef::Declared(ra), RelRef::Declared(rb)) = (ra, rb) else {
        return Ok(None);
    };
    if rel_id(a, ra) != rel_id(b, rb) {
        return Ok(None);
    }
    let key = |s: &Schema, r: RelId| -> Option<Vec<(CatFieldId, Ty)>> {
        key_ids(s, r)
            .into_iter()
            .zip(key_names(s, r))
            .map(|(id, n)| Some((id?, key_field_ty(s, r, &n))))
            .collect()
    };
    let (Some(ka), Some(kb)) = (key(a, ra), key(b, rb)) else {
        return Ok(None);
    };
    let lacks = || "a key field has no value in stored keys".to_owned();
    Ok(match (ka.as_slice(), kb.as_slice()) {
        ([(i, _)], [(j, _)]) if i != j => Some(Plan::Refused(lacks())),
        ([(_, x)], [(_, y)]) => Some(plan(types, x, y)?),
        ([_, _, ..], [_, _, ..]) => Some(Plan::Key(
            kb.iter()
                .map(|(id, t)| {
                    Ok(match ka.iter().position(|(i, _)| i == id) {
                        Some(at) => Part::At(at, plan(types, &ka[at].1, t)?),
                        None => Part::Missing(lacks()),
                    })
                })
                .collect::<Result<_, Failed>>()?,
        )),
        _ => None,
    })
}

/// A declared type and its arguments.
type Instance<'t> = (TypeId, &'t [Ty]);

/// A declared type two types are, with the definition and arguments of each.
struct SameType<'t> {
    id: CatTypeId,
    was: Instance<'t>,
    is: Instance<'t>,
}

/// Returns the catalog id of the declared type `ta` of `a`, with the definition and arguments of
/// `ta` and of `tb` of `b`, when both are that declared type.
fn same_type<'t>(a: &Schema, ta: &'t Ty, b: &Schema, tb: &'t Ty) -> Option<SameType<'t>> {
    let (
        Ty::Data {
            def: da, args: aa, ..
        },
        Ty::Data {
            def: db, args: ab, ..
        },
    ) = (ta, tb)
    else {
        return None;
    };
    let tid = type_id(a, *da)?;
    (type_id(b, *db) == Some(tid)).then_some(SameType {
        id: tid,
        was: (*da, aa.as_slice()),
        is: (*db, ab.as_slice()),
    })
}

/// Returns how a value of type `ra` of `types.a` becomes one of the same declared type `rb` of
/// `types.b`: each field its constructor keeps by id converted, each field it gains filled by
/// `types.values`, and a value of a constructor it replaces routed by `types.routes`. Returns
/// `None` when `ra` and `rb` are not one declared type.
fn held<'m>(types: &Types<'m>, ra: &Ty, rb: &Ty) -> Result<Option<Plan<'m>>, Failed> {
    let (a, b) = (types.a, types.b);
    let Some(SameType {
        id: tid,
        was: (da, aa),
        is: (db, ab),
    }) = same_type(a, ra, b, rb)
    else {
        return Ok(None);
    };
    let ctors_b = exec::stored_ctors(b, rb);
    let images = exec::stored_ctors(a, ra)
        .into_iter()
        .enumerate()
        .map(|(ca, (cid, fields_a))| {
            let id = catalog(cid);
            let Some(cb) = ctors_b.iter().position(|(c, _)| *c == cid) else {
                return Ok(match types.routes.get(&(tid, id)) {
                    Some(route) => match route(a, b, aa, ab) {
                        Ok(f) => Image::Routed(f),
                        Err(Failed::Refused(why)) => Image::Gone(why),
                        Err(e) => return Err(e),
                    },
                    None => Image::Gone(format!(
                        "a stored value holds constructor {}.{} of a sum that no longer has it",
                        a.ty(da).name,
                        a.ty(da).ctors()[ca].name
                    )),
                });
            };
            let parts = ctors_b[cb]
                .1
                .iter()
                .map(|(name, t)| {
                    let fid = field_id(b, db, cb as u32, name);
                    if let Some(f) = fid.and_then(|f| {
                        types.values.get(&ValueField {
                            ty: tid,
                            ctor: id,
                            field: f,
                        })
                    }) {
                        let field = fid.expect("the field of a fill has an id");
                        let again = refilled(types, da, id, field, t)?;
                        return Ok(Part::Made(f(a, b, aa, ab)?, again));
                    }
                    let at = fields_a
                        .iter()
                        .position(|(n, _)| fid.is_some() && field_id(a, da, ca as u32, n) == fid);
                    Ok(match at {
                        Some(at) => Part::At(at, plan(types, &fields_a[at].1, t)?),
                        None => {
                            Part::Missing(format!("field `{name}` has no value in stored values"))
                        }
                    })
                })
                .collect::<Result<_, Failed>>()?;
            Ok(Image::Kept(cb as u32, parts))
        })
        .collect::<Result<_, Failed>>()?;
    Ok(Some(Plan::Held(images)))
}

/// Returns how a value of `Tag ta` of `types.a` becomes one of `Tag tb` of `types.b`: a tag
/// whose constructor `tb` keeps names it by id, and a tag of a constructor the operator replaces
/// names the constructor `types.tags` gives it; `None` when `ta` and `tb` are not one declared
/// type.
fn tagged<'m>(types: &Types<'m>, ta: &Ty, tb: &Ty) -> Option<Plan<'m>> {
    let (a, b) = (types.a, types.b);
    let (ra, rb) = (repr(a, ta), repr(b, tb));
    let SameType {
        id: tid,
        was: (da, _),
        ..
    } = same_type(a, &ra, b, &rb)?;
    let ctors_b = exec::stored_ctors(b, &rb);
    let at = |id: CtorId| ctors_b.iter().position(|(c, _)| *c == id).map(|k| k as u32);
    let images = exec::stored_ctors(a, &ra)
        .into_iter()
        .enumerate()
        .map(|(k, (cid, _))| {
            if let Some(cb) = at(cid) {
                return Ok(cb);
            }
            let d = a.ty(da);
            let name = format!("{}.{}", d.name, d.ctors()[k].name);
            match types.tags.get(&(tid, catalog(cid))) {
                Some(Some(to)) => at(stored(*to)).ok_or_else(|| {
                    format!("a stored tag names `{name}`, which the operator replaces by no one constructor")
                }),
                Some(None) => Err(format!(
                    "a stored tag names `{name}`, whose values the routing sends to no one product"
                )),
                None => Err(format!(
                    "a stored tag names `{name}`, which the operator replaces by no one constructor"
                )),
            }
        })
        .collect();
    Some(Plan::Tag(images))
}

/// Returns whether `v`, a stored value of type `t`, holds a value of the constructor stored as
/// `id`, in a key it holds only with `keys`. A stored tag names a constructor and holds no value of
/// it.
pub(super) fn holds_ctor(schema: &Schema, t: &Ty, v: &Value, id: CtorId, keys: bool) -> bool {
    let within = |fs: &[(String, Ty)], vs: &[Value]| {
        fs.iter()
            .zip(vs)
            .any(|((_, t), v)| holds_ctor(schema, t, v, id, keys))
    };
    match (repr(schema, t), v) {
        (Ty::Tag(_), _) => false,
        (Ty::Key { rel, .. }, v) => {
            keys && holds_ctor(schema, &exec::declared_key_ty(schema, rel), v, id, keys)
        }
        (Ty::Record(fs), Value::Record(vs)) => within(&fs, vs),
        (t, Value::Record(vs)) if exec::is_record(schema, &t) => {
            within(&exec::stored_ctors(schema, &t)[0].1, vs)
        }
        (t @ (Ty::Data { .. } | Ty::Sum { .. }), Value::Sum { ctor, fields }) => {
            exec::stored_ctors(schema, &t)
                .get(*ctor as usize)
                .is_some_and(|(c, fs)| *c == id || within(fs, fields))
        }
        _ => false,
    }
}

/// Returns `v`, stored as `from`, as a field of type `to` stores it: a constructor of a sum by
/// its id.
pub(super) fn convert(from: &FieldType, to: &FieldType, v: &Value) -> Result<Value, Unconverted> {
    if from == to {
        return Ok(v.clone());
    }
    let refuse = || Unconverted::Types(from.clone(), to.clone());
    match (from, to, v) {
        (FieldType::Record(fs), FieldType::Record(ts), Value::Record(vs))
            if fs.len() == ts.len() =>
        {
            Ok(Value::Record(
                fs.iter()
                    .zip(ts)
                    .zip(vs)
                    .map(|((f, t), v)| convert(f, t, v))
                    .collect::<Result<_, _>>()?,
            ))
        }
        (FieldType::Sum(fs), FieldType::Sum(ts), Value::Sum { ctor, fields }) => {
            let f = fs.get(*ctor as usize).ok_or_else(refuse)?;
            let Some(k) = ts.iter().position(|t| t.id == f.id) else {
                return Err(Unconverted::Gone(f.id));
            };
            let t = &ts[k];
            if t.fields.len() != f.fields.len() {
                return Err(refuse());
            }
            Ok(Value::Sum {
                ctor: k as u32,
                fields: f
                    .fields
                    .iter()
                    .zip(&t.fields)
                    .zip(fields)
                    .map(|((f, t), v)| convert(f, t, v))
                    .collect::<Result<_, _>>()?,
            })
        }
        _ => Err(refuse()),
    }
}

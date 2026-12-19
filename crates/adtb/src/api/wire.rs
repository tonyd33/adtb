//! Values of the schema's types in the wire value encoding, through the codec of `adtb_wire`.

use adtb_lang::schema::{Generator, Schema, TypeDefKind};
use adtb_lang::textual::{key_field_ty, key_names};
use adtb_lang::types::{Base, Fields, KeyCtors, RelId, RelRef, Ty, TypeId};
use adtb_wire::wire::{self, Ctor, Field, ResultType, Type, Value, Writer};

use crate::exec::{Val, zoned_offset};

/// Append `v`, a value of `ty` at `schema`, in the wire value encoding. Returns `None` for a value
/// not of `ty`, a type with no wire type or a zone the rules do not define.
pub(in crate::api) fn encode(schema: &Schema, ty: &Ty, v: &Val, out: &mut Vec<u8>) -> Option<()> {
    let wty = result_type(schema, ty)?;
    let mut w = Writer::new();
    wire::encode(&wty, &value(schema, (ty, &[]), &wty, v)?, &mut w).ok()?;
    out.extend(w.into_bytes());
    Some(())
}

/// Returns the wire type of `ty` at `schema`, each anonymous record's fields and anonymous sum's
/// constructors in the order written. Returns `None` for a type no value of a result takes: a
/// type parameter, a function, a group, a change, or a key of a relation or constructors not yet
/// resolved.
pub(in crate::api) fn result_type(schema: &Schema, ty: &Ty) -> Option<Type> {
    wire_type(schema, ty, &[])
}

/// Returns the body of the ResultType message of a result whose elements are of wire type `ty`,
/// in the order of an `order by` when `ordered`.
///
/// Errors: `NonNfcText` for a name not in NFC.
pub(in crate::api) fn described(ty: Type, ordered: bool) -> Result<Vec<u8>, wire::Error> {
    let mut w = Writer::new();
    ResultType { ty, ordered }.write(&mut w)?;
    Ok(w.into_bytes())
}

/// Returns `v`, a value of `ty` at `schema`, as a value of `w`, the wire type of `ty`. Returns
/// `None` for a value not of `ty` or a zoned date-time whose zone the rules do not define.
pub(in crate::api) fn to_wire(schema: &Schema, ty: &Ty, w: &Type, v: &Val) -> Option<Value> {
    value(schema, (ty, &[]), w, v)
}

/// Returns the report of `rows`, rows of type `row` at `schema`: the ResultType of `row`, which
/// no `order by` orders, and the rows as a Rows body. Returns `None` when `row` has no wire type
/// or a row is not of it.
pub(in crate::api) fn report(
    schema: &Schema,
    row: &Ty,
    rows: &[Val],
) -> Option<(Vec<u8>, Vec<u8>)> {
    let wty = result_type(schema, row)?;
    let mut body = Writer::new();
    body.uvarint(rows.len() as u64);
    for v in rows {
        wire::encode(&wty, &to_wire(schema, row, &wty, v)?, &mut body).ok()?;
    }
    Some((described(wty, false).ok()?, body.into_bytes()))
}

/// Returns the wire type of `ty` with type arguments `env`. Each anonymous record's fields and
/// each anonymous sum's constructors are in the order written; an anonymous sum's constructor
/// is tagged by its place in that order, counting from 1.
fn wire_type(schema: &Schema, ty: &Ty, env: &[Ty]) -> Option<Type> {
    Some(match ty {
        Ty::Base(b) => base(*b),
        Ty::Param(i) => wire_type(schema, env.get(*i as usize)?, &[])?,
        Ty::Data { def, args, ctors } => {
            let inner: Vec<Ty> = args.iter().map(|a| a.subst(env)).collect();
            match &schema.ty(*def).kind {
                TypeDefKind::Newtype { base, .. } => Type::Newtype {
                    name: type_name(schema, *def),
                    inner: Box::new(wire_type(schema, base, &inner)?),
                },
                TypeDefKind::Sum { .. } => {
                    sum_type(schema, (*def, ctors.as_deref()), &inner, false)?
                }
            }
        }
        Ty::Key {
            rel: RelRef::Declared(rel),
            ctors,
        } => key_type(schema, *rel, ctors)?,
        Ty::Tag(t) => match &**t {
            Ty::Data { def, ctors, .. } => sum_type(schema, (*def, ctors.as_deref()), &[], true)?,
            Ty::Sum { .. } => strip(wire_type(schema, t, env)?),
            _ => return None,
        },
        Ty::Set(t) | Ty::NonEmpty(t) => Type::Set(Box::new(wire_type(schema, t, env)?)),
        Ty::Record(fs) => Type::Record {
            name: String::new(),
            fields: anon_fields(schema, fs, env)?,
        },
        Ty::Sum { ctors, sel } => Type::Sum {
            name: String::new(),
            ctors: (ctors.written().zip(1..))
                .filter(|((at, _), _)| sel.as_ref().is_none_or(|s| s.contains(&(*at as u32))))
                .map(|((_, (name, fs)), tag)| {
                    Some(Ctor {
                        tag,
                        name: name.clone(),
                        fields: anon_fields(schema, fs, env)?,
                    })
                })
                .collect::<Option<_>>()?,
        },
        Ty::Unit => Type::Record {
            name: String::new(),
            fields: Vec::new(),
        },
        Ty::Key {
            rel: RelRef::Ahead(_),
            ..
        }
        | Ty::Group(..)
        | Ty::Fn(..)
        | Ty::Change => return None,
    })
}

/// Returns the fields `fs` of an anonymous record or constructor in the order written.
fn anon_fields(schema: &Schema, fs: &Fields, env: &[Ty]) -> Option<Vec<Field>> {
    (fs.written())
        .map(|(_, (n, t))| field(schema, n, t, env))
        .collect()
}

fn field(schema: &Schema, name: &str, ty: &Ty, env: &[Ty]) -> Option<Field> {
    Some(Field {
        name: name.to_owned(),
        ty: wire_type(schema, ty, env)?,
    })
}

/// Returns `ty`, a sum, with every constructor's fields removed.
fn strip(ty: Type) -> Type {
    match ty {
        Type::Sum { name, ctors } => Type::Sum {
            name,
            ctors: (ctors.into_iter())
                .map(|c| Ctor {
                    fields: Vec::new(),
                    ..c
                })
                .collect(),
        },
        other => other,
    }
}

/// Returns the wire type of declared sum `def` restricted to constructors `set`, every one for
/// `None`, with type arguments `env`: a record for a sum of one constructor, else the sum of the
/// set's constructors tagged by their ids, without fields when `tags`.
fn sum_type(
    schema: &Schema,
    (def, set): (TypeId, Option<&[u32]>),
    env: &[Ty],
    tags: bool,
) -> Option<Type> {
    let TypeDefKind::Sum {
        header, ctors: all, ..
    } = &schema.ty(def).kind
    else {
        return None;
    };
    let payload = |c: usize| -> Option<Vec<Field>> {
        if tags {
            return Some(Vec::new());
        }
        (header.iter().chain(&all.get(c)?.fields))
            .map(|f| field(schema, &f.name, &f.ty, env))
            .collect()
    };
    let name = type_name(schema, def);
    if all.len() == 1 && !tags {
        return Some(Type::Record {
            name,
            fields: payload(0)?,
        });
    }
    let members: Vec<u32> = match set {
        Some(set) => set.to_vec(),
        None => (0..all.len() as u32).collect(),
    };
    let ctors = (members.into_iter())
        .map(|c| {
            Some(Ctor {
                tag: ctor_id(schema, def, c)?,
                name: all.get(c as usize)?.name.clone(),
                fields: payload(c as usize)?,
            })
        })
        .collect::<Option<_>>()?;
    Some(Type::Sum { name, ctors })
}

/// Returns the wire type of a key of `rel` naming constructors `ctors`: its value a sequence's
/// `I64`, a `uuidv7` key's sixteen bytes, its one field's type, or a record of its fields in the
/// order its `key` clause writes them.
fn key_type(schema: &Schema, rel: RelId, ctors: &KeyCtors) -> Option<Type> {
    let r = schema.relation(rel);
    let listed: Vec<u64> = match ctors {
        KeyCtors::All => (schema.ids().type_ctor_ids(r.elem_def))
            .map(|(_, id)| id.raw())
            .collect(),
        KeyCtors::Only(set) => (set.iter())
            .map(|c| ctor_id(schema, r.elem_def, *c))
            .collect::<Option<_>>()?,
        KeyCtors::Late(_) => return None,
    };
    let field_ty = |f: &String| wire_type(schema, &key_field_ty(schema, rel, f), &[]);
    let value = match (&r.generate, r.key.as_slice()) {
        (Some(Generator::Sequence), _) => Type::I64,
        (Some(Generator::Uuidv7), _) => Type::Uuid,
        (None | Some(Generator::Clock), [f]) => field_ty(f)?,
        (None | Some(Generator::Clock), declared) => Type::Record {
            name: String::new(),
            fields: (declared.iter())
                .map(|f| {
                    Some(Field {
                        name: f.clone(),
                        ty: field_ty(f)?,
                    })
                })
                .collect::<Option<_>>()?,
        },
    };
    Some(Type::Key {
        relation: format!("{}::{}", schema.module(r.module).name, r.name),
        ctors: listed,
        value: Box::new(value),
    })
}

/// Returns the qualified name of declared type `def`.
fn type_name(schema: &Schema, def: TypeId) -> String {
    let d = schema.ty(def);
    format!("{}::{}", schema.module(d.module).name, d.name)
}

fn base(b: Base) -> Type {
    match b {
        Base::I8 => Type::I8,
        Base::I16 => Type::I16,
        Base::I32 => Type::I32,
        Base::I64 => Type::I64,
        Base::F32 => Type::F32,
        Base::F64 => Type::F64,
        Base::Decimal(s) => Type::Decimal(s),
        Base::Text => Type::Text,
        Base::Bytes => Type::Bytes,
        Base::Instant => Type::Instant,
        Base::Date => Type::Date,
        Base::Time => Type::Time,
        Base::DateTime => Type::DateTime,
        Base::ZonedDateTime => Type::ZonedDateTime,
        Base::Duration => Type::Duration,
        Base::Period => Type::Period,
        Base::SortKey => Type::SortKey,
    }
}

/// Returns `v`, a value of `ty` with type arguments `env`, as a value of `w`, the wire type of
/// `ty`. Each field and constructor of `w` is matched to `v`'s by name, or by catalog id for a
/// declared sum's constructor.
fn value(schema: &Schema, (ty, env): (&Ty, &[Ty]), w: &Type, v: &Val) -> Option<Value> {
    Some(match (ty, w, v) {
        (Ty::Base(_), _, v) => scalar(v)?,
        (Ty::Param(i), w, v) => value(schema, (env.get(*i as usize)?, &[]), w, v)?,
        (Ty::Data { def, args, .. }, w, v) => {
            let inner: Vec<Ty> = args.iter().map(|a| a.subst(env)).collect();
            data(schema, (*def, &inner), w, v)?
        }
        (Ty::Key { rel, .. }, Type::Key { value: kw, .. }, v) => key(schema, *rel, kw, v)?,
        (Ty::Tag(t), Type::Sum { ctors: wcs, .. }, Val::Ctor(at, xs)) if xs.is_empty() => {
            let tag = match &**t {
                Ty::Data { def, .. } => ctor_id(schema, *def, *at)?,
                Ty::Sum { ctors, .. } => {
                    let name = &ctors.get(*at as usize)?.0;
                    wcs.iter().find(|c| c.name == *name)?.tag
                }
                _ => return None,
            };
            Value::Ctor {
                tag,
                fields: Vec::new(),
            }
        }
        (Ty::Set(t) | Ty::NonEmpty(t), Type::Set(we), Val::Set(xs)) => Value::Set(
            (xs.iter())
                .map(|x| value(schema, (t, env), we, x))
                .collect::<Option<_>>()?,
        ),
        (Ty::Set(t) | Ty::NonEmpty(t), Type::Set(we), Val::List(xs)) => Value::Set(
            (xs.iter())
                .map(|x| value(schema, (t, env), we, x))
                .collect::<Option<_>>()?,
        ),
        (Ty::Record(fs), Type::Record { fields: wfs, .. }, Val::Record(xs)) => {
            Value::Record(by_name(schema, (fs, env), wfs, xs)?)
        }
        (Ty::Sum { ctors, .. }, Type::Sum { ctors: wcs, .. }, Val::Ctor(at, xs)) => {
            let (name, fs) = ctors.get(*at as usize)?;
            let c = wcs.iter().find(|c| c.name == *name)?;
            Value::Ctor {
                tag: c.tag,
                fields: by_name(schema, (fs, env), &c.fields, xs)?,
            }
        }
        (Ty::Unit, _, Val::Record(xs)) if xs.is_empty() => Value::Record(Vec::new()),
        _ => return None,
    })
}

/// Returns `v`, a value of declared type `def` with type arguments `env`, as a value of `w`.
fn data(schema: &Schema, (def, env): (TypeId, &[Ty]), w: &Type, v: &Val) -> Option<Value> {
    Some(match (&schema.ty(def).kind, w) {
        (TypeDefKind::Newtype { base, .. }, Type::Newtype { inner: w, .. }) => {
            value(schema, (base, env), w, v)?
        }
        (TypeDefKind::Sum { header, ctors, .. }, _) => {
            let (at, xs) = match v {
                Val::Ctor(at, xs) => (*at, &xs[..]),
                Val::Record(xs) => (0, &xs[..]),
                _ => return None,
            };
            let declared: Vec<(String, Ty)> = (header.iter())
                .chain(&ctors.get(at as usize)?.fields)
                .map(|f| (f.name.clone(), f.ty.clone()))
                .collect();
            match w {
                Type::Record { fields: wfs, .. } => {
                    Value::Record(by_name(schema, (&declared, env), wfs, xs)?)
                }
                Type::Sum { ctors: wcs, .. } => {
                    let tag = ctor_id(schema, def, at)?;
                    let c = wcs.iter().find(|c| c.tag == tag)?;
                    Value::Ctor {
                        tag,
                        fields: by_name(schema, (&declared, env), &c.fields, xs)?,
                    }
                }
                _ => return None,
            }
        }
        _ => return None,
    })
}

/// Returns the values `xs` of fields `fs` with type arguments `env` as the fields `wfs` order
/// them, each taken by its name.
fn by_name(
    schema: &Schema,
    (fs, env): (&[(String, Ty)], &[Ty]),
    wfs: &[Field],
    xs: &[Val],
) -> Option<Vec<Value>> {
    (fs.len() == xs.len() && fs.len() == wfs.len()).then_some(())?;
    (wfs.iter())
        .map(|f| {
            let at = fs.iter().position(|(n, _)| *n == f.name)?;
            value(schema, (&fs.get(at)?.1, env), &f.ty, xs.get(at)?)
        })
        .collect()
}

/// Returns `v`, a key of `rel`, as a value of `w`, the wire type of the key's value.
fn key(schema: &Schema, rel: RelRef, w: &Type, v: &Val) -> Option<Value> {
    let RelRef::Declared(rel) = rel else {
        return None;
    };
    let r = schema.relation(rel);
    Some(match (&r.generate, w, v) {
        (Some(Generator::Uuidv7), Type::Uuid, Val::Bytes(b)) => Value::Uuid((**b).try_into().ok()?),
        (Some(Generator::Sequence), _, Val::Int(n)) => Value::Int(*n),
        (Some(Generator::Sequence | Generator::Uuidv7), _, _) => return None,
        (None | Some(Generator::Clock), Type::Record { fields: wfs, .. }, Val::Record(xs))
            if r.key.len() > 1 =>
        {
            let names = key_names(schema, rel);
            (names.len() == xs.len()).then_some(())?;
            Value::Record(
                (wfs.iter())
                    .map(|f| {
                        let at = names.iter().position(|n| *n == f.name)?;
                        let t = key_field_ty(schema, rel, &f.name);
                        value(schema, (&t, &[]), &f.ty, xs.get(at)?)
                    })
                    .collect::<Option<_>>()?,
            )
        }
        (None | Some(Generator::Clock), w, v) => {
            let [f] = r.key.as_slice() else {
                return None;
            };
            value(schema, (&key_field_ty(schema, rel, f), &[]), w, v)?
        }
    })
}

/// Returns the catalog id of constructor `at` of declared sum `def`.
fn ctor_id(schema: &Schema, def: TypeId, at: u32) -> Option<u64> {
    let mut ids = schema.ids().type_ctor_ids(def);
    ids.find(|(r, _)| r.index() == at).map(|(_, id)| id.raw())
}

/// Returns `v`, a value of a base type, as a wire value. Returns `None` for a zoned date-time
/// whose zone the rules do not define, or a value of no base type.
fn scalar(v: &Val) -> Option<Value> {
    Some(match v {
        Val::Int(n) => Value::Int(*n),
        Val::F32(x) => Value::F32(x.get()),
        Val::F64(x) => Value::F64(x.get()),
        Val::Decimal(n) => Value::Decimal(*n),
        Val::Text(t) => Value::Text(t.to_string()),
        Val::Bytes(b) => Value::Bytes(b.to_vec()),
        Val::SortKey(b) => Value::SortKey(b.to_vec()),
        Val::Instant(n) => Value::Instant(*n),
        Val::Date(d) => Value::Date(*d),
        Val::Time(n) => Value::Time(*n),
        Val::DateTime(n) => Value::DateTime(*n),
        Val::Zoned { local, zone } => Value::Zoned {
            local: *local,
            zone: zone.to_string(),
            offset: zoned_offset(*local, zone)?,
        },
        Val::Duration(n) => Value::Duration(*n),
        Val::Period { months, days } => Value::Period {
            months: *months,
            days: *days,
        },
        Val::Ctor(..) | Val::Record(_) | Val::Set(_) | Val::List(_) | Val::Placeholder { .. } => {
            return None;
        }
    })
}

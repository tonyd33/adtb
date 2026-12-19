//! The wire types of the schema's types: the shapes the result descriptors of the wire value
//! encoding describe, each constructor of a declared sum tagged by its catalog id.

use std::collections::HashMap;

use adtb_lang::schema::{Generator, Schema, TypeDefKind};
use adtb_lang::textual::key_field_ty;
use adtb_lang::types::{Base, Fields, KeyCtors, RelId, RelRef, Ty, TypeId};
use adtb_wire::wire::{Ctor, Field, Type};

/// Returns the wire type of `ty` at `schema`, each anonymous record's fields and anonymous sum's
/// constructors in the order written. Returns `None` for a type no value of a result takes: a
/// type parameter, a function, a group, a change, or a key of a relation or constructors not yet
/// resolved.
pub(crate) fn result_type(schema: &Schema, ty: &Ty) -> Option<Type> {
    wire_type(schema, ty, &[])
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
                tag: wire_tag(schema, def, c)?,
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
            .map(|c| wire_tag(schema, r.elem_def, *c))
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

/// Returns the levels the descriptor of `ty` nests, each record, sum, field, set, key and newtype
/// a level, as the type [`result_type`] returns nests; `None` where that returns `None`. `memo`
/// holds the depth of each type reached.
pub(crate) fn descriptor_depth(
    schema: &Schema,
    ty: &Ty,
    memo: &mut HashMap<Ty, Option<usize>>,
) -> Option<usize> {
    if let Some(d) = memo.get(ty) {
        return *d;
    }
    let deepest = |tys: Vec<Ty>, memo: &mut HashMap<Ty, Option<usize>>| -> Option<usize> {
        tys.iter()
            .try_fold(0, |m, t| Some(m.max(descriptor_depth(schema, t, memo)?)))
    };
    let below = match ty {
        Ty::Base(_) | Ty::Unit => Some(0),
        Ty::Data { def, args, ctors } => match &schema.ty(*def).kind {
            TypeDefKind::Newtype { base, .. } => descriptor_depth(schema, &base.subst(args), memo),
            TypeDefKind::Sum {
                header, ctors: all, ..
            } => {
                let members: Vec<usize> = match ctors.as_deref() {
                    Some(set) if all.len() > 1 => set.iter().map(|c| *c as usize).collect(),
                    _ => (0..all.len()).collect(),
                };
                let mut tys = Vec::new();
                for c in members {
                    let fs = header.iter().chain(&all.get(c)?.fields);
                    tys.extend(fs.map(|f| f.ty.subst(args)));
                }
                deepest(tys, memo)
            }
        },
        Ty::Key {
            rel: RelRef::Declared(rel),
            ctors,
        } => {
            if matches!(ctors, KeyCtors::Late(_)) {
                return None;
            }
            let r = schema.relation(*rel);
            let field = |f: &String| key_field_ty(schema, *rel, f);
            match (&r.generate, r.key.as_slice()) {
                (Some(Generator::Sequence | Generator::Uuidv7), _) => Some(1),
                (None | Some(Generator::Clock), [f]) => descriptor_depth(schema, &field(f), memo),
                (None | Some(Generator::Clock), fs) => {
                    deepest(fs.iter().map(field).collect(), memo).map(|d| d + 1)
                }
            }
        }
        Ty::Tag(t) if matches!(**t, Ty::Data { .. } | Ty::Sum { .. }) => Some(0),
        Ty::Set(t) | Ty::NonEmpty(t) => descriptor_depth(schema, t, memo),
        Ty::Record(fs) => deepest(fs.iter().map(|(_, t)| t.clone()).collect(), memo),
        Ty::Sum { ctors, sel } => {
            let tys = (ctors.into_iter().enumerate())
                .filter(|(at, _)| sel.as_ref().is_none_or(|s| s.contains(&(*at as u32))))
                .flat_map(|(_, (_, fs))| fs.iter().map(|(_, t)| t.clone()))
                .collect();
            deepest(tys, memo)
        }
        _ => None,
    };
    let depth = below.map(|d| d + 1);
    memo.insert(ty.clone(), depth);
    depth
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

/// Returns the catalog id of constructor `at` of declared sum `def`.
pub(crate) fn wire_tag(schema: &Schema, def: TypeId, at: u32) -> Option<u64> {
    let mut ids = schema.ids().type_ctor_ids(def);
    ids.find(|(r, _)| r.index() == at).map(|(_, id)| id.raw())
}

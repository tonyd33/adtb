//! The wire types of the schema's types: the shapes the result descriptors of the wire value
//! encoding describe, each constructor of a declared sum tagged by its catalog id.

use std::collections::HashMap;

use adtb_lang::schema::{Generator, Schema, TypeDefKind};
use adtb_lang::textual::key_field_ty;
use adtb_lang::types::{Base, CtorSet, Ctors, Fields, KeyCtors, RelId, RelRef, Ty, TypeId};
use adtb_wire::wire::{Ctor, DEPTH, Field, Type, levels};

/// Returns the wire type of `ty` at `schema`, each anonymous record's fields and anonymous sum's
/// constructors in the order written. Returns `None` for a type no value of a result takes: a
/// type parameter, a function, a group, a change, or a key of a relation or constructors not yet
/// resolved.
pub(crate) fn result_type(schema: &Schema, ty: &Ty) -> Option<Type> {
    walk(&mut Types, schema, ty)
}

/// The depth of each type a walk reached, kept across walks over one schema.
#[derive(Default)]
pub(crate) struct Depths(HashMap<Ty, Option<usize>>);

/// Returns the levels the descriptor of `ty` nests, as [`DEPTH`] counts them, the depth of the
/// type [`result_type`] returns; `None` where that returns `None`.
fn descriptor_depth(schema: &Schema, ty: &Ty, depths: &mut Depths) -> Option<usize> {
    walk(depths, schema, ty)
}

/// Returns the refusal of `what`, of type `ty`, when the descriptor of `ty` nests deeper than
/// [`DEPTH`]: what it is, how deep it nests and the limit.
pub(crate) fn too_deep(
    schema: &Schema,
    what: &str,
    ty: &Ty,
    depths: &mut Depths,
) -> Option<String> {
    let depth = descriptor_depth(schema, ty, depths)?;
    (depth > DEPTH)
        .then(|| format!("{what} nests {depth} levels deep, past the wire limit of {DEPTH}"))
}

/// A constructor of a sum as a walk builds it, its fields already built.
pub(crate) struct BuiltCtor<O> {
    pub(crate) tag: u64,
    pub(crate) name: String,
    pub(crate) fields: Vec<(String, O)>,
}

/// The type a record, sum or newtype is of: the qualified name of a declared one with what the
/// walk keeps of its type arguments, an empty name and none for an anonymous one.
pub(crate) struct TypeHead<A> {
    pub(crate) name: String,
    pub(crate) args: A,
}

/// What a walk of a schema type makes of each node of its wire type, from what it made of the
/// node's fields, element, key value or wrapped type.
pub(crate) trait Build {
    type Out: Clone;
    /// What it keeps of a declared type's arguments.
    type Args: Default;
    /// Returns what it keeps of the type arguments `args`, `None` when it can keep one of them not.
    fn args(&mut self, schema: &Schema, args: &[Ty]) -> Option<Self::Args>;
    fn base(&mut self, ty: Type) -> Self::Out;
    fn record_type(
        &mut self,
        head: TypeHead<Self::Args>,
        fields: Vec<(String, Self::Out)>,
    ) -> Self::Out;
    fn sum(&mut self, head: TypeHead<Self::Args>, ctors: Vec<BuiltCtor<Self::Out>>) -> Self::Out;
    fn set(&mut self, elem: Self::Out) -> Self::Out;
    fn key(&mut self, relation: String, ctors: Vec<u64>, value: Self::Out) -> Self::Out;
    fn newtype(&mut self, head: TypeHead<Self::Args>, inner: Self::Out) -> Self::Out;
    /// Returns what the walk made of each type it reached, when the builder keeps it.
    fn memo(&mut self) -> Option<&mut HashMap<Ty, Option<Self::Out>>> {
        None
    }
}

/// The builder of wire types themselves.
struct Types;

impl Build for Types {
    type Out = Type;
    type Args = ();

    fn args(&mut self, _: &Schema, _: &[Ty]) -> Option<()> {
        Some(())
    }

    fn base(&mut self, ty: Type) -> Type {
        ty
    }

    fn record_type(&mut self, head: TypeHead<()>, fields: Vec<(String, Type)>) -> Type {
        Type::Record {
            name: head.name,
            fields: fields
                .into_iter()
                .map(|(name, ty)| Field { name, ty })
                .collect(),
        }
    }

    fn sum(&mut self, head: TypeHead<()>, ctors: Vec<BuiltCtor<Type>>) -> Type {
        let ctors = (ctors.into_iter())
            .map(|c| Ctor {
                tag: c.tag,
                name: c.name,
                fields: (c.fields.into_iter())
                    .map(|(name, ty)| Field { name, ty })
                    .collect(),
            })
            .collect();
        Type::Sum {
            name: head.name,
            ctors,
        }
    }

    fn set(&mut self, elem: Type) -> Type {
        Type::Set(Box::new(elem))
    }

    fn key(&mut self, relation: String, ctors: Vec<u64>, value: Type) -> Type {
        Type::Key {
            relation,
            ctors,
            value: Box::new(value),
        }
    }

    fn newtype(&mut self, head: TypeHead<()>, inner: Type) -> Type {
        Type::Newtype {
            name: head.name,
            inner: Box::new(inner),
        }
    }
}

impl Build for Depths {
    type Out = usize;
    type Args = ();

    fn args(&mut self, _: &Schema, _: &[Ty]) -> Option<()> {
        Some(())
    }

    fn base(&mut self, _: Type) -> usize {
        levels([])
    }

    fn record_type(&mut self, _: TypeHead<()>, fields: Vec<(String, usize)>) -> usize {
        levels(fields.into_iter().map(|(_, d)| d))
    }

    fn sum(&mut self, _: TypeHead<()>, ctors: Vec<BuiltCtor<usize>>) -> usize {
        levels(ctors.into_iter().flat_map(|c| c.fields).map(|(_, d)| d))
    }

    fn set(&mut self, elem: usize) -> usize {
        levels([elem])
    }

    fn key(&mut self, _: String, _: Vec<u64>, value: usize) -> usize {
        levels([value])
    }

    fn newtype(&mut self, _: TypeHead<()>, inner: usize) -> usize {
        levels([inner])
    }

    fn memo(&mut self) -> Option<&mut HashMap<Ty, Option<usize>>> {
        Some(&mut self.0)
    }
}

/// Returns what `b` makes of the wire type of `ty`, each anonymous record's fields and each
/// anonymous sum's constructors in the order written, an anonymous sum's constructor tagged by
/// its place in that order, counting from 1. Returns `None` where [`result_type`] does, and where
/// `b` keeps not every type argument.
pub(crate) fn walk<B: Build>(b: &mut B, schema: &Schema, ty: &Ty) -> Option<B::Out> {
    if let Some(known) = b.memo().and_then(|m| m.get(ty)) {
        return known.clone();
    }
    let out = node(b, schema, ty);
    if let Some(m) = b.memo() {
        m.insert(ty.clone(), out.clone());
    }
    out
}

fn node<B: Build>(b: &mut B, schema: &Schema, ty: &Ty) -> Option<B::Out> {
    Some(match ty {
        Ty::Base(x) => b.base(base(*x)),
        Ty::Data { def, args, ctors } => match &schema.ty(*def).kind {
            TypeDefKind::Newtype { base, .. } => {
                let head = head(b, schema, *def, args)?;
                let inner = walk(b, schema, &base.subst(args))?;
                b.newtype(head, inner)
            }
            TypeDefKind::Sum { .. } => sum_type(b, schema, *def, ctors.as_deref(), args, false)?,
        },
        Ty::Key {
            rel: RelRef::Declared(rel),
            ctors,
        } => key_type(b, schema, *rel, ctors)?,
        Ty::Tag(t) => match &**t {
            Ty::Data { def, args, ctors } => {
                sum_type(b, schema, *def, ctors.as_deref(), args, true)?
            }
            Ty::Sum { ctors, sel } => anon_sum(b, schema, ctors, sel.as_ref(), true)?,
            _ => return None,
        },
        Ty::Set(t) | Ty::NonEmpty(t) => {
            let elem = walk(b, schema, t)?;
            b.set(elem)
        }
        Ty::Record(fs) => {
            let fields = anon_fields(b, schema, fs)?;
            b.record_type(anonymous(), fields)
        }
        Ty::Sum { ctors, sel } => anon_sum(b, schema, ctors, sel.as_ref(), false)?,
        Ty::Unit => b.record_type(anonymous(), Vec::new()),
        Ty::Param(_)
        | Ty::Key {
            rel: RelRef::Ahead(_),
            ..
        }
        | Ty::Group(..)
        | Ty::Fn(..)
        | Ty::Change
        | Ty::Open(_) => return None,
    })
}

fn anonymous<A: Default>() -> TypeHead<A> {
    TypeHead {
        name: String::new(),
        args: A::default(),
    }
}

/// Returns the head of declared type `def` with type arguments `args`.
fn head<B: Build>(
    b: &mut B,
    schema: &Schema,
    def: TypeId,
    args: &[Ty],
) -> Option<TypeHead<B::Args>> {
    Some(TypeHead {
        name: type_name(schema, def),
        args: b.args(schema, args)?,
    })
}

/// Returns the fields `fs` of an anonymous record or constructor in the order written.
fn anon_fields<B: Build>(b: &mut B, schema: &Schema, fs: &Fields) -> Option<Vec<(String, B::Out)>> {
    (fs.written())
        .map(|(_, (n, t))| Some((n.clone(), walk(b, schema, t)?)))
        .collect()
}

/// Returns the anonymous sum of `ctors` restricted to `sel`, every one for `None`, each
/// constructor tagged by its place in the order written, without fields when `tags`.
fn anon_sum<B: Build>(
    b: &mut B,
    schema: &Schema,
    ctors: &Ctors,
    sel: Option<&CtorSet>,
    tags: bool,
) -> Option<B::Out> {
    let mut built = Vec::new();
    for ((at, (name, fs)), tag) in ctors.written().zip(1..) {
        if sel.is_some_and(|s| !s.contains(&(at as u32))) {
            continue;
        }
        let fields = if tags {
            Vec::new()
        } else {
            anon_fields(b, schema, fs)?
        };
        built.push(BuiltCtor {
            tag,
            name: name.clone(),
            fields,
        });
    }
    Some(b.sum(anonymous(), built))
}

/// Returns the wire type of declared sum `def` restricted to constructors `set`, every one for
/// `None`, with type arguments `args`: a record for a sum of one constructor, else the sum of the
/// set's constructors tagged by their ids, without fields when `tags`.
fn sum_type<B: Build>(
    b: &mut B,
    schema: &Schema,
    def: TypeId,
    set: Option<&[u32]>,
    args: &[Ty],
    tags: bool,
) -> Option<B::Out> {
    let TypeDefKind::Sum {
        header, ctors: all, ..
    } = &schema.ty(def).kind
    else {
        return None;
    };
    let payload = |b: &mut B, c: usize| -> Option<Vec<(String, B::Out)>> {
        if tags {
            return Some(Vec::new());
        }
        (header.iter().chain(&all.get(c)?.fields))
            .map(|f| Some((f.name.clone(), walk(b, schema, &f.ty.subst(args))?)))
            .collect()
    };
    let head = head(b, schema, def, args)?;
    if all.len() == 1 && !tags {
        let fields = payload(b, 0)?;
        return Some(b.record_type(head, fields));
    }
    let members: Vec<u32> = match set {
        Some(set) => set.to_vec(),
        None => (0..all.len() as u32).collect(),
    };
    let mut built = Vec::new();
    for c in members {
        built.push(BuiltCtor {
            tag: wire_tag(schema, def, c)?,
            name: all.get(c as usize)?.name.clone(),
            fields: payload(b, c as usize)?,
        });
    }
    Some(b.sum(head, built))
}

/// Returns the wire type of a key of `rel` naming constructors `ctors`: its value a sequence's
/// `I64`, a `uuidv7` key's sixteen bytes, its one field's type, or a record of its fields in the
/// order its `key` clause writes them.
fn key_type<B: Build>(b: &mut B, schema: &Schema, rel: RelId, ctors: &KeyCtors) -> Option<B::Out> {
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
    let value = match (&r.generate, r.key.as_slice()) {
        (Some(Generator::Sequence), _) => b.base(Type::I64),
        (Some(Generator::Uuidv7), _) => b.base(Type::Uuid),
        (None | Some(Generator::Clock), [f]) => walk(b, schema, &key_field_ty(schema, rel, f))?,
        (None | Some(Generator::Clock), declared) => {
            let mut fields = Vec::new();
            for f in declared {
                fields.push((f.clone(), walk(b, schema, &key_field_ty(schema, rel, f))?));
            }
            b.record_type(anonymous(), fields)
        }
    };
    let relation = relation_name(schema, rel);
    Some(b.key(relation, listed, value))
}

/// Returns the qualified name of relation `rel`.
pub(crate) fn relation_name(schema: &Schema, rel: RelId) -> String {
    let r = schema.relation(rel);
    format!("{}::{}", schema.module(r.module).name, r.name)
}

/// Returns the qualified name of declared type `def`.
pub(crate) fn type_name(schema: &Schema, def: TypeId) -> String {
    let d = schema.ty(def);
    format!("{}::{}", schema.module(d.module).name, d.name)
}

/// Returns the wire type of base type `b`.
pub(crate) fn base(b: Base) -> Type {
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

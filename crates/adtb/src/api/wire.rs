//! Values of the schema's types in the wire value encoding.

use adtb_lang::ast;
use adtb_lang::schema::{Generator, Schema, TypeDefKind};
use adtb_lang::textual::{key_field_ty, key_names};
use adtb_lang::types::{Base, CtorSet, KeyCtors, RelId, RelRef, Ty, TypeId};

use crate::exec::{Val, zoned_offset};
use crate::heap::put_uvarint;

/// A type argument in scope: its type and the type expression a signature writes for it.
#[derive(Clone)]
struct Arg<'a> {
    ty: Ty,
    written: Option<&'a ast::Type>,
}

/// Append `v`, a value of `ty` at `schema`, in the wire value encoding, the fields and
/// constructors of each anonymous record and sum in the order `written`, the type expression of a
/// signature, writes them. Returns `None` for a value not of `ty`, an anonymous record or sum
/// `written` does not write, a key of a relation not yet declared or a zone the rules do not
/// define.
pub(in crate::api) fn encode(
    schema: &Schema,
    (ty, written): (&Ty, Option<&ast::Type>),
    v: &Val,
    out: &mut Vec<u8>,
) -> Option<()> {
    value(
        Cx {
            schema,
            free: false,
        },
        (ty, written),
        &[],
        v,
        out,
    )
}

/// Returns the report of `rows`, rows of type `row` at `schema`: the result descriptor of `row`,
/// and the rows as a Rows body, each anonymous record's fields in name order as the descriptor
/// lists them. Returns `None` when `row` has no descriptor or a row is not of it.
pub(in crate::api) fn report(
    schema: &Schema,
    row: &Ty,
    rows: &[Val],
) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut head = Vec::new();
    descriptor(schema, row, &mut head)?;
    let mut body = Vec::new();
    put_uvarint(rows.len() as u64, &mut body);
    for v in rows {
        value(Cx { schema, free: true }, (row, None), &[], v, &mut body)?;
    }
    Some((head, body))
}

/// The schema values are encoded at, and whether an anonymous record's fields are taken in name
/// order.
#[derive(Clone, Copy)]
struct Cx<'s> {
    schema: &'s Schema,
    free: bool,
}

fn value(
    cx: Cx<'_>,
    (ty, written): (&Ty, Option<&ast::Type>),
    env: &[Arg<'_>],
    v: &Val,
    out: &mut Vec<u8>,
) -> Option<()> {
    let schema = cx.schema;
    match ty {
        Ty::Base(b) => base(*b, v, out),
        Ty::Param(i) => {
            let a = env.get(*i as usize)?;
            value(cx, (&a.ty, a.written), &[], v, out)
        }
        Ty::Data { def, args, ctors } => {
            let tys: Vec<Ty> = env.iter().map(|a| a.ty.clone()).collect();
            let inner: Vec<Arg<'_>> = (args.iter().enumerate())
                .map(|(i, a)| match a {
                    Ty::Param(j) => env.get(*j as usize).cloned(),
                    _ => Some(Arg {
                        ty: a.subst(&tys),
                        written: written_arg(written, i),
                    }),
                })
                .collect::<Option<_>>()?;
            match &schema.ty(*def).kind {
                TypeDefKind::Newtype { base, .. } => value(cx, (base, None), &inner, v, out),
                TypeDefKind::Sum {
                    header, ctors: all, ..
                } => {
                    let (at, fields) = match v {
                        Val::Ctor(at, fields) => (*at, fields),
                        Val::Record(fields) => (0, fields),
                        _ => return None,
                    };
                    let c = all.get(at as usize)?;
                    tag(schema, (*def, ctors.as_ref(), all.len()), at, out)?;
                    let declared: Vec<_> = header.iter().chain(&c.fields).collect();
                    (declared.len() == fields.len()).then_some(())?;
                    (declared.iter().zip(fields.iter()))
                        .try_for_each(|(f, x)| value(cx, (&f.ty, None), &inner, x, out))
                }
            }
        }
        Ty::Key {
            rel: RelRef::Declared(rel),
            ..
        } => key(cx, *rel, v, out),
        Ty::Tag(t) => {
            let (Ty::Data { def, ctors, .. }, Val::Ctor(at, fs)) = (&**t, v) else {
                return None;
            };
            let TypeDefKind::Sum { ctors: all, .. } = &schema.ty(*def).kind else {
                return None;
            };
            (fs.is_empty() && (*at as usize) < all.len()).then_some(())?;
            tag(schema, (*def, ctors.as_ref(), all.len()), *at, out)
        }
        Ty::Set(t) | Ty::NonEmpty(t) => {
            let Val::Set(xs) = v else {
                return None;
            };
            let mut elems = Vec::new();
            for x in xs.iter() {
                elems.push(Vec::new());
                value(cx, (t, written_arg(written, 0)), env, x, elems.last_mut()?)?;
            }
            elems.sort();
            put_uvarint(elems.len() as u64, out);
            out.extend(elems.concat());
            Some(())
        }
        Ty::Record(fs) => {
            let Val::Record(xs) = v else {
                return None;
            };
            let wfs = written.map(|w| match &w.kind {
                ast::TypeKind::Record(wfs) => &wfs[..],
                _ => &[],
            });
            record(cx, (fs, xs), wfs, env, out)
        }
        Ty::Sum { ctors, sel } => {
            let (Val::Ctor(at, xs), Some(ast::TypeKind::Sum(wcs))) = (v, written.map(|w| &w.kind))
            else {
                return None;
            };
            let (name, fs) = ctors.get(*at as usize)?;
            let (pos, w) = wcs.iter().enumerate().find(|(_, c)| c.name.text == *name)?;
            if sel.as_ref().map_or(wcs.len(), Vec::len) > 1 {
                put_uvarint(pos as u64 + 1, out);
            }
            let wfs = w.record.as_deref().unwrap_or_default();
            record(cx, (fs, xs), Some(wfs), env, out)
        }
        Ty::Unit => matches!(v, Val::Record(xs) if xs.is_empty()).then_some(()),
        Ty::Key {
            rel: RelRef::Ahead(_),
            ..
        }
        | Ty::Group(..)
        | Ty::Fn(..)
        | Ty::Change => None,
    }
}

/// Append `xs`, the values of fields `fs`, in the order `written` writes the fields, or in name
/// order when nothing is written and `cx` takes it.
fn record(
    cx: Cx<'_>,
    (fs, xs): (&[(String, Ty)], &[Val]),
    written: Option<&[ast::FieldType]>,
    env: &[Arg<'_>],
    out: &mut Vec<u8>,
) -> Option<()> {
    (fs.len() == xs.len()).then_some(())?;
    match written {
        Some(wfs) if wfs.len() == fs.len() => wfs.iter().try_for_each(|w| {
            let at = fs.iter().position(|(n, _)| *n == w.name.text)?;
            value(cx, (&fs.get(at)?.1, Some(&w.ty)), env, xs.get(at)?, out)
        }),
        None if cx.free => {
            (fs.iter().zip(xs)).try_for_each(|((_, t), x)| value(cx, (t, None), env, x, out))
        }
        _ => None,
    }
}

/// Append the tag of constructor `at` of sum `def` of `n` constructors, a value of the
/// constructors `set`, every one for `None`, when the set has two or more members.
fn tag(
    schema: &Schema,
    (def, set, n): (TypeId, Option<&CtorSet>, usize),
    at: u32,
    out: &mut Vec<u8>,
) -> Option<()> {
    if set.map_or(n, Vec::len) > 1 {
        let mut ids = schema.ids().type_ctor_ids(def);
        let (_, id) = ids.find(|(r, _)| r.index() == at)?;
        put_uvarint(id.raw(), out);
    }
    Some(())
}

/// Returns the type expression `written` gives for argument `i` of the type it names.
fn written_arg(written: Option<&ast::Type>, i: usize) -> Option<&ast::Type> {
    let ast::TypeKind::Named { args, .. } = &written?.kind else {
        return None;
    };
    let mut types = args.iter().filter_map(|a| match a {
        ast::TypeArg::Type(t) => Some(t),
        ast::TypeArg::Int(..) => None,
    });
    types.nth(i)
}

/// Append `v`, a key of `rel`, in the wire value encoding, as [`encode`] does.
fn key(cx: Cx<'_>, rel: RelId, v: &Val, out: &mut Vec<u8>) -> Option<()> {
    let schema = cx.schema;
    let r = schema.relation(rel);
    match (&r.generate, v) {
        (Some(Generator::Sequence), Val::Int(n)) => out.extend_from_slice(&n.to_le_bytes()),
        (Some(Generator::Uuidv7), Val::Bytes(b)) if b.len() == 16 => out.extend_from_slice(b),
        (Some(Generator::Sequence | Generator::Uuidv7), _) => return None,
        (None | Some(Generator::Clock), _) => {
            let field = |f: &String| key_field_ty(schema, rel, f);
            return match r.key.as_slice() {
                [f] => value(cx, (&field(f), None), &[], v, out),
                declared => {
                    let Val::Record(fields) = v else {
                        return None;
                    };
                    let sorted = key_names(schema, rel);
                    declared.iter().try_for_each(|f| {
                        let at = sorted.iter().position(|n| n == f)?;
                        value(cx, (&field(f), None), &[], fields.get(at)?, out)
                    })
                }
            };
        }
    }
    Some(())
}

/// Append the result descriptor of `ty` at `schema`. Returns `None` for a type with none: an
/// anonymous sum, a key generated by `uuidv7`, whose sixteen bytes no descriptor describes, a key
/// of a relation not yet declared or of constructors not yet resolved, or a type no value takes.
fn descriptor(schema: &Schema, ty: &Ty, out: &mut Vec<u8>) -> Option<()> {
    match ty {
        Ty::Base(b) => {
            let (code, scale) = base_code(*b);
            out.push(code);
            if let Some(s) = scale {
                put_uvarint(u64::from(s), out);
            }
        }
        Ty::Data { def, args, .. } => match &schema.ty(*def).kind {
            TypeDefKind::Newtype { base, .. } => {
                out.push(0x24);
                text(&type_name(schema, *def), out);
                descriptor(schema, &base.subst(args), out)?;
            }
            TypeDefKind::Sum { .. } => sum_descriptor(schema, ty, false, out)?,
        },
        Ty::Key {
            rel: RelRef::Declared(rel),
            ctors,
        } => key_descriptor(schema, (*rel, ctors), out)?,
        Ty::Tag(t) => sum_descriptor(schema, t, true, out)?,
        Ty::Set(t) | Ty::NonEmpty(t) => {
            out.push(0x22);
            descriptor(schema, t, out)?;
        }
        Ty::Record(fs) => {
            out.push(0x20);
            text("", out);
            fields(
                schema,
                &mut fs.iter().map(|(n, t)| (n.as_str(), t.clone())),
                out,
            )?;
        }
        Ty::Key {
            rel: RelRef::Ahead(_),
            ..
        }
        | Ty::Sum { .. }
        | Ty::Param(_)
        | Ty::Group(..)
        | Ty::Fn(..)
        | Ty::Unit
        | Ty::Change => return None,
    }
    Some(())
}

/// Append the result descriptor of `ty`, a declared sum, or of a tag of it when `tags`: a record
/// for a sum of one constructor, else each constructor of its set, with no fields for a tag.
fn sum_descriptor(schema: &Schema, ty: &Ty, tags: bool, out: &mut Vec<u8>) -> Option<()> {
    let Ty::Data { def, args, ctors } = ty else {
        return None;
    };
    let TypeDefKind::Sum {
        header, ctors: all, ..
    } = &schema.ty(*def).kind
    else {
        return None;
    };
    let payload = |c: usize| {
        (header.iter().chain(&all[c].fields))
            .filter(|_| !tags)
            .map(|f| (f.name.as_str(), f.ty.subst(args)))
    };
    if all.len() == 1 && !tags {
        out.push(0x20);
        text(&type_name(schema, *def), out);
        return fields(schema, &mut payload(0), out);
    }
    out.push(0x21);
    text(&type_name(schema, *def), out);
    let ids: Vec<_> = schema.ids().type_ctor_ids(*def).collect();
    let members: Vec<u32> = match ctors {
        Some(set) => set.clone(),
        None => (0..all.len() as u32).collect(),
    };
    put_uvarint(members.len() as u64, out);
    members.into_iter().try_for_each(|c| {
        let (_, id) = ids.iter().find(|(r, _)| r.index() == c)?;
        put_uvarint(id.raw(), out);
        text(&all.get(c as usize)?.name, out);
        fields(schema, &mut payload(c as usize), out)
    })
}

/// Returns the qualified name of declared type `def`.
fn type_name(schema: &Schema, def: TypeId) -> String {
    let d = schema.ty(def);
    format!("{}::{}", schema.module(d.module).name, d.name)
}

/// Append the result descriptor of a key of `rel` naming constructors `ctors`, as [`descriptor`]
/// does.
fn key_descriptor(
    schema: &Schema,
    (rel, ctors): (RelId, &KeyCtors),
    out: &mut Vec<u8>,
) -> Option<()> {
    let r = schema.relation(rel);
    let ids: Vec<_> = schema.ids().type_ctor_ids(r.elem_def).collect();
    let listed: Vec<u64> = match ctors {
        KeyCtors::All => ids.iter().map(|(_, id)| id.raw()).collect(),
        KeyCtors::Only(set) => (set.iter())
            .map(|c| {
                ids.iter()
                    .find(|(r, _)| r.index() == *c)
                    .map(|(_, id)| id.raw())
            })
            .collect::<Option<_>>()?,
        KeyCtors::Late(_) => return None,
    };
    out.push(0x23);
    text(
        &format!("{}::{}", schema.module(r.module).name, r.name),
        out,
    );
    put_uvarint(listed.len() as u64, out);
    listed.into_iter().for_each(|id| put_uvarint(id, out));
    match (&r.generate, r.key.as_slice()) {
        (Some(Generator::Sequence), _) => out.push(0x04),
        (Some(Generator::Uuidv7), _) => {
            out.push(0x24);
            text(&type_name(schema, schema.prelude().uuid()), out);
            out.push(0x09);
        }
        (None | Some(Generator::Clock), [f]) => {
            descriptor(schema, &key_field_ty(schema, rel, f), out)?;
        }
        (None | Some(Generator::Clock), declared) => {
            out.push(0x20);
            text("", out);
            let mut fs = declared
                .iter()
                .map(|f| (f.as_str(), key_field_ty(schema, rel, f)));
            fields(schema, &mut fs, out)?;
        }
    }
    Some(())
}

/// Append the `list` of `fs`, each a field name and its type's result descriptor.
fn fields(
    schema: &Schema,
    fs: &mut dyn Iterator<Item = (&str, Ty)>,
    out: &mut Vec<u8>,
) -> Option<()> {
    let fs: Vec<_> = fs.collect();
    put_uvarint(fs.len() as u64, out);
    fs.iter().try_for_each(|(n, t)| {
        text(n, out);
        descriptor(schema, t, out)
    })
}

fn text(t: &str, out: &mut Vec<u8>) {
    bytes(t.as_bytes(), out);
}

/// Returns the first byte of the result descriptor of base type `b`, and its scale for a
/// `Decimal`.
fn base_code(b: Base) -> (u8, Option<u8>) {
    match b {
        Base::I8 => (0x01, None),
        Base::I16 => (0x02, None),
        Base::I32 => (0x03, None),
        Base::I64 => (0x04, None),
        Base::F32 => (0x05, None),
        Base::F64 => (0x06, None),
        Base::Decimal(s) => (0x07, Some(s)),
        Base::Text => (0x08, None),
        Base::Bytes => (0x09, None),
        Base::Instant => (0x0A, None),
        Base::Date => (0x0B, None),
        Base::Time => (0x0C, None),
        Base::DateTime => (0x0D, None),
        Base::ZonedDateTime => (0x0E, None),
        Base::Duration => (0x0F, None),
        Base::Period => (0x10, None),
        Base::SortKey => (0x11, None),
    }
}

/// Append `v`, a value of base type `b`, in the wire value encoding. Returns `None` when it is no
/// value of `b` or names a zone the rules do not define.
fn base(b: Base, v: &Val, out: &mut Vec<u8>) -> Option<()> {
    match (b, v) {
        (Base::I8, Val::Int(n)) => out.extend_from_slice(&i8::try_from(*n).ok()?.to_le_bytes()),
        (Base::I16, Val::Int(n)) => out.extend_from_slice(&i16::try_from(*n).ok()?.to_le_bytes()),
        (Base::I32, Val::Int(n)) => out.extend_from_slice(&i32::try_from(*n).ok()?.to_le_bytes()),
        (Base::I64, Val::Int(n))
        | (Base::Instant, Val::Instant(n))
        | (Base::Time, Val::Time(n))
        | (Base::DateTime, Val::DateTime(n))
        | (Base::Duration, Val::Duration(n)) => out.extend_from_slice(&n.to_le_bytes()),
        (Base::F32, Val::F32(x)) => out.extend_from_slice(&x.get().to_bits().to_le_bytes()),
        (Base::F64, Val::F64(x)) => out.extend_from_slice(&x.get().to_bits().to_le_bytes()),
        (Base::Decimal(_), Val::Decimal(n)) => out.extend_from_slice(&n.to_le_bytes()),
        (Base::Text, Val::Text(s)) => bytes(s.as_bytes(), out),
        (Base::Bytes, Val::Bytes(b)) | (Base::SortKey, Val::SortKey(b)) => bytes(b, out),
        (Base::Date, Val::Date(d)) => out.extend_from_slice(&d.to_le_bytes()),
        (Base::ZonedDateTime, Val::Zoned { local, zone }) => {
            let offset = zoned_offset(*local, zone)?;
            out.extend_from_slice(&local.to_le_bytes());
            bytes(zone.as_bytes(), out);
            out.extend_from_slice(&offset.to_le_bytes());
        }
        (Base::Period, Val::Period { months, days }) => {
            out.extend_from_slice(&months.to_le_bytes());
            out.extend_from_slice(&days.to_le_bytes());
        }
        _ => return None,
    }
    Some(())
}

fn bytes(b: &[u8], out: &mut Vec<u8>) {
    put_uvarint(b.len() as u64, out);
    out.extend_from_slice(b);
}

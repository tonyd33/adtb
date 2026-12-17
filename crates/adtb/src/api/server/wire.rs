//! Values of the schema's types in the wire value encoding.

use adtb_lang::ast;
use adtb_lang::schema::{Generator, Schema, TypeDefKind};
use adtb_lang::textual::{key_field_ty, key_names};
use adtb_lang::types::{Base, RelId, RelRef, Ty};

use crate::exec::{Val, zoned_offset};
use crate::heap::put_uvarint;

/// A type argument in scope: its type and the type expression a signature writes for it.
#[derive(Clone)]
struct Arg<'a> {
    ty: Ty,
    written: Option<&'a ast::Type>,
}

/// Append `v`, a value of `ty` at `schema`, in the wire value encoding, the fields of each
/// anonymous record in the order `written`, the type expression of a signature, writes them.
/// Returns `None` when the encoding of `v` is not fixed: a set, whose element order is free, an
/// anonymous record with no written order, an anonymous sum, a key of a relation not yet declared,
/// a zone the rules do not define, or a value not of `ty`.
pub(in crate::api) fn encode(
    schema: &Schema,
    (ty, written): (&Ty, Option<&ast::Type>),
    v: &Val,
    out: &mut Vec<u8>,
) -> Option<()> {
    value(schema, (ty, written), &[], v, out)
}

fn value(
    schema: &Schema,
    (ty, written): (&Ty, Option<&ast::Type>),
    env: &[Arg<'_>],
    v: &Val,
    out: &mut Vec<u8>,
) -> Option<()> {
    match ty {
        Ty::Base(b) => base(*b, v, out),
        Ty::Param(i) => {
            let a = env.get(*i as usize)?;
            value(schema, (&a.ty, a.written), &[], v, out)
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
                TypeDefKind::Newtype { base, .. } => value(schema, (base, None), &inner, v, out),
                TypeDefKind::Sum {
                    header, ctors: all, ..
                } => {
                    let (at, fields) = match v {
                        Val::Ctor(at, fields) => (*at, fields),
                        Val::Record(fields) => (0, fields),
                        _ => return None,
                    };
                    let c = all.get(at as usize)?;
                    if ctors.as_ref().map_or(all.len(), Vec::len) > 1 {
                        let ids = schema.ids().type_ctor_ids(*def);
                        let (_, id) = ids.into_iter().find(|(r, _)| r.index() == at)?;
                        put_uvarint(id.raw(), out);
                    }
                    let declared: Vec<_> = header.iter().chain(&c.fields).collect();
                    (declared.len() == fields.len()).then_some(())?;
                    (declared.iter().zip(fields.iter()))
                        .try_for_each(|(f, x)| value(schema, (&f.ty, None), &inner, x, out))
                }
            }
        }
        Ty::Key {
            rel: RelRef::Declared(rel),
            ..
        } => key(schema, *rel, v, out),
        Ty::Record(fs) => {
            let (Val::Record(xs), Some(ast::TypeKind::Record(wfs))) = (v, written.map(|w| &w.kind))
            else {
                return None;
            };
            (fs.len() == xs.len() && wfs.len() == fs.len()).then_some(())?;
            wfs.iter().try_for_each(|w| {
                let at = fs.iter().position(|(n, _)| *n == w.name.text)?;
                value(schema, (&fs.get(at)?.1, Some(&w.ty)), env, xs.get(at)?, out)
            })
        }
        Ty::Key {
            rel: RelRef::Ahead(_),
            ..
        }
        | Ty::Set(_)
        | Ty::NonEmpty(_)
        | Ty::Sum { .. }
        | Ty::Group(..)
        | Ty::Tag(_)
        | Ty::Fn(..)
        | Ty::Unit
        | Ty::Change => None,
    }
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
fn key(schema: &Schema, rel: RelId, v: &Val, out: &mut Vec<u8>) -> Option<()> {
    let r = schema.relation(rel);
    match (&r.generate, v) {
        (Some(Generator::Sequence), Val::Int(n)) => out.extend_from_slice(&n.to_le_bytes()),
        (Some(Generator::Uuidv7), Val::Bytes(b)) if b.len() == 16 => out.extend_from_slice(b),
        (Some(Generator::Sequence | Generator::Uuidv7), _) => return None,
        (None | Some(Generator::Clock), _) => {
            let field = |f: &String| key_field_ty(schema, rel, f);
            return match r.key.as_slice() {
                [f] => value(schema, (&field(f), None), &[], v, out),
                declared => {
                    let Val::Record(fields) = v else {
                        return None;
                    };
                    let sorted = key_names(schema, rel);
                    declared.iter().try_for_each(|f| {
                        let at = sorted.iter().position(|n| n == f)?;
                        value(schema, (&field(f), None), &[], fields.get(at)?, out)
                    })
                }
            };
        }
    }
    Some(())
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
        (Base::F32, Val::F32(x)) => {
            let x = canonical(f64::from(x.get())) as f32;
            out.extend_from_slice(&x.to_bits().to_le_bytes());
        }
        (Base::F64, Val::F64(x)) => {
            out.extend_from_slice(&canonical(x.get()).to_bits().to_le_bytes());
        }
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

/// Returns `x` with every NaN the canonical quiet NaN and -0.0 as 0.0.
fn canonical(x: f64) -> f64 {
    if x.is_nan() {
        f64::NAN
    } else if x == 0.0 {
        0.0
    } else {
        x
    }
}

fn bytes(b: &[u8], out: &mut Vec<u8>) {
    put_uvarint(b.len() as u64, out);
    out.extend_from_slice(b);
}

//! Print a value a server sent, read at the type its result describes, in the textual syntax.

use adtb::Value;
use adtb_lang::textual::{Ctor, Form, KeyForm, Named, Scalar, Textual, print};
use adtb_lang::types::Base;
use adtb_wire::wire::{self, Field, Type};

/// The names the wire gives the prelude's types that print in a syntax of their own.
const UUID: &str = "prelude::Uuid";
const SPAN: &str = "prelude::Span";

/// Returns `v`, a value of `ty`, in the textual syntax, each declared name without its module,
/// or why it does not print.
pub(crate) fn printed(ty: &Type, v: &wire::Value) -> Result<String, String> {
    let value = value(ty, v).ok_or_else(|| format!("a row is not a value of {ty:?}: {v:?}"))?;
    print(&value, &form(ty)).map_err(|e| e.to_string())
}

/// Returns `name` without the module that qualifies it.
fn short(name: &str) -> String {
    name.rsplit("::").next().unwrap_or(name).to_owned()
}

fn base(ty: &Type) -> Option<Base> {
    Some(match ty {
        Type::I8 => Base::I8,
        Type::I16 => Base::I16,
        Type::I32 => Base::I32,
        Type::I64 => Base::I64,
        Type::F32 => Base::F32,
        Type::F64 => Base::F64,
        Type::Decimal(scale) => Base::Decimal(*scale),
        Type::Text => Base::Text,
        Type::Bytes | Type::Uuid => Base::Bytes,
        Type::Instant => Base::Instant,
        Type::Date => Base::Date,
        Type::Time => Base::Time,
        Type::DateTime => Base::DateTime,
        Type::ZonedDateTime => Base::ZonedDateTime,
        Type::Duration => Base::Duration,
        Type::Period => Base::Period,
        Type::SortKey => Base::SortKey,
        _ => return None,
    })
}

/// Returns the forms of `fields`, in the order given.
fn forms(fields: &[Field]) -> Vec<(String, Form)> {
    (fields.iter())
        .map(|f| (f.name.clone(), form(&f.ty)))
        .collect()
}

/// Returns the form of the values of `ty`. An anonymous record's or constructor's fields are held
/// sorted by name and print in the order the type gives them, which is the order written.
fn form(ty: &Type) -> Form {
    if let Some(b) = base(ty) {
        return match ty {
            Type::Uuid => Form::Uuid,
            _ => Form::Base(b),
        };
    }
    match ty {
        Type::Record { name, fields } if name.is_empty() && fields.is_empty() => Form::Unit,
        Type::Record { name, fields } if name.is_empty() => {
            Form::Record(Named::written(forms(fields)))
        }
        Type::Record { name, fields } if name == SPAN => Form::Span(Box::new(
            fields.first().map_or(Form::Opaque, |f| form(&f.ty)),
        )),
        Type::Record { name, fields } => Form::Sum {
            ctors: vec![Ctor {
                name: short(name),
                fields: Named::new(forms(fields)),
            }],
            allowed: None,
        },
        Type::Sum { name, ctors } => Form::Sum {
            ctors: (ctors.iter())
                .map(|c| Ctor {
                    name: c.name.clone(),
                    fields: if name.is_empty() {
                        Named::written(forms(&c.fields))
                    } else {
                        Named::new(forms(&c.fields))
                    },
                })
                .collect(),
            allowed: None,
        },
        Type::Set(elem) => Form::Set {
            elem: Box::new(form(elem)),
            nonempty: false,
        },
        Type::Key {
            relation, value, ..
        } => Form::Key {
            rel: short(relation),
            value: match &**value {
                Type::Record { name, fields } if name.is_empty() && !fields.is_empty() => {
                    KeyForm::Fields(Named::written(forms(fields)))
                }
                one => KeyForm::One(Box::new(form(one))),
            },
        },
        Type::Newtype { name, .. } if name == UUID => Form::Uuid,
        Type::Newtype { name, inner } => Form::Newtype {
            name: short(name),
            base: Box::new(form(inner)),
        },
        _ => Form::Opaque,
    }
}

/// Returns the scalar `v` holds.
fn scalar(v: &wire::Value) -> Option<Scalar<'_>> {
    use wire::Value as V;
    Some(match v {
        V::Int(x) => Scalar::Int(*x),
        V::F32(x) => Scalar::F32(*x),
        V::F64(x) => Scalar::F64(*x),
        V::Decimal(x) => Scalar::Decimal(*x),
        V::Text(t) => Scalar::Text(t),
        V::Bytes(b) | V::SortKey(b) => Scalar::Bytes(b),
        V::Uuid(b) => Scalar::Bytes(b),
        V::Instant(t) => Scalar::Instant(*t),
        V::Date(d) => Scalar::Date(i64::from(*d)),
        V::Time(t) => Scalar::Time(*t),
        V::DateTime(t) => Scalar::DateTime(*t),
        V::Zoned { local, zone, .. } => Scalar::Zoned {
            local: *local,
            zone,
        },
        V::Duration(d) => Scalar::Duration(*d),
        V::Period { months, days } => Scalar::Period {
            months: *months,
            days: *days,
        },
        V::Record(_) | V::Ctor { .. } | V::Set(_) => return None,
    })
}

/// Returns the values of `fields` that `vs` holds, paired with their names, sorted by name when
/// `sorted`.
fn fields<'f>(
    fields: &'f [Field],
    vs: &[wire::Value],
    sorted: bool,
) -> Option<Vec<(&'f str, Value)>> {
    if fields.len() != vs.len() {
        return None;
    }
    let mut out = (fields.iter().zip(vs))
        .map(|(f, v)| Some((f.name.as_str(), value(&f.ty, v)?)))
        .collect::<Option<Vec<_>>>()?;
    if sorted {
        out.sort_by(|a, b| a.0.cmp(b.0));
    }
    Some(out)
}

/// Returns the engine's value of `v`, a value of `ty`, shaped as [`form`] of `ty` reads it, or
/// `None` when `v` is not a value of `ty`.
fn value(ty: &Type, v: &wire::Value) -> Option<Value> {
    if let Some(b) = base(ty) {
        return Some(Value::of_scalar(scalar(v)?, b));
    }
    Some(match (ty, v) {
        (Type::Record { name, fields: fs }, wire::Value::Record(vs)) if name.is_empty() => {
            Value::of_record(fields(fs, vs, true)?)
        }
        (Type::Record { fields: fs, .. }, wire::Value::Record(vs)) => {
            Value::of_ctor(0, fields(fs, vs, false)?)
        }
        (Type::Sum { name, ctors }, wire::Value::Ctor { tag, fields: vs }) => {
            let at = ctors.iter().position(|c| c.tag == *tag)?;
            let fs = fields(&ctors[at].fields, vs, name.is_empty())?;
            Value::of_ctor(u32::try_from(at).ok()?, fs)
        }
        (Type::Set(elem), wire::Value::Set(vs)) => {
            Value::of_set(vs.iter().map(|v| value(elem, v)).collect::<Option<_>>()?)
        }
        (Type::Key { value: inner, .. }, v) => Value::of_key(value(inner, v)?),
        (Type::Newtype { inner, .. }, v) => value(inner, v)?,
        _ => return None,
    })
}

//! Values of the schema's types in the wire value encoding, through the codec of `adtb_wire`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::refs::CtorRef;
use adtb_lang::schema::{Generator, Schema, TypeDefKind};
use adtb_lang::textual::{key_field_ty, key_names};
use adtb_lang::types::{Base, Ctors, Fields, RelId, RelRef, Ty, TypeId};
use adtb_wire::wire::{self, Field, ResultType, Type, Value, Writer};

pub(in crate::api) use crate::catalog::result_type;
use crate::catalog::wire_tag;
use crate::exec::{F32, F64, Val, nodes, shared, zoned_offset};
use crate::write::ChangeRows;
use crate::write::ChangedRows;

use super::error::Error;
use super::error_value::unwired;

/// Append `v`, a value of `ty` at `schema`, in the wire value encoding.
///
/// Errors: `NoType` when `ty` has no wire type, `NotOfType` for a value not of `ty` or a zone the
/// rules do not define, and `Wire` when the codec refuses the value.
fn encode(schema: &Schema, ty: &Ty, v: &Val, out: &mut Vec<u8>) -> Result<(), Unencoded> {
    let wty = result_type(schema, ty).ok_or(Unencoded::NoType)?;
    encode_as(schema, ty, &wty, v, out)
}

/// Append `v`, a value of `ty` at `schema`, as [`encode`] does, `wty` the wire type of `ty`.
fn encode_as(
    schema: &Schema,
    ty: &Ty,
    wty: &Type,
    v: &Val,
    out: &mut Vec<u8>,
) -> Result<(), Unencoded> {
    let v = value(schema, ty, &[], wty, v).ok_or(Unencoded::NotOfType)?;
    let mut w = Writer::new();
    wire::encode(wty, &v, &mut w).map_err(Unencoded::Wire)?;
    out.extend(w.into_bytes());
    Ok(())
}

/// Append `v`, the argument `what` names of a parameter of type `ty` at `schema`, in the wire
/// value encoding.
///
/// Fail with `Malformed` naming `what` when `v` is not a value of `ty`, the codec's refusal
/// among them, and with an internal error naming why when `ty` has no wire type.
pub(in crate::api) fn argument(
    schema: &Schema,
    ty: &Ty,
    v: &Val,
    out: &mut Vec<u8>,
    what: impl Fn() -> String,
) -> Result<(), Error> {
    let encoded = if super::value::valid(schema, ty, v) {
        encode(schema, ty, v, out)
    } else {
        Err(Unencoded::NotOfType)
    };
    let refused = |why: &str| {
        let what = what();
        Error::malformed(format!(
            "{what} is not a value of its declared parameter type{why}"
        ))
    };
    match encoded {
        Ok(()) => Ok(()),
        Err(Unencoded::NotOfType) => Err(refused("")),
        Err(why @ Unencoded::Wire(_)) => Err(refused(&format!(": {why}"))),
        Err(why @ Unencoded::NoType) => {
            Err(Error::rejected(unwired(Unwired::Argument(what()), why)))
        }
    }
}

/// The wire forms a test compares the results of in-process calls in, and the calls it sends.
#[cfg(any(test, feature = "testing"))]
mod tested {
    use adtb_lang::schema::Schema;
    use adtb_lang::types::Ty;
    use adtb_wire::wire::{self, Type, Writer};

    use super::super::Database;
    use super::super::RejectReason;
    use super::super::error::Error;
    use super::super::error_value::unwired;
    use super::super::registered::Registered;
    use super::super::text::DynRows;
    use super::{Unencoded, Unwired, argument, result_type, to_wire};
    use crate::exec::Val;
    use crate::runtime::Runtime;

    impl<R: Runtime> Registered<R> {
        /// Returns `args`, the arguments of the callable of `ordinal` in parameter order, as a Call's
        /// `args`: each in the wire encoding of its parameter's type at the version the registration
        /// is checked at, concatenated.
        fn wire_arguments(&self, ordinal: u32, args: &[Val]) -> Result<Vec<u8>, Error> {
            let callee = (self.callee(ordinal))
                .ok_or_else(|| Error::rejected(RejectReason::UnknownQuery))?;
            if callee.types.len() != args.len() {
                return Err(Error::malformed(format!(
                    "`{}` takes {} arguments, not {}",
                    callee.name,
                    callee.types.len(),
                    args.len()
                )));
            }
            let mut out = Vec::new();
            for (i, (ty, v)) in callee.types.iter().zip(args).enumerate() {
                argument(self.schema(), ty, v, &mut out, || {
                    format!("argument {} of `{}`", i + 1, callee.name)
                })?;
            }
            Ok(out)
        }

        /// Returns the wire type of each element of the result of the callable of `ordinal` at the
        /// version the registration is checked at: the element type of a set, else the result's
        /// type. Returns `None` for an ordinal past the callables or a type with no wire type.
        pub fn wire_result(&self, ordinal: u32) -> Option<Type> {
            let result = self.callee(ordinal)?.result;
            let element = match result {
                Ty::Set(e) | Ty::NonEmpty(e) => e,
                t => t,
            };
            result_type(self.schema(), element)
        }

        /// Returns each of `rows`, the result of a call of this registration, in the wire encoding
        /// at the version the registration is checked at, as a Rows message holds it.
        ///
        /// Fail with an internal error naming why when the rows' type has no wire encoding or a row
        /// is no value of it.
        pub fn wire_rows(&self, rows: &DynRows) -> Result<Vec<Vec<u8>>, Error> {
            rows.wire_rows(self.schema())
        }
    }

    impl DynRows {
        /// Returns each row left to read, a value of the rows' type at `schema`, in the wire
        /// encoding, as a Rows message holds it.
        ///
        /// Fail with an internal error naming why when the rows' type has no wire encoding at
        /// `schema`, among them a type `schema` lacks such as a temp relation's, or a row is no value
        /// of it.
        pub fn wire_rows(&self, schema: &Schema) -> Result<Vec<Vec<u8>>, Error> {
            let unwired_as =
                |why| Error::rejected(unwired(Unwired::Result(self.ty().clone()), why));
            let outside =
                |t: &Ty| matches!(t, Ty::Data { def, .. } if def.0 as usize >= schema.types.len());
            if self.ty().mentions(&outside) {
                return Err(unwired_as(Unencoded::NoType));
            }
            let w = result_type(schema, self.ty()).ok_or_else(|| unwired_as(Unencoded::NoType))?;
            self.left()
                .iter()
                .map(|v| {
                    let v = to_wire(schema, self.ty(), &w, v)
                        .ok_or_else(|| unwired_as(Unencoded::NotOfType))?;
                    let mut out = Writer::new();
                    wire::encode(&w, &v, &mut out).map_err(|e| unwired_as(Unencoded::Wire(e)))?;
                    Ok(out.into_bytes())
                })
                .collect()
        }
    }

    impl<R: Runtime> Database<R> {
        /// Returns a call of `ordinal` of the registration `name` this open serves with `args` as a
        /// client sends it, binding nothing and renewing no lease: the Call's `args` and the wire
        /// type of each element of its result.
        ///
        /// Fail with `UnknownBundle` for a name no registration of this open has, with
        /// `UnknownQuery` for an ordinal past the callables, and with `Malformed` naming the first
        /// argument that is no value of its type or the count when it differs.
        pub fn wire_call(
            &self,
            name: &str,
            ordinal: u32,
            args: &[Val],
        ) -> Result<(Vec<u8>, Option<Type>), Error> {
            let reg = Registered::served(&self.engine, name).ok_or_else(|| {
                Error::rejected(RejectReason::UnknownBundle {
                    bundle: name.to_owned(),
                })
            })?;
            let encoded = reg.wire_arguments(ordinal, args)?;
            Ok((encoded, reg.wire_result(ordinal)))
        }
    }
}

/// Returns the body of the ResultType message of a result whose elements are of wire type `ty`,
/// in the order of an `order by` when `ordered`.
///
/// Errors: `NonNfcText` for a name not in NFC, and `Limit` for a type nesting deeper than the
/// codec's limit.
pub(in crate::api) fn described(ty: Type, ordered: bool) -> Result<Vec<u8>, wire::Error> {
    let mut w = Writer::new();
    ResultType { ty, ordered }.write(&mut w)?;
    Ok(w.into_bytes())
}

/// Returns the body of the ResultType message of a result whose elements are of type `ty`, `w`
/// its wire type if it has one, in the order of an `order by` when `ordered`.
///
/// Fail with an internal error naming why when `ty` has no wire encoding.
pub(in crate::api) fn result_type_body(
    ty: &Ty,
    w: Option<Type>,
    ordered: bool,
) -> Result<Vec<u8>, Error> {
    let why = match w.map(|w| described(w, ordered)) {
        Some(Ok(body)) => return Ok(body),
        Some(Err(e)) => Unencoded::Wire(e),
        None => Unencoded::NoType,
    };
    Err(Error::rejected(unwired(Unwired::Result(ty.clone()), why)))
}

/// Returns `v`, a value of `ty` at `schema`, as a value of `w`, the wire type of `ty`. Returns
/// `None` for a value not of `ty` or a zoned date-time whose zone the rules do not define.
pub(in crate::api) fn to_wire(schema: &Schema, ty: &Ty, w: &Type, v: &Val) -> Option<Value> {
    value(schema, ty, &[], w, v)
}

/// A constructor relation as a change set names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CtorKey {
    relation: u64,
    tag: u64,
}

/// The encodings of the rows of a constructor relation a change set changes.
#[derive(Default)]
struct EncodedRows {
    inserted: Vec<Vec<u8>>,
    deleted: Vec<Vec<u8>>,
}

/// The encodings of a change set's rows, in the order it lists the relations.
type Entries = BTreeMap<CtorKey, EncodedRows>;

/// Returns the change set of `rows`, rows of `schema`, every user relation's, in the
/// encoding of a feed's `changes`: a list of the constructor relations it changed, in order of
/// relation variable id and then constructor tag, each its relation variable id and its tag as
/// `uvarint`s, then its inserted rows and its deleted rows, each a list in ascending order of
/// their encodings as the constructor's row type.
///
/// Fail with an internal error naming the relation when a row has no wire encoding or its
/// relation or constructor no catalog id.
pub(in crate::api) fn change_set(schema: &Schema, rows: &ChangeRows) -> Result<Vec<u8>, Error> {
    let mut out = Entries::new();
    for ChangedRows {
        rel: r,
        inserted,
        deleted,
    } in rows.rows()
    {
        entries(schema, r, inserted.iter().map(|v| (v, true)), &mut out)?;
        entries(schema, r, deleted.iter().map(|v| (v, false)), &mut out)?;
    }
    Ok(written(out))
}

/// Returns the change set of a migration in the encoding of [`change_set`]: the rows `deleted`
/// of `before`, the schema it migrates from, and the rows `inserted` of `after`, the schema it
/// produces, each a row of the relation it names.
///
/// Fail as [`change_set`] fails.
pub(in crate::api) fn migration_change_set(
    before: &Schema,
    deleted: &[(RelId, Val)],
    after: &Schema,
    inserted: &[(RelId, Val)],
) -> Result<Vec<u8>, Error> {
    let mut out = Entries::new();
    for &(r, ref v) in deleted {
        entries(before, r, std::iter::once((v, false)), &mut out)?;
    }
    for &(r, ref v) in inserted {
        entries(after, r, std::iter::once((v, true)), &mut out)?;
    }
    Ok(written(out))
}

/// Add the encoding of each of `rows` of relation `r` of `schema` to `out`, as inserted when its
/// flag is set, else as deleted. Add nothing for a relation of the engine.
fn entries<'v>(
    schema: &Schema,
    r: RelId,
    rows: impl Iterator<Item = (&'v Val, bool)>,
    out: &mut Entries,
) -> Result<(), Error> {
    let rel = schema.relation(r);
    if schema.module(rel.module).engine {
        return Ok(());
    }
    let what = || format!("a row of {} in a `Commit` row's change set", rel.name);
    let fail = |why| Error::rejected(unwired(Unwired::Argument(what()), why));
    let id = (schema.ids().relation_id(r)).ok_or_else(|| fail(Unencoded::NoType))?;
    for (v, ins) in rows {
        let Val::Ctor(c, _) = v else {
            return Err(fail(Unencoded::NotOfType));
        };
        let tag = wire_tag(schema, rel.elem_def, *c).ok_or_else(|| fail(Unencoded::NoType))?;
        let args = match &rel.elem {
            Ty::Data { args, .. } => args.clone(),
            _ => Vec::new(),
        };
        let ty = Ty::Data {
            def: rel.elem_def,
            args,
            ctors: Some(vec![*c]),
        };
        let mut row = Vec::new();
        encode(schema, &ty, v, &mut row).map_err(fail)?;
        let EncodedRows {
            inserted: i,
            deleted: d,
        } = out
            .entry(CtorKey {
                relation: id.raw(),
                tag,
            })
            .or_default();
        if ins { i } else { d }.push(row);
    }
    Ok(())
}

/// The wire encoding of the rows of one relation, each as a value of its element type.
#[derive(Debug)]
pub(in crate::api) struct RowEncoding<'s> {
    schema: &'s Schema,
    elem: &'s Ty,
    wire: Option<Type>,
}

impl<'s> RowEncoding<'s> {
    /// Returns the encoding of the rows of relation `r` of `schema`.
    pub(in crate::api) fn of(schema: &'s Schema, r: RelId) -> RowEncoding<'s> {
        let elem = &schema.relation(r).elem;
        let wire = result_type(schema, elem);
        RowEncoding { schema, elem, wire }
    }

    /// Returns the wire encoding of the row `v`.
    ///
    /// Fail with why when the row has no wire encoding.
    pub(in crate::api) fn row(&self, v: &Val) -> Result<Vec<u8>, Unencoded> {
        let wire = self.wire.as_ref().ok_or(Unencoded::NoType)?;
        let mut out = Vec::new();
        encode_as(self.schema, self.elem, wire, v, &mut out)?;
        Ok(out)
    }
}

/// Returns `out` in the encoding of [`change_set`].
fn written(out: Entries) -> Vec<u8> {
    let mut w = Writer::new();
    w.uvarint(out.len() as u64);
    for (
        CtorKey { relation: id, tag },
        EncodedRows {
            mut inserted,
            mut deleted,
        },
    ) in out
    {
        w.uvarint(id);
        w.uvarint(tag);
        for rows in [&mut inserted, &mut deleted] {
            rows.sort_unstable();
            w.list(rows, |w, row| w.fixed(row));
        }
    }
    w.into_bytes()
}

/// Values that have no wire encoding.
#[derive(Debug)]
pub(in crate::api) enum Unwired {
    /// The argument this names.
    Argument(String),
    /// The report of the violated constraint this names.
    Report(String),
    /// A result of this type.
    Result(Ty),
    /// A recorded result whose values are read as of this type.
    Recorded(Ty),
}

/// Why values of a type have no wire encoding.
#[derive(Debug)]
pub(in crate::api) enum Unencoded {
    /// The type has no wire type.
    NoType,
    /// A value is not of the type.
    NotOfType,
    /// The codec refused the type's descriptor or a value.
    Wire(wire::Error),
}

impl std::fmt::Display for Unencoded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unencoded::NoType => f.write_str("the type has no wire type"),
            Unencoded::NotOfType => f.write_str("a value is not of the type"),
            Unencoded::Wire(e) => write!(f, "the codec refuses it: {e}"),
        }
    }
}

/// A violation report in wire form: the ResultType of its rows and the rows as a Rows body.
pub(in crate::api) struct WireReport {
    pub(in crate::api) descriptor: Vec<u8>,
    pub(in crate::api) body: Vec<u8>,
}

/// Returns the report of `rows`, rows of type `row` at `schema`: the ResultType of `row`, which
/// no `order by` orders, and the rows as a Rows body.
///
/// Errors: `NoType` when `row` has no wire type, `NotOfType` when a row is not of it, and `Wire`
/// when the codec refuses the type or a row.
pub(in crate::api) fn report(
    schema: &Schema,
    row: &Ty,
    rows: &[Val],
) -> Result<WireReport, Unencoded> {
    let wty = result_type(schema, row).ok_or(Unencoded::NoType)?;
    let mut body = Writer::new();
    body.uvarint(rows.len() as u64);
    for v in rows {
        let v = to_wire(schema, row, &wty, v).ok_or(Unencoded::NotOfType)?;
        wire::encode(&wty, &v, &mut body).map_err(Unencoded::Wire)?;
    }
    let described = described(wty, false).map_err(Unencoded::Wire)?;
    Ok(WireReport {
        descriptor: described,
        body: body.into_bytes(),
    })
}

/// Returns the wire type the values of `ty` take of `w`: `w` itself where `ty` may name the relation
/// of a key or the newtype `w` is of, else what `w` holds under each key and newtype, as for the
/// type [`structure`] gives `w`.
fn bare<'w>(ty: &Ty, mut w: &'w Type) -> &'w Type {
    if !matches!(ty, Ty::Data { .. } | Ty::Key { .. } | Ty::Param(_)) {
        while let Type::Key { value: of, .. } | Type::Newtype { inner: of, .. } = w {
            w = of;
        }
    }
    w
}

/// Returns `v`, a value of `ty` with type arguments `env`, as a value of `w`, the wire type of
/// `ty`. Each field and constructor of `w` is matched to `v`'s by name, or by catalog id for a
/// declared sum's constructor.
fn value(schema: &Schema, ty: &Ty, env: &[Ty], w: &Type, v: &Val) -> Option<Value> {
    Some(match (ty, bare(ty, w), v) {
        (Ty::Base(Base::Bytes), Type::Uuid, Val::Bytes(b)) => Value::Uuid((**b).try_into().ok()?),
        (Ty::Base(_), _, v) => scalar(v)?,
        (Ty::Param(i), w, v) => value(schema, env.get(*i as usize)?, &[], w, v)?,
        (Ty::Data { def, args, .. }, w, v) => {
            let inner: Vec<Ty> = args.iter().map(|a| a.subst(env)).collect();
            data(schema, *def, &inner, w, v)?
        }
        (Ty::Key { rel, .. }, Type::Key { value: kw, .. }, v) => key(schema, *rel, kw, v)?,
        (Ty::Tag(t), Type::Sum { ctors: wcs, .. }, Val::Ctor(at, xs)) if xs.is_empty() => {
            let tag = match &**t {
                Ty::Data { def, .. } => wire_tag(schema, *def, *at)?,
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
                .map(|x| value(schema, t, env, we, x))
                .collect::<Option<_>>()?,
        ),
        (Ty::Set(t) | Ty::NonEmpty(t), Type::Set(we), Val::List(xs)) => Value::Set(
            (xs.iter())
                .map(|x| value(schema, t, env, we, x))
                .collect::<Option<_>>()?,
        ),
        (Ty::Record(fs), Type::Record { fields: wfs, .. }, Val::Record(xs)) => {
            Value::Record(by_name(schema, fs, env, wfs, xs)?)
        }
        (Ty::Sum { ctors, .. }, Type::Sum { ctors: wcs, .. }, Val::Ctor(at, xs)) => {
            let (name, fs) = ctors.get(*at as usize)?;
            let c = wcs.iter().find(|c| c.name == *name)?;
            Value::Ctor {
                tag: c.tag,
                fields: by_name(schema, fs, env, &c.fields, xs)?,
            }
        }
        (Ty::Unit, _, Val::Record(xs)) if xs.is_empty() => Value::Record(Vec::new()),
        _ => return None,
    })
}

/// Returns `v`, a value of declared type `def` with type arguments `env`, as a value of `w`.
fn data(schema: &Schema, def: TypeId, env: &[Ty], w: &Type, v: &Val) -> Option<Value> {
    Some(match (&schema.ty(def).kind, w) {
        (TypeDefKind::Newtype { base, .. }, Type::Newtype { inner: w, .. }) => {
            value(schema, base, env, w, v)?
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
                    let position = def == schema.prelude().position();
                    let n = if position { wfs.len() } else { xs.len() };
                    Value::Record(by_name(schema, declared.get(..n)?, env, wfs, xs.get(..n)?)?)
                }
                Type::Sum { ctors: wcs, .. } => {
                    let tag = wire_tag(schema, def, at)?;
                    let c = wcs.iter().find(|c| c.tag == tag)?;
                    Value::Ctor {
                        tag,
                        fields: by_name(schema, &declared, env, &c.fields, xs)?,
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
    fs: &[(String, Ty)],
    env: &[Ty],
    wfs: &[Field],
    xs: &[Val],
) -> Option<Vec<Value>> {
    (fs.len() == xs.len() && fs.len() == wfs.len()).then_some(())?;
    (wfs.iter())
        .map(|f| {
            let at = fs.iter().position(|(n, _)| *n == f.name)?;
            value(schema, &fs.get(at)?.1, env, &f.ty, xs.get(at)?)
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
                        value(schema, &t, &[], &f.ty, xs.get(at)?)
                    })
                    .collect::<Option<_>>()?,
            )
        }
        (None | Some(Generator::Clock), w, v) => {
            let [f] = r.key.as_slice() else {
                return None;
            };
            value(schema, &key_field_ty(schema, rel, f), &[], w, v)?
        }
    })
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

/// Returns `v`, a value of `w`, the wire type of `ty`, as a value of `ty` at `schema`: the inverse
/// of [`to_wire`]. Returns `None` for a value no value of `ty` encodes as, among them a zoned
/// date-time whose offset is not its zone's at its local time.
pub(in crate::api) fn from_wire(schema: &Schema, ty: &Ty, w: &Type, v: &Value) -> Option<Val> {
    back(schema, ty, &[], w, v)
}

/// Returns what [`from_wire`] takes at once to make the value of `v`, outside its own slot.
pub(in crate::api) fn copied(v: &Value) -> usize {
    /// Returns what the value holds, and what the lists it is built from take beside it.
    fn of(v: &Value) -> (usize, usize) {
        let all = |xs: &[Value], held: usize, list: usize| {
            (xs.iter().map(of)).fold((held, list), |(held, lists), (h, l)| {
                (held + h, lists.max(list + l))
            })
        };
        let slots = |n: usize| shared(n * size_of::<Val>());
        match v {
            Value::Text(t) | Value::Zoned { zone: t, .. } => (shared(t.len()), 0),
            Value::Bytes(b) | Value::SortKey(b) => (shared(b.len()), 0),
            Value::Uuid(b) => (shared(b.len()), 0),
            Value::Record(xs) | Value::Ctor { fields: xs, .. } => {
                all(xs, slots(xs.len()), slots(xs.len()))
            }
            Value::Set(xs) => {
                let held = shared(size_of::<BTreeSet<Val>>()) + nodes::<Val, ()>(xs.len());
                all(xs, held, 2 * slots(xs.len()))
            }
            Value::Int(_)
            | Value::F32(_)
            | Value::F64(_)
            | Value::Decimal(_)
            | Value::Instant(_)
            | Value::Date(_)
            | Value::Time(_)
            | Value::DateTime(_)
            | Value::Duration(_)
            | Value::Period { .. } => (0, 0),
        }
    }
    let (held, lists) = of(v);
    held + lists
}

fn back(schema: &Schema, ty: &Ty, env: &[Ty], w: &Type, v: &Value) -> Option<Val> {
    Some(match (ty, bare(ty, w), v) {
        (Ty::Base(Base::Bytes), Type::Uuid, Value::Uuid(b)) => Val::Bytes(Arc::from(&b[..])),
        (Ty::Base(b), _, v) => unscalar(*b, v)?,
        (Ty::Param(i), w, v) => back(schema, env.get(*i as usize)?, &[], w, v)?,
        (Ty::Data { def, args, .. }, w, v) => {
            let inner: Vec<Ty> = args.iter().map(|a| a.subst(env)).collect();
            back_data(schema, *def, &inner, w, v)?
        }
        (Ty::Key { rel, .. }, Type::Key { value: kw, .. }, v) => back_key(schema, *rel, kw, v)?,
        (Ty::Tag(t), Type::Sum { ctors: wcs, .. }, Value::Ctor { tag, fields }) => {
            fields.is_empty().then_some(())?;
            let at = match &**t {
                Ty::Data { def, .. } => ctor_at(schema, *def, *tag)?,
                Ty::Sum { ctors, .. } => {
                    let name = &wcs.of(*tag)?.name;
                    u32::try_from(ctors.iter().position(|(n, _)| n == name)?).ok()?
                }
                _ => return None,
            };
            Val::tag(at)
        }
        (Ty::Set(t) | Ty::NonEmpty(t), Type::Set(we), Value::Set(xs)) => {
            let mut held = Vec::with_capacity(xs.len());
            for x in xs {
                held.push(back(schema, t, env, we, x)?);
            }
            Val::set(held.into_iter().collect())
        }
        (Ty::Record(fs), Type::Record { fields: wfs, .. }, Value::Record(xs)) => {
            Val::record(unname(schema, fs, env, wfs, xs)?)
        }
        (Ty::Sum { ctors, .. }, Type::Sum { ctors: wcs, .. }, Value::Ctor { tag, fields }) => {
            let c = wcs.of(*tag)?;
            let at = ctors.iter().position(|(n, _)| *n == c.name)?;
            let fs = &ctors.get(at)?.1;
            Val::ctor(
                u32::try_from(at).ok()?,
                unname(schema, fs, env, &c.fields, fields)?,
            )
        }
        (Ty::Unit, _, Value::Record(xs)) if xs.is_empty() => Val::record(Vec::new()),
        _ => return None,
    })
}

/// Returns whether `v` holds a zoned date-time whose offset is not the one the zone rules give its
/// zone at its local time.
pub(in crate::api) fn outdated_zone(v: &Value) -> bool {
    match v {
        Value::Zoned {
            local,
            zone,
            offset,
        } => zoned_offset(*local, zone) != Some(*offset),
        Value::Record(xs) | Value::Set(xs) | Value::Ctor { fields: xs, .. } => {
            xs.iter().any(outdated_zone)
        }
        _ => false,
    }
}

/// Returns the type of the values of `w` that names no declaration: a declared record or sum as an
/// anonymous one, and a key or a newtype as the type its values take.
pub(in crate::api) fn structure(w: &Type) -> Ty {
    let fields = |fs: &[Field]| Fields::new(fs.iter().map(|f| (f.name.clone(), structure(&f.ty))));
    Ty::Base(match w {
        Type::I8 => Base::I8,
        Type::I16 => Base::I16,
        Type::I32 => Base::I32,
        Type::I64 => Base::I64,
        Type::F32 => Base::F32,
        Type::F64 => Base::F64,
        Type::Decimal(s) => Base::Decimal(*s),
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
        Type::Record { fields: fs, .. } if fs.is_empty() => return Ty::Unit,
        Type::Record { fields: fs, .. } => return Ty::Record(fields(fs)),
        Type::Sum { ctors, .. } => {
            return Ty::Sum {
                ctors: Ctors::new(ctors.iter().map(|c| (c.name.clone(), fields(&c.fields)))),
                sel: None,
            };
        }
        Type::Set(e) => return Ty::Set(Box::new(structure(e))),
        Type::Key { value, .. } => return structure(value),
        Type::Newtype { inner, .. } => return structure(inner),
    })
}

/// Returns the position of the constructor of `def` whose wire tag is `tag`.
fn ctor_at(schema: &Schema, def: TypeId, tag: u64) -> Option<u32> {
    (schema.ids().ctor_numbered(def, tag)).map(CtorRef::index)
}

fn back_data(schema: &Schema, def: TypeId, env: &[Ty], w: &Type, v: &Value) -> Option<Val> {
    Some(match (&schema.ty(def).kind, w, v) {
        (TypeDefKind::Newtype { base, .. }, Type::Newtype { inner: w, .. }, v) => {
            back(schema, base, env, w, v)?
        }
        (TypeDefKind::Sum { header, ctors, .. }, _, _) => {
            let (at, wfs, xs) = match (w, v) {
                (Type::Record { fields, .. }, Value::Record(xs)) if ctors.len() == 1 => {
                    (0, fields, xs)
                }
                (Type::Sum { ctors: wcs, .. }, Value::Ctor { tag, fields }) => {
                    let c = wcs.of(*tag)?;
                    (ctor_at(schema, def, *tag)?, &c.fields, fields)
                }
                _ => return None,
            };
            let declared: Vec<(String, Ty)> = (header.iter())
                .chain(&ctors.get(at as usize)?.fields)
                .map(|f| (f.name.clone(), f.ty.clone()))
                .collect();
            Val::ctor(at, unname(schema, &declared, env, wfs, xs)?)
        }
        _ => return None,
    })
}

/// Returns the values `xs` of the wire fields `wfs` in the order of fields `fs`, each taken by its
/// name.
fn unname(
    schema: &Schema,
    fs: &[(String, Ty)],
    env: &[Ty],
    wfs: &[Field],
    xs: &[Value],
) -> Option<Vec<Val>> {
    (fs.len() == xs.len() && fs.len() == wfs.len()).then_some(())?;
    let mut made = Vec::with_capacity(fs.len());
    for (name, ty) in fs {
        let at = wfs.iter().position(|f| f.name == *name)?;
        made.push(back(schema, ty, env, &wfs.get(at)?.ty, xs.get(at)?)?);
    }
    Some(made)
}

fn back_key(schema: &Schema, rel: RelRef, w: &Type, v: &Value) -> Option<Val> {
    let RelRef::Declared(rel) = rel else {
        return None;
    };
    let r = schema.relation(rel);
    Some(match (&r.generate, w, v) {
        (Some(Generator::Uuidv7), Type::Uuid, Value::Uuid(b)) => Val::Bytes(Arc::from(&b[..])),
        (Some(Generator::Sequence), _, Value::Int(n)) => Val::Int(*n),
        (Some(Generator::Sequence | Generator::Uuidv7), _, _) => return None,
        (None | Some(Generator::Clock), Type::Record { fields: wfs, .. }, Value::Record(xs))
            if r.key.len() > 1 =>
        {
            let names = key_names(schema, rel);
            (names.len() == xs.len() && names.len() == wfs.len()).then_some(())?;
            Val::record(
                (names.iter())
                    .map(|n| {
                        let at = wfs.iter().position(|f| f.name == *n)?;
                        let t = key_field_ty(schema, rel, n);
                        back(schema, &t, &[], &wfs.get(at)?.ty, xs.get(at)?)
                    })
                    .collect::<Option<_>>()?,
            )
        }
        (None | Some(Generator::Clock), w, v) => {
            let [f] = r.key.as_slice() else {
                return None;
            };
            back(schema, &key_field_ty(schema, rel, f), &[], w, v)?
        }
    })
}

/// Returns `v` as a value of base type `b`. Returns `None` for a value of another base type and a
/// zoned date-time whose offset is not its zone's at its local time.
fn unscalar(b: Base, v: &Value) -> Option<Val> {
    Some(match (b, v) {
        (Base::I8 | Base::I16 | Base::I32 | Base::I64, Value::Int(n)) => Val::Int(*n),
        (Base::F32, Value::F32(x)) => Val::F32(F32::new(*x)),
        (Base::F64, Value::F64(x)) => Val::F64(F64::new(*x)),
        (Base::Decimal(_), Value::Decimal(n)) => Val::Decimal(*n),
        (Base::Text, Value::Text(t)) => Val::Text(Arc::from(t.as_str())),
        (Base::Bytes, Value::Bytes(b)) => Val::Bytes(Arc::from(&b[..])),
        (Base::SortKey, Value::SortKey(b)) => Val::SortKey(Arc::from(&b[..])),
        (Base::Instant, Value::Instant(n)) => Val::Instant(*n),
        (Base::Date, Value::Date(d)) => Val::Date(*d),
        (Base::Time, Value::Time(n)) => Val::Time(*n),
        (Base::DateTime, Value::DateTime(n)) => Val::DateTime(*n),
        (
            Base::ZonedDateTime,
            Value::Zoned {
                local,
                zone,
                offset,
            },
        ) => {
            (zoned_offset(*local, zone)? == *offset).then_some(())?;
            Val::Zoned {
                local: *local,
                zone: Arc::from(zone.as_str()),
            }
        }
        (Base::Duration, Value::Duration(n)) => Val::Duration(*n),
        (Base::Period, Value::Period { months, days }) => Val::Period {
            months: *months,
            days: *days,
        },
        _ => return None,
    })
}

#[cfg(test)]
#[path = "tests/wire.rs"]
mod tests;

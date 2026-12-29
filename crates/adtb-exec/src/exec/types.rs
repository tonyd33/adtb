use adtb_lang::schema::Schema;
use adtb_lang::textual::key_names;
use adtb_lang::types::{Base, RelId, Ty};

use super::{Broken, Error};
use crate::plan::{repr, shown};

/// The constructors a value of a sum type is built from, each with its fields in the order a
/// `Val::Ctor` holds them.
pub fn ctors(schema: &Schema, ty: &Ty) -> Option<Vec<Vec<(String, Ty)>>> {
    let ty = &*shown(schema, ty);
    let each = |c| ctor_fields(schema, ty, c).unwrap_or_default();
    matches!(ty, Ty::Data { .. } | Ty::Sum { .. } | Ty::Tag(_))
        .then(|| (0..ctor_count(schema, ty) as u32).map(each).collect())
}

/// Returns how many constructors a value of `ty` is built from, 0 for a type that is no sum.
pub(super) fn ctor_count(schema: &Schema, ty: &Ty) -> usize {
    match &*shown(schema, ty) {
        Ty::Data { def, .. } => schema.ty(*def).ctors().len(),
        Ty::Sum { ctors, .. } => ctors.len(),
        Ty::Tag(t) => ctor_count(schema, t),
        _ => 0,
    }
}

/// Returns the fields of constructor `c` of sum type `ty`, in the order a `Val::Ctor` holds them.
pub(super) fn ctor_fields(schema: &Schema, ty: &Ty, c: u32) -> Option<Vec<(String, Ty)>> {
    let c = c as usize;
    match &*shown(schema, ty) {
        Ty::Data { def, args, .. } => {
            let d = schema.ty(*def);
            let fields = d.header().iter().chain(&d.ctors().get(c)?.fields);
            Some(fields.map(|f| (f.name.clone(), f.ty.subst(args))).collect())
        }
        Ty::Sum { ctors, .. } => Some(ctors.get(c)?.1.to_vec()),
        _ => None,
    }
}

/// Returns where field `name` lies in a value of constructor `c` of `ty`, a sum type that names no
/// newtype.
fn place(schema: &Schema, ty: &Ty, c: u32, name: &str) -> Option<usize> {
    let c = c as usize;
    match ty {
        Ty::Data { def, .. } => {
            let d = schema.ty(*def);
            let mut fields = d.header().iter().chain(&d.ctors().get(c)?.fields);
            fields.position(|f| f.name == name)
        }
        Ty::Sum { ctors, .. } => ctors.get(c)?.1.iter().position(|(n, _)| n == name),
        _ => None,
    }
}

/// Returns where field `name` lies in a row of constructor `c` of relation `rel`. Fail with
/// `Broken::NoCtorHasField` when it has none.
pub(super) fn row_place(schema: &Schema, rel: RelId, c: u32, name: &str) -> Result<usize, Error> {
    let elem = &schema.relation(rel).elem;
    place(schema, &shown(schema, elem), c, name).ok_or_else(|| {
        Broken::NoCtorHasField {
            ty: elem.clone(),
            name: name.into(),
        }
        .into()
    })
}

/// The constructors a value of `ty` may hold: its constructor set, or every constructor.
pub fn ctor_set(schema: &Schema, ty: &Ty) -> Vec<u32> {
    match &*shown(schema, ty) {
        Ty::Data { ctors: Some(s), .. } | Ty::Sum { sel: Some(s), .. } => s.clone(),
        Ty::Tag(t) => ctor_set(schema, t),
        t => (0..ctor_count(schema, t) as u32).collect(),
    }
}

/// Where a field is in the values of a type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum At {
    /// At this position whatever the constructor.
    Fixed(usize),
    /// At the position this constructor's entry names; `None` for a constructor the type
    /// excludes.
    ByCtor(Vec<Option<usize>>),
}

impl At {
    /// Returns the field's position in a value of constructor `ctor`. Fail with
    /// `Broken::Unreachable` for a constructor the type excludes.
    pub fn of(&self, ctor: u32) -> Result<usize, Error> {
        match self {
            At::Fixed(i) => Ok(*i),
            At::ByCtor(at) => at
                .get(ctor as usize)
                .copied()
                .flatten()
                .ok_or_else(|| Broken::Unreachable.into()),
        }
    }
}

/// Returns where field `name` of a value of type `ty` lies. A type whose constructor set is empty
/// holds no value, and the field lies at no constructor.
pub(super) fn field(schema: &Schema, ty: &Ty, name: &str) -> Result<At, Error> {
    let shown = shown(schema, ty);
    if let Ty::Record(fs) = &*shown {
        let i = fs
            .iter()
            .position(|(n, _)| n == name)
            .ok_or_else(|| Broken::RecordLacksField {
                ty: ty.clone(),
                name: name.into(),
            })?;
        return Ok(At::Fixed(i));
    }
    if !matches!(*shown, Ty::Data { .. } | Ty::Sum { .. } | Ty::Tag(_)) {
        return Err(Error::Unsupported(format!(
            "field `{name}` of a value of type {}",
            schema.show_ty(ty)
        )));
    }
    let set = ctor_set(schema, &shown);
    if let Ty::Data { def, .. } = &*shown
        && !set.is_empty()
        && let Some(i) = schema.ty(*def).header().iter().position(|f| f.name == name)
    {
        return Ok(At::Fixed(i));
    }
    let mut at = vec![None; ctor_count(schema, &shown)];
    for &c in &set {
        at[c as usize] = place(schema, &shown, c, name);
    }
    if !set.is_empty() && set.iter().all(|&c| at[c as usize].is_none()) {
        return Err(Broken::NoCtorHasField {
            ty: ty.clone(),
            name: name.into(),
        }
        .into());
    }
    let first = set.first().and_then(|&c| at[c as usize]);
    let fixed = set.iter().all(|&c| at[c as usize] == first);
    match (fixed, first) {
        (true, Some(i)) => Ok(At::Fixed(i)),
        _ => Ok(At::ByCtor(at)),
    }
}

/// Returns, for a row of relation `rel` of type `row`, where each key field is, in the order of the key,
/// and whether the key is one field's value rather than a record of them.
pub fn key_fields(schema: &Schema, rel: RelId, row: &Ty) -> Result<(Vec<At>, bool), Error> {
    let names = key_names(schema, rel);
    let single = names.len() == 1;
    let at = names
        .iter()
        .map(|n| field(schema, row, n))
        .collect::<Result<_, _>>()?;
    Ok((at, single))
}

/// Returns the base type `ty` represents, if it represents one.
pub(super) fn base(schema: &Schema, ty: &Ty) -> Option<Base> {
    match repr(schema, ty) {
        Ty::Base(b) => Some(b),
        _ => None,
    }
}

/// Returns the type an `Option` type holds.
pub(super) fn option_arg(schema: &Schema, ty: &Ty) -> Option<Ty> {
    match repr(schema, ty) {
        Ty::Data { def, args, .. } if def == schema.prelude().option() => args.first().cloned(),
        _ => None,
    }
}

/// Returns the element type of a set type.
pub(super) fn elem(schema: &Schema, ty: &Ty) -> Option<Ty> {
    match repr(schema, ty) {
        Ty::Set(t) | Ty::NonEmpty(t) => Some(*t),
        _ => None,
    }
}

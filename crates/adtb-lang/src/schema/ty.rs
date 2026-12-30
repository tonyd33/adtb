use std::collections::BTreeSet;

use crate::schema::{CtorDef, FieldDef, Schema, TypeDefKind};
use crate::types::*;

/// Returns whether type parameter `i` of `def` occurs in a field, so is covariant; otherwise it is bivariant.
pub(crate) fn occurs_in_field(schema: &Schema, def: TypeId, i: u32) -> bool {
    let t = schema.ty(def);
    match &t.kind {
        TypeDefKind::Newtype { .. } => false,
        TypeDefKind::Sum { header, ctors, .. } => header
            .iter()
            .chain(ctors.iter().flat_map(|c| c.fields.iter()))
            .any(|f| mentions_param(&f.ty, i)),
    }
}

fn mentions_param(ty: &Ty, i: u32) -> bool {
    match ty {
        Ty::Param(j) => *j == i,
        Ty::Data { args, .. } => args.iter().any(|a| mentions_param(a, i)),
        Ty::Set(t) | Ty::NonEmpty(t) | Ty::Tag(t) => mentions_param(t, i),
        Ty::Group(a, b) | Ty::Fn(a, b) => mentions_param(a, i) || mentions_param(b, i),
        Ty::Record(fs) => fs.iter().any(|(_, t)| mentions_param(t, i)),
        Ty::Sum { ctors, .. } => ctors
            .iter()
            .any(|(_, fs)| fs.iter().any(|(_, t)| mentions_param(t, i))),
        Ty::Base(_) | Ty::Key { .. } | Ty::Unit | Ty::Change => false,
        Ty::Open(open) => open.escaped(),
    }
}

fn subset(schema: &Schema, def: TypeId, a: &Option<CtorSet>, b: &Option<CtorSet>) -> bool {
    match (a, b) {
        (_, None) => true,
        (None, Some(b)) => b.len() == schema.ty(def).ctors().len(),
        (Some(a), Some(b)) => a.iter().all(|c| b.contains(c)),
    }
}

fn union(a: &Option<CtorSet>, b: &Option<CtorSet>) -> Option<CtorSet> {
    match (a, b) {
        (Some(a), Some(b)) => {
            let mut u: CtorSet = a.iter().chain(b.iter()).copied().collect();
            u.sort_unstable();
            u.dedup();
            Some(u)
        }
        _ => None,
    }
}

/// Returns whether every row of `rel` key `a` admits, key `b` admits.
fn key_subset(schema: &Schema, rel: RelRef, a: &KeyCtors, b: &KeyCtors) -> bool {
    match (a, b) {
        (_, KeyCtors::All | KeyCtors::Late(_)) => true,
        (KeyCtors::All, KeyCtors::Only(b)) => schema.covers(rel, b),
        (KeyCtors::Late(_), KeyCtors::Only(_)) => false,
        (KeyCtors::Only(a), KeyCtors::Only(b)) => a.iter().all(|c| b.contains(c)),
    }
}

/// Returns whether `a` and `b` admit the same row keys of `rel`.
pub(crate) fn same_keys(schema: &Schema, rel: RelRef, a: &KeyCtors, b: &KeyCtors) -> bool {
    key_subset(schema, rel, a, b) && key_subset(schema, rel, b, a)
}

impl Ty {
    /// Returns whether `self` and `other` are alike as [`Ty::alike`] states, a key of a relation
    /// being alike to one of a selection of its every constructor in `schema`.
    pub(crate) fn alike_in(&self, schema: &Schema, other: &Ty) -> bool {
        self.alike_keyed(other, &|&r, (x, y)| Some(same_keys(schema, r, x, y)))
    }
}

/// Returns the names of the constructors `sel` selects, every one for `None`.
pub(crate) fn sum_selected<'c>(ctors: &'c Ctors, sel: &Option<CtorSet>) -> Vec<&'c str> {
    match sel {
        None => ctors.iter().map(|(c, _)| c.as_str()).collect(),
        Some(s) => s.iter().map(|&i| ctors[i as usize].0.as_str()).collect(),
    }
}

/// Returns the selection of `ctors` that names `names`, `None` when it names every constructor.
pub(crate) fn sum_sel(ctors: &Ctors, names: &[&str]) -> Option<CtorSet> {
    let names: BTreeSet<&str> = names.iter().copied().collect();
    let mut set: CtorSet = ctors
        .iter()
        .enumerate()
        .filter(|(_, (c, _))| names.contains(c.as_str()))
        .map(|(i, _)| i as u32)
        .collect();
    set.sort_unstable();
    (set.len() != ctors.len()).then_some(set)
}

fn equiv(schema: &Schema, a: &Ty, b: &Ty) -> bool {
    subtype(schema, a, b) && subtype(schema, b, a)
}

fn same_fields(schema: &Schema, a: &Fields, b: &Fields) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|((n, t), (m, u))| n == m && equiv(schema, t, u))
}

/// Returns whether two anonymous sums have the same constructors with equivalent fields.
fn same_ctors(schema: &Schema, a: &Ctors, b: &Ctors) -> bool {
    let same = |((c, fs), (d, gs)): (&(String, Fields), &(String, Fields))| {
        c == d && same_fields(schema, fs, gs)
    };
    a.shares(b) || a.len() == b.len() && a.iter().zip(b).all(same)
}

/// `a <: b`.
pub fn subtype(schema: &Schema, a: &Ty, b: &Ty) -> bool {
    if a == b {
        return true;
    }
    match (a, b) {
        (
            Ty::Data {
                def: d1,
                args: a1,
                ctors: c1,
            },
            Ty::Data {
                def: d2,
                args: a2,
                ctors: c2,
            },
        ) => {
            d1 == d2
                && subset(schema, *d1, c1, c2)
                && a1.iter().zip(a2).enumerate().all(|(i, (x, y))| {
                    !occurs_in_field(schema, *d1, i as u32) || subtype(schema, x, y)
                })
        }
        (Ty::Key { rel: r1, ctors: c1 }, Ty::Key { rel: r2, ctors: c2 }) => {
            r1 == r2 && key_subset(schema, *r1, c1, c2)
        }
        (Ty::Set(x) | Ty::NonEmpty(x), Ty::Set(y)) | (Ty::NonEmpty(x), Ty::NonEmpty(y)) => {
            subtype(schema, x, y)
        }
        (Ty::Fn(p1, r1), Ty::Fn(p2, r2)) => subtype(schema, p2, p1) && subtype(schema, r1, r2),
        (Ty::Record(x), Ty::Record(y)) => same_fields(schema, x, y),
        (Ty::Tag(x), Ty::Tag(y)) => equiv(schema, x, y),
        (Ty::Sum { ctors: x, sel: s1 }, Ty::Sum { ctors: y, sel: s2 }) => {
            same_ctors(schema, x, y) && {
                let want: BTreeSet<&str> = sum_selected(y, s2).into_iter().collect();
                sum_selected(x, s1).iter().all(|c| want.contains(c))
            }
        }
        _ => false,
    }
}

/// Returns the least upper bound of `a` and `b`, where one exists.
///
/// Each anonymous sum of it lists its constructors as `a` and `b` first write them, whichever of
/// the two comes first.
pub fn join(schema: &Schema, a: &Ty, b: &Ty) -> Option<Ty> {
    let joined = least_above(schema, a, b)?;
    if !joined.mentions(&|t| matches!(t, Ty::Sum { .. })) {
        return Some(joined);
    }
    Some(joined.first_written(a).first_written(b))
}

fn least_above(schema: &Schema, a: &Ty, b: &Ty) -> Option<Ty> {
    if subtype(schema, b, a) {
        return Some(a.clone());
    }
    if subtype(schema, a, b) {
        return Some(b.clone());
    }
    match (a, b) {
        (
            Ty::Data {
                def: d1,
                args: a1,
                ctors: c1,
            },
            Ty::Data {
                def: d2,
                args: a2,
                ctors: c2,
            },
        ) if d1 == d2 => {
            let mut args = Vec::new();
            for (i, (x, y)) in a1.iter().zip(a2).enumerate() {
                if occurs_in_field(schema, *d1, i as u32) {
                    args.push(least_above(schema, x, y)?);
                } else {
                    args.push(x.clone());
                }
            }
            Some(Ty::Data {
                def: *d1,
                args,
                ctors: union(c1, c2),
            })
        }
        (
            Ty::Key {
                rel: RelRef::Declared(r1),
                ctors: c1,
            },
            Ty::Key {
                rel: RelRef::Declared(r2),
                ctors: c2,
            },
        ) if r1 == r2 => Some(Ty::Key {
            rel: RelRef::Declared(*r1),
            ctors: KeyCtors::of_row(union(&c1.listed(), &c2.listed())),
        }),
        (Ty::Fn(p1, r1), Ty::Fn(p2, r2)) => Some(Ty::Fn(
            Box::new(meet(schema, p1, p2)?),
            Box::new(least_above(schema, r1, r2)?),
        )),
        (Ty::NonEmpty(x), Ty::NonEmpty(y)) => {
            Some(Ty::NonEmpty(Box::new(least_above(schema, x, y)?)))
        }
        (Ty::Set(x) | Ty::NonEmpty(x), Ty::Set(y) | Ty::NonEmpty(y)) => {
            Some(Ty::Set(Box::new(least_above(schema, x, y)?)))
        }
        (Ty::Sum { ctors: x, sel: s1 }, Ty::Sum { ctors: y, sel: s2 })
            if same_ctors(schema, x, y) =>
        {
            let ctors = x.first_written(y);
            let mut names = sum_selected(x, s1);
            names.extend(sum_selected(y, s2));
            Some(Ty::Sum {
                sel: sum_sel(&ctors, &names),
                ctors,
            })
        }
        _ => None,
    }
}

/// Returns whether each value of `a` is one of `b`, as [`subtype`] says or by the parts of `a`.
pub(crate) fn fits(schema: &Schema, a: &Ty, b: &Ty) -> bool {
    subtype(schema, a, b) || wide(schema, a, b).is_some_and(|w| subtype(schema, &w, b))
}

/// Returns the least type that holds each value of `a` and of `b`: their [`join`], else, for two of
/// one form, that of both with each part the least type that holds the two parts, whatever the form.
/// The language gives none for records and anonymous sums whose fields differ. Types that hold a
/// function have only their join, since a parameter narrows.
pub(crate) fn wide(schema: &Schema, a: &Ty, b: &Ty) -> Option<Ty> {
    join(schema, a, b).or_else(|| {
        let (x, y) = (a.children(), b.children());
        let same = x.len() == y.len() && !a.mentions_fn();
        let parts = same.then(|| x.iter().zip(&y).map(|(x, y)| wide(schema, x, y)));
        let parts: Vec<Ty> = parts?.collect::<Option<_>>()?;
        let of = |t: &Ty| {
            let mut parts = parts.iter().cloned();
            t.map(|part| parts.next().unwrap_or_else(|| part.clone()))
        };
        join(schema, &of(a), &of(b))
    })
}

/// Returns the greatest lower bound of `a` and `b`, where one exists. Returns `None` when
/// either holds a key of a selection not yet resolved.
pub(crate) fn meet(schema: &Schema, a: &Ty, b: &Ty) -> Option<Ty> {
    let late = |t: &Ty| {
        matches!(
            t,
            Ty::Key {
                ctors: KeyCtors::Late(_),
                ..
            }
        )
    };
    if a.mentions(&late) || b.mentions(&late) {
        return None;
    }
    if subtype(schema, a, b) {
        return Some(a.clone());
    }
    if subtype(schema, b, a) {
        return Some(b.clone());
    }
    match (a, b) {
        (
            Ty::Data {
                def: d1,
                args: a1,
                ctors: c1,
            },
            Ty::Data {
                def: d2,
                args: a2,
                ctors: c2,
            },
        ) if d1 == d2 => {
            let mut args = Vec::new();
            for (i, (x, y)) in a1.iter().zip(a2).enumerate() {
                if occurs_in_field(schema, *d1, i as u32) {
                    args.push(meet(schema, x, y)?);
                } else {
                    args.push(x.clone());
                }
            }
            Some(Ty::Data {
                def: *d1,
                args,
                ctors: intersection(c1, c2)?,
            })
        }
        (
            Ty::Key {
                rel: RelRef::Declared(r1),
                ctors: c1,
            },
            Ty::Key {
                rel: RelRef::Declared(r2),
                ctors: c2,
            },
        ) if r1 == r2 => Some(Ty::Key {
            rel: RelRef::Declared(*r1),
            ctors: KeyCtors::of_row(intersection(&c1.listed(), &c2.listed())?),
        }),
        (Ty::Fn(p1, r1), Ty::Fn(p2, r2)) => Some(Ty::Fn(
            Box::new(join(schema, p1, p2)?),
            Box::new(meet(schema, r1, r2)?),
        )),
        (Ty::Set(x), Ty::Set(y)) => Some(Ty::Set(Box::new(meet(schema, x, y)?))),
        (Ty::Set(x) | Ty::NonEmpty(x), Ty::Set(y) | Ty::NonEmpty(y)) => {
            Some(Ty::NonEmpty(Box::new(meet(schema, x, y)?)))
        }
        (Ty::Sum { ctors: x, sel: s1 }, Ty::Sum { ctors: y, sel: s2 })
            if same_ctors(schema, x, y) =>
        {
            let ctors = x.first_written(y);
            let theirs = sum_selected(y, s2);
            let names: Vec<&str> = sum_selected(x, s1)
                .into_iter()
                .filter(|c| theirs.contains(c))
                .collect();
            (!names.is_empty()).then(|| Ty::Sum {
                sel: sum_sel(&ctors, &names),
                ctors,
            })
        }
        _ => None,
    }
}

/// Returns the constructors of `def` both `a` and `b` admit, `None` of the outer option when
/// they share none.
fn intersection(a: &Option<CtorSet>, b: &Option<CtorSet>) -> Option<Option<CtorSet>> {
    match (a, b) {
        (None, c) | (c, None) => Some(c.clone()),
        (Some(a), Some(b)) => {
            let both: CtorSet = a.iter().filter(|c| b.contains(c)).copied().collect();
            (!both.is_empty()).then_some(Some(both))
        }
    }
}

/// The element type of a set, a nonempty set or a group.
pub(crate) fn elem(ty: &Ty) -> Option<&Ty> {
    match ty {
        Ty::Set(t) | Ty::NonEmpty(t) | Ty::Group(_, t) => Some(t),
        _ => None,
    }
}

/// Returns every field each value of `ty` holds: those [`fields`] gives, and on a sum over every
/// constructor also each field every constructor declares at one type.
pub(crate) fn held_fields(schema: &Schema, ty: &Ty) -> Vec<(String, Ty)> {
    match ty {
        Ty::Data {
            def,
            args,
            ctors: None,
        } => {
            let n = schema.ty(*def).ctors().len() as u32;
            let every = Ty::Data {
                def: *def,
                args: args.clone(),
                ctors: Some((0..n).collect()),
            };
            fields(schema, &every)
        }
        _ => fields(schema, ty),
    }
}

/// Returns the type of the field `name` of each value of `ty`, as [`held_fields`] gives it.
pub(crate) fn held_field(schema: &Schema, ty: &Ty, name: &str) -> Option<Ty> {
    let (def, args, ctors) = match ty {
        Ty::Data { def, args, ctors } => (def, args, ctors),
        Ty::Record(fs) => return field_named(fs, name).cloned(),
        Ty::Sum { ctors, sel } => {
            let (first, rest) = selected(ctors, sel)?;
            return field_named(first, name)
                .filter(|t| shared_by(schema, &rest, name, t))
                .cloned();
        }
        _ => return None,
    };
    let TypeDefKind::Sum {
        header, ctors: all, ..
    } = &schema.ty(*def).kind
    else {
        return None;
    };
    if let Some(f) = header.iter().find(|f| f.name == name) {
        return Some(f.ty.subst(args));
    }
    let every: Vec<u32>;
    let set = match ctors {
        Some(set) => set,
        None => {
            every = (0..all.len() as u32).collect();
            &every
        }
    };
    let first = &all[*set.first()? as usize];
    (first.fields.iter().filter(|f| f.name == name))
        .find_map(|f| shared_field(schema, all, args, set, f))
}

fn field_named<'t>(fs: &'t Fields, name: &str) -> Option<&'t Ty> {
    let at = fs.binary_search_by(|(n, _)| n.as_str().cmp(name)).ok()?;
    Some(&fs[at].1)
}

/// Returns the fields of the first constructor `sel` selects of `ctors`, and those of each other.
fn selected<'t>(
    ctors: &'t Ctors,
    sel: &'t Option<CtorSet>,
) -> Option<(&'t Fields, Vec<&'t Fields>)> {
    let names = sum_selected(ctors, sel);
    let mut chosen = (ctors.iter()).filter(|(c, _)| names.contains(&c.as_str()));
    let (_, first) = chosen.next()?;
    Some((first, chosen.map(|(_, fs)| fs).collect()))
}

/// Returns whether each of `rest` holds the field `name` at type `ty`.
fn shared_by(schema: &Schema, rest: &[&Fields], name: &str, ty: &Ty) -> bool {
    let at = |fs: &&Fields| field_named(fs, name).is_some_and(|u| equiv(schema, ty, u));
    rest.iter().all(at)
}

/// Returns the type of `f`, a field of one constructor of `all`, under `args` when each
/// constructor of `set` declares it at that type.
fn shared_field(
    schema: &Schema,
    all: &[CtorDef],
    args: &[Ty],
    set: &[u32],
    f: &FieldDef,
) -> Option<Ty> {
    let ty = f.ty.subst(args);
    let declares = |c: &u32| {
        (all[*c as usize].fields.iter())
            .any(|g| g.name == f.name && g.ty.subst(args).alike_in(schema, &ty))
    };
    set.iter().all(declares).then_some(ty)
}

/// Every field a value of `ty` has, in field-access order: header fields, then the fields every constructor shares.
pub(crate) fn fields(schema: &Schema, ty: &Ty) -> Vec<(String, Ty)> {
    match ty {
        Ty::Record(fs) => fs.to_vec(),
        Ty::Sum { ctors, sel } => {
            let Some((first, rest)) = selected(ctors, sel) else {
                return Vec::new();
            };
            (first.iter())
                .filter(|(n, t)| shared_by(schema, &rest, n, t))
                .cloned()
                .collect()
        }
        Ty::Data { def, args, ctors } => {
            let t = schema.ty(*def);
            let TypeDefKind::Sum {
                header, ctors: all, ..
            } = &t.kind
            else {
                return Vec::new();
            };
            let mut out: Vec<(String, Ty)> = header
                .iter()
                .map(|f| (f.name.clone(), f.ty.subst(args)))
                .collect();
            let set: Vec<u32> = match ctors {
                Some(s) => s.clone(),
                None if all.len() == 1 => vec![0],
                None => return out,
            };
            let Some(&first) = set.first() else {
                return out;
            };
            for f in &all[first as usize].fields {
                if let Some(fty) = shared_field(schema, all, args, &set, f) {
                    out.push((f.name.clone(), fty));
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

/// A field of a constructor at its type's arguments.
#[derive(Clone, Debug)]
pub(crate) struct CtorField {
    pub(crate) name: String,
    pub(crate) ty: Ty,
    /// Whether it is of the header.
    pub(crate) header: bool,
}

/// The fields of constructor `c` of `def` at `args`, header fields first.
pub(crate) fn ctor_fields(schema: &Schema, def: TypeId, args: &[Ty], c: u32) -> Vec<CtorField> {
    let t = schema.ty(def);
    let mut out: Vec<CtorField> = t
        .header()
        .iter()
        .map(|f| CtorField {
            name: f.name.clone(),
            ty: f.ty.subst(args),
            header: true,
        })
        .collect();
    if let Some(ctor) = t.ctors().get(c as usize) {
        out.extend(ctor.fields.iter().map(|f| CtorField {
            name: f.name.clone(),
            ty: f.ty.subst(args),
            header: false,
        }));
    }
    out
}

/// The constructors of a sum type `ty`, by index, each with its name.
pub(crate) fn ctor_names(schema: &Schema, ty: &Ty) -> Option<Vec<(u32, String)>> {
    match ty {
        Ty::Data { def, ctors, .. } => {
            let t = schema.ty(*def);
            if !matches!(t.kind, TypeDefKind::Sum { .. }) {
                return None;
            }
            let all: Vec<u32> = (0..t.ctors().len() as u32).collect();
            let set = ctors.as_ref().unwrap_or(&all);
            Some(
                set.iter()
                    .map(|&c| (c, t.ctors()[c as usize].name.clone()))
                    .collect(),
            )
        }
        Ty::Tag(inner) => {
            let Ty::Data { def, .. } = inner.as_ref() else {
                return None;
            };
            let t = schema.ty(*def);
            Some(
                t.ctors()
                    .iter()
                    .enumerate()
                    .map(|(i, c)| (i as u32, c.name.clone()))
                    .collect(),
            )
        }
        Ty::Sum { ctors, sel } => Some(
            ctors
                .iter()
                .enumerate()
                .filter(|(i, _)| sel.as_ref().is_none_or(|s| s.contains(&(*i as u32))))
                .map(|(i, (n, _))| (i as u32, n.clone()))
                .collect(),
        ),
        _ => None,
    }
}

/// `ty` narrowed to the constructors `set` of its sum.
pub(crate) fn restrict(schema: &Schema, ty: &Ty, set: CtorSet) -> Ty {
    match ty {
        Ty::Data { def, ctors, .. } if schema.selected(*def, ctors) == set => ty.clone(),
        Ty::Data { def, args, .. } => Ty::Data {
            def: *def,
            args: args.clone(),
            ctors: Some(set),
        },
        Ty::Sum { ctors, .. } => Ty::Sum {
            ctors: ctors.clone(),
            sel: (set.len() != ctors.len()).then_some(set),
        },
        _ => ty.clone(),
    }
}

/// Returns the names of the key fields of `rel`, in the order its key declares them, which is the
/// order a value of its key holds them in.
pub fn key_names(schema: &Schema, rel: RelId) -> Vec<String> {
    schema.relation(rel).key.clone()
}

/// Returns the type of key field `f` of `rel`, where a key field that is a key of `rel` itself
/// has the type of the value its generator draws.
pub fn key_field_ty(schema: &Schema, rel: RelId, f: &str) -> Ty {
    let r = schema.relation(rel);
    if schema.self_key(rel, f) {
        return schema.generated_key_ty(rel).unwrap_or(Ty::Base(Base::I64));
    }
    schema
        .ty(r.elem_def)
        .field_named(0, f)
        .unwrap_or_else(|| panic!("`{}` has key field `{f}`", r.name))
        .ty
        .subst(r.elem_args())
}

/// Returns the type of the value a key of `rel` holds: that of its one key field, or the record of
/// its key fields in the order the key declares them.
pub fn key_ty(schema: &Schema, rel: RelId) -> Ty {
    match schema.relation(rel).key.as_slice() {
        [k] => key_field_ty(schema, rel, k),
        ks => {
            let field = |k: &String| (k.clone(), key_field_ty(schema, rel, k));
            Ty::Record(Fields::listed(ks.iter().map(field)))
        }
    }
}

/// Returns the type of the value `r.key(v)` takes and `value(k)` returns, a record's fields in name
/// order.
pub fn key_value_ty(schema: &Schema, rel: RelId) -> Result<Ty, String> {
    let r = schema.relation(rel);
    let def = schema.ty(r.elem_def);
    if let Some(k) = r.key.iter().find(|k| def.field_named(0, k).is_none()) {
        return Err(format!("`{}` has no key field `{k}`", r.name));
    }
    let drawn = |k: &String| schema.self_key(rel, k) && schema.generated_key_ty(rel).is_none();
    if r.key.iter().any(drawn) {
        return Err(format!(
            "`{}` identifies its rows by `Key {}` with no generator, so its key has no value",
            r.name, r.name
        ));
    }
    Ok(match key_ty(schema, rel) {
        Ty::Record(fs) => Ty::Record(fs.into_iter().collect()),
        one => one,
    })
}

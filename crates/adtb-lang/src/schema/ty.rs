use crate::schema::{FN_FIELD, FN_SET_ELEMENT, FN_TYPE_ARGUMENT, Schema, TypeDefKind};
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
    }
}

fn subset(a: &Option<CtorSet>, b: &Option<CtorSet>) -> bool {
    match (a, b) {
        (_, None) => true,
        (None, Some(_)) => false,
        (Some(a), Some(b)) => a.iter().all(|c| b.contains(c)),
    }
}

fn union(
    schema: &Schema,
    def: TypeId,
    a: &Option<CtorSet>,
    b: &Option<CtorSet>,
) -> Option<CtorSet> {
    match (a, b) {
        (Some(a), Some(b)) => {
            let mut u: CtorSet = a.iter().chain(b.iter()).copied().collect();
            u.sort_unstable();
            u.dedup();
            schema.normalize_ctors(def, u)
        }
        _ => None,
    }
}

/// Returns whether every row key `a` admits, key `b` admits.
fn key_subset(a: &KeyCtors, b: &KeyCtors) -> bool {
    match (a, b) {
        (_, KeyCtors::All | KeyCtors::Late(_)) => true,
        (KeyCtors::All | KeyCtors::Late(_), KeyCtors::Only(_)) => false,
        (KeyCtors::Only(a), KeyCtors::Only(b)) => a.iter().all(|c| b.contains(c)),
    }
}

/// Returns the selection of the keys of rows of type `def` that `a` or `b` admits.
fn key_union(schema: &Schema, def: TypeId, a: &KeyCtors, b: &KeyCtors) -> KeyCtors {
    match (a, b) {
        (KeyCtors::Only(a), KeyCtors::Only(b)) => {
            KeyCtors::of_row(union(schema, def, &Some(a.clone()), &Some(b.clone())))
        }
        (KeyCtors::All | KeyCtors::Late(_), _) | (_, KeyCtors::All | KeyCtors::Late(_)) => {
            KeyCtors::All
        }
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
    let mut set: CtorSet = ctors
        .iter()
        .enumerate()
        .filter(|(_, (c, _))| names.contains(&c.as_str()))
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
    a.class() == b.class()
        && a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|((c, fs), (d, gs))| c == d && same_fields(schema, fs, gs))
}

/// Returns why no value has type `ty`: a function type inside a set element, a field or a type
/// argument, at the top or on either side of an arrow.
pub(crate) fn fn_inside_value(ty: &Ty) -> Option<&'static str> {
    match ty {
        Ty::Fn(a, b) => fn_inside_value(a).or_else(|| fn_inside_value(b)),
        Ty::Set(t) | Ty::NonEmpty(t) | Ty::Group(_, t) if t.mentions_fn() => Some(FN_SET_ELEMENT),
        Ty::Group(k, _) if k.mentions_fn() => Some(FN_FIELD),
        Ty::Record(_) | Ty::Sum { .. } if ty.mentions_fn() => Some(FN_FIELD),
        Ty::Data { args, .. } if args.iter().any(Ty::mentions_fn) => Some(FN_TYPE_ARGUMENT),
        Ty::Tag(t) => fn_inside_value(t),
        _ => None,
    }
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
                && subset(c1, c2)
                && a1.iter().zip(a2).enumerate().all(|(i, (x, y))| {
                    !occurs_in_field(schema, *d1, i as u32) || subtype(schema, x, y)
                })
        }
        (Ty::Key { rel: r1, ctors: c1 }, Ty::Key { rel: r2, ctors: c2 }) => {
            r1 == r2 && key_subset(c1, c2)
        }
        (Ty::Set(x) | Ty::NonEmpty(x), Ty::Set(y)) | (Ty::NonEmpty(x), Ty::NonEmpty(y)) => {
            subtype(schema, x, y)
        }
        (Ty::Fn(p1, r1), Ty::Fn(p2, r2)) => subtype(schema, p2, p1) && subtype(schema, r1, r2),
        (Ty::Record(x), Ty::Record(y)) => same_fields(schema, x, y),
        (Ty::Tag(x), Ty::Tag(y)) => equiv(schema, x, y),
        (Ty::Sum { ctors: x, sel: s1 }, Ty::Sum { ctors: y, sel: s2 }) => {
            (one_class(x, y) || same_ctors(schema, x, y)) && {
                let want = sum_selected(y, s2);
                sum_selected(x, s1).iter().all(|c| want.contains(c))
            }
        }
        _ => false,
    }
}

/// Returns whether `a <: b` admits a key of `a` as a key of `b` whose selection resolves at the
/// migration's end, without checking its constructors.
pub(crate) fn admits_late_key(schema: &Schema, a: &Ty, b: &Ty) -> bool {
    if a == b {
        return false;
    }
    let admits = |x: &Ty, y: &Ty| admits_late_key(schema, x, y);
    match (a, b) {
        (Ty::Data { def, args: a1, .. }, Ty::Data { args: a2, .. }) => a1
            .iter()
            .zip(a2)
            .enumerate()
            .any(|(i, (x, y))| occurs_in_field(schema, *def, i as u32) && admits(x, y)),
        (
            Ty::Key { .. },
            Ty::Key {
                ctors: KeyCtors::Late(_),
                ..
            },
        ) => true,
        (Ty::Set(x) | Ty::NonEmpty(x), Ty::Set(y) | Ty::NonEmpty(y)) => admits(x, y),
        (Ty::Fn(p1, r1), Ty::Fn(p2, r2)) => admits(p2, p1) || admits(r1, r2),
        (Ty::Record(x), Ty::Record(y)) => x
            .iter()
            .any(|(n, t)| y.iter().any(|(m, u)| n == m && admits(t, u))),
        (Ty::Sum { ctors: x, .. }, Ty::Sum { ctors: y, .. }) => x.iter().any(|(c, fs)| {
            y.iter().any(|(d, gs)| {
                c == d
                    && fs
                        .iter()
                        .any(|(n, t)| gs.iter().any(|(m, u)| n == m && admits(t, u)))
            })
        }),
        _ => false,
    }
}

/// Returns the least upper bound of `a` and `b`, where one exists.
pub fn join(schema: &Schema, a: &Ty, b: &Ty) -> Option<Ty> {
    if subtype(schema, a, b) {
        return Some(b.clone());
    }
    if subtype(schema, b, a) {
        return Some(a.clone());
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
                    args.push(join(schema, x, y)?);
                } else {
                    args.push(x.clone());
                }
            }
            Some(Ty::Data {
                def: *d1,
                args,
                ctors: union(schema, *d1, c1, c2),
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
        ) if r1 == r2 => {
            let def = schema.relation(*r1).elem_def;
            Some(Ty::Key {
                rel: RelRef::Declared(*r1),
                ctors: key_union(schema, def, c1, c2),
            })
        }
        (Ty::Fn(p1, r1), Ty::Fn(p2, r2)) => Some(Ty::Fn(
            Box::new(meet(schema, p1, p2)?),
            Box::new(join(schema, r1, r2)?),
        )),
        (Ty::NonEmpty(x), Ty::NonEmpty(y)) => Some(Ty::NonEmpty(Box::new(join(schema, x, y)?))),
        (Ty::Set(x) | Ty::NonEmpty(x), Ty::Set(y) | Ty::NonEmpty(y)) => {
            Some(Ty::Set(Box::new(join(schema, x, y)?)))
        }
        (Ty::Sum { ctors: x, sel: s1 }, Ty::Sum { ctors: y, sel: s2 })
            if one_class(x, y) || same_ctors(schema, x, y) =>
        {
            let ctors = both_forms(x, y);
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

/// Returns whether `a` and `b` are forms of one sum the checker is inferring, which agree on
/// every constructor both hold.
fn one_class(a: &Ctors, b: &Ctors) -> bool {
    a.class().is_some() && a.class() == b.class()
}

/// Returns the constructors of `a` with those of `b` it lacks.
fn both_forms(a: &Ctors, b: &Ctors) -> Ctors {
    let lacking = b.iter().filter(|(c, _)| a.iter().all(|(d, _)| d != c));
    Ctors::open(a.iter().chain(lacking).cloned(), a.class())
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
                ctors: intersection(schema, *d1, c1, c2)?,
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
        ) if r1 == r2 => {
            let def = schema.relation(*r1).elem_def;
            let row = |c: &KeyCtors| match c {
                KeyCtors::Only(cs) => Some(Some(cs.clone())),
                KeyCtors::All => Some(None),
                KeyCtors::Late(_) => None,
            };
            Some(Ty::Key {
                rel: RelRef::Declared(*r1),
                ctors: KeyCtors::of_row(intersection(schema, def, &row(c1)?, &row(c2)?)?),
            })
        }
        (Ty::Fn(p1, r1), Ty::Fn(p2, r2)) => Some(Ty::Fn(
            Box::new(join(schema, p1, p2)?),
            Box::new(meet(schema, r1, r2)?),
        )),
        (Ty::Set(x), Ty::Set(y)) => Some(Ty::Set(Box::new(meet(schema, x, y)?))),
        (Ty::Set(x) | Ty::NonEmpty(x), Ty::Set(y) | Ty::NonEmpty(y)) => {
            Some(Ty::NonEmpty(Box::new(meet(schema, x, y)?)))
        }
        (Ty::Sum { ctors: x, sel: s1 }, Ty::Sum { ctors: y, sel: s2 })
            if one_class(x, y) || same_ctors(schema, x, y) =>
        {
            let ctors = both_forms(x, y);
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
fn intersection(
    schema: &Schema,
    def: TypeId,
    a: &Option<CtorSet>,
    b: &Option<CtorSet>,
) -> Option<Option<CtorSet>> {
    match (a, b) {
        (None, c) | (c, None) => Some(c.clone()),
        (Some(a), Some(b)) => {
            let both: CtorSet = a.iter().filter(|c| b.contains(c)).copied().collect();
            (!both.is_empty()).then(|| schema.normalize_ctors(def, both))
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

/// Every field a value of `ty` has, in field-access order: header fields, then the fields every constructor shares.
pub(crate) fn fields(schema: &Schema, ty: &Ty) -> Vec<(String, Ty)> {
    match ty {
        Ty::Record(fs) => fs.to_vec(),
        Ty::Sum { ctors, sel } => {
            let names = sum_selected(ctors, sel);
            let mut chosen = ctors.iter().filter(|(c, _)| names.contains(&c.as_str()));
            let Some((_, first)) = chosen.next() else {
                return Vec::new();
            };
            let rest: Vec<&Fields> = chosen.map(|(_, fs)| fs).collect();
            first
                .iter()
                .filter(|(n, t)| {
                    rest.iter()
                        .all(|fs| fs.iter().any(|(m, u)| m == n && equiv(schema, t, u)))
                })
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
                let fty = f.ty.subst(args);
                let shared = set.iter().all(|&c| {
                    all[c as usize]
                        .fields
                        .iter()
                        .any(|g| g.name == f.name && g.ty.subst(args).alike(&fty))
                });
                if shared {
                    out.push((f.name.clone(), fty));
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

/// The fields of constructor `c` of `def` at `args`, header fields first.
pub(crate) fn ctor_fields(
    schema: &Schema,
    def: TypeId,
    args: &[Ty],
    c: u32,
) -> Vec<(String, Ty, bool)> {
    let t = schema.ty(def);
    let mut out: Vec<(String, Ty, bool)> = t
        .header()
        .iter()
        .map(|f| (f.name.clone(), f.ty.subst(args), true))
        .collect();
    if let Some(ctor) = t.ctors().get(c as usize) {
        out.extend(
            ctor.fields
                .iter()
                .map(|f| (f.name.clone(), f.ty.subst(args), false)),
        );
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
        Ty::Data { def, args, .. } => Ty::Data {
            def: *def,
            args: args.clone(),
            ctors: schema.normalize_ctors(*def, set),
        },
        Ty::Sum { ctors, .. } => Ty::Sum {
            ctors: ctors.clone(),
            sel: (set.len() != ctors.len()).then_some(set),
        },
        _ => ty.clone(),
    }
}

/// The fields of one constructor of a sum type at its arguments, header first.
pub(crate) fn fields_of_ctor(schema: &Schema, ty: &Ty, c: u32) -> Vec<(String, Ty, bool)> {
    match ty {
        Ty::Data { def, args, .. } => ctor_fields(schema, *def, args, c),
        Ty::Sum { ctors, .. } => ctors[c as usize]
            .1
            .iter()
            .map(|(n, t)| (n.clone(), t.clone(), false))
            .collect(),
        _ => Vec::new(),
    }
}

/// Returns the key fields of `rel` in the order a value of `Key rel` holds them.
pub fn key_names(schema: &Schema, rel: RelId) -> Vec<String> {
    let mut names = schema.relation(rel).key.clone();
    names.sort();
    names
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

/// Returns the type of the value `r.key(v)` takes and `value(k)` returns.
pub(crate) fn key_value_ty(schema: &Schema, rel: RelId) -> Result<Ty, String> {
    let r = schema.relation(rel);
    let def = schema.ty(r.elem_def);
    let field_ty = |name: &str| -> Result<Ty, String> {
        let f = def
            .field_named(0, name)
            .ok_or_else(|| format!("`{}` has no key field `{name}`", r.name))?;
        match &f.ty {
            _ if schema.self_key(rel, name) => schema.generated_key_ty(rel).ok_or_else(|| {
                format!(
                    "`{}` identifies its rows by `Key {}` with no generator, so its key has no value",
                    r.name, r.name
                )
            }),
            t => Ok(t.subst(r.elem_args())),
        }
    };
    match r.key.as_slice() {
        [one] => field_ty(one),
        _ => {
            let mut fs = Vec::new();
            for k in key_names(schema, rel) {
                let ty = field_ty(&k)?;
                fs.push((k, ty));
            }
            Ok(Ty::Record(Fields::new(fs)))
        }
    }
}

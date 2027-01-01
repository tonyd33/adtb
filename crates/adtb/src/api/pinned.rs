//! Values of a bundle pinned before the current version: its arguments carried forward to the
//! current version, its results encoded at the pinned one.

use std::collections::BTreeSet;
use std::sync::Arc;

use adtb_lang::schema::Committed as CommittedSchema;
use adtb_lang::textual::{key_field_ty, key_names, parse};
use adtb_lang::translate::Map;
use adtb_lang::types::{RelId, Ty, TypeId};

use crate::catalog::relation_name;
use crate::exec::Val;
use crate::plan::repr;

use super::error::{Error, RejectReason, key_form, print_key};

/// A pinned version and the current one, with the map between them.
pub(super) struct Versions<'a> {
    map: Map<'a>,
    from: &'a CommittedSchema,
}

impl<'a> Versions<'a> {
    pub(super) fn new(from: &'a CommittedSchema, to: &'a CommittedSchema) -> Versions<'a> {
        Versions {
            map: Map::new(from, to),
            from,
        }
    }
}

/// Returns `err` with the report of a violation encoded at the pinned version: each row carried
/// back to it, and a row with no value there left out and counted in `redacted`. When the pinned
/// version has no type for the rows, the report describes `()` and every row is counted. Name the
/// relation and the key of a key violation as that version does.
pub(super) fn reported(versions: &Versions<'_>, err: Error) -> Error {
    if let Error::Rejected {
        reason: RejectReason::KeyViolation { relation, key },
    } = &err
        && let Some(told) = violated_key(versions, relation, key)
    {
        return Error::rejected(told);
    }
    let Error::Rejected {
        reason:
            RejectReason::Violated {
                constraint,
                report,
                redacted,
            },
    } = err
    else {
        return err;
    };
    let (pinned, current) = (versions.from, versions.map.to);
    let row = Map::new(current, pinned).ty(report.row()).ok();
    let mut rows = BTreeSet::new();
    let mut lost: i64 = 0;
    for v in report.rows() {
        match row.as_ref().and_then(|t| carried_back(versions, t, v)) {
            Some(v) => {
                rows.insert(v);
            }
            None => lost = lost.saturating_add(1),
        }
    }
    let row = row.unwrap_or(Ty::Unit);
    let rows = rows.into_iter().collect();
    let reason = match super::error_value::violated(pinned, constraint, &row, rows) {
        RejectReason::Violated {
            constraint, report, ..
        } => RejectReason::Violated {
            constraint,
            report,
            redacted: redacted.saturating_add(lost),
        },
        other => other,
    };
    Error::Rejected { reason }
}

/// Returns the violation of `text`, a key of `relation` as the current version names both, as the
/// pinned version names them: with no key where the relation has another key there. `None` when
/// the pinned version lacks the relation.
fn violated_key(versions: &Versions<'_>, relation: &str, text: &str) -> Option<RejectReason> {
    let (map, pinned) = (&versions.map, versions.from);
    let mut relations = map.to.ids().relation_ids();
    let (now, _) = relations.find(|(r, _)| relation_name(map.to, *r) == relation)?;
    let pin = Map::new(map.to, pinned).relation(now)?;
    let held = map.key_layout(pin).ok();
    let held = held.and_then(|_| parse(text, &key_form(map.to, now)).ok());
    let told = held.and_then(|v| print_key(pinned, pin, &key(versions, pin, &v, false)?).ok());
    Some(RejectReason::KeyViolation {
        relation: relation_name(pinned, pin),
        key: told.unwrap_or_default(),
    })
}

/// Returns `v`, a value of `ty` at the pinned version, as the current version holds it.
///
/// Preconditions:
/// - `ty` carries whole and exactly to the current version: every constructor and field it
///   reaches has a counterpart, and it reaches no field the current version adds.
pub(super) fn forward(versions: &Versions<'_>, ty: &Ty, v: &Val) -> Val {
    recode(versions, ty, v, true).expect("a carried value has a counterpart at both versions")
}

/// Returns `v`, a value of the current version's image of `ty`, as the pinned version holds it.
///
/// Preconditions:
/// - Every field of the pinned version that `ty` reaches has a counterpart.
/// - `v` holds no constructor added since the pinned version.
pub(super) fn back(versions: &Versions<'_>, ty: &Ty, v: &Val) -> Val {
    carried_back(versions, ty, v).expect("a returned value has a counterpart at both versions")
}

/// Returns `v`, a value of the current version's image of `ty`, as the pinned version holds it;
/// `None` when it has no value there: it holds a constructor the pinned version lacks, or a field
/// of the pinned version `ty` reaches has no counterpart.
pub(super) fn carried_back(versions: &Versions<'_>, ty: &Ty, v: &Val) -> Option<Val> {
    recode(versions, ty, v, false)
}

fn recode(versions: &Versions<'_>, ty: &Ty, v: &Val, forward: bool) -> Option<Val> {
    let (map, from) = (&versions.map, versions.from);
    let ty = repr(from, ty);
    Some(match (&ty, v) {
        (Ty::Data { def, args, .. }, Val::Ctor(c, fs)) => {
            data(versions, *def, args, *c, fs, forward)?
        }
        (Ty::Tag(t), Val::Ctor(c, fs)) if fs.is_empty() => {
            let Ty::Data { def, .. } = repr(from, t) else {
                return None;
            };
            let c = if forward {
                map.ctor(def, *c)
            } else {
                map.ctor_back(def, *c)
            };
            Val::tag(c?)
        }
        (Ty::Key { rel, .. }, _) => key(versions, from.declared(*rel), v, forward)?,
        (Ty::Record(ts), Val::Record(fs)) => Val::record(
            (ts.iter().zip(fs.iter()))
                .map(|((_, t), f)| recode(versions, t, f, forward))
                .collect::<Option<_>>()?,
        ),
        (Ty::Sum { ctors, .. }, Val::Ctor(c, fs)) => {
            let (_, ts) = ctors.get(*c as usize)?;
            let fields = (ts.iter().zip(fs.iter()))
                .map(|((_, t), f)| recode(versions, t, f, forward))
                .collect::<Option<_>>()?;
            Val::ctor(*c, fields)
        }
        (Ty::Set(t) | Ty::NonEmpty(t), Val::Set(s)) => Val::set(
            (s.iter())
                .map(|e| recode(versions, t, e, forward))
                .collect::<Option<BTreeSet<_>>>()?,
        ),
        (Ty::Set(t) | Ty::NonEmpty(t), Val::List(l)) => {
            let mut seen = BTreeSet::new();
            let mut elems = Vec::new();
            for e in l.iter() {
                let e = recode(versions, t, e, forward)?;
                if seen.insert(e.clone()) {
                    elems.push(e);
                }
            }
            Val::List(Arc::from(elems))
        }
        (Ty::Base(_) | Ty::Param(_) | Ty::Unit | Ty::Change, _) => v.clone(),
        (
            Ty::Data { .. }
            | Ty::Tag(_)
            | Ty::Record(_)
            | Ty::Sum { .. }
            | Ty::Set(_)
            | Ty::NonEmpty(_)
            | Ty::Group(..)
            | Ty::Fn(..)
            | Ty::Open(_),
            _,
        ) => return None,
    })
}

/// Returns `fs`, the fields of constructor `c` of declared sum `def` at arguments `args`, as the
/// other version holds the value.
fn data(
    versions: &Versions<'_>,
    def: TypeId,
    args: &[Ty],
    c: u32,
    fs: &[Val],
    forward: bool,
) -> Option<Val> {
    let (map, from) = (&versions.map, versions.from);
    let (pin, now) = if forward {
        (Some(c), map.ctor(def, c))
    } else {
        (map.ctor_back(def, c), Some(c))
    };
    let (pin, now, to) = (pin?, now?, map.def(def)?);
    let to_args = (args.iter())
        .map(|a| map.ty(a).ok())
        .collect::<Option<Vec<_>>>()?;
    let pinned = Map::fields(from, def, args, pin);
    let current = Map::fields(map.to, to, &to_args, now);
    let image = |f: &str| map.field(def, Some(pin), f);
    let fields: Vec<Val> = if forward {
        (current.iter())
            .map(|(n, _)| {
                let at = (pinned.iter()).position(|(f, _)| image(f).as_deref() == Some(n))?;
                recode(versions, &pinned[at].1, fs.get(at)?, true)
            })
            .collect::<Option<_>>()?
    } else {
        (pinned.iter())
            .map(|(f, t)| {
                let n = image(f)?;
                let at = current.iter().position(|(c, _)| *c == n)?;
                recode(versions, t, fs.get(at)?, false)
            })
            .collect::<Option<_>>()?
    };
    Some(Val::ctor(if forward { now } else { pin }, fields))
}

/// Returns `v`, a key of `rel` at the pinned version, as the other version holds it; `None` when
/// the two versions key it by other fields.
fn key(versions: &Versions<'_>, rel: RelId, v: &Val, forward: bool) -> Option<Val> {
    let from = versions.from;
    let tys: Vec<Ty> = (key_names(from, rel).iter())
        .map(|f| key_field_ty(from, rel, f))
        .collect();
    let layout = versions.map.key_layout(rel).ok()?;
    let (fs, tys) = match (v, tys.as_slice()) {
        (_, [ty]) => return recode(versions, ty, v, forward),
        (Val::Record(fs), tys) if fs.len() == tys.len() => (fs, tys),
        _ => return None,
    };
    let at: Vec<usize> = match layout {
        Some(order) => order.into_iter().map(|(p, _)| p).collect(),
        None => (0..fs.len()).collect(),
    };
    let mut out = fs.to_vec();
    for (i, &p) in at.iter().enumerate() {
        if forward {
            *out.get_mut(i)? = recode(versions, tys.get(p)?, fs.get(p)?, true)?;
        } else {
            *out.get_mut(p)? = recode(versions, tys.get(p)?, fs.get(i)?, false)?;
        }
    }
    Some(Val::record(out))
}

//! Values of a bundle pinned before the current version: its arguments carried forward to the
//! current version, its results encoded at the pinned one.

use std::collections::BTreeSet;
use std::sync::Arc;

use adtb_lang::schema::Committed as CommittedSchema;
use adtb_lang::textual::{Form, key_field_ty, key_names, parse, print};
use adtb_lang::translate::Map;
use adtb_lang::types::{RelId, Ty, TypeId};

use crate::catalog::relation_name;
use crate::exec::Val;
use crate::plan::repr;
use crate::write::Told;

use super::error::{Error, RejectReason, key_form, print_key};

/// The version a value is at, a pinned one or the current one, and the map to the other.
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

/// Returns `err`, met at the current version, with the report of a violation encoded at the pinned
/// version `versions` maps to: each row carried to it, and a row with no value there left out and
/// counted in `redacted`. When the pinned version has no type for the rows, the report describes
/// `()` and every row is counted. Name the relation and the key of a key violation as that version
/// does.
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
    let pinned = versions.map.to;
    let row = versions.map.ty(report.row()).ok();
    let mut rows = BTreeSet::new();
    let mut lost: i64 = 0;
    for v in report.rows() {
        let told = row.as_ref();
        match told.and_then(|_| carried(versions, report.row(), v)) {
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
    let (map, current) = (&versions.map, versions.from);
    let mut relations = current.ids().relation_ids();
    let (now, _) = relations.find(|(r, _)| relation_name(current, *r) == relation)?;
    let pin = map.relation(now)?;
    let held = map.key_layout(now).ok();
    let held = held.and_then(|_| parse(text, &key_form(current, now)).ok());
    let told = held.and_then(|v| print_key(map.to, pin, &key(versions, now, &v)?).ok());
    Some(RejectReason::KeyViolation {
        relation: relation_name(map.to, pin),
        key: told.unwrap_or_default(),
    })
}

/// Returns how a bundle checked at `pin` sees the rows of `now`, the current version.
pub(super) fn told(pin: &Arc<CommittedSchema>, now: &Arc<CommittedSchema>) -> Told {
    let (pin, now) = (pin.clone(), now.clone());
    Told(Box::new(move |rel, ty, row| {
        let back = Versions::new(&now, &pin);
        let row = carried(&back, ty, row)?;
        let text = print(&row, &Form::of(&pin, &back.map.ty(ty).ok()?)).ok()?;
        Some((pin.relation(back.map.relation(rel)?).name.clone(), text))
    }))
}

/// Returns `v`, a value of `ty` at the version `versions` carries from, as the other version holds
/// it; `None` when it has no value there: it holds a constructor the other version lacks, or a
/// field of the other version it reaches has no counterpart.
pub(super) fn carried(versions: &Versions<'_>, ty: &Ty, v: &Val) -> Option<Val> {
    let (map, from) = (&versions.map, versions.from);
    let ty = repr(from, ty);
    Some(match (&ty, v) {
        (Ty::Data { def, args, .. }, Val::Ctor(c, fs)) => data(versions, *def, args, *c, fs)?,
        (Ty::Tag(t), Val::Ctor(c, fs)) if fs.is_empty() => {
            let Ty::Data { def, .. } = repr(from, t) else {
                return None;
            };
            Val::tag(map.ctor(def, *c)?)
        }
        (Ty::Key { rel, .. }, _) => key(versions, from.declared(*rel), v)?,
        (Ty::Record(ts), Val::Record(fs)) => Val::record(
            (ts.iter().zip(fs.iter()))
                .map(|((_, t), f)| carried(versions, t, f))
                .collect::<Option<_>>()?,
        ),
        (Ty::Sum { ctors, .. }, Val::Ctor(c, fs)) => {
            let (_, ts) = ctors.get(*c as usize)?;
            let fields = (ts.iter().zip(fs.iter()))
                .map(|((_, t), f)| carried(versions, t, f))
                .collect::<Option<_>>()?;
            Val::ctor(*c, fields)
        }
        (Ty::Set(t) | Ty::NonEmpty(t), Val::Set(s)) => Val::set(
            (s.iter())
                .map(|e| carried(versions, t, e))
                .collect::<Option<BTreeSet<_>>>()?,
        ),
        (Ty::Set(t) | Ty::NonEmpty(t), Val::List(l)) => {
            let mut seen = BTreeSet::new();
            let mut elems = Vec::new();
            for e in l.iter() {
                let e = carried(versions, t, e)?;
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
fn data(versions: &Versions<'_>, def: TypeId, args: &[Ty], c: u32, fs: &[Val]) -> Option<Val> {
    let map = &versions.map;
    let (to, other) = (map.def(def)?, map.ctor(def, c)?);
    let to_args = (args.iter())
        .map(|a| map.ty(a).ok())
        .collect::<Option<Vec<_>>>()?;
    let held = Map::fields(versions.from, def, args, c);
    let fields = (Map::fields(map.to, to, &to_args, other).iter())
        .map(|(n, _)| {
            let at =
                (held.iter()).position(|(f, _)| map.field(def, Some(c), f).as_ref() == Some(n))?;
            carried(versions, &held[at].1, fs.get(at)?)
        })
        .collect::<Option<_>>()?;
    Some(Val::ctor(other, fields))
}

/// Returns `v`, a key of `rel`, as the other version holds it; `None` when the two versions key it
/// by other fields.
fn key(versions: &Versions<'_>, rel: RelId, v: &Val) -> Option<Val> {
    let from = versions.from;
    let tys: Vec<Ty> = (key_names(from, rel).iter())
        .map(|f| key_field_ty(from, rel, f))
        .collect();
    let layout = versions.map.key_layout(rel).ok()?;
    let (fs, tys) = match (v, tys.as_slice()) {
        (_, [ty]) => return carried(versions, ty, v),
        (Val::Record(fs), tys) if fs.len() == tys.len() => (fs, tys),
        _ => return None,
    };
    let at: Vec<usize> = match layout {
        Some(order) => order.into_iter().map(|(p, _)| p).collect(),
        None => (0..fs.len()).collect(),
    };
    let out = (at.into_iter()).map(|p| carried(versions, &tys[p], &fs[p]));
    Some(Val::record(out.collect::<Option<_>>()?))
}

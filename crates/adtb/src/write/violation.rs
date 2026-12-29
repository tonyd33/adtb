use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::norm::NormalProgram;
use adtb_lang::types::{DenialIdx, RelId, Ty, TypeId};

use crate::exec::{Arena, Footprint, Grant, Val};
use crate::plan::IndexId;

use super::{Error, Rejection};

/// What a statement's write violates, besides the key of a relation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub enum Violator {
    Denial(DenialIdx),
    Unique(IndexId),
    /// A reference field of a relation, by constructor, `None` for a header field, and position.
    Reference(RelId, Option<u32>, usize),
    /// The domain of a newtype.
    Domain(TypeId),
}

/// What a refused statement violated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub enum Violated {
    /// The key of a relation.
    Key(RelId),
    Other(Violator),
}

impl Rejection {
    /// Returns what the statement violated, when it is refused for a violation.
    #[cfg_attr(
        not(any(test, feature = "testing")),
        expect(
            unreachable_pub,
            reason = "goes if the testing feature stops exposing it"
        )
    )]
    pub fn violated(&self) -> Option<Violated> {
        match self {
            Rejection::Violated { violator, .. } => Some(Violated::Other(*violator)),
            Rejection::KeyViolation { relation, .. } => Some(Violated::Key(*relation)),
            _ => None,
        }
    }
}

/// The report of a violation: the constraint's name, the type of the rows and the rows.
#[derive(Debug)]
struct OtherReport {
    name: String,
    row: Ty,
    rows: BTreeSet<Val>,
}

/// The violations a statement found, each with the name its refusal prints, held in a grant.
#[derive(Debug)]
pub(super) struct Violations {
    /// The keys rows of each relation share.
    keys: BTreeMap<RelId, (String, BTreeSet<Val>)>,
    /// The type of the rows of each other violation's report, and its report.
    others: BTreeMap<Violator, OtherReport>,
    arena: Arena,
}

impl Violations {
    pub(super) fn new(grant: &Arc<Grant>) -> Violations {
        Violations {
            keys: BTreeMap::new(),
            others: BTreeMap::new(),
            arena: grant.arena(),
        }
    }
}

pub(super) fn violate_key(
    v: &mut Violations,
    name: &str,
    rel: RelId,
    key: Val,
) -> Result<(), Error> {
    let fresh = !v.keys.contains_key(&rel);
    v.arena
        .grow(key.footprint() + if fresh { name.len() } else { 0 })?;
    let (_, keys) = v
        .keys
        .entry(rel)
        .or_insert_with(|| (name.to_string(), BTreeSet::new()));
    let n = key.footprint();
    if !keys.insert(key) {
        v.arena.release(n);
    }
    Ok(())
}

/// Record `rows`, rows of type `row`, in the report of the violation of `of`, named `name`.
pub(super) fn violate(
    v: &mut Violations,
    of: Violator,
    name: &str,
    row: &Ty,
    rows: impl IntoIterator<Item = Val>,
) -> Result<(), Error> {
    let mut rows = rows.into_iter().peekable();
    if rows.peek().is_none() {
        return Ok(());
    }
    if !v.others.contains_key(&of) {
        v.arena.grow(name.len())?;
    }
    let OtherReport { rows: report, .. } = v.others.entry(of).or_insert_with(|| OtherReport {
        name: name.to_string(),
        row: row.clone(),
        rows: BTreeSet::new(),
    });
    for row in rows {
        let n = row.footprint();
        v.arena.grow(n)?;
        if !report.insert(row) {
            v.arena.release(n);
        }
    }
    Ok(())
}

/// Returns the rows of every group of more than one, as a unique's report.
pub(super) fn shared<'a>(
    groups: impl IntoIterator<Item = &'a BTreeMap<Val, Val>>,
) -> impl Iterator<Item = Val> {
    (groups.into_iter().filter(|g| g.len() > 1)).flat_map(|g| g.values().cloned())
}

/// Returns the type of the rows the query of constraint or check `of` returns, as `normal` holds
/// it.
pub(super) fn denial_row(normal: &NormalProgram, of: DenialIdx) -> Option<Ty> {
    let t = match of {
        DenialIdx::Constraint(c) => normal.constraint(c),
        DenialIdx::Check(c) => normal.check(c),
    }?;
    match normal.terms().ty(t) {
        Ty::Set(row) | Ty::NonEmpty(row) => Some((**row).clone()),
        _ => None,
    }
}

/// Fail with the violation of least name in `viol`, if it holds any, once `learned` recorded what
/// a refusal by the constraint it is given the name of tells of the others.
pub(super) fn refuse(
    viol: Violations,
    learned: impl FnOnce(&str) -> Result<(), Error>,
) -> Result<(), Error> {
    let key = viol
        .keys
        .into_iter()
        .min_by(|(_, (a, _)), (_, (b, _))| a.cmp(b));
    let other = viol
        .others
        .into_iter()
        .min_by(|(_, OtherReport { name: a, .. }), (_, OtherReport { name: b, .. })| a.cmp(b));
    let names = [
        key.as_ref().map(|(_, (name, _))| name),
        other.as_ref().map(|(_, report)| &report.name),
    ];
    if let Some(name) = names.into_iter().flatten().min() {
        learned(name)?;
    }
    let rejection = match (key, other) {
        (None, None) => return Ok(()),
        (
            Some((_, (k, _))),
            Some((
                violator,
                OtherReport {
                    name: o,
                    row,
                    rows: report,
                },
            )),
        ) if o < k => Rejection::Violated {
            violator,
            constraint: o,
            row: Box::new(row),
            report,
        },
        (Some((relation, (_, keys))), _) => Rejection::KeyViolation {
            relation,
            key: keys.into_iter().next().expect("a key violation has a key"),
        },
        (
            None,
            Some((
                violator,
                OtherReport {
                    name: constraint,
                    row,
                    rows: report,
                },
            )),
        ) => Rejection::Violated {
            violator,
            constraint,
            row: Box::new(row),
            report,
        },
    };
    Err(Error::Rejected(rejection))
}

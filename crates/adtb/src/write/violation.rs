use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::ids::{CatConstraintId, Rule};
use adtb_lang::norm::NormalProgram;
use adtb_lang::schema::Schema;
use adtb_lang::types::{DenialIdx, RelId, Ty, TypeId};

use crate::exec::{Arena, Footprint, Grant, Val, slot};
use crate::plan::IndexId;

use super::schema::Rel;
use super::{Error, Rejection};

/// What a statement's write violates, besides the key of a relation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Violator {
    Denial(DenialIdx),
    Unique(IndexId),
    /// A reference field of a relation, by constructor, `None` for a header field, and position.
    Reference(RelId, Option<u32>, usize),
    /// The domain of a newtype.
    Domain(TypeId),
}

/// What a principal must be able to read to be shown a value taken from rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Reads {
    /// What the query of a constraint or check reads.
    Denial(DenialIdx),
    /// Every row of a relation.
    Relation(RelId),
    /// The whole rows of a constructor of a relation.
    Row(RelId, u32),
    /// The field at a position of the rows of a constructor of a relation.
    Field(RelId, u32, usize),
    /// Every row of every relation outside the engine's modules.
    Data,
}

impl Reads {
    /// Returns what reads field `at` of the value this reads, when that is a whole row, else what
    /// reads the value.
    pub(super) fn field(self, at: usize) -> Reads {
        match self {
            Reads::Row(rel, ctor) => Reads::Field(rel, ctor, at),
            of => of,
        }
    }

    /// Returns what reads the witness of a violation of the constraint of id `id`; `None` when
    /// `schema` has no such constraint.
    pub(crate) fn of_witness(schema: &Schema, id: CatConstraintId) -> Option<Reads> {
        let ids = schema.ids();
        match ids.rule_of(id) {
            Some(Rule::Key(r) | Rule::Unique(r, _) | Rule::Reference(r, _)) => {
                Some(Reads::Relation(r))
            }
            Some(Rule::Domain(_)) => Some(Reads::Data),
            None => ids.denial_of(id).map(Reads::Denial),
        }
    }
}

/// Values taken from rows, each with what reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(
        unreachable_pub,
        reason = "goes if the testing feature stops exposing it"
    )
)]
pub struct Withheld(BTreeMap<Reads, BTreeSet<Val>>);

impl Withheld {
    /// Returns `key`, a key of `rel`.
    pub(crate) fn key(rel: RelId, key: Val) -> Withheld {
        Withheld([(Reads::Relation(rel), [key].into())].into())
    }

    pub(super) fn least(&self) -> Option<&Val> {
        self.0.values().flatten().min()
    }

    /// Returns the values that `may` shows, in order, and how many it shows from none of the rows
    /// they were taken from.
    pub(crate) fn shown<E>(
        self,
        mut may: impl FnMut(&Reads) -> Result<bool, E>,
    ) -> Result<(BTreeSet<Val>, usize), E> {
        let (mut shown, mut hidden) = (BTreeSet::new(), BTreeSet::new());
        for (by, values) in self.0 {
            let to = if may(&by)? { &mut shown } else { &mut hidden };
            to.extend(values);
        }
        hidden.retain(|v| !shown.contains(v));
        Ok((shown, hidden.len()))
    }
}

/// The report of a violation: the constraint's name, the type of the rows and the rows.
#[derive(Debug)]
struct OtherReport {
    name: String,
    row: Ty,
    rows: Withheld,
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
    v.arena.grow(if fresh { name.len() } else { 0 })?;
    let (_, keys) = v
        .keys
        .entry(rel)
        .or_insert_with(|| (name.to_string(), BTreeSet::new()));
    let n = slot::<Val, ()>(keys.len()) + key.footprint();
    v.arena.grow(n)?;
    if !keys.insert(key) {
        v.arena.release(n);
    }
    Ok(())
}

/// Record `rows`, rows of type `row` each with what reads it, in the report of the violation of
/// `of`, named `name`.
pub(super) fn violate(
    v: &mut Violations,
    of: Violator,
    name: &str,
    row: &Ty,
    rows: impl IntoIterator<Item = (Reads, Val)>,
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
        rows: Withheld::default(),
    });
    for (by, row) in rows {
        let held = report.0.entry(by).or_default();
        let n = slot::<Val, ()>(held.len()) + row.footprint();
        v.arena.grow(n)?;
        if !held.insert(row) {
            v.arena.release(n);
        }
    }
    Ok(())
}

/// Record `rows`, rows of `of` sharing a key of its unique index `index`, in the report of the
/// violation of the unique, named `name`.
pub(super) fn violate_unique(
    v: &mut Violations,
    of: &Rel,
    index: IndexId,
    name: &str,
    rows: impl IntoIterator<Item = Val>,
) -> Result<(), Error> {
    for row in rows {
        let by = Reads::Row(of.id, row.ctor_of()?);
        violate(v, Violator::Unique(index), name, &of.elem, [(by, row)])?;
    }
    Ok(())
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

/// Fail with the violation of least name in `viol`, if it holds any.
pub(super) fn refuse(viol: Violations) -> Result<(), Error> {
    let key = viol
        .keys
        .into_iter()
        .min_by(|(_, (a, _)), (_, (b, _))| a.cmp(b));
    let other = (viol.others.into_values()).min_by(|a, b| a.name.cmp(&b.name));
    let rejection = match (key, other) {
        (Some((relation, (name, keys))), other)
            if other.as_ref().is_none_or(|o| name <= o.name) =>
        {
            let least = keys.into_iter().next().expect("a key violation has a key");
            Rejection::KeyViolation {
                relation,
                key: Withheld::key(relation, least),
            }
        }
        (_, Some(OtherReport { name, row, rows })) => Rejection::Violated {
            constraint: name,
            row: Box::new(row),
            report: rows,
        },
        (_, None) => return Ok(()),
    };
    Err(Error::Rejected(rejection))
}

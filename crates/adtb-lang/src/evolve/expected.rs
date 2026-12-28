use super::*;
use crate::schema::{Adder, AheadKind, AheadState};

/// A relation variable an operator of the migration being applied adds, or a type or function
/// a refused operator of it would have declared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expected {
    module: String,
    /// Its name as the adding operator spells it.
    relation: String,
    /// Whether the migration also adds the relation variable's type.
    typed: bool,
    by: Adder,
    state: Added,
    kind: AheadKind,
}

/// How far the operator that adds an expected relation variable has gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Added {
    Not,
    Applying,
    /// Refused: its name stays bound, poisoned, to the end of the migration.
    Refused,
    /// Added, as the relation variable of this id.
    As(CatRelId),
}

/// An expected relation variable as the operator adding it states it.
pub(super) struct ExpectedParts<'a> {
    pub(super) module: &'a str,
    /// Its name as the operator spells it.
    pub(super) relation: &'a str,
    /// Whether the migration also adds its type.
    pub(super) typed: bool,
    pub(super) by: Adder,
}

impl Expected {
    /// Returns relation variable `relation` of module `module`, which `by` adds, `typed` when the
    /// migration also adds its type.
    pub fn new(module: String, relation: String, typed: bool, by: Adder) -> Expected {
        Expected {
            module,
            relation,
            typed,
            by,
            state: Added::Not,
            kind: AheadKind::Relation,
        }
    }

    /// Returns relation variable `relation` of module `module` as [`Expected::new`] does, its
    /// adding operator gone as far as `state`.
    pub(super) fn added(
        module: String,
        relation: String,
        typed: bool,
        by: Adder,
        state: Added,
        kind: AheadKind,
    ) -> Expected {
        Expected {
            state,
            kind,
            ..Expected::new(module, relation, typed, by)
        }
    }

    pub(super) fn parts(&self) -> ExpectedParts<'_> {
        ExpectedParts {
            module: &self.module,
            relation: &self.relation,
            typed: self.typed,
            by: self.by,
        }
    }
}

impl Source {
    /// Returns the relation variables the builder takes as ones a later operator adds, by their
    /// names in this source.
    pub(super) fn ahead_inputs(&self) -> Vec<schema::Ahead> {
        self.ahead
            .iter()
            .filter_map(|e| {
                let (module, relation, state) = match (e.state, e.by) {
                    (Added::Not, _) => (e.module.clone(), e.relation.clone(), AheadState::Pending),
                    (Added::Refused, _) if e.kind != AheadKind::Relation => {
                        return Some(schema::Ahead::refused(
                            e.module.as_str().into(),
                            e.relation.as_str().into(),
                            e.kind,
                            e.by,
                        ));
                    }
                    (Added::Refused, _) => {
                        (e.module.clone(), e.relation.clone(), AheadState::Refused)
                    }
                    (Added::Applying, _) => (
                        e.module.clone(),
                        e.relation.clone(),
                        AheadState::UnlessDeclared,
                    ),
                    (Added::As(id), _) => {
                        let named = self.relation_named(id)?;
                        (named.module, named.name, AheadState::Declared)
                    }
                };
                Some(schema::Ahead::new(
                    module.into(),
                    relation.into(),
                    e.typed,
                    state,
                    e.by,
                ))
            })
            .collect()
    }

    /// Keep only the relation variables whose adding operator was refused.
    pub(super) fn keep_refused(&mut self) {
        self.ahead.retain(|e| e.state == Added::Refused);
    }
}

/// Returns the relation variable each `add relation` of `ops`, a migration of `module`, adds,
/// the one at position `k` added by `by(k)`.
pub(super) fn adds(module: &str, ops: &[Operator], by: impl Fn(usize) -> Adder) -> Vec<Expected> {
    let types: BTreeSet<&str> = ops
        .iter()
        .filter_map(|op| match &op.kind {
            OperatorKind::AddType(t) => Some(t.name.text.as_str()),
            _ => None,
        })
        .collect();
    ops.iter()
        .enumerate()
        .filter_map(|(k, op)| match &op.kind {
            OperatorKind::AddRelation(r) => Some(Expected::new(
                module.to_string(),
                r.name.name.text.clone(),
                matches!(
                    &r.ty.kind,
                    ast::TypeKind::Named { name, .. }
                        if name.module.as_ref().is_none_or(|m| m.text == module)
                            && types.contains(name.name.text.as_str())
                ),
                by(k),
            )),
            _ => None,
        })
        .collect()
}

/// Returns the name and kind of the type or function `op` declares.
pub(super) fn poisons(op: &OperatorKind) -> Option<(&str, AheadKind)> {
    match op {
        OperatorKind::AddType(t) => Some((&t.name.text, AheadKind::Type)),
        OperatorKind::DefineFn(f) => Some((&f.name.text, AheadKind::Function)),
        _ => None,
    }
}

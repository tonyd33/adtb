use std::collections::BTreeSet;

use super::op::{Kind, Res, refuse};
use super::run::Run;
use super::{AheadM, Item, Model};
use crate::ast::OperatorKind;
use crate::ids::PRINCIPAL;
use crate::schema::{AheadKind, KeyKind};

impl Model {
    /// Refuse operator `op`, which left this model from `before`, when it makes a module declare
    /// `Principal` past the first migration, except a `revert` in a log whose first version
    /// declares it. Refuse nothing in the text of a logged migration.
    pub(super) fn principal_holds(&self, before: &Model, run: &Run, op: &OperatorKind) -> Res<()> {
        let restores = || matches!(op, OperatorKind::Revert { .. }) && before.declared_first();
        if self.version == 1
            || !run.is_new_text()
            || self.principals().is_subset(&before.principals())
            || restores()
        {
            return Ok(());
        }
        refuse("`Principal` is declared only in the schema's first migration")
    }

    /// Returns whether a module declares a type `Principal` or a refused operator of the
    /// migration being applied would have.
    pub(super) fn names_principal(&self) -> bool {
        let refused = |a: &AheadM| a.kind == AheadKind::Type && *a.name == *PRINCIPAL;
        !self.principals().is_empty() || self.ahead.iter().any(refused)
    }

    /// Returns the modules declaring a type `Principal`.
    fn principals(&self) -> BTreeSet<&str> {
        self.decls
            .iter()
            .filter(|d| match d.item {
                Item::Type(t) => self.types[&t].name == PRINCIPAL,
                Item::Held(Kind::Type, k) => self.held[&k].name == PRINCIPAL,
                _ => false,
            })
            .map(|d| d.module.as_str())
            .collect()
    }

    /// Returns whether version 1 of the log declares `Principal`.
    fn declared_first(&self) -> bool {
        match self.logged.get(1) {
            Some(second) => (second.before().ids().keys())
                .any(|k| k.kind() == KeyKind::Type && k.name() == Some(PRINCIPAL)),
            None => !self.principals().is_empty(),
        }
    }
}

//! The marks of the rules a version enforces and does not promise: constraints, checks, uniques and
//! the domains of newtypes, each held by the object that states it.

use super::inverse::{Inverse, Step};
use super::op::{RuleOf, broken, refuse};
use super::run::Run;
use super::*;
use crate::ast::Marking;
use crate::evolve::{Clause, Logged, Resolved, ResolvedBody};

impl Model {
    /// Deprecate or enable the rule `of`.
    pub(super) fn mark_rule(
        &mut self,
        run: &mut Run,
        marking: Marking,
        of: &RuleOf,
    ) -> op::Res<(Resolved, Vec<Clause>)> {
        let rule = match of {
            RuleOf::Object(o) => Some(*o),
            RuleOf::Unique {
                relation,
                fields,
                on,
            } => {
                let at = self.index_named(run, IndexKind::Unique, *relation, fields, on)?;
                let held = self.relations[relation].index_at(at);
                held.and_then(indexes::Held::id)
                    .map(|id| Space::Index.obj(id))
            }
        };
        let built = self.schema_now(run)?;
        let ids = built.schema().ids();
        let Some((rule, id)) = rule.and_then(|o| Some((o, ids.constraint_of(o)?))) else {
            return broken("a rule of the model has no constraint id");
        };
        let constraint = id.raw();
        let op = match (marking, self.set_mark(rule, marking)) {
            (Marking::Deprecate, true) => ResolvedBody::DeprecateRule { constraint },
            (Marking::Enable, true) => ResolvedBody::EnableRule { constraint },
            (Marking::Deprecate, false) => return refuse("the rule is already deprecated"),
            (Marking::Enable, false) => return refuse("the rule is not deprecated"),
        };
        Ok((Resolved::Body(op), Vec::new()))
    }

    /// Set the mark of `rule`, returning whether it changed.
    pub(super) fn set_mark(&mut self, rule: Obj, marking: Marking) -> bool {
        let held = Arc::make_mut(&mut self.deprecated);
        match marking {
            Marking::Deprecate => held.insert(rule),
            Marking::Enable => held.remove(&rule),
        }
    }

    /// Deprecate each unique that is the image of deprecated ones, refusing one that is the image of
    /// a promised one too, and forget the marks of objects that are gone.
    pub(super) fn carry_marks(&mut self) -> op::Res<()> {
        if self.deprecated.is_empty() {
            return Ok(());
        }
        for (new, was) in self.images.clone() {
            let marked = was
                .iter()
                .filter(|&&id| self.deprecated.contains(&Space::Index.obj(id)));
            match marked.count() {
                0 => {}
                n if n == was.len() => {
                    self.set_mark(Space::Index.obj(new), Marking::Deprecate);
                }
                _ => {
                    return refuse(
                        "merging or nesting a deprecated unique with one that is not is refused: \
                         deprecate or enable both first",
                    );
                }
            }
        }
        let held = self.deprecated.iter().copied().filter(|&o| self.holds(o));
        self.deprecated = Arc::new(held.collect());
        Ok(())
    }
}

/// Returns the steps that give each rule the mark it has in the first of `models`, which the
/// operators of `logged` step through, once every other inverse applied.
pub(super) fn undone(models: &[Model], logged: &Logged) -> Vec<Step> {
    let was = &models[0].deprecated;
    let is = &models[models.len() - 1].deprecated;
    let held = was
        .symmetric_difference(is)
        .filter(|&&o| models[0].holds(o));
    let changed = held.map(|&rule| {
        let marked = |m: &Model| m.deprecated.contains(&rule);
        let by = models
            .windows(2)
            .position(|m| marked(&m[0]) != marked(&m[1]));
        let op = &logged.operators()[by.unwrap_or(0)];
        let marking = if was.contains(&rule) {
            Marking::Deprecate
        } else {
            Marking::Enable
        };
        Step {
            inverse: Inverse::Mark { rule, marking },
            of: logged.text()[op.span.range()].to_owned(),
        }
    });
    changed.collect()
}

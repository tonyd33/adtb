use super::model::Replay;
use super::*;
use crate::ast::FieldOperator;
use crate::canon;
use crate::elab::FileRef;
use crate::ids::{CatConstraintId, CatIndexId};
use crate::norm::Root;

impl Source {
    /// Returns the names of each declaration, by span in its file of [`Source::files`], declaration `i`
    /// at index `i`.
    pub fn names(&self) -> Result<Vec<Names>, Vec<FileDiag>> {
        Ok(self.names_in(&self.schema()?))
    }

    /// Returns each constraint, check, unique and index that a `redefine` of a function or computed
    /// field past version `since` of the log, or a `revert` that makes one, takes to another meaning.
    pub fn redefined(&self, since: u64) -> Replaying<Vec<Redefined>> {
        let mut out = Vec::new();
        for l in self.log.iter().filter(|l| l.number() > since) {
            let ops = l.operators().iter().enumerate();
            for (operator, _) in ops.filter(|(_, op)| self.redefines(op)) {
                let (mut at, steps) = l.stepped(operator)?;
                for s in steps {
                    let after = s.after.source().clone();
                    let redeclares = match &s.applied {
                        Some(r) => matches!(
                            r.op,
                            Resolved::Body(ResolvedBody::RedefineFn { .. })
                                | Resolved::Field(ResolvedField::RedefineComputed { .. })
                        ),
                        // A revert states no operator for what it declares again under its ids.
                        None => s.maps.is_empty() && after.ids == at.ids,
                    };
                    if redeclares {
                        let (rules, indexes) = differing(&at, &after)?;
                        out.push(Redefined {
                            version: l.number(),
                            operator,
                            rules,
                            indexes,
                        });
                    }
                    at = after;
                }
            }
        }
        Ok(out)
    }

    /// Returns whether `op` redefines a function or a computed field, or reverts a migration of the log
    /// an operator of which does.
    fn redefines(&self, op: &Operator) -> bool {
        match &op.kind {
            OperatorKind::RedefineFn(_)
            | OperatorKind::Field(FieldOperator::RedefineComputed { .. }) => true,
            OperatorKind::Revert { migration, .. } => (self.logged_at(migration))
                .is_some_and(|k| self.log[k].operators().iter().any(|op| self.redefines(op))),
            _ => false,
        }
    }

    /// Returns the id of every constructor a `remove constructor` of the log removed.
    pub fn removed_ctors(&self) -> Replaying<BTreeSet<u64>> {
        let removes =
            |op: &Operator| matches!(op.kind, OperatorKind::Ctor(CtorOperator::Remove(_)));
        let mut out = BTreeSet::new();
        for l in self
            .log
            .iter()
            .filter(|l| l.operators().iter().any(removes))
        {
            for op in self.resolved(l.number())? {
                if let Resolved::Ctor(ResolvedCtor::Remove { ctor }) = op.op {
                    out.insert(ctor);
                }
            }
        }
        Ok(out)
    }

    pub(super) fn names_in(&self, schema: &Schema) -> Vec<Names> {
        let mut out = vec![Names::default(); self.decls.len()];
        for (file, f) in self.files().expect("a source whose schema builds parses") {
            let module = schema
                .module_named(&f.module.text)
                .unwrap_or(schema::PRELUDE);
            for d in &f.decls {
                canon::decl_names(schema, module, d, &mut out[file.get() as usize]);
            }
        }
        for FileRef { file, span, to: r } in check::schema_refs(schema) {
            if let Some(names) = out.get_mut(file.get() as usize) {
                names.note(schema, span, &r);
            }
        }
        out
    }
}

/// What one operator of a log takes to another meaning without dropping it.
#[derive(Clone, Debug)]
pub struct Redefined {
    pub version: u64,
    /// The position of the operator in its migration.
    pub operator: usize,
    pub rules: BTreeSet<CatConstraintId>,
    pub indexes: BTreeSet<CatIndexId>,
}

/// Returns the constraints and checks, and the uniques and indexes, of `after` whose bodies mean
/// otherwise at `before`: every one of them where one of the two does not check.
fn differing(
    before: &Source,
    after: &Source,
) -> Replaying<(BTreeSet<CatConstraintId>, BTreeSet<CatIndexId>)> {
    let (Ok(before), Ok(compiled)) = (before.check(), after.check()) else {
        let schema = after.schema().map_err(|ds| {
            let ds: Vec<Diag> = ds.into_iter().map(|d| d.diag).collect();
            ds
        })?;
        let ids = schema.ids();
        return Ok((
            (ids.constraint_ids().map(|(_, id)| id))
                .chain(ids.check_ids().map(|(_, id)| id))
                .collect(),
            ids.index_ids().map(|(_, id)| id).collect(),
        ));
    };
    let ids = compiled.schema().ids();
    let (mut rules, mut indexes) = (BTreeSet::new(), BTreeSet::new());
    for root in crate::depends::changed(&before, &compiled) {
        match root {
            Root::Constraint(c) => rules.extend(ids.constraint_id(c)),
            Root::Check(c) => rules.extend(ids.check_id(c)),
            Root::IndexField(r, i, _) => indexes.extend(ids.index_id(r, i)),
            _ => {}
        }
    }
    Ok((rules, indexes))
}

impl Logged {
    /// Returns the names of this migration's text, by span.
    ///
    /// An operand the operator copies into a declaration (a declaration, a constructor, a field type, an
    /// arm, an index field, a default, a computed field) resolves where it was copied, in the source
    /// after the operator. When that source does not build, or the declaration writes a name of a
    /// type, relation variable, constructor or named set that source does not declare, the
    /// operand resolves in the first later source that builds and declares every such name the
    /// declaration writes, else in the migration's result. The fields of a dropped unique or index
    /// resolve in the clause they match before the operator. A fill or a routing resolves as the
    /// operator checks it. Any other operand naming an object resolves in the source before the
    /// operator, and the field an `add field` or `add computed` declares in the source after it.
    pub fn names(&self) -> Replaying<Names> {
        Ok(self.resolution()?.1)
    }

    /// Returns the source before this migration's first operator and after each.
    pub fn states(&self) -> Replaying<Vec<Source>> {
        Ok(model::replay(self)?.states())
    }

    /// Returns the source before operator `k` of this migration and the steps operator `k` takes
    /// from it, as [`Recorded::steps`] gives them.
    ///
    /// Fail with the refusals of the operators that do not apply, or why the steps fail.
    pub fn stepped(&self, k: usize) -> Replaying<(Source, Vec<Step>)> {
        let replay = model::replay(self)?;
        let before = replay.states().swap_remove(k);
        let Replay { mut got, .. } = replay;
        let m = model::logged_file(self);
        let steps = got.op_steps(&m).into_iter().nth(k);
        let steps = steps.ok_or_else(|| {
            vec![Diag::new(
                self.operators()[k].span,
                "an earlier operator's steps fail",
            )]
        })??;
        Ok((before, steps))
    }
}

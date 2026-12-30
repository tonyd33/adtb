use super::model::Replay;
use super::*;
use crate::canon;
use crate::elab::FileRef;
use crate::ids::CatConstraintId;

impl Source {
    /// Returns the names of each declaration, by span in its file of [`Source::files`], declaration `i`
    /// at index `i`.
    pub fn names(&self) -> Result<Vec<Names>, Vec<FileDiag>> {
        Ok(self.names_in(&self.schema()?))
    }

    /// Returns the constructors of each relation each constraint of this source ranges over, itself or
    /// through the functions it calls, leaving out one whose reads are not known.
    pub fn constrained(&self) -> BTreeMap<CatConstraintId, BTreeMap<RelId, CtorSet>> {
        let Ok(compiled) = self.check() else {
            return BTreeMap::new();
        };
        let ranged = |c| {
            let src = compiled.program().constraint_source(c)?;
            let reads = crate::limit::uncharged(|| crate::reads::of(&compiled, src)).ok()?;
            Some(reads.ranged().clone())
        };
        (compiled.schema().ids().constraint_ids())
            .filter_map(|(c, id)| Some((id, ranged(c)?)))
            .collect()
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

use super::model::Replay;
use super::*;
use crate::canon;
use crate::elab::FileRef;
use crate::meaning::{Meanings, Promise, Same};

impl Source {
    /// Returns the names of each declaration, by span in its file of [`Source::files`], declaration `i`
    /// at index `i`.
    pub fn names(&self) -> Result<Vec<Names>, Vec<FileDiag>> {
        Ok(self.names_in(&self.schema()?))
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

    /// Returns each of `of` this migration takes to another meaning, with the position of the
    /// operator from which on it differs.
    ///
    /// A step that changes the types carries what it rewrites, so it takes none of them.
    pub fn taken(&self, of: &BTreeSet<Promise>) -> Replaying<BTreeMap<Promise, usize>> {
        let mut replay = model::replay(self)?;
        let m = model::logged_file(self);
        let mut out = BTreeMap::new();
        let before = self.before().check().map_err(|ds| {
            let ds: Vec<Diag> = ds.into_iter().map(|d| d.diag).collect();
            ds
        })?;
        let (mut last, mut folded) = (before.clone(), false);
        for (k, steps) in replay.got.op_steps(&m).into_iter().enumerate() {
            for step in steps? {
                let Ok(now) = step.after.source().check() else {
                    folded = true;
                    continue;
                };
                let (whole, one) = (Meanings::new(&before, &now), Meanings::new(&last, &now));
                for &p in of {
                    let differs = match whole.same(p) {
                        Same::Yes => {
                            out.remove(&p);
                            false
                        }
                        Same::No => true,
                        Same::Unclear => match one.same(p) {
                            Same::Yes => false,
                            Same::No => true,
                            Same::Unclear => folded,
                        },
                    };
                    if differs {
                        out.entry(p).or_insert(k);
                    }
                }
                drop((whole, one));
                (last, folded) = (now, false);
            }
        }
        Ok(out)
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

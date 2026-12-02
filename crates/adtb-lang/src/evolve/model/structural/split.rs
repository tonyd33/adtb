use super::{Routing, ctor_in, def_in, sel_text};
use crate::ast::{self, CtorScope, SplitClause};
use crate::capability::RootKind;
use crate::check::{self, RowBody};
use crate::evolve::RowFn;
use crate::evolve::carry::Structural;
use crate::evolve::ctor::deciding;
use crate::evolve::model::admin::canonical;
use crate::evolve::model::clause::scope_objects;
use crate::evolve::model::field::Applied;
use crate::evolve::model::indexes::{Held, NewIndex, Part};
use crate::evolve::model::op::{Fail, Res, broken, refuse, refuse_at, refuse_first};
use crate::evolve::model::reselect::Mode;
use crate::evolve::model::run::{Built, Late, Run, checked_in_migration};
use crate::evolve::model::*;
use crate::evolve::{Clause, Cx, Resolved, RowMap};
use crate::schema::Schema;
use crate::span::{FileDiag, FileId};
use crate::types::{KeyCtors, RelRef, Ty, TypeId};

/// A model without the declarations that do not check, each declaration removed, and the schema
/// the rest builds with its program, or the failures of another declaration.
pub(super) type Pruned = (
    Model,
    Vec<Item>,
    Result<check::Compiled<Schema>, Vec<FileDiag>>,
);

/// Returns how a unique or index of kind `kind` is written.
pub(super) fn kind_word(kind: IndexKind) -> &'static str {
    match kind {
        IndexKind::Unique => "unique",
        IndexKind::Plain => "index",
        IndexKind::Interval => "interval index",
    }
}

/// Returns the names of scope `s`.
fn scope_names(s: &CtorScope) -> Vec<ast::Ident> {
    match s {
        CtorScope::One(c) => vec![c.clone()],
        CtorScope::Many(cs) => cs.clone(),
    }
}

/// A unique or index a split states: its text, its kind, its elements as written, and the
/// names of its scope.
type Stated = (String, IndexKind, String, Vec<ast::Ident>);

/// Returns the replacements `given` states, each with its text, and its arms.
fn replacements(run: &mut Run, given: &[SplitClause]) -> (Vec<Stated>, Vec<ast::ArmClause>) {
    let mut out = Vec::new();
    let mut arms = Vec::new();
    for cl in given {
        let (kind, fields, scope) = match cl {
            SplitClause::Unique(fs, s) => (IndexKind::Unique, fs, s),
            SplitClause::Index {
                interval: true,
                fields,
                scope,
            } => (IndexKind::Interval, fields, scope),
            SplitClause::Index { fields, scope, .. } => (IndexKind::Plain, fields, scope),
            SplitClause::Arm(a) => {
                arms.push((**a).clone());
                continue;
            }
        };
        let span = fields[0].span.to(fields[fields.len() - 1].span);
        let elems = &run.text()[span.range()];
        let names = scope_names(scope);
        out.push((
            format!(
                "{} ({elems}) in {}",
                kind_word(kind),
                sel_text(&names.iter().map(|n| n.text.clone()).collect::<Vec<_>>())
            ),
            kind,
            elems.to_string(),
            names,
        ));
    }
    (out, arms)
}

impl Model {
    /// Check routing `arms` over the rows of `sources` of type `t` against the products `made`,
    /// in the schema the operator gives with `sources` kept: `made` after the other
    /// constructors, every selection and reference to `sources` outside a check put to them,
    /// with `whole` as the operator's, the arms of `given` in the bodies, checked whole, and no
    /// unique or index on a relation variable of `t`. `built` resolves the declarations before
    /// the operator.
    ///
    /// Preconditions:
    /// - `made` are constructors of `t` that its body does not yet list.
    pub(super) fn routing(
        &self,
        run: &mut Run,
        built: &Built,
        (t, sources, made): (u64, &[u64], &[u64]),
        (arms, given): (&[ast::Arm], &[ast::ArmClause]),
        whole: bool,
    ) -> Res<Routing> {
        let mut probe = self.clone();
        probe.reselect_products(run, t, sources, made)?;
        if let TypeBody::Ctors(cs) = &mut probe.types.get_mut(&t).expect("the type").body {
            cs.extend(made);
        }
        let mut edits = probe.reselect(
            built,
            t,
            sources,
            made,
            Mode::structural("the routing", false),
        )?;
        edits.extend(probe.reselect_rows(built, t, (sources, made), "the routing", whole)?);
        edits.extend(probe.arm_writes(run, built, t, (sources, &[]), given)?.0);
        probe.edit_decls(edits)?;
        for (r, ..) in probe.rels_of(built, t) {
            probe
                .relations
                .get_mut(&r)
                .expect("a relation variable")
                .drop_indexes();
        }
        let compiled = probe.checked_without_dependents(run)?;
        let schema = compiled.schema();
        let def = def_in(schema, t);
        let module = schema
            .module_named(self.module_of((Space::Shared, t)).expect("a declared type"))
            .expect("the type's module");
        let src: Vec<u32> = sources.iter().map(|&c| ctor_in(schema, c)).collect();
        let prod: Vec<u32> = made.iter().map(|&c| ctor_in(schema, c)).collect();
        let row = Cx::row_ty(schema, def, Some(src));
        let result = Cx::row_ty(schema, def, Some(prod));
        let span = run.span();
        let body = || RowBody::Match(arms, span);
        let refs = check::check_row(
            &compiled,
            module,
            &row,
            body(),
            Some(&result),
            RootKind::Routing,
        )
        .or_else(|d| refuse_at(d.span, d.message))?;
        let text = match (arms.first(), arms.last()) {
            (Some(a), Some(z)) => canonical(run, schema, &refs, a.patterns[0].span.to(z.body.span)),
            _ => String::new(),
        };
        let q = check::row_query(
            &compiled,
            module,
            &row,
            body(),
            Some(&result),
            RootKind::Routing,
        )
        .or_else(|d| refuse_at(d.span, d.message))?;
        let rows = RowFn::checked(&compiled, &q).or_else(|e| match e.cause {
            crate::norm::Cause::TooLarge => refuse_at(span, e.cause.to_string()),
            _ => Err(Fail::Broken(format!("a routing does not normalise: {e:?}"))),
        })?;
        Ok(Routing {
            reads: rows.reads().clone(),
            rows,
            text,
        })
    }

    /// Returns the schema the model builds now and its program, without each function,
    /// aggregate, constraint and check that does not check, refusing the operator with the
    /// first failure of any other declaration.
    fn checked_without_dependents(self, run: &mut Run) -> Res<check::Compiled<Schema>> {
        match self.without_dependents(run).2 {
            Ok(c) => Ok(c),
            Err(ds) => refuse_first(&ds, str::to_string),
        }
    }

    /// Returns the model without each function, aggregate, constraint and check that does not
    /// check, each declaration it removed, in the order removed, and the schema the model builds with its program; the failures when any other
    /// declaration fails, each failure's file the position of its declaration in the returned
    /// model.
    pub(super) fn without_dependents(mut self, run: &mut Run) -> Pruned {
        let mut removed: Vec<Item> = Vec::new();
        loop {
            let ds = match self.schema(&run.ahead(&self)).map(checked_in_migration) {
                Ok(Ok(c)) => return (self, removed, Ok(c)),
                Ok(Err(ds)) | Err(ds) => ds,
            };
            let failing: Vec<Item> = ds
                .iter()
                .filter_map(|d| self.decls.get(d.file.0 as usize))
                .map(|d| d.item)
                .filter(|i| {
                    matches!(
                        i,
                        Item::Fn(_) | Item::Aggregate(_) | Item::Constraint(_) | Item::Check(_)
                    )
                })
                .collect();
            if failing.is_empty() {
                return (self, removed, Err(ds));
            }
            for item in failing {
                self.remove(item);
                removed.push(item);
            }
        }
    }

    /// Put the products `made` in place of the constructors `sources` of type `t` in the
    /// reference types of the products' own fields.
    ///
    /// Preconditions:
    /// - `made` are constructors of `t` that its body does not yet list.
    pub(super) fn reselect_products(
        &mut self,
        run: &mut Run,
        t: u64,
        sources: &[u64],
        made: &[u64],
    ) -> Res<()> {
        let mut probe = self.clone();
        if let TypeBody::Ctors(cs) = &mut probe.types.get_mut(&t).expect("the type").body {
            cs.extend(made);
        }
        let Ok((pre, _)) = probe.built(&[], &run.ahead(&probe)) else {
            return Ok(());
        };
        let ps = pre.schema();
        let def = def_in(ps, t);
        let src: Vec<u32> = sources.iter().map(|&c| ctor_in(ps, c)).collect();
        let names_source = made.iter().any(|&p| {
            ps.ty(def).ctors()[ctor_in(ps, p) as usize]
                .fields
                .iter()
                .any(|f| names_ctor(ps, &f.ty, def, &src))
        });
        if !names_source {
            return Ok(());
        }
        let edits = probe.reselect(&pre, t, sources, made, Mode::structural("the split", false))?;
        probe.edit_decls(edits)?;
        for &p in made {
            for f in self.ctors[&p].fields.clone().unwrap_or_default() {
                self.fields.get_mut(&f).expect("a product's field").ty =
                    probe.fields[&f].ty.clone();
            }
        }
        Ok(())
    }

    #[expect(clippy::too_many_lines, reason = "split it below the threshold")]
    pub(in crate::evolve::model) fn split(
        &mut self,
        run: &mut Run,
        (t, c): (u64, u64),
        into: &[ast::CtorDef],
        arms: &[ast::Arm],
        given: &[SplitClause],
    ) -> Res<Applied> {
        let built = self.schema_now(run)?;
        let schema = built.schema();
        for d in into {
            self.fresh_ctor(t, d)?;
        }
        self.paths_image(t, &[c], "the split")?;
        let (replacements, arm_clauses) = replacements(run, given);
        let made: Vec<u64> = into
            .iter()
            .map(|d| self.new_ctor(run, t, &d.name.text, d.record.as_deref()))
            .collect();
        let image = self.routed_image(
            (Structural::Split, t),
            (&[c], &made),
            &[c],
            arms,
            Vec::new(),
        );
        self.defaults_image(&built, &image, "the split")?;
        self.reselect_products(run, t, &[c], &made)?;
        let plan = self.carry_plan(run, &built, Structural::Split, t, (&[c], &made));
        let mut edits = self.carried_checks(run, &built, &image)?;
        edits.extend(self.reselect_rows(&built, t, (&[c], &made), "the split", false)?);
        let mut rewrite = self.clause_images(&built, &image, !replacements.is_empty())?;
        let first = self
            .rels_of(&built, t)
            .into_iter()
            .map(|r| r.0)
            .find(|r| rewrite.appending().contains(r));
        let mut replaced_at = Vec::new();
        for r in rewrite.appending() {
            let rel = Self::rel_in(built.schema(), r)?;
            for (_, kind, elems, names) in &replacements {
                let found = scope_objects(built.schema(), rel, names);
                let parts = names
                    .iter()
                    .zip(found)
                    .map(
                        |(n, o)| match (made.iter().find(|p| self.ctors[p].name == n.text), o) {
                            (Some(&p), _) => Ok(self.part(p)),
                            (None, Some(o)) => Ok(Part::held(o, &n.text)),
                            (None, None) => refuse(format!(
                                "`{}` is neither a constructor of `{}` nor a named set of `{}`",
                                n.text, self.types[&t].name, self.relations[&r].name
                            )),
                        },
                    )
                    .collect::<Res<Vec<Part>>>()?;
                let clause = NewIndex::new(*kind, vec![Term::text(elems)], Some(parts), Vec::new());
                let k = rewrite.append(r, clause);
                if Some(r) == first {
                    replaced_at.push(k);
                }
            }
        }
        let (arm_edits, written) = self.arm_writes(run, &built, t, (&[c], &[c]), &arm_clauses)?;
        edits.extend(arm_edits);
        edits.extend(self.reselect(
            &built,
            t,
            &[c],
            &made,
            Mode::structural("the split", false),
        )?);
        let stages = self.restated(&built, t, &[c], false)?;
        let routing = self.routing(run, &built, (t, &[c], &made), (arms, &arm_clauses), false)?;
        let before = self.clone();
        self.edit_decls(edits)?;
        let (rels, base) = self.rewrite_clauses(rewrite);
        let replaced_at: Vec<usize> = first
            .and_then(|r| base.get(&r))
            .map(|b| replaced_at.iter().map(|k| b + k).collect())
            .unwrap_or_default();
        self.identify();
        self.replace_ctors(t, &[c], &made);
        self.rebind(&before);
        self.indexes_hold(&before)?;
        self.restate(&made, &stages);
        let after = self.rebuilt(run, t, &rels)?;
        let armed = self.arm_clauses(run, after.as_ref().map_err(Vec::as_slice), written)?;
        let after = after.ok();
        let record = into.last().is_some_and(|d| d.record.is_some());
        let (decl, clauses) = match &after {
            Some(after) => (
                self.products_canonical(after, run, t, &made, record)?,
                self.split_resolved(run, after, armed, given, (first, replaced_at))?,
            ),
            None => {
                if !replaced_at.is_empty() {
                    run.late(Late::Unresolved);
                }
                (
                    run.late(Late::Ctors {
                        first: made[0],
                        last: made[made.len() - 1],
                        record,
                    }),
                    armed,
                )
            }
        };
        let routed_schema = &routing.rows.schema;
        let decided: Vec<u64> = deciding(
            routed_schema,
            def_in(routed_schema, t),
            &[ctor_in(routed_schema, c)],
            &routing.reads,
        )
        .iter()
        .filter_map(|n| {
            before
                .field_of(t, None, n)
                .or(before.field_of(t, Some(c), n))
        })
        .collect();
        self.settle_ids(run);
        self.carry_grants(plan, &image, &decided);
        self.restructured = Some(Arc::new(image));
        Ok((
            Resolved::Split {
                ctor: c,
                decl,
                routing: routing.text,
            },
            clauses,
            Ok(vec![RowMap::Route {
                def: def_in(schema, t),
                from: vec![ctor_in(schema, c)],
                routing: routing.rows,
            }]),
        ))
    }

    /// Returns the clauses of a split's resolved form, in the order `given` states them: each
    /// replacement with its index, as `after` the split writes it, and each of `arms`.
    fn split_resolved(
        &mut self,
        run: &mut Run,
        after: &Built,
        arms: Vec<Clause>,
        given: &[SplitClause],
        (first, replaced_at): (Option<u64>, Vec<usize>),
    ) -> Res<Vec<Clause>> {
        let mut replaced = replaced_at.into_iter();
        let mut arms = arms.into_iter();
        let mut out = Vec::new();
        for cl in given {
            let kind = match cl {
                SplitClause::Arm(_) => {
                    out.extend(arms.next());
                    continue;
                }
                SplitClause::Unique(..) => crate::evolve::IndexKind::Unique,
                SplitClause::Index { interval: true, .. } => crate::evolve::IndexKind::Interval,
                SplitClause::Index { .. } => crate::evolve::IndexKind::Plain,
            };
            let (Some(r), Some(at)) = (first, replaced.next()) else {
                return broken("a split's replacement without a new index");
            };
            let Some(index) = self.relations[&r].index_at(at).and_then(Held::id) else {
                return broken("a split's replacement without a new index");
            };
            out.push(Clause::Replacement {
                index,
                kind,
                fields: self.elems_canonical(after, run, first, at)?,
            });
        }
        Ok(out)
    }

    /// Returns the canonical form of the constructors `made` of type `t` as `built` declares
    /// them, from the first's name through the last's record when `record`.
    fn products_canonical(
        &self,
        built: &Built,
        run: &mut Run,
        t: u64,
        made: &[u64],
        record: bool,
    ) -> Res<String> {
        let file = FileId(self.decl_at(Item::Type(t)).expect("the type") as u32);
        Ok(self
            .ctors_written(built, file, (made[0], made[made.len() - 1]), record)?
            .unwrap_or_else(|| run.late(Late::Unresolved)))
    }

    /// Returns the canonical form of the elements of clause `at` of relation variable `r` as
    /// `built` declares it.
    fn elems_canonical(
        &self,
        built: &Built,
        run: &mut Run,
        r: Option<u64>,
        at: usize,
    ) -> Res<String> {
        let Some(r) = r else {
            return broken("a split's replacement with no relation variable");
        };
        let file = FileId(self.decl_at(Item::Relation(r)).expect("the relation") as u32);
        let Some(ast::Decl::Relation(rd)) = built.decl(file) else {
            return broken("a relation the model printed does not parse");
        };
        let Some(
            ast::RelationClause::Unique(fields, ..) | ast::RelationClause::Index { fields, .. },
        ) = rd.clauses.get(at)
        else {
            return broken("a replacement the model printed as another clause");
        };
        let span = fields[0].span.to(fields[fields.len() - 1].span);
        Ok(Self::canonical_at(built, run, file, span))
    }
}

/// Returns whether type `ty` names a constructor of `cs` of type `def`.
fn names_ctor(schema: &Schema, ty: &Ty, def: TypeId, cs: &[u32]) -> bool {
    let named = |set: &[u32]| set.iter().any(|c| cs.contains(c));
    match ty {
        Ty::Key {
            rel: RelRef::Declared(r),
            ctors: KeyCtors::Only(set),
        } => schema.relation(*r).elem_def == def && named(set),
        Ty::Data {
            def: d,
            args,
            ctors,
        } => {
            (*d == def && ctors.as_deref().is_some_and(named))
                || args.iter().any(|a| names_ctor(schema, a, def, cs))
        }
        Ty::Set(a) | Ty::NonEmpty(a) | Ty::Tag(a) => names_ctor(schema, a, def, cs),
        Ty::Group(a, b) => names_ctor(schema, a, def, cs) || names_ctor(schema, b, def, cs),
        Ty::Record(fs) => fs.iter().any(|(_, f)| names_ctor(schema, f, def, cs)),
        Ty::Sum { ctors, .. } => ctors
            .iter()
            .any(|(_, fs)| fs.iter().any(|(_, f)| names_ctor(schema, f, def, cs))),
        _ => false,
    }
}

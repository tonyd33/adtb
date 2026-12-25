use super::Restructured;
use super::clauses::Rewrite;
use super::restructure::Restructure;
use super::{Routing, ctor_in, def_in};
use crate::ast::{self, CtorScope, SplitClause};
use crate::canon::Names;
use crate::capability::RootKind;
use crate::check::{self, RowBody};
use crate::evolve::RowFn;
use crate::evolve::carry::Structural;
use crate::evolve::model::admin::canonical;
use crate::evolve::model::clause::scope_objects;
use crate::evolve::model::indexes::{Held, NewIndex, Part};
use crate::evolve::model::op::{Fail, Res, broken, refuse, refuse_at, refuse_first};
use crate::evolve::model::reselect::{Mode, RelationName};
use crate::evolve::model::run::{Built, Run, checked_in_migration};
use crate::evolve::model::*;
use crate::evolve::{Clause, Cx};
use crate::schema::Schema;
use crate::span::{FileDiag, FileId};
use crate::types::{KeyCtors, RelRef, Ty, TypeId};

/// A model without the declarations that do not check.
pub(super) struct Pruned {
    pub(super) model: Model,
    /// Each declaration removed, in the order removed.
    pub(super) removed: Vec<Item>,
    /// The schema the model builds with its program, or the failures of another declaration.
    pub(super) compiled: Result<check::Compiled<Schema>, Vec<FileDiag>>,
}

/// Returns the names of scope `s`.
fn scope_names(s: &CtorScope) -> Vec<ast::Ident> {
    match s {
        CtorScope::One(c) => vec![c.clone()],
        CtorScope::Many(cs) => cs.clone(),
    }
}

/// A unique or index a split states.
pub(super) struct Stated {
    pub(super) kind: IndexKind,
    /// Its elements as written.
    pub(super) elems: Term,
    /// The names of its scope.
    pub(super) scope: Vec<ast::Ident>,
}

/// Returns the replacements `given` states, and its arms.
pub(super) fn replacements(
    run: &mut Run,
    given: &[SplitClause],
) -> (Vec<Stated>, Vec<ast::ArmClause>) {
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
        out.push(Stated {
            kind,
            elems: Term::verbatim(elems, run.copied(span.range()).map(|r| r.start)),
            scope: names,
        });
    }
    (out, arms)
}

impl Model {
    /// Check routing `arms` over the rows of the sources of `r` against its products, in the
    /// schema the operator gives with the sources kept: the products after the other
    /// constructors, every selection and reference to the sources outside a check put to them,
    /// with `whole` as the operator's, the arms `r` writes in the bodies, checked whole, and no
    /// unique or index on a relation variable of the type.
    ///
    /// Preconditions:
    /// - The products are constructors of the type that its body does not yet list.
    pub(super) fn routing(
        &self,
        run: &mut Run,
        r: &Restructure<'_>,
        arms: &[ast::Arm],
        whole: bool,
    ) -> Res<Routing> {
        let (built, given) = (r.built(), r.arms());
        let (t, sources, made) = (r.image().ty(), r.image().sources(), r.image().products());
        let mut probe = self.clone();
        let mode = Mode::structural("the routing", false);
        probe.reselect_products(run, t, sources, made, mode)?;
        if let TypeBody::Ctors(cs) = &mut probe.types.get_mut(&t).expect("the type").body {
            cs.extend(made);
        }
        let mut edits = probe.reselect(built, t, sources, made, mode)?;
        edits.extend(probe.reselect_rows(built, t, sources, made, "the routing", whole)?);
        edits.extend(probe.arm_writes(run, built, t, sources, &[], given)?.0);
        probe.edit_decls(edits)?;
        for RelationName { id: r, .. } in probe.rels_of(built, t) {
            probe
                .relations
                .get_mut(&r)
                .expect("a relation variable")
                .drop_indexes();
        }
        let compiled = match probe.without_dependents(run).compiled {
            Ok(c) => c,
            Err(ds) => return refuse_first(&ds, str::to_string),
        };
        let schema = compiled.schema();
        let def = def_in(schema, t);
        let module = schema
            .module_named(
                self.module_of(Space::Shared.obj(t))
                    .expect("a declared type"),
            )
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
        let mut names = Names::default();
        for (s, r) in &refs {
            names.note(schema, *s, r);
        }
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
            crate::norm::Cause::TooLarge(_) => refuse_at(span, e.cause.to_string()),
            crate::norm::Cause::Stuck(_) | crate::norm::Cause::Invalid(_) => {
                Err(Fail::Broken(format!("a routing does not normalise: {e:?}")))
            }
        })?;
        Ok(Routing {
            reads: rows.reads().clone(),
            rows,
            text,
            names,
        })
    }

    /// Returns the model without each function, aggregate, constraint and check that does not
    /// check, each declaration it removed, in the order removed, and the schema the model builds with its program; the failures when any other
    /// declaration fails, each failure's file the position of its declaration in the returned
    /// model.
    pub(super) fn without_dependents(mut self, run: &mut Run) -> Pruned {
        let mut removed: Vec<Item> = Vec::new();
        loop {
            let ds = match self.schema(&run.ahead(&self)).map(checked_in_migration) {
                Ok(Ok(c)) => {
                    return Pruned {
                        model: self,
                        removed,
                        compiled: Ok(c),
                    };
                }
                Ok(Err(ds)) | Err(ds) => ds,
            };
            let failing: Vec<Item> = ds
                .iter()
                .filter_map(|d| self.decls.get(d.file.get() as usize))
                .map(|d| d.item)
                .filter(|i| {
                    matches!(
                        i,
                        Item::Fn(_) | Item::Aggregate(_) | Item::Constraint(_) | Item::Check(_)
                    )
                })
                .collect();
            if failing.is_empty() {
                return Pruned {
                    model: self,
                    removed,
                    compiled: Err(ds),
                };
            }
            for item in failing {
                self.remove(item);
                removed.push(item);
            }
        }
    }

    /// Put the products `made` in place of the constructors `sources` of type `t` in the
    /// reference types of the products' own fields, as `mode` reselects.
    ///
    /// Preconditions:
    /// - `made` are constructors of `t` that its body does not yet list.
    pub(super) fn reselect_products(
        &mut self,
        run: &mut Run,
        t: u64,
        sources: &[u64],
        made: &[u64],
        mode: Mode,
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
        let edits = probe.reselect(&pre, t, sources, made, mode)?;
        probe.edit_decls(edits)?;
        for &p in made {
            for f in self.ctors[&p].fields.clone().unwrap_or_default() {
                self.fields.get_mut(&f).expect("a product's field").ty =
                    probe.fields[&f].ty.clone();
            }
        }
        Ok(())
    }

    pub(in crate::evolve::model) fn split(
        &mut self,
        run: &mut Run,
        t: u64,
        c: u64,
        into: &[ast::CtorDef],
        arms: &[ast::Arm],
        given: &[SplitClause],
    ) -> Res<Restructured> {
        let built = self.schema_now(run)?;
        for d in into {
            self.fresh_ctor(t, d)?;
        }
        self.paths_image(t, &[c], "the split")?;
        let made: Vec<u64> = into
            .iter()
            .map(|d| self.new_ctor(run, t, &d.name, d.record.as_deref()))
            .collect();
        let image = self.routed_image(Structural::Split, t, &[c], &made, &[c], arms, Vec::new());
        let r = Restructure::split(run, built, image, arms, given);
        self.apply_structural(run, r)
    }

    /// Append to `rewrite` each unique and index of `stated`, over the products `made` of type
    /// `t` and the named sets `built` resolves, on each relation variable it appends to. Returns
    /// the first such relation variable of `t` and the places of the stated clauses among those
    /// appended to it.
    pub(super) fn stated_clauses(
        &self,
        built: &Built,
        t: u64,
        made: &[u64],
        stated: &[Stated],
        rewrite: &mut Rewrite,
    ) -> Res<(Option<u64>, Vec<usize>)> {
        let first = self
            .rels_of(built, t)
            .into_iter()
            .map(|r| r.id)
            .find(|r| rewrite.appending().contains(r));
        let mut replaced_at = Vec::new();
        for r in rewrite.appending() {
            let rel = Self::rel_in(built.schema(), r)?;
            for Stated {
                kind,
                elems,
                scope: names,
            } in stated
            {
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
                let from = elems.origin().filter(|_| Some(r) == first);
                let elems = Term::verbatim(&elems.print(self), from.map(|f| f.start));
                let clause = NewIndex::new(*kind, vec![elems], Some(parts), Vec::new());
                let k = rewrite.append(r, clause);
                if Some(r) == first {
                    replaced_at.push(k);
                }
            }
        }
        Ok((first, replaced_at))
    }

    /// Returns the clauses of a split's resolved form, in the order `given` states them: each
    /// replacement with its index, as `after` the split writes it, and each of `arms`.
    pub(super) fn split_resolved(
        &mut self,
        run: &mut Run,
        after: &Built,
        arms: Vec<Clause>,
        given: &[SplitClause],
        first: Option<u64>,
        replaced_at: Vec<usize>,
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
        let file = FileId::at(self.decl_at(Item::Relation(r)).expect("the relation"));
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

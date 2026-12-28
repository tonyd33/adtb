use super::op::{Fail, Res, broken, refuse_at, unchecked};
use super::run::{Built, Late, Run, checked_in_migration};
use super::*;
use crate::ast::{self, Fill};
use crate::canon::{Names, canonical_term};
use crate::capability::RootKind;
use crate::check::{self, RowBody};
use crate::evolve::model::op::RecordPart;
use crate::evolve::{Clause, Resolved, ResolvedField, RowFn, RowMap};
use crate::schema::{CtorRef, Schema};
use crate::span::{FileId, Span};
use crate::types::{Ty, TypeId};

/// An operator applied.
pub(super) struct Applied {
    /// Its resolved form.
    pub(super) resolved: Resolved,
    pub(super) clauses: Vec<Clause>,
    /// Its row maps, or why they fail.
    pub(super) maps: Maps,
}

/// The row maps of an operator's one step, or why they cannot be stated.
pub(super) type Maps = Result<Vec<RowMap>, String>;

/// Fill `fill` of a field of type `ty` over the rows of constructors `ctors` of type `t`, the
/// whole sum when `None`.
#[derive(Clone)]
pub(super) struct Filling<'a> {
    pub(super) t: u64,
    pub(super) ctors: Option<Vec<u32>>,
    pub(super) ty: &'a Ty,
    pub(super) fill: &'a Fill,
}

/// What a fill reads as checked of the rows of each constructor it fills, by position.
pub(super) type FillReads = BTreeMap<u32, crate::reads::ReadSet>;

/// A fill checked.
pub(super) struct Filled {
    pub(super) fun: RowFn,
    /// Its canonical form.
    pub(super) text: String,
    pub(super) reads: FillReads,
}

impl Model {
    /// Returns whether a field named `name` may join `ctor` of type `t`, the header when `None`.
    fn field_free(&self, t: u64, ctor: Option<u64>, name: &str) -> bool {
        !self.fields_of(t).into_iter().any(|f| {
            let x = &self.fields[&f];
            x.name == name
                && (ctor.is_none() || self.types.contains_key(&x.owner) || Some(x.owner) == ctor)
        })
    }

    /// Returns the field of `ctor` of type `t`, the header when `None`, named `name`.
    pub(super) fn field_of(&self, t: u64, ctor: Option<u64>, name: &str) -> Option<u64> {
        self.own_fields(t, ctor)
            .into_iter()
            .find(|f| self.fields[f].name == name)
    }

    /// Returns the schema the model builds now and its program, refusing the operator as one
    /// that checks against a schema that does not check when they do not build or check.
    pub(super) fn checked(&self, run: &mut Run) -> Res<check::Compiled<Schema>> {
        let schema = match self.schema(&run.ahead(self)) {
            Ok(s) => s,
            Err(ds) => return unchecked(&ds),
        };
        match checked_in_migration(schema) {
            Ok(c) => Ok(c),
            Err(ds) => unchecked(&ds),
        }
    }

    /// Returns the type `t` is in `schema`.
    pub(super) fn def_in(&self, schema: &Schema, t: u64) -> Option<TypeId> {
        schema.ids().type_of(cat_type(t))
    }

    pub(super) fn ctor_index(&self, schema: &Schema, c: u64) -> Option<u32> {
        schema.ids().ctor_of(cat_ctor(c)).map(CtorRef::index)
    }

    /// Lift the type and delete action of field `f` from `built`, every name in them resolving
    /// as `built` resolves it. Returns the file of its type's declaration.
    fn lift_field(&mut self, built: &Built, f: u64) -> Res<FileId> {
        let t = self.field_type(f).expect("a held field");
        let file = FileId::at(self.decl_at(Item::Type(t)).expect("a declared type"));
        let owner = self.fields[&f].owner;
        let ctor = self.ctors.get(&owner).map(|c| c.name.clone());
        let written = Self::field_written(built, file, ctor.as_deref(), &self.fields[&f].name)?;
        let (names, ahead) = (built.names(file), built.ahead_ranges(file));
        let fine = self.origins_at(file.get() as usize);
        let lift = |span: Span| Term::lift(built.text(file), span.range(), &names, &ahead, &fine);
        let held = self.fields.get_mut(&f).expect("the field");
        held.ty = lift(written.ty.span);
        held.action = written.on_delete.as_ref().map(|a| lift(a.span));
        Ok(file)
    }

    /// Returns field `name` of `ctor` of type declaration `file` as `built` parses it, the
    /// header's when `ctor` is `None`.
    pub(super) fn field_written(
        built: &Built,
        file: FileId,
        ctor: Option<&str>,
        name: &str,
    ) -> Res<ast::FieldType> {
        let Some(ast::Decl::Type(t)) = built.decl(file) else {
            return broken("a type the model printed does not parse");
        };
        let fields: Vec<&ast::FieldType> = match (ctor, &t.body) {
            (None, _) => t.header.iter().flatten().collect(),
            (Some(_), ast::TypeBody::Record(fs)) => fs.iter().collect(),
            (Some(c), ast::TypeBody::Ctors(cs)) => cs
                .iter()
                .filter(|x| x.name.text == c)
                .flat_map(|x| x.record.iter().flatten())
                .collect(),
            _ => Vec::new(),
        };
        match fields.into_iter().find(|f| f.name.text == name) {
            Some(f) => Ok(f.clone()),
            None => broken("a field the model printed does not parse"),
        }
    }

    /// Returns the canonical form of the field `name` of `ctor` of type declaration `file`, the
    /// header's when `ctor` is `None`: through its delete action, or of the action alone.
    pub(super) fn field_canonical(
        built: &Built,
        file: FileId,
        ctor: Option<&str>,
        name: &str,
        action_only: bool,
    ) -> Res<Option<String>> {
        let f = Self::field_written(built, file, ctor, name)?;
        let span = match (&f.on_delete, action_only) {
            (Some(a), true) => a.span,
            (None, true) => return broken("an altered field the model printed has no action"),
            (a, false) => Span {
                start: f.name.span.start,
                end: a.as_ref().map_or(f.ty.span.end, |a| a.span.end),
            },
        };
        Ok(canonical_term(built.text(file), span, &built.names(file)).ok())
    }

    /// Check `filling` in the declarations now. Returns its row function, its canonical form
    /// and what it reads as checked of the rows of each of its constructors: the arm of a
    /// `match` for that constructor alone when the fill begins with one on the row.
    pub(super) fn fill(&self, run: &mut Run, filling: &Filling<'_>) -> Res<Filled> {
        let Filling {
            t,
            ref ctors,
            ty: field_ty,
            fill,
        } = *filling;
        let ctors = ctors.clone();
        let compiled = self.checked(run)?;
        let schema = compiled.schema();
        let def = self.def_in(schema, t).expect("a type the model holds");
        let module = schema
            .module_named(
                self.module_of(Space::Shared.obj(t))
                    .expect("a declared type"),
            )
            .expect("the type's module");
        let td = schema.ty(def);
        let filled: Vec<u32> = ctors
            .clone()
            .unwrap_or_else(|| (0..td.ctors().len() as u32).collect());
        let row = Ty::Data {
            def,
            args: (0..td.params.len() as u32).map(Ty::Param).collect(),
            ctors: ctors.and_then(|cs| schema.normalize_ctors(def, cs)),
        };
        let span = run.span();
        let body = || match fill {
            Fill::Match(arms) => RowBody::Match(arms, span),
            Fill::Expr(e) => RowBody::Expr(e),
        };
        let refs = check::check_row(
            &compiled,
            module,
            &row,
            body(),
            Some(field_ty),
            RootKind::Fill,
        )
        .or_else(|d| refuse_at(d.span, d.message))?;
        run.note(schema, &refs);
        let mut names = Names::default();
        for (span, r) in &refs {
            names.note(schema, *span, r);
        }
        let span = match fill {
            Fill::Expr(e) => e.span,
            Fill::Match(arms) => {
                let first = arms[0].patterns[0].span;
                first.to(arms.last().expect("an arm").body.span)
            }
        };
        let text = canonical_term(run.text(), span, &names)
            .map_err(|u| Fail::Broken(format!("a fill does not resolve: {u:?}")))?;
        let q = check::row_query(
            &compiled,
            module,
            &row,
            body(),
            Some(field_ty),
            RootKind::Fill,
        )
        .or_else(|d| refuse_at(d.span, d.message))?;
        let src = q.source();
        let reads = filled
            .into_iter()
            .map(|k| crate::reads::of(&compiled, src.branch(k).unwrap_or(src)).map(|r| (k, r)))
            .collect::<Result<_, _>>()
            .or_else(|s| refuse_at(span, s.to_string()))?;
        let fun = RowFn::checked(&compiled, &q).or_else(|e| match e.cause {
            crate::norm::Cause::TooLarge(_) => refuse_at(span, e.to_string()),
            crate::norm::Cause::Stuck(_) | crate::norm::Cause::Invalid(_) => {
                Err(Fail::Broken(format!("a fill does not normalise: {e:?}")))
            }
        })?;
        Ok(Filled { fun, text, reads })
    }

    /// Add field `field` of type `ty` and delete action `action` to `part`,
    /// every existing row taking `fill`.
    pub(super) fn add_field(
        &mut self,
        run: &mut Run,
        part: RecordPart,
        field: &ast::Ident,
        from: std::ops::Range<usize>,
        ty: Term,
        action: Option<Term>,
        fill: &Fill,
    ) -> Res<Applied> {
        let RecordPart { ty: t, ctor } = part;
        let name = field.text.clone();
        if !self.field_free(t, ctor, &name) {
            return refuse_at(
                field.span,
                format!(
                    "`{}` already has a field `{name}`",
                    self.shown_part(t, ctor)
                ),
            );
        }
        let id = self.fresh(Space::Field);
        Arc::make_mut(&mut self.naming).hold(Holder::Field(id), [from]);
        let owner = ctor.unwrap_or(t);
        self.fields.insert(
            id,
            FieldM {
                owner,
                name: name.clone(),
                ty,
                action,
            },
        );
        let held = match ctor {
            Some(c) => &mut self.ctors.get_mut(&c).expect("the constructor").fields,
            None => &mut self.types.get_mut(&t).expect("the type").header,
        };
        held.get_or_insert_with(Vec::new).push(id);
        let built = self.built_for(run)?;
        let file = self.lift_field(&built, id)?;
        let ctor_name = ctor.map(|c| self.ctors[&c].name.clone());
        let decl = Self::field_canonical(&built, file, ctor_name.as_deref(), &name, false)?
            .unwrap_or_else(|| {
                run.late(Late::Field {
                    field: id,
                    action_only: false,
                })
            });
        let after_def = self.def_in(built.schema(), t).expect("the type");
        let ad = built.schema().ty(after_def);
        let fty = match ctor {
            None => ad.header().iter().find(|f| f.name == name),
            Some(c) => {
                let k = self.ctor_index(built.schema(), c).expect("the constructor");
                ad.field_named(k, &name)
            }
        }
        .map(|f| f.ty.clone());
        let Some(fty) = fty else {
            return broken("an added field the schema does not hold");
        };
        let at = ctor.map(|c| {
            vec![
                self.ctor_index(built.schema(), c)
                    .expect("a held constructor"),
            ]
        });
        let filling = Filling {
            t,
            ctors: at,
            ty: &fty,
            fill,
        };
        let Filled {
            text: fill_text, ..
        } = self.fill(run, &filling)?;
        let mut before = self.clone();
        before.remove_field(id);
        let maps = match before.fill_map(run, filling, id) {
            Ok(map) => Ok(vec![map]),
            Err(Fail::Refused(r)) => Err(r.into_why()),
            Err(e) => return Err(e),
        };
        Ok(Applied {
            resolved: Resolved::Field(ResolvedField::Add {
                field: id,
                owner,
                decl,
                fill: fill_text,
            }),
            clauses: Vec::new(),
            maps,
        })
    }

    /// Returns the map that gives field `field` of the rows `filling` covers their fill, over
    /// the declarations now.
    pub(super) fn fill_map(&self, run: &mut Run, filling: Filling<'_>, field: u64) -> Res<RowMap> {
        let checked = self.checked(run)?;
        let before = checked.schema();
        let def = self
            .def_in(before, filling.t)
            .expect("a type the model holds");
        let all: Vec<u32> = (0..before.ty(def).ctors().len() as u32).collect();
        let Filled { fun: row_fn, .. } = self.fill(run, &filling)?;
        Ok(RowMap::Fill {
            def,
            ctors: filling.ctors.unwrap_or(all),
            field: cat_field(field),
            fill: row_fn,
        })
    }

    /// Remove field `f` from the part that holds it.
    fn remove_field(&mut self, f: u64) {
        let owner = self.fields[&f].owner;
        let held = match self.types.get_mut(&owner) {
            Some(t) => &mut t.header,
            None => {
                &mut self
                    .ctors
                    .get_mut(&owner)
                    .expect("the field's constructor")
                    .fields
            }
        };
        if let Some(fs) = held {
            fs.retain(|x| *x != f);
        }
        let bare = self.ctors.get(&owner).is_some_and(|c| {
            c.fields.as_ref().is_some_and(Vec::is_empty)
                && matches!(self.types[&c.ty].body, TypeBody::Ctors(_))
        });
        if bare {
            self.ctors.get_mut(&owner).expect("the constructor").fields = None;
        }
        let holds = |_, r: &RelM| {
            r.implied.contains_key(&Implied::Field(f)) || r.indexes().any(|(_, h)| h.names_field(f))
        };
        for (_, r) in self.relations.where_mut(holds) {
            r.implied.remove(&Implied::Field(f));
            r.reimage_where(|h| h.names_field(f));
        }
        self.forget_defaults(&[f]);
        self.fields.remove(&f);
    }

    pub(super) fn drop_field(&mut self, f: u64) -> Res<Applied> {
        self.remove_field(f);
        Ok(Applied {
            resolved: Resolved::Field(ResolvedField::Drop { field: f }),
            clauses: Vec::new(),
            maps: Ok(Vec::new()),
        })
    }

    /// Give field `f`, named `name`, the delete action `action`.
    pub(super) fn alter_field(
        &mut self,
        run: &mut Run,
        f: u64,
        ctor: Option<u64>,
        name: &str,
        action: Term,
    ) -> Res<Applied> {
        self.fields.get_mut(&f).expect("the field").action = Some(action);
        let built = self.built_for(run)?;
        let file = self.lift_field(&built, f)?;
        let ctor_name = ctor.map(|c| self.ctors[&c].name.clone());
        let action = Self::field_canonical(&built, file, ctor_name.as_deref(), name, true)?
            .unwrap_or_else(|| {
                run.late(Late::Field {
                    field: f,
                    action_only: true,
                })
            });
        Ok(Applied {
            resolved: Resolved::Field(ResolvedField::Alter { field: f, action }),
            clauses: Vec::new(),
            maps: Ok(Vec::new()),
        })
    }
}

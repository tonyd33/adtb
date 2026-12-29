use super::Restructured;
use super::restructure::Restructure;
use super::{SelectedCtors, ctor_in, def_in};
use crate::ast::{self, CtorSel};
use crate::evolve::model::op::{Res, broken, refuse, refuse_at};
use crate::evolve::model::run::{Built, Run};
use crate::evolve::model::*;
use crate::schema::{Schema, TypeDefKind};
use crate::span::FileDiag;
use crate::types::{Ty, TypeId};

/// Returns whether the field of nesting constructor `nc` of type `def` in `after` holds a sum
/// without a header whose constructors are `sources` of `def` in `before`, by name and fields.
fn holds_sources(
    before: &Schema,
    after: &Schema,
    def: TypeId,
    sources: &[u32],
    inner: &Ty,
) -> bool {
    let Ty::Data {
        def: s,
        args,
        ctors: None,
    } = inner
    else {
        return false;
    };
    if !args.is_empty() {
        return false;
    }
    let td = before.ty(def);
    let st = after.ty(*s);
    st.header().is_empty()
        && st.ctors().len() == sources.len()
        && sources.iter().all(|&k| {
            let src = &td.ctors()[k as usize];
            st.ctor_index(&src.name).is_some_and(|j| {
                let b = &st.ctors()[j as usize].fields;
                src.fields.len() == b.len()
                    && src.fields.iter().all(|f| {
                        b.iter()
                            .any(|g| g.name == f.name && g.ty.alike_in(after, &f.ty))
                    })
            })
        })
}

impl Model {
    /// Build after a structural operator, and lift the type `t` and each relation variable of
    /// `rels` again from the build. Returns the failures when the declarations do not build.
    pub(super) fn rebuilt(
        &mut self,
        run: &mut Run,
        t: u64,
        rels: &[u64],
    ) -> Res<Result<Built, Vec<FileDiag>>> {
        self.restate_held()?;
        let built = match self.build_adopting(&[], &run.ahead(self)) {
            Ok(b) => b,
            Err(ds) => return Ok(Err(ds)),
        };
        self.relift(&built, Item::Type(t))?;
        for &r in rels {
            self.relift(&built, Item::Relation(r))?;
        }
        let mut probe = self.clone();
        let respelled: Vec<Item> = (0..self.decls.len())
            .filter(|&i| {
                let defaults = match self.decls[i].item {
                    Item::Relation(r) => self.relations[&r].defaults.values().any(Term::dropped),
                    _ => false,
                };
                defaults || probe.decl_terms_mut(i).iter().any(|x| x.dropped())
            })
            .map(|i| self.decls[i].item)
            .collect();
        for item in respelled {
            self.relift(&built, item)?;
        }
        match self.build_adopting(&[], &run.ahead(self)) {
            Ok(b) => Ok(Ok(b)),
            Err(_) => broken("declarations lifted again from a build do not build"),
        }
    }

    pub(in crate::evolve::model) fn nest(
        &mut self,
        run: &mut Run,
        t: u64,
        sel: &CtorSel,
        into: &ast::CtorDef,
        arms: &[ast::ArmClause],
    ) -> Res<Restructured> {
        let built = self.schema_now(run)?;
        let schema = built.schema();
        let SelectedCtors {
            declared: sources,
            named,
        } = self.sources(t, sel)?;
        self.fresh_ctor(t, into)?;
        let n = into.name.text.clone();
        let fields = into.record.as_deref().unwrap_or_default();
        let [field] = fields else {
            return refuse_at(
                into.name.span,
                format!("the nesting constructor `{n}` has exactly one field"),
            );
        };
        let def = def_in(schema, t);
        let src_ix: Vec<u32> = sources.iter().map(|&c| ctor_in(schema, c)).collect();
        let c = self.new_ctor(run, t, &into.name, Some(fields));
        let (probed, nfields) = self.probed(run, t, c)?;
        let ps = probed.schema();
        let inner = &nfields[0].ty;
        if !holds_sources(schema, ps, def, &src_ix, inner) {
            let names: Vec<&str> = sources
                .iter()
                .map(|c| self.ctors[c].name.as_str())
                .collect();
            return refuse_at(
                field.ty.span,
                format!(
                    "the field of `{n}` holds an existing sum whose constructors have the names and fields of {}",
                    names.join(", ")
                ),
            );
        }
        let Ty::Data { def: inner, .. } = inner else {
            return broken("a nesting field not typed by a sum");
        };
        let Some(sum) = ps.ids().type_id(*inner).map(u64::from) else {
            return broken("a nesting field's sum without an id");
        };
        self.paths_image(t, &sources, "the nest")?;
        let image = self.nest_image(t, &sources, c, &named, sum)?;
        let r = Restructure::new(built, image, None, arms, None);
        self.apply_structural(run, r)
    }

    pub(in crate::evolve::model) fn unnest(
        &mut self,
        run: &mut Run,
        t: u64,
        c: u64,
        path: &ast::CtorPath,
        arms: &[ast::ArmClause],
    ) -> Res<Restructured> {
        let built = self.schema_now(run)?;
        let schema = built.schema();
        let tname = self.types[&t].name.clone();
        let n = self.ctors[&c].name.clone();
        let def = def_in(schema, t);
        let ci = ctor_in(schema, c);
        let td = schema.ty(def);
        let [field] = td.ctors()[ci as usize].fields.as_slice() else {
            return refuse_at(
                path.ctor.span,
                format!("`{n}` holds one field of a sum, which unnest lifts"),
            );
        };
        let Ty::Data { def: s, args, .. } = &field.ty else {
            return refuse_at(
                path.ctor.span,
                format!("the field of `{n}` holds no declared sum"),
            );
        };
        let st = schema.ty(*s);
        if !args.is_empty()
            || !st.header().is_empty()
            || !matches!(st.kind, TypeDefKind::Sum { record: false, .. })
        {
            return refuse_at(
                path.ctor.span,
                format!("the field of `{n}` holds no declared sum without a header and parameters"),
            );
        }
        for p in st.ctors().iter().map(|x| &x.name) {
            if *p != n && self.ctor_named(t, p).is_some() {
                return refuse(format!("`{p}` is already a constructor of `{tname}`"));
            }
        }
        let not_declared = || refuse(format!("`{}` is not a type of the schema", st.name));
        let Some(inner) = schema.ids().type_id(*s).map(u64::from) else {
            return not_declared();
        };
        let Some(inner_ctors) = self.types.get(&inner).map(|_| self.ctors_of(inner)) else {
            return not_declared();
        };
        let mut made = Vec::new();
        for &ic in &inner_ctors {
            let p = self.fresh(Space::Shared);
            let own = self.ctors[&ic].fields.clone().map(|fs| {
                fs.iter()
                    .map(|x| {
                        let id = self.fresh(Space::Field);
                        let mut held = self.fields[x].clone();
                        held.owner = p;
                        self.fields.insert(id, held);
                        id
                    })
                    .collect()
            });
            self.ctors.insert(
                p,
                CtorM {
                    ty: t,
                    name: self.ctors[&ic].name.clone(),
                    fields: own,
                },
            );
            made.push(p);
        }
        self.paths_image(t, &[c], "the unnest")?;
        let image = self.unnest_image(t, c, &made, &inner_ctors)?;
        let r = Restructure::new(built, image, None, arms, None);
        self.apply_structural(run, r)
    }
}

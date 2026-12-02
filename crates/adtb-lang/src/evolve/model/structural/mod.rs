mod clauses;
mod image;
mod merge;
mod nest;
mod split;

pub(super) use image::Image;

use super::indexes::Part;
use super::op::{Res, refuse, refuse_at};
use super::reselect::{Edit, reselected, sel_range};
use super::run::{Built, Run};
use super::*;
use crate::ast::{self, CtorSel};
use crate::check::{self, Ref};
use crate::evolve::carry::{self, Carry, Plan, Structural};
use crate::evolve::ctor::element_head;
use crate::evolve::{GrantNames, GrantSel, GrantTarget, RowFn};
use crate::schema::{Schema, Stage};
use crate::span::FileId;
use crate::types::TypeId;

/// The write state each relation variable of a type, by id, and the type itself, as `None`,
/// give the constructors a structural operator makes.
pub(super) type Stages = Vec<(Option<u64>, Stage)>;

/// Returns the type of `t` in `schema`.
pub(super) fn def_in(schema: &Schema, t: u64) -> TypeId {
    schema
        .ids()
        .type_of(cat_type(t))
        .expect("a type the model holds")
}

/// Returns the position of constructor `c` in its type in `schema`.
pub(super) fn ctor_in(schema: &Schema, c: u64) -> u32 {
    schema
        .ids()
        .ctor_of(cat_ctor(c))
        .expect("a constructor the model holds")
        .index()
}

/// Returns a selection of `names` as written: `C`, or `(C | D)`.
pub(super) fn sel_text(names: &[String]) -> String {
    match names {
        [one] => one.clone(),
        many => format!("({})", many.join(" | ")),
    }
}

/// Returns the names of a constructor selection.
pub(super) fn sel_idents(sel: &CtorSel) -> Vec<&ast::Ident> {
    match sel {
        CtorSel::One(c) => vec![c],
        CtorSel::Many(cs) => cs.iter().collect(),
    }
}

impl Model {
    /// Returns the clause of a relation variable over `t` whose scope reaches the constructors
    /// `gone`, by relation and position, with its kind, elements as printed, scope reached and
    /// scope rewritten with `by` in place of each of `gone` it lists, `None` when it lists none.
    fn scoped(&self, built: &Built, t: u64, gone: &[u64], by: &[u64]) -> Vec<Scoped> {
        let mut out = Vec::new();
        for (r, ..) in self.rels_of(built, t) {
            for (k, h) in self.relations[&r].indexes() {
                out.push(Scoped {
                    relation: r,
                    at: k,
                    id: h.id(),
                    kind: h.kind(),
                    elems: h.elems().iter().map(|e| e.print(self)).collect(),
                    terms: h.elems().iter().map(|e| e.term().clone()).collect(),
                    parts: h.parts(),
                    reached: h.reach(self),
                    rescoped: h.rescoped(self, gone, by),
                });
            }
        }
        out
    }

    /// Returns the elements `terms` of a clause over type `t` as the constructors `made` hold
    /// them, each written as in `fs`: a header element as it is, any other held by the field of
    /// its name of each of `made` and by the fields of `kept` its head holds. `None` when one of
    /// `made` has no such field.
    pub(super) fn product_elems(
        &self,
        t: u64,
        terms: &[Term],
        fs: &[String],
        (made, kept): (&[u64], &[u64]),
    ) -> Option<Vec<Term>> {
        let header = self.header_names(t);
        terms
            .iter()
            .zip(fs)
            .map(|(e, f)| {
                let (head, rest) = element_head(f);
                if header.iter().any(|h| h == head) {
                    return Some(e.clone());
                }
                let mut ids: Vec<Obj> = made
                    .iter()
                    .map(|&p| Some((Space::Field, self.field_of(t, Some(p), head)?)))
                    .collect::<Option<_>>()?;
                let held = e.held_names().first().map_or(&[][..], |h| *h);
                ids.extend(held.iter().filter(|o| {
                    o.0 == Space::Field
                        && self
                            .fields
                            .get(&o.1)
                            .is_some_and(|f| kept.contains(&f.owner))
                }));
                Some(
                    e.clone().with_head(ids.clone(), head).unwrap_or_else(|| {
                        Term::concat([Term::names(ids, head), Term::text(rest)])
                    }),
                )
            })
            .collect()
    }

    /// Refuse as the operator `what` replacing the constructors `sources` of type `t` a unique
    /// or index of any relation variable with an element path through one of them.
    pub(super) fn paths_image(&self, t: u64, sources: &[u64], what: &str) -> Res<()> {
        for rel in self.relations.values() {
            for (_, h) in rel.indexes() {
                let elems = h.elems();
                let through = elems.iter().find_map(|e| {
                    e.objects()
                        .find(|o| o.0 == Space::Shared && sources.contains(&o.1))
                        .map(|o| (e, o.1))
                });
                if let Some((e, s)) = through {
                    return refuse(format!(
                        "{what} is refused: `{} ({})` of `{}` names `{}.{}` in its element `{}`, which has no image under it",
                        split::kind_word(h.kind()),
                        elems
                            .iter()
                            .map(|x| x.print(self))
                            .collect::<Vec<_>>()
                            .join(", "),
                        rel.name,
                        self.types[&t].name,
                        self.ctors[&s].name,
                        e.print(self)
                    ));
                }
            }
        }
        Ok(())
    }

    /// Returns the constructors of type `t` that `sel` names, in declaration order.
    pub(super) fn sources(&self, t: u64, sel: &CtorSel) -> Res<Vec<u64>> {
        let all = self.ctors_of(t);
        let mut at = Vec::new();
        for x in sel_idents(sel) {
            match all.iter().position(|c| self.ctors[c].name == x.text) {
                Some(k) => at.push(k),
                None => {
                    return refuse_at(
                        x.span,
                        format!(
                            "`{}` is not a constructor of `{}`",
                            x.text, self.types[&t].name
                        ),
                    );
                }
            }
        }
        at.sort_unstable();
        at.dedup();
        Ok(at.into_iter().map(|k| all[k]).collect())
    }

    /// Refuse a constructor named `d`'s name that type `t` already has.
    pub(super) fn fresh_ctor(&self, t: u64, d: &ast::CtorDef) -> Res<()> {
        if self.ctor_named(t, &d.name.text).is_some() {
            return refuse_at(
                d.name.span,
                format!(
                    "`{}` is already a constructor of `{}`",
                    d.name.text, self.types[&t].name
                ),
            );
        }
        Ok(())
    }

    /// Returns the write states the constructors replacing `sources` of type `t` take, for each
    /// relation variable of `t` in `built`'s order and then the type. With `merge` a product is
    /// deprecated when every source is, declared when a source is, else enabled, and a
    /// deprecated source among others refuses; otherwise it takes the first source's state.
    pub(super) fn restated(
        &self,
        built: &Built,
        t: u64,
        sources: &[u64],
        merge: bool,
    ) -> Res<Stages> {
        let combine = |states: &[Stage]| -> Option<Stage> {
            if !merge {
                return Some(states.first().copied().unwrap_or(Stage::Enabled));
            }
            if states.contains(&Stage::Deprecated) {
                return states
                    .iter()
                    .all(|s| *s == Stage::Deprecated)
                    .then_some(Stage::Deprecated);
            }
            Some(if states.contains(&Stage::Declared) {
                Stage::Declared
            } else {
                Stage::Enabled
            })
        };
        let mut owners: Vec<(Option<u64>, String)> = self
            .rels_of(built, t)
            .into_iter()
            .map(|(r, _, name)| (Some(r), name))
            .collect();
        owners.push((None, self.types[&t].name.clone()));
        let mut out = Vec::new();
        for (owner, shown) in owners {
            let state = |c: u64| match owner {
                Some(r) => self.states.get(&(r, c)),
                None => self.value_states.get(&c),
            };
            let of: Vec<Stage> = sources
                .iter()
                .map(|&c| state(c).map_or(Stage::Enabled, |s| s.stage))
                .collect();
            let Some(stage) = combine(&of) else {
                let which = sources
                    .iter()
                    .find(|&&c| state(c).is_some_and(|s| s.stage == Stage::Deprecated))
                    .map(|c| self.ctors[c].name.as_str())
                    .unwrap_or_default();
                return refuse(format!(
                    "merging or nesting a deprecated constructor with one in another state is refused: `{shown}.{which}` is deprecated"
                ));
            };
            out.push((owner, stage));
        }
        Ok(out)
    }

    /// Give each of `products` the write states `stages`, since this migration.
    pub(super) fn restate(&mut self, products: &[u64], stages: &Stages) {
        let since = self.version;
        for &p in products {
            for &(owner, stage) in stages {
                let state = State { stage, since };
                match owner {
                    Some(r) => self.states.insert((r, p), state),
                    None => self.value_states.insert(p, state),
                };
            }
        }
    }

    /// Put `made` in the place of the first of `sources` among the constructors of type `t`, and
    /// remove `sources` with their fields.
    pub(super) fn replace_ctors(&mut self, t: u64, sources: &[u64], made: &[u64]) {
        let TypeBody::Ctors(cs) = &mut self.types.get_mut(&t).expect("the type").body else {
            return;
        };
        let at = cs
            .iter()
            .position(|c| sources.contains(c))
            .unwrap_or(cs.len());
        for (k, &m) in made.iter().enumerate() {
            cs.insert(at + k, m);
        }
        for &s in sources {
            if !made.contains(&s) {
                self.drop_ctor(t, s);
            }
        }
        for rel in self.relations.values_mut() {
            rel.reach_images(sources, made);
        }
    }

    /// Add constructor `name` with fields `fields` written in `run`, to type `t`'s table of
    /// constructors only. Returns its id.
    pub(super) fn new_ctor(
        &mut self,
        run: &mut Run,
        t: u64,
        name: &str,
        fields: Option<&[ast::FieldType]>,
    ) -> u64 {
        let c = self.fresh(Space::Shared);
        let fields = fields.map(|fs| {
            fs.iter()
                .map(|f| {
                    let id = self.fresh(Space::Field);
                    self.fields.insert(
                        id,
                        FieldM {
                            owner: c,
                            name: f.name.text.clone(),
                            ty: Term::text(&run.text()[f.ty.span.range()]),
                            action: f
                                .on_delete
                                .as_ref()
                                .map(|a| Term::text(&run.text()[a.span.range()])),
                        },
                    );
                    id
                })
                .collect()
        });
        self.ctors.insert(
            c,
            CtorM {
                ty: t,
                name: name.to_string(),
                fields,
            },
        );
        c
    }

    /// Returns how a structural operator `what` replacing `sources` of type `t` with `products`
    /// carries grants, as `built`, before it, resolves the declarations.
    pub(super) fn carry_plan(
        &self,
        run: &mut Run,
        built: &Built,
        what: Structural,
        t: u64,
        (sources, products): (&[u64], &[u64]),
    ) -> Plan {
        let relations: Vec<(u64, String)> = self
            .rels_of(built, t)
            .into_iter()
            .map(|(r, _, n)| (r, n))
            .collect();
        let mut sets = BTreeMap::new();
        for (r, _) in &relations {
            for s in self.sets_of(*r) {
                let held = self.sets[&s]
                    .members
                    .iter()
                    .filter_map(|m| m.objects().next().map(|o| o.1))
                    .filter(|c| sources.contains(c))
                    .collect();
                sets.insert(s, held);
            }
        }
        Plan::new(
            what,
            run.span(),
            (relations, sets),
            (
                sources
                    .iter()
                    .map(|&s| (s, self.ctors[&s].name.clone()))
                    .collect(),
                products.to_vec(),
            ),
            self.grants
                .iter()
                .map(|g| {
                    let revoked = g.privilege.revoked(&GrantNamesM(self));
                    let revoke = g
                        .dormant
                        .then(|| Some(format!("revoke {} from {}", revoked?, g.role)))
                        .flatten();
                    (g.clone(), revoke)
                })
                .collect(),
        )
    }

    /// Carry the grants across the structural operator of `image` by `plan`, whose products the
    /// model now holds, `decided` the source fields its routing decides by, and note those it
    /// could not carry.
    pub(super) fn carry_grants(&mut self, plan: Plan, image: &Image, decided: &[u64]) {
        if self.grants.is_empty() {
            return;
        }
        let held = self.ctors_of(image.ty());
        let products: Vec<(String, u64)> = plan
            .products()
            .iter()
            .filter(|p| held.contains(p))
            .map(|&p| (self.ctors[&p].name.clone(), p))
            .collect();
        let routed = image.given(self);
        let carry = Carry::new(&plan, routed, image.told(), image.matched(decided));
        assert!(
            plan.carries(&self.grants),
            "a structural operator changes no grant between its plan and its carry"
        );
        let named = |g: &GrantTarget| {
            let rel = &self.relations[&g.relation].name;
            match &g.sel {
                GrantSel::Whole => Some(rel.clone()),
                GrantSel::Ctors(cs) => {
                    let names: Vec<&str> = cs
                        .iter()
                        .filter_map(|c| self.ctors.get(c))
                        .map(|c| c.name.as_str())
                        .collect();
                    match names.as_slice() {
                        [] => None,
                        [one] => Some(format!("{rel}.{one}")),
                        _ => Some(format!("{rel}.({})", names.join(" | "))),
                    }
                }
                GrantSel::Set(s) => Some(format!("{rel}.{}", self.sets[s].name)),
            }
        };
        let (grants, unstated) = carry.carry(&products, &named);
        self.grants = grants;
        for u in unstated {
            carry::note(&mut self.unstated, u);
        }
    }

    /// Returns the edits that put `by` in place of `gone` of type `t` in every selection an
    /// expression or a row type makes, such as `from l in places.Location` or
    /// `(p: Place.Location)`, as `built` resolves the declarations. With `whole`, refuse a
    /// selection of only some of `gone` as the operator `what`.
    pub(super) fn reselect_rows(
        &self,
        built: &Built,
        t: u64,
        (gone, by): (&[u64], &[u64]),
        what: &str,
        whole: bool,
    ) -> Res<Vec<Edit>> {
        let schema = built.schema();
        let def = def_in(schema, t);
        let gone_ix: Vec<u32> = gone.iter().map(|&c| ctor_in(schema, c)).collect();
        let noted: BTreeSet<(FileId, u32)> = check::schema_refs(schema)
            .into_iter()
            .filter(|(_, _, r)| matches!(r, Ref::Ctor(d, c) if *d == def && gone_ix.contains(c)))
            .map(|(f, s, _)| (f, s.start))
            .collect();
        let tname = &self.types[&t].name;
        let tmodule = self.module_of((Space::Shared, t)).unwrap_or_default();
        let mut out: Vec<Edit> = Vec::new();
        for j in 0..self.decls.len() {
            let file = FileId(j as u32);
            let Some(d) = built.decl(file) else {
                continue;
            };
            let home = &self.decls[j].module;
            let mut sels: Vec<Vec<ast::Ident>> = Vec::new();
            for e in crate::evolve::text::decl_exprs(d) {
                crate::visit::each_expr(e, &mut |x| {
                    if let ast::ExprKind::Select(_, sel) = &x.kind
                        && sel_idents(sel)
                            .iter()
                            .any(|i| noted.contains(&(file, i.span.start)))
                    {
                        sels.push(sel_idents(sel).into_iter().cloned().collect());
                    }
                });
            }
            crate::evolve::each_type(d, &mut |ty| {
                if let ast::TypeKind::Named {
                    name,
                    sel: Some(sel),
                    ..
                } = &ty.kind
                    && name.name.text == *tname
                    && name
                        .module
                        .as_ref()
                        .map_or(home == tmodule, |m| m.text == tmodule)
                {
                    sels.push(sel_idents(sel).into_iter().cloned().collect());
                }
            });
            let h = format!("module {home}\n").len();
            for idents in sels {
                let Some(names) = idents
                    .iter()
                    .map(|x| self.ctor_named(t, &x.text))
                    .collect::<Option<Vec<u64>>>()
                else {
                    continue;
                };
                match reselected(&names, gone, by, whole) {
                    Some(None) => {
                        let shown: Vec<&str> = idents.iter().map(|x| x.text.as_str()).collect();
                        return refuse(format!(
                            "{what} is refused: {} selects `{}`, some but not all of its constructors",
                            self.shown_decl(j),
                            shown.join(" | ")
                        ));
                    }
                    Some(Some(sel)) if !sel.is_empty() => {
                        let range = sel_range(built.text(file), &idents);
                        let edit =
                            Edit::new(j, range.start - h..range.end - h, self.selection(&sel));
                        if !out.iter().any(|e| e.same_place(&edit)) {
                            out.push(edit);
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(out)
    }
}

/// A unique or index clause of a relation variable, as [`Model::scoped`] reads it.
struct Scoped {
    relation: u64,
    at: usize,
    id: Option<u64>,
    kind: IndexKind,
    elems: Vec<String>,
    terms: Vec<Term>,
    parts: Option<Vec<Part>>,
    /// The constructors its scope reaches, every one when `None`.
    reached: Option<Vec<u64>>,
    rescoped: Option<Vec<Part>>,
}

/// What a routing gives: its function of a row, what it reads as checked and its canonical form.
pub(super) struct Routing {
    rows: RowFn,
    reads: crate::reads::ReadSet,
    text: String,
}

/// The names of a model, as a grant before the operator being applied writes them.
struct GrantNamesM<'m>(&'m Model);

impl GrantNames for GrantNamesM<'_> {
    fn relation(&self, id: u64) -> Option<String> {
        Some(self.0.relations.get(&id)?.name.clone())
    }

    fn set(&self, id: u64) -> Option<String> {
        Some(self.0.sets.get(&id)?.name.clone())
    }

    fn ctor(&self, id: u64) -> Option<String> {
        Some(self.0.ctors.get(&id)?.name.clone())
    }

    fn field(&self, id: u64) -> Option<String> {
        let f = self.0.fields.get(&id)?;
        let Some(c) = self.0.ctors.get(&f.owner) else {
            return Some(f.name.clone());
        };
        let several = self.0.ctors.values().filter(|o| o.ty == c.ty).count() > 1;
        Some(if several {
            format!("{}.{}", c.name, f.name)
        } else {
            f.name.clone()
        })
    }

    fn function(&self, _: u64) -> Option<String> {
        None
    }
}

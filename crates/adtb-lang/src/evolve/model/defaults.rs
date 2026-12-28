use std::ops::Range;

use super::clause::after_eq;
use super::field::Applied;
use super::op::{Res, broken, refuse, refuse_at};
use super::print::Printed;
use super::reselect::RelationName;
use super::run::{Built, Late, Run};
use super::structural::Image;
use super::*;
use crate::ast::{self, RelationClause};
use crate::canon::canonical_term;
use crate::evolve::carry::Structural;
use crate::evolve::{Clause, Resolved, ResolvedField};
use crate::ids::CatTypeId;
use crate::span::FileId;

/// The defaults of a relation variable, one for each field it fills, by the field's id.
#[derive(Clone, Debug, Default)]
pub(super) struct Defaults(BTreeMap<u64, Held>);

/// The default of one field: its id, its value and the names of the migration's text the
/// constructor and field names of its clause copy.
#[derive(Clone, Debug)]
struct Held {
    id: u64,
    value: Term,
    from: ClauseNames,
}

/// The names of the migration's text a `default` clause's constructor and field names copy.
pub(super) type ClauseNames = [Option<Range<usize>>; 2];

/// A `default` clause as printed: the fields it fills, in declaration order, and the constructor
/// it names, `None` when it names none.
struct Group {
    fields: Vec<u64>,
    ctor: Option<u64>,
}

/// Why a default on a field a structural operator replaces has no image.
enum Unimaged {
    /// The routing carries the field whole to no product field.
    Uncarried,
    /// The field has no other image.
    Unlike,
}

impl Defaults {
    /// Returns the defaults `fills` lists, each a field, its default's id, its value and the
    /// names its clause copies.
    ///
    /// Fail when a field is listed twice.
    pub(super) fn lifted(fills: Vec<(u64, u64, Term, ClauseNames)>) -> Result<Defaults, String> {
        let mut out = BTreeMap::new();
        for (field, id, value, from) in fills {
            if out.insert(field, Held { id, value, from }).is_some() {
                return Err(format!("field {field} has two defaults"));
            }
        }
        Ok(Defaults(out))
    }

    /// Returns whether default `id` is one of these.
    pub(super) fn holds(&self, id: u64) -> bool {
        self.0.values().any(|h| h.id == id)
    }

    /// Returns the value of the default of field `f` and the names of the migration's text its
    /// clause copies.
    pub(super) fn held(&self, f: u64) -> Option<(&Term, &ClauseNames)> {
        self.0.get(&f).map(|h| (&h.value, &h.from))
    }

    /// Returns the id of the default of field `f`.
    pub(super) fn id_of(&self, f: u64) -> Option<u64> {
        self.0.get(&f).map(|h| h.id)
    }

    /// Returns whether each field has the default it has in `was`, by its id.
    pub(super) fn same_ids(&self, was: &Defaults) -> bool {
        let ids = |d: &Defaults| d.0.iter().map(|(&f, h)| (f, h.id)).collect::<Vec<_>>();
        ids(self) == ids(was)
    }

    /// Returns the value of each default.
    pub(super) fn values(&self) -> impl Iterator<Item = &Term> {
        self.0.values().map(|h| &h.value)
    }

    /// Call `f` on the value of each default.
    pub(super) fn each_value_mut(&mut self, f: &mut dyn FnMut(&mut Term)) {
        for h in self.0.values_mut() {
            f(&mut h.value);
        }
    }
}

/// The default of a field in a relation variable.
pub(super) struct FieldDefault {
    pub(super) relation: u64,
    pub(super) field: u64,
    pub(super) value: Term,
}

impl Model {
    /// Returns the `default` clauses of relation variable `r` as printed, in declaration order of
    /// their first fields: `default f` for the header field `f`, for the field `f` of a type's
    /// only constructor, and when two or more constructors have a field `f` and each has a
    /// default of one value; else `default C.f` for each field.
    fn default_groups(&self, r: u64) -> Vec<Group> {
        let rel = &self.relations[&r];
        let Some(t) = self.relation_type(r) else {
            return Vec::new();
        };
        let printed = |f: &u64| rel.defaults.0.get(f).map(|h| h.value.print(self));
        let mut out = Vec::new();
        let mut done = BTreeSet::new();
        for f in self.fields_of(t) {
            let Some(value) = printed(&f).filter(|_| !done.contains(&f)) else {
                continue;
            };
            let owner = self.fields[&f].owner;
            if owner == t {
                done.insert(f);
                out.push(Group {
                    fields: vec![f],
                    ctor: None,
                });
                continue;
            }
            let name = &self.fields[&f].name;
            let ctors = self.ctors_of(t);
            let peers: Vec<u64> = ctors
                .iter()
                .filter_map(|&c| self.field_of(t, Some(c), name))
                .collect();
            let shared = peers.len() > 1 || ctors.len() == 1;
            let (fields, ctor) =
                if shared && peers.iter().all(|p| printed(p).as_ref() == Some(&value)) {
                    (peers, None)
                } else {
                    (vec![f], Some(owner))
                };
            done.extend(fields.iter().copied());
            out.push(Group { fields, ctor });
        }
        out
    }

    /// Print the `default` clauses of relation variable `r`, each on a line of its own.
    pub(super) fn print_defaults(&self, r: u64, out: &mut Printed) {
        let rel = &self.relations[&r];
        for g in self.default_groups(r) {
            let first = g.fields[0];
            let [ctor, field] = rel.defaults.0[&first].from.clone();
            out.push("\n  default ");
            if let Some(c) = g.ctor {
                out.name(&self.ctors[&c].name, ctor);
                out.push(".");
            }
            out.name(&self.fields[&first].name, field);
            out.push(" = ");
            out.term(&rel.defaults.0[&first].value, self);
            let rest: Vec<&Term> = g.fields[1..]
                .iter()
                .map(|f| &rel.defaults.0[f].value)
                .collect();
            out.alias(&rest, self);
        }
    }

    /// Returns the fields of relation variable `r` that have a default, in the order
    /// [`Model::print_defaults`] prints them.
    pub(super) fn default_order(&self, r: u64) -> Vec<u64> {
        self.default_groups(r)
            .into_iter()
            .flat_map(|g| g.fields)
            .collect()
    }

    /// Replace bytes `range` of the value of the default of field `f` of relation variable `r`,
    /// as `names` prints it, by `with`.
    ///
    /// Fail when `f` has no default in `r` or an end of `range` falls inside a name.
    pub(super) fn edit_default(
        &mut self,
        names: &Model,
        r: u64,
        f: u64,
        range: Range<usize>,
        with: Term,
    ) -> Result<(), String> {
        let rel = self.relations.get_mut(&r).expect("a relation variable");
        let held = rel
            .defaults
            .0
            .get_mut(&f)
            .ok_or("an edit of a default the relation variable does not hold")?;
        held.value.replace(names, range, with)
    }

    /// Returns the position among the clauses relation variable `r` prints of the `default`
    /// clause that prints default `default`.
    pub(super) fn default_place(&self, r: u64, default: u64) -> Option<usize> {
        let rel = self.relations.get(&r)?;
        let g = self.default_groups(r).iter().position(|g| {
            g.fields
                .iter()
                .any(|f| rel.defaults.0.get(f).is_some_and(|h| h.id == default))
        })?;
        Some(rel.clauses.len() + g)
    }

    /// Returns the default of field `f` of relation variable `r` as a refusal names it: `r.C.f`,
    /// or `r.f` for a header field.
    fn default_shown(&self, r: u64, f: u64) -> String {
        let field = &self.fields[&f];
        match self.ctors.get(&field.owner) {
            Some(c) => format!("{}.{}.{}", self.relations[&r].name, c.name, field.name),
            None => format!("{}.{}", self.relations[&r].name, field.name),
        }
    }

    /// Returns a `Member` clause for each constructor whose field of `fields` a default fills.
    fn default_members(&self, fields: &[u64]) -> Vec<Clause> {
        fields
            .iter()
            .filter_map(|f| {
                let owner = self.fields.get(f)?.owner;
                self.ctors
                    .contains_key(&owner)
                    .then_some(Clause::Member { ctor: owner })
            })
            .collect()
    }

    /// Returns the user's type of the rows of relation variable `r`, whose field `field`, of
    /// `ctor` when named, a default operator names. In text the log holds, and for a relation
    /// variable that has a default, it is the first user type its element type names, which the
    /// log took it for.
    ///
    /// Refuse a type the engine declares, whose fields are the engine's.
    fn defaulted_type(
        &self,
        run: &Run,
        r: u64,
        ctor: Option<&ast::Ident>,
        field: &ast::Ident,
    ) -> Res<u64> {
        let rel = &self.relations[&r];
        if let Some(t) = self.relation_type(r)
            && (!run.is_new_text()
                || !rel.defaults.0.is_empty()
                || rel.ty.starts_with(Space::Shared.obj(t)))
        {
            return Ok(t);
        }
        let (built, def) = self.row_type(r)?;
        let schema = built.schema();
        let id = schema.ids().type_id(def).map(CatTypeId::raw);
        if let Some(t) = id.filter(|t| self.types.contains_key(t)) {
            return Ok(t);
        }
        let ty = schema.ty(def);
        let ctors = ty.ctors().iter();
        let ctors: Vec<_> = ctors
            .filter(|c| ctor.is_none_or(|n| n.text == c.name))
            .collect();
        if let (Some(c), []) = (ctor, ctors.as_slice()) {
            let why = format!("`{}` is not a constructor of `{}`", c.text, ty.name);
            return refuse_at(c.span, why);
        }
        let fields = ctors.iter().flat_map(|c| &c.fields);
        let why = if (ty.header().iter().chain(fields)).any(|f| f.name == field.text) {
            format!(
                "`{}` is a field of `{}`, which is the engine's: no migration changes its default",
                field.text, ty.name
            )
        } else {
            format!("`{}` has no field `{}`", ty.name, field.text)
        };
        refuse_at(field.span, why)
    }

    /// Returns the fields a default written on `field` of a relation variable of type `t` fills:
    /// the header field of that name, else that field of `ctor`, or of each constructor
    /// declaring it when `ctor` is `None`, in declaration order.
    ///
    /// Refuse when `ctor` names no constructor of `t`.
    fn default_targets(&self, t: u64, ctor: Option<&ast::Ident>, field: &str) -> Res<Vec<u64>> {
        let ctors = self.ctors_of(t);
        if let Some(c) = ctor
            && !ctors.iter().any(|k| self.ctors[k].name == c.text)
        {
            return refuse_at(
                c.span,
                format!(
                    "`{}` is not a constructor of `{}`",
                    c.text, self.types[&t].name
                ),
            );
        }
        Ok(match self.field_of(t, None, field) {
            Some(f) => vec![f],
            None => ctors
                .into_iter()
                .filter(|c| ctor.is_none_or(|n| self.ctors[c].name == n.text))
                .filter_map(|c| self.field_of(t, Some(c), field))
                .collect(),
        })
    }

    pub(super) fn add_default(
        &mut self,
        run: &mut Run,
        r: u64,
        ctor: Option<&ast::Ident>,
        field: &ast::Ident,
        value: Term,
    ) -> Res<Applied> {
        let t = self.defaulted_type(run, r, ctor, field)?;
        let fields = self.default_targets(t, ctor, &field.text)?;
        let Some(&first) = fields.first() else {
            return refuse_at(
                field.span,
                format!("`{}` has no field `{}`", self.types[&t].name, field.text),
            );
        };
        if let Some(&f) = fields
            .iter()
            .find(|f| self.relations[&r].defaults.0.contains_key(f))
        {
            return refuse_at(
                field.span,
                format!("`{}` already has a default", self.default_shown(r, f)),
            );
        }
        let mut default = 0;
        for &f in &fields {
            let id = self.fresh(Space::Default);
            if f == first {
                default = id;
            }
            let held = Held {
                id,
                value: value.clone(),
                from: ClauseNames::default(),
            };
            let rel = self
                .relations
                .get_mut(&r)
                .expect("a resolved relation variable");
            rel.defaults.0.insert(f, held);
        }
        let members = self.default_members(&fields);
        let resolved = |value| {
            Resolved::Field(ResolvedField::AddDefault {
                default,
                relation: r,
                field: first,
                value,
            })
        };
        let Some((built, file)) = self.rebuilt_relation(run, r)? else {
            let Some(k) = self.default_place(r, default) else {
                return broken("an added default the model does not print");
            };
            self.clause_typed(run, r, k, None)?;
            self.unbuilt_clauses.insert(Space::Default.obj(default));
            let value = run.late(Late::Default {
                relation: r,
                default,
            });
            return Ok(Applied {
                resolved: resolved(value),
                clauses: members,
                maps: Ok(Vec::new()),
            });
        };
        let Some(k) = self.default_place(r, default) else {
            return broken("an added default its build does not hold");
        };
        self.clause_typed(run, r, k, Some(&built))?;
        let value = self.default_written(&built, file, k).unwrap_or_else(|| {
            run.late(Late::Default {
                relation: r,
                default,
            })
        });
        Ok(Applied {
            resolved: resolved(value),
            clauses: members,
            maps: Ok(Vec::new()),
        })
    }

    /// Drop the defaults `drop default` names: of `ctor`'s field `field`, or of every field named
    /// `field` of relation variable `r` without `ctor`.
    ///
    /// Refuse when none of them has a default.
    pub(super) fn drop_default(
        &mut self,
        run: &mut Run,
        r: u64,
        ctor: Option<&ast::Ident>,
        field: &ast::Ident,
    ) -> Res<Applied> {
        let t = self.defaulted_type(run, r, ctor, field)?;
        let named = self.default_targets(t, ctor, &field.text)?;
        let rel = &self.relations[&r];
        let dropped: Vec<u64> = named
            .into_iter()
            .filter(|f| rel.defaults.0.contains_key(f))
            .collect();
        let Some(first) = dropped.first() else {
            let target = match ctor {
                Some(c) => format!("{}.{}", c.text, field.text),
                None => field.text.clone(),
            };
            return refuse_at(
                field.span,
                format!("`{}` has no default for `{target}`", rel.name),
            );
        };
        let default = rel.defaults.0[first].id;
        let members = self.default_members(&dropped);
        let rel = self.relations.get_mut(&r).expect("the relation variable");
        for f in &dropped {
            rel.defaults.0.remove(f);
        }
        self.settle_ids(run);
        Ok(Applied {
            resolved: Resolved::Field(ResolvedField::DropDefault { default }),
            clauses: members,
            maps: Ok(Vec::new()),
        })
    }

    /// Returns the canonical form of the value of `default` clause `k` of the relation
    /// declaration of `file` in `built`, `None` when it does not resolve there.
    fn default_written(&self, built: &Built, file: FileId, k: usize) -> Option<String> {
        let Ok(RelationClause::Default { field, value, .. }) = Self::clause_written(built, file, k)
        else {
            return None;
        };
        let end = match &value {
            ast::DefaultValue::Generate(g) => g.span.end,
            ast::DefaultValue::Expr(e) => e.span.end,
        };
        let span = after_eq(built.text(file), field.span.end as usize, end as usize);
        canonical_term(built.text(file), span, &built.names(file)).ok()
    }

    /// Returns the canonical form of the value of default `default` of relation variable `r` as
    /// `built` writes it, `None` when it does not resolve there.
    pub(super) fn default_canonical(&self, built: &Built, r: u64, default: u64) -> Option<String> {
        let file = FileId::at(self.decl_at(Item::Relation(r))?);
        self.default_written(built, file, self.default_place(r, default)?)
    }

    /// Returns the relation variable holding default `default`.
    pub(super) fn default_holder(&self, default: u64) -> Option<u64> {
        self.relations
            .iter()
            .find(|(_, rel)| rel.defaults.holds(default))
            .map(|(&r, _)| r)
    }

    /// Drop the default of each field of `fields` in every relation variable.
    pub(super) fn forget_defaults(&mut self, fields: &[u64]) {
        let holds = |_, rel: &RelM| fields.iter().any(|f| rel.defaults.0.contains_key(f));
        for (_, rel) in self.relations.where_mut(holds) {
            rel.defaults.0.retain(|f, _| !fields.contains(f));
        }
    }

    /// Give each field of `to` a default of its own with the value of field `from`'s, in each
    /// relation variable where `from` has one.
    pub(super) fn copy_default(&mut self, from: u64, to: &[u64]) {
        let rels: Vec<u64> = self
            .relations
            .iter()
            .filter(|(_, rel)| rel.defaults.0.contains_key(&from))
            .map(|(&r, _)| r)
            .collect();
        for r in rels {
            for &f in to {
                let id = self.fresh(Space::Default);
                let rel = self.relations.get_mut(&r).expect("a relation variable");
                let Held { value, from, .. } = rel.defaults.0[&from].clone();
                rel.defaults.0.insert(f, Held { id, value, from });
            }
        }
    }

    /// Returns the default of each field of `fields` in each relation variable, by the relation
    /// variable and the field, with its value, in the relation variables' and the fields' order.
    pub(super) fn defaults_of(&self, fields: &[u64]) -> Vec<FieldDefault> {
        let mut out = Vec::new();
        for (&r, rel) in &self.relations {
            for &f in fields {
                if let Some(h) = rel.defaults.0.get(&f) {
                    out.push(FieldDefault {
                        relation: r,
                        field: f,
                        value: h.value.clone(),
                    });
                }
            }
        }
        out
    }

    /// Put each default of a relation variable of the type of `image` on a field of one of its
    /// sources on the product fields `image` takes that field to, each with a new default id.
    /// Refuse as the operator `what`, naming the default, one with no such image.
    pub(super) fn defaults_image(&mut self, built: &Built, image: &Image, what: &str) -> Res<()> {
        let t = image.ty();
        let own: Vec<u64> = image
            .sources()
            .iter()
            .flat_map(|s| self.ctors[s].fields.clone().unwrap_or_default())
            .collect();
        for RelationName { id: r, .. } in self.rels_of(built, t) {
            let on: Vec<u64> = self
                .default_order(r)
                .into_iter()
                .filter(|f| own.contains(f))
                .collect();
            let mut put: BTreeMap<u64, (Term, ClauseNames)> = BTreeMap::new();
            for &f in &on {
                let Held { value, from, .. } = self.relations[&r].defaults.0[&f].clone();
                let images = match self.default_images(r, f, image) {
                    Ok(images) => images,
                    Err(Unimaged::Uncarried) => {
                        return refuse(format!(
                            "{what} is refused: `{}` has the default `{}` and its routing does \
                             not carry that field whole; drop the default first",
                            self.default_shown(r, f),
                            value.print(self)
                        ));
                    }
                    Err(Unimaged::Unlike) => {
                        return refuse(format!(
                            "{what} is refused: the default of `{}` has no image under it",
                            self.default_shown(r, f)
                        ));
                    }
                };
                for g in images {
                    put.entry(g)
                        .or_insert_with(|| (value.clone(), from.clone()));
                }
            }
            for (g, (value, from)) in put {
                let id = self.fresh(Space::Default);
                let rel = self.relations.get_mut(&r).expect("a relation variable");
                rel.defaults.0.insert(g, Held { id, value, from });
            }
        }
        Ok(())
    }

    /// Returns the product fields `image` takes field `f` of one of its sources to, its default as
    /// relation variable `r` holds it taken there. A split or merge takes a field only to the
    /// product fields a route gives it whole; a nest or unnest to none.
    ///
    /// Fail with `Uncarried` when a split or merge carries `f` whole to no product field, and
    /// with `Unlike` when it has no other image: under a merge, a source lacks a default of the
    /// same value on the field a route gives the image.
    fn default_images(&self, r: u64, f: u64, image: &Image) -> Result<Vec<u64>, Unimaged> {
        let made = image.products();
        let images: Vec<u64> = match image.op() {
            Structural::Nest | Structural::Unnest => Vec::new(),
            Structural::Split => {
                let images: Vec<u64> = made
                    .iter()
                    .filter_map(|&p| image.carried_to(self, f, p))
                    .collect();
                if images.is_empty() {
                    return Err(Unimaged::Uncarried);
                }
                images
            }
            Structural::Merge => {
                let Some(g) = image.carried_to(self, f, made[0]) else {
                    return Err(Unimaged::Uncarried);
                };
                let rel = &self.relations[&r];
                let value = rel.defaults.0[&f].value.print(self);
                let alike = image.sources().iter().all(|&s| {
                    self.ctors[&s].fields.iter().flatten().any(|&x| {
                        image.carried_to(self, x, made[0]) == Some(g)
                            && rel.defaults.0.get(&x).map(|h| h.value.print(self))
                                == Some(value.clone())
                    })
                });
                if alike { vec![g] } else { Vec::new() }
            }
        };
        if images.is_empty() {
            return Err(Unimaged::Unlike);
        }
        Ok(images)
    }
}

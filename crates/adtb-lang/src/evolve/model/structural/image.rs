use crate::ast;
use crate::evolve::carry::{Given, Reaches, Structural};
use crate::evolve::ctor::arm_branches;
use crate::evolve::model::op::{Res, broken, refuse};
use crate::evolve::model::*;
use crate::schema::{FieldDef, TypeDef};

/// What a structural operator replaces and makes in one type, by catalog id.
pub(in crate::evolve::model) struct Image {
    op: Structural,
    ty: u64,
    /// The constructors replaced, in declaration order.
    sources: Vec<u64>,
    /// The constructors made, in the order the operator writes them.
    products: Vec<u64>,
    routes: Vec<Route>,
    tags: Vec<Tag>,
    /// The source fields the routes read whole to choose a row's product.
    read: Vec<u64>,
}

/// Rows of `source` that one branch of a routing arm sends on.
struct Route {
    source: u64,
    /// The product the branch writes out, `None` for a body that writes out no one product.
    product: Option<u64>,
    /// Each source path the branch gives whole to a product path, in the order it gives them.
    carried: Vec<(Path, Path)>,
}

/// A source, a product field that tells the sources apart, and the value the source's rows give
/// it.
pub(super) type Tag = (u64, u64, Term);

/// A field, and within its value one field of a value constructor.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Path {
    field: u64,
    inner: Option<(u64, u64)>,
}

impl Path {
    fn whole(field: u64) -> Path {
        Path { field, inner: None }
    }

    fn within(field: u64, v: u64, g: u64) -> Path {
        Path {
            field,
            inner: Some((v, g)),
        }
    }

    /// Returns how many names the path takes in a clause element.
    fn steps(&self) -> usize {
        if self.inner.is_some() { 3 } else { 1 }
    }

    /// Returns whether the element path whose names hold `names` starts with this path.
    fn starts(&self, names: &[&[Obj]]) -> bool {
        let holds = |k: usize, o: Obj| names.get(k).is_some_and(|n| n.contains(&o));
        holds(0, (Space::Field, self.field))
            && self
                .inner
                .is_none_or(|(v, g)| holds(1, (Space::Shared, v)) && holds(2, (Space::Field, g)))
    }
}

impl Image {
    pub(in crate::evolve::model) fn op(&self) -> Structural {
        self.op
    }

    pub(in crate::evolve::model) fn ty(&self) -> u64 {
        self.ty
    }

    pub(in crate::evolve::model) fn sources(&self) -> &[u64] {
        &self.sources
    }

    pub(in crate::evolve::model) fn products(&self) -> &[u64] {
        &self.products
    }

    /// Returns the product fields that tell the sources apart, in the order a unique keyed by
    /// them lists them.
    pub(super) fn told(&self) -> Vec<u64> {
        let mut out = Vec::new();
        for &(_, f, _) in &self.tags {
            if !out.contains(&f) {
                out.push(f);
            }
        }
        out
    }

    /// Returns the product field of `product` the first route from the owner of source field `f`
    /// to it gives `f` whole.
    pub(in crate::evolve::model) fn carried_to(
        &self,
        model: &Model,
        f: u64,
        product: u64,
    ) -> Option<u64> {
        self.between(model.fields[&f].owner, product)
            .find(|(from, _)| *from == Path::whole(f))
            .map(|(_, to)| to.field)
    }

    /// Returns each source with each product its rows reach, and, for each source, product and
    /// field of the product, how each route gives the field: the source field it carries whole,
    /// `None` when it computes it. A nest gives its field each source field the route carries
    /// into it.
    pub(super) fn given(&self, model: &Model) -> (Reaches, Given) {
        let mut reaches = Reaches::new();
        let mut given = Given::new();
        for r in &self.routes {
            for p in r.product.map_or_else(|| self.products.clone(), |p| vec![p]) {
                reaches.insert((r.source, p));
                for g in model.ctors[&p].fields.iter().flatten() {
                    let entries = given.entry((r.source, p, *g)).or_default();
                    let into = r.carried.iter().filter(|(_, to)| to.field == *g);
                    if self.op == Structural::Nest {
                        entries.extend(into.map(|(from, _)| Some(from.field)));
                    } else {
                        let whole = into.clone().find(|(_, to)| to.inner.is_none());
                        entries.push(whole.map(|(from, _)| from.field));
                    }
                }
            }
        }
        (reaches, given)
    }

    /// Returns the source fields the routes read to choose a row's product, `decided` among them.
    pub(super) fn matched(&self, decided: &[u64]) -> BTreeSet<u64> {
        decided.iter().chain(&self.read).copied().collect()
    }

    /// Returns the source and product paths of the first route from `source` to `product` whose
    /// source path clause element `e` starts with.
    pub(super) fn take(&self, (source, product): (u64, u64), e: &Term) -> Option<&(Path, Path)> {
        let names = e.path();
        self.between(source, product)
            .find(|(from, _)| from.starts(&names))
    }

    /// Returns whether clause element `e` starts at a field of the header.
    pub(super) fn is_header(&self, model: &Model, e: &Term) -> bool {
        let mut header = model.types[&self.ty].header.iter().flatten();
        e.path()
            .first()
            .is_some_and(|n| header.any(|&h| n.contains(&(Space::Field, h))))
    }

    fn between(&self, source: u64, product: u64) -> impl Iterator<Item = &(Path, Path)> {
        self.routes
            .iter()
            .filter(move |r| r.source == source && r.product == Some(product))
            .flat_map(|r| &r.carried)
    }

    /// Returns whether a route from `source` to `product` gives the source field clause element
    /// `e` starts with to a field of another name.
    pub(super) fn renames(&self, model: &Model, (source, product): (u64, u64), e: &Term) -> bool {
        let names = e.path();
        self.between(source, product).any(|(from, to)| {
            from.inner.is_none()
                && from.starts(&names)
                && model.fields[&from.field].name != model.fields[&to.field].name
        })
    }

    /// Returns the one product field that tells the sources apart and the value each source's
    /// rows give it, in source order; `None` unless one field tells them apart and each source
    /// gives it a value.
    pub(super) fn tag(&self) -> Option<(u64, Vec<&Term>)> {
        let &[f] = self.told().as_slice() else {
            return None;
        };
        let value = |s: &u64| {
            self.tags
                .iter()
                .find(|x| x.0 == *s && x.1 == f)
                .map(|x| &x.2)
        };
        Some((f, self.sources.iter().map(value).collect::<Option<_>>()?))
    }

    /// Returns each product field of the name of source field `f`: where an unnest takes the
    /// default of its nesting field.
    pub(in crate::evolve::model) fn named_as(&self, model: &Model, f: u64) -> Vec<u64> {
        let name = &model.fields[&f].name;
        let held = |p: &u64| model.field_of(self.ty, Some(*p), name);
        self.products.iter().filter_map(held).collect()
    }
}

impl Model {
    /// Returns clause element `e`, which starts with source path `from`, with `from` replaced by
    /// product path `to[0]`, its head held by the head field of each of `to` and by each field
    /// of a constructor of `kept` it held.
    pub(super) fn element(&self, e: &Term, (from, to): (&Path, &[&Path]), kept: &[u64]) -> Term {
        let mut ids: Vec<Obj> = to.iter().map(|p| (Space::Field, p.field)).collect();
        let held = e.path().first().copied().unwrap_or_default();
        ids.extend(held.iter().filter(|o| {
            o.0 == Space::Field && (self.fields.get(&o.1)).is_some_and(|f| kept.contains(&f.owner))
        }));
        let mut out = Term::names(ids, &self.fields[&to[0].field].name);
        if let Some((v, g)) = to[0].inner {
            out.push(".");
            out.append(Term::name((Space::Shared, v), &self.ctors[&v].name));
            out.push(".");
            out.append(Term::name((Space::Field, g), &self.fields[&g].name));
        }
        out.append(e.after(from.steps()));
        out
    }

    /// Returns the image of operator `op` replacing `sources` of type `t` with `products`, routed
    /// by `arms`, its products told apart by `tags`.
    pub(super) fn routed_image(
        &self,
        (op, t): (Structural, u64),
        (sources, products): (&[u64], &[u64]),
        arms: &[ast::Arm],
        tags: Vec<Tag>,
    ) -> Image {
        let mut routes = Vec::new();
        let mut guarded = false;
        for a in arms {
            let (from, branches) = arm_branches(a);
            guarded |= a.guard.is_some()
                || branches.len() > 1
                || branches.iter().any(|(to, _)| to.is_none());
            let froms = sources
                .iter()
                .filter(|s| from.as_ref().is_none_or(|n| self.ctors[s].name == *n));
            for &s in froms {
                let source_field =
                    |n: &str| self.field_of(t, Some(s), n).or(self.field_of(t, None, n));
                for (to, given) in &branches {
                    let product = products
                        .iter()
                        .copied()
                        .find(|p| Some(&self.ctors[p].name) == to.as_ref());
                    if to.is_some() && product.is_none() {
                        continue;
                    }
                    let carried = given
                        .iter()
                        .filter_map(|(g, f)| {
                            let from = source_field(f.as_deref()?)?;
                            let to = self.field_of(t, Some(product?), g)?;
                            Some((Path::whole(from), Path::whole(to)))
                        })
                        .collect();
                    routes.push(Route {
                        source: s,
                        product,
                        carried,
                    });
                }
            }
        }
        let mut read = Vec::new();
        if guarded {
            read.extend(self.own_fields(t, None));
            for &s in sources {
                read.extend(self.own_fields(t, Some(s)));
            }
        }
        Image {
            op,
            ty: t,
            sources: sources.to_vec(),
            products: products.to_vec(),
            routes,
            tags,
            read,
        }
    }

    /// Returns the image of a merge without routing of `sources` of type `t` into `c`, whose
    /// fields `mfields` gives, told apart by `tags`: each source field given whole to the field of
    /// `c` of its name. Refuse a field of a source or of `c` with no counterpart of its name and
    /// type, as `td`, the type before the merge, declares the sources.
    pub(super) fn by_name_image(
        &self,
        (t, td): (u64, &TypeDef),
        (sources, c): (&[u64], u64),
        mfields: &[FieldDef],
        tags: Vec<Tag>,
    ) -> Res<Image> {
        let m = &self.ctors[&c].name;
        let discs: Vec<&str> = tags
            .iter()
            .map(|x| self.fields[&x.1].name.as_str())
            .collect();
        let mut routes = Vec::new();
        for &s in sources {
            let name = &self.ctors[&s].name;
            let k = td.ctor_index(name).expect("a source");
            let sf = &td.ctors()[k as usize].fields;
            let mut carried = Vec::new();
            for f in sf {
                let counterpart = mfields
                    .iter()
                    .find(|g| g.name == f.name && !discs.contains(&g.name.as_str()));
                let to = self.field_of(t, Some(c), &f.name);
                match (counterpart, self.field_of(t, Some(s), &f.name), to) {
                    (Some(g), Some(from), Some(to)) if g.ty.alike(&f.ty) => {
                        carried.push((Path::whole(from), Path::whole(to)));
                    }
                    _ => {
                        return refuse(format!(
                            "field `{name}.{}` has no counterpart in `{m}`",
                            f.name
                        ));
                    }
                }
            }
            for g in mfields {
                if !discs.contains(&g.name.as_str()) && !sf.iter().any(|f| f.name == g.name) {
                    return refuse(format!(
                        "field `{m}.{}` has no counterpart in `{name}`",
                        g.name
                    ));
                }
            }
            routes.push(Route {
                source: s,
                product: Some(c),
                carried,
            });
        }
        Ok(Image {
            op: Structural::Merge,
            ty: t,
            sources: sources.to_vec(),
            products: vec![c],
            routes,
            tags,
            read: Vec::new(),
        })
    }

    /// Returns the image of a nest of `sources` of type `t` into `c`, whose one field holds the
    /// sum `inner`: each source's row to the value constructor of `inner` of its name, each field
    /// whole to that constructor's field of its name.
    pub(super) fn nest_image(&self, t: u64, (sources, c): (&[u64], u64), inner: u64) -> Res<Image> {
        let Some(&[field]) = self.ctors[&c].fields.as_deref() else {
            return broken("a nesting constructor without one field");
        };
        let mut routes = Vec::new();
        for &s in sources {
            let Some(v) = self.ctor_named(inner, &self.ctors[&s].name) else {
                return broken("a nested constructor the nesting field's sum does not hold");
            };
            let mut carried = Vec::new();
            for f in self.own_fields(t, Some(s)) {
                let Some(g) = self.field_of(inner, Some(v), &self.fields[&f].name) else {
                    return broken("a nested field the nesting field's sum does not hold");
                };
                carried.push((Path::whole(f), Path::within(field, v, g)));
            }
            routes.push(Route {
                source: s,
                product: Some(c),
                carried,
            });
        }
        Ok(Image {
            op: Structural::Nest,
            ty: t,
            sources: sources.to_vec(),
            products: vec![c],
            routes,
            tags: Vec::new(),
            read: Vec::new(),
        })
    }

    /// Returns the image of an unnest of `c` of type `t` into `made`, each the product of the
    /// value constructor of `inner` at its place, its fields copies of that constructor's.
    pub(super) fn unnest_image(
        &self,
        t: u64,
        (c, made): (u64, &[u64]),
        inner: &[u64],
    ) -> Res<Image> {
        let Some(&[field]) = self.ctors[&c].fields.as_deref() else {
            return broken("an unnested constructor without one field");
        };
        let mut routes = Vec::new();
        for (&v, &p) in inner.iter().zip(made) {
            let own = self.ctors[&p].fields.iter().flatten();
            let carried = (self.ctors[&v].fields.iter().flatten().zip(own))
                .map(|(&g, &f)| (Path::within(field, v, g), Path::whole(f)))
                .collect();
            routes.push(Route {
                source: c,
                product: Some(p),
                carried,
            });
        }
        Ok(Image {
            op: Structural::Unnest,
            ty: t,
            sources: vec![c],
            products: made.to_vec(),
            routes,
            tags: Vec::new(),
            read: vec![field],
        })
    }
}

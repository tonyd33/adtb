use crate::ast;
use crate::canon::{Names, TiedName};
use crate::evolve::carry::{Given, GivenField, Reach, Reaches, Structural};
use crate::evolve::ctor::arm_branches;
use crate::evolve::model::op::{Res, broken, refuse};
use crate::evolve::model::reselect::reselected;
use crate::evolve::model::*;
use crate::evolve::{RowMap, Unnested};
use crate::schema::{FieldDef, Schema, same_keys};
use crate::span::Span;
use crate::types::{KeyCtors, RelRef};

/// What a structural operator replaces and makes in one type, by catalog id.
#[derive(Debug)]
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
    /// The sources in the order the operator names them.
    named: Vec<u64>,
}

/// A source path given whole to a product path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CarriedPath {
    pub(super) from: Path,
    pub(super) to: Path,
}

/// Rows of `source` that one branch of a routing arm sends on.
#[derive(Debug)]
pub(in crate::evolve::model) struct Route {
    source: u64,
    /// The product the branch writes out, `None` for a body that writes out no one product.
    product: Option<u64>,
    /// Each source path the branch gives whole to a product path, in the order it gives them.
    carried: Vec<CarriedPath>,
    /// Each source field the arm's pattern fixes, with the value it fixes it to.
    fixed: Vec<(u64, Fixed)>,
    /// The product the arm's body writes as one constructor in any record form, `None` for a
    /// conditional or any other body.
    written: Option<u64>,
    /// Whether the arm's pattern is a constructor pattern.
    by_ctor: bool,
    /// The value constructor of the nesting field holding the source's rows: the one a nest
    /// wraps them in, or the one an unnest takes them from.
    held: Option<u64>,
    /// The position of the routing arm the route follows.
    arm: Option<usize>,
}

/// A field a pattern fixes.
#[derive(Debug)]
pub(in crate::evolve::model) struct FixedField {
    /// The span of its name.
    pub(in crate::evolve::model) span: Span,
    pub(in crate::evolve::model) value: Fixed,
}

/// A value a routing pattern fixes a field to: the span of its literal or constructor, and, for
/// a constructor pattern with a record, each field it fixes in turn.
#[derive(Debug)]
pub(in crate::evolve::model) struct Fixed {
    at: Span,
    fields: Option<Vec<FixedField>>,
}

impl Fixed {
    /// Returns the value pattern `p` fixes, when it fixes one and `names` resolves each field it
    /// fixes to one field.
    fn of(names: &Names, p: &ast::Pattern) -> Option<Fixed> {
        match &p.kind {
            ast::PatternKind::Lit { .. } => Some(Fixed {
                at: p.span,
                fields: None,
            }),
            ast::PatternKind::Ctor {
                path,
                ctor,
                payload,
            } => {
                let end = ctor.as_ref().map_or(path.span().end, |c| c.span.end);
                let fixes = |x: &ast::FieldPat| match x.usage() {
                    ast::FieldUse::Fixes(v) => {
                        let at = x.field.span;
                        field_at(names, at)?;
                        Some(FixedField {
                            span: at,
                            value: Fixed::of(names, v)?,
                        })
                    }
                    _ => None,
                };
                let fields = match payload {
                    Some(ast::Payload::Record(fs)) => {
                        Some(fs.iter().map(fixes).collect::<Option<_>>()?)
                    }
                    _ => None,
                };
                Some(Fixed {
                    at: Span {
                        start: path.span().start,
                        end,
                    },
                    fields,
                })
            }
            _ => None,
        }
    }

    /// Returns the span of the literal or constructor.
    pub(in crate::evolve::model) fn at(&self) -> Span {
        self.at
    }

    /// Returns each field a constructor pattern with a record fixes, with the span of its name
    /// and its value.
    pub(in crate::evolve::model) fn fields(&self) -> Option<&[FixedField]> {
        self.fields.as_deref()
    }
}

impl Route {
    fn new(source: u64, product: Option<u64>, carried: Vec<CarriedPath>) -> Route {
        Route {
            source,
            product,
            carried,
            fixed: Vec::new(),
            written: product,
            by_ctor: true,
            held: None,
            arm: None,
        }
    }

    pub(in crate::evolve::model) fn source(&self) -> u64 {
        self.source
    }

    pub(in crate::evolve::model) fn written(&self) -> Option<u64> {
        self.written
    }

    /// Returns the product this route alone writes out when an inverse can read it back: its arm
    /// matches a constructor and its body writes out that product, giving its fields or none.
    pub(in crate::evolve::model) fn alone(&self) -> Option<u64> {
        self.product
            .filter(|p| self.by_ctor && self.written == Some(*p))
    }

    /// Returns the value the route's pattern fixes source field `f` to.
    pub(in crate::evolve::model) fn fixed(&self, f: u64) -> Option<&Fixed> {
        self.fixed.iter().find(|x| x.0 == f).map(|x| &x.1)
    }

    /// Returns the product field the route gives source field `f` whole.
    pub(in crate::evolve::model) fn carries(&self, f: u64) -> Option<u64> {
        let whole =
            |CarriedPath { from, to }: &&CarriedPath| *from == Path::whole(f) && to.inner.is_none();
        self.carried.iter().find(whole).map(|c| c.to.field)
    }
}

/// A product field that tells the sources apart, and the value the rows of `source` give it.
#[derive(Clone, Debug)]
pub(super) struct Tag {
    pub(super) source: u64,
    pub(super) field: u64,
    pub(super) value: Term,
}

/// A field of a value constructor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InnerField {
    ctor: u64,
    field: u64,
}

/// A field, and within its value one field of a value constructor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Path {
    field: u64,
    inner: Option<InnerField>,
}

impl Path {
    fn whole(field: u64) -> Path {
        Path { field, inner: None }
    }

    fn within(field: u64, v: u64, g: u64) -> Path {
        Path {
            field,
            inner: Some(InnerField { ctor: v, field: g }),
        }
    }

    /// Returns how many names the path takes in a clause element.
    fn steps(&self) -> usize {
        if self.inner.is_some() { 3 } else { 1 }
    }

    /// Returns whether the element path whose names hold `names` starts with this path.
    fn starts(&self, names: &[&[Obj]]) -> bool {
        let holds = |k: usize, o: Obj| names.get(k).is_some_and(|n| n.contains(&o));
        holds(0, Space::Field.obj(self.field))
            && self.inner.is_none_or(|InnerField { ctor: v, field: g }| {
                holds(1, Space::Shared.obj(v)) && holds(2, Space::Field.obj(g))
            })
    }
}

impl Image {
    /// Returns the image of `op` replacing `sources` of type `t` with `products` by `routes`,
    /// named in the order of `named`, with no tags and no fields read.
    fn new(
        op: Structural,
        t: u64,
        sources: &[u64],
        products: &[u64],
        routes: Vec<Route>,
        named: &[u64],
    ) -> Image {
        Image {
            op,
            ty: t,
            sources: sources.to_vec(),
            products: products.to_vec(),
            routes,
            tags: Vec::new(),
            read: Vec::new(),
            named: named.to_vec(),
        }
    }

    /// Resolve the fields the arm of `arms` each route follows fixes through `names`, the names
    /// the check of the routing `arms` resolved.
    pub(super) fn fix(&mut self, arms: &[ast::Arm], names: &Names) {
        for r in &mut self.routes {
            if let Some(a) = r.arm.and_then(|k| arms.get(k)) {
                r.fixed = fixed_fields(a, names);
            }
        }
    }

    /// Returns the value constructor a nest wraps the rows of `source` in, with the field of it
    /// the nest gives each field of `source`, in the order of the source's fields.
    pub(super) fn wrapped(&self, source: u64) -> Option<(u64, Vec<u64>)> {
        let r = self.routes.iter().find(|r| r.source == source)?;
        let fields =
            (r.carried.iter()).filter_map(|c| c.to.inner.map(|InnerField { field: g, .. }| g));
        Some((r.held?, fields.collect()))
    }

    /// Returns how a nest or an unnest of this image takes each row, by the constructors'
    /// places in `schema`, the schema before it.
    pub(super) fn held_map(&self, schema: &Schema) -> Res<RowMap> {
        let def = super::def_in(schema, self.ty);
        let held = |r: &Route| Some((r.source, r.held?, r.product?));
        let Some(routes) = self.routes.iter().map(held).collect::<Option<Vec<_>>>() else {
            return broken("a route of a nest or an unnest without its value constructor");
        };
        match (self.op, self.sources.as_slice(), self.products.as_slice()) {
            (Structural::Nest, _, &[c]) => Ok(RowMap::Nest {
                def,
                into: cat_ctor(c),
                from: (routes.iter())
                    .map(|&(s, v, _)| (super::ctor_in(schema, s), cat_ctor(v)))
                    .collect(),
            }),
            (Structural::Unnest, &[c], _) => Ok(RowMap::Unnest {
                def,
                from: super::ctor_in(schema, c),
                products: (routes.iter())
                    .map(|&(_, v, p)| Unnested {
                        inner: cat_ctor(v),
                        product: cat_ctor(p),
                    })
                    .collect(),
            }),
            _ => broken("a row map of an image routed by match"),
        }
    }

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

    pub(in crate::evolve::model) fn routes(&self) -> &[Route] {
        &self.routes
    }

    /// Returns the sources in the order the operator names them.
    pub(in crate::evolve::model) fn named(&self) -> &[u64] {
        &self.named
    }

    /// Returns the value constructor of the nesting field holding the rows of `source`.
    pub(in crate::evolve::model) fn held(&self, source: u64) -> Option<u64> {
        self.routes.iter().find(|r| r.source == source)?.held
    }

    /// Returns the value the rows of `source` give the one product field that tells the sources
    /// apart.
    pub(in crate::evolve::model) fn tag_of(&self, source: u64) -> Option<&Term> {
        let (f, _) = self.tag()?;
        self.tags
            .iter()
            .find(|x| x.source == source && x.field == f)
            .map(|x| &x.value)
    }

    /// Returns the product fields that tell the sources apart, in the order a unique keyed by
    /// them lists them.
    pub(super) fn told(&self) -> Vec<u64> {
        let mut out = Vec::new();
        for &Tag { field: f, .. } in &self.tags {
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
            .find(|c| c.from == Path::whole(f))
            .map(|c| c.to.field)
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
                reaches.insert(Reach {
                    source: r.source,
                    product: p,
                });
                for g in model.ctors[&p].fields.iter().flatten() {
                    let entries = given
                        .entry(GivenField {
                            source: r.source,
                            product: p,
                            field: *g,
                        })
                        .or_default();
                    let into = r.carried.iter().filter(|c| c.to.field == *g);
                    if self.op == Structural::Nest {
                        entries.extend(into.map(|c| Some(c.from.field)));
                    } else {
                        let whole = into.clone().find(|c| c.to.inner.is_none());
                        entries.push(whole.map(|c| c.from.field));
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
    pub(super) fn take(&self, source: u64, product: u64, e: &Term) -> Option<&CarriedPath> {
        let names = e.path();
        self.between(source, product)
            .find(|c| c.from.starts(&names))
    }

    /// Returns whether clause element `e` starts at a field of the header.
    pub(super) fn is_header(&self, model: &Model, e: &Term) -> bool {
        let mut header = model.types[&self.ty].header.iter().flatten();
        e.path()
            .first()
            .is_some_and(|n| header.any(|&h| n.contains(&Space::Field.obj(h))))
    }

    fn between(&self, source: u64, product: u64) -> impl Iterator<Item = &CarriedPath> {
        self.routes
            .iter()
            .filter(move |r| r.source == source && r.product == Some(product))
            .flat_map(|r| &r.carried)
    }

    /// Returns whether a route from `source` to `product` gives the source field clause element
    /// `e` starts with to a field of another name.
    pub(super) fn renames(&self, model: &Model, source: u64, product: u64, e: &Term) -> bool {
        let names = e.path();
        self.between(source, product)
            .any(|CarriedPath { from, to }| {
                from.inner.is_none()
                    && from.starts(&names)
                    && model.fields[&from.field].name != model.fields[&to.field].name
            })
    }

    /// Returns the one product field that tells the sources apart and the value each source's
    /// rows give it, in source order; `None` unless one field tells them apart and each source
    /// gives it a value.
    pub(in crate::evolve::model) fn tag(&self) -> Option<(u64, Vec<&Term>)> {
        let &[f] = self.told().as_slice() else {
            return None;
        };
        let value = |s: &u64| {
            self.tags
                .iter()
                .find(|x| x.source == *s && x.field == f)
                .map(|x| &x.value)
        };
        Some((f, self.sources.iter().map(value).collect::<Option<_>>()?))
    }
}

impl Model {
    /// Returns clause element `e`, which starts with source path `from`, with `from` replaced by
    /// product path `to[0]`, its head held by the head field of each of `to` and by each field
    /// of a constructor of `kept` it held.
    pub(super) fn element(&self, e: &Term, from: &Path, to: &[&Path], kept: &[u64]) -> Term {
        let mut ids: Vec<Obj> = to.iter().map(|p| Space::Field.obj(p.field)).collect();
        let held = e.path().first().copied().unwrap_or_default();
        ids.extend(held.iter().filter(|o| {
            o.space == Space::Field
                && (self.fields.get(&o.id)).is_some_and(|f| kept.contains(&f.owner))
        }));
        let mut out = Term::names(ids, &self.fields[&to[0].field].name);
        if let Some(InnerField { ctor: v, field: g }) = to[0].inner {
            out.push(".");
            out.append(Term::name(Space::Shared.obj(v), &self.ctors[&v].name));
            out.push(".");
            out.append(Term::name(Space::Field.obj(g), &self.fields[&g].name));
        }
        out.append(e.after(from.steps()));
        out
    }

    /// Returns the image of operator `op` replacing `sources` of type `t`, named in the order of
    /// `named`, with `products`, routed by `arms`, its products told apart by `tags`.
    pub(super) fn routed_image(
        &self,
        op: Structural,
        t: u64,
        sources: &[u64],
        products: &[u64],
        named: &[u64],
        arms: &[ast::Arm],
        tags: Vec<Tag>,
    ) -> Image {
        let mut routes = Vec::new();
        let mut guarded = false;
        let product_named = |n: &str| products.iter().copied().find(|p| self.ctors[p].name == n);
        for (k, a) in arms.iter().enumerate() {
            let (from, branches) = arm_branches(a);
            guarded |= a.guard.is_some()
                || branches.len() > 1
                || branches.iter().any(|(to, _)| to.is_none());
            let written = match &a.body.kind {
                ast::ExprKind::Ctor { path, ctor, .. } => {
                    product_named(&ctor.as_ref().unwrap_or(&path.name).text)
                }
                _ => None,
            };
            let froms = sources
                .iter()
                .filter(|s| from.as_ref().is_none_or(|n| self.ctors[s].name == *n));
            for &s in froms {
                let source_field =
                    |n: &str| self.field_of(t, Some(s), n).or(self.field_of(t, None, n));
                for (to, given) in &branches {
                    let product = to.as_deref().and_then(product_named);
                    if to.is_some() && product.is_none() {
                        continue;
                    }
                    let carried = given
                        .iter()
                        .filter_map(|(g, f)| {
                            let from = source_field(f.as_deref()?)?;
                            let to = self.field_of(t, Some(product?), g)?;
                            Some(CarriedPath {
                                from: Path::whole(from),
                                to: Path::whole(to),
                            })
                        })
                        .collect();
                    let mut route = Route::new(s, product, carried);
                    route.written = written;
                    route.by_ctor = from.is_some();
                    route.arm = Some(k);
                    routes.push(route);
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
            tags,
            read,
            ..Image::new(op, t, sources, products, routes, named)
        }
    }

    /// Returns the image of a merge without routing of `sources` of type `t`, named in the order
    /// of `named`, into `c`, whose fields `mfields` gives, told apart by `tags`: each source field
    /// given whole to the field of `c` of its name. Refuse a field of a source or of `c` with no
    /// counterpart of its name and of its type once a set holding every source names `c`, as `ps`
    /// types them.
    pub(super) fn by_name_image(
        &self,
        t: u64,
        ps: &Schema,
        sources: &[u64],
        c: u64,
        named: &[u64],
        mfields: &[FieldDef],
        tags: Vec<Tag>,
    ) -> Res<Image> {
        let m = &self.ctors[&c].name;
        let discs: Vec<&str> = tags
            .iter()
            .map(|x| self.fields[&x.field].name.as_str())
            .collect();
        let def = super::def_in(ps, t);
        let td = ps.ty(def);
        let ix = |s: &u64| u64::from(super::ctor_in(ps, *s));
        let src: Vec<u64> = sources.iter().map(ix).collect();
        let merged = |k: &KeyCtors| -> BTreeSet<u64> {
            let set: Vec<u64> = match k {
                KeyCtors::Only(set) => set.iter().map(|&x| x.into()).collect(),
                _ => (0..td.ctors().len() as u64).collect(),
            };
            let out = reselected(&set, &src, &[ix(&c)], true).flatten();
            out.unwrap_or(set).into_iter().collect()
        };
        let keys = |r: &RelRef, (a, b): (&KeyCtors, &KeyCtors)| match r {
            RelRef::Declared(r) if ps.relation(*r).elem_def == def => Some(merged(a) == merged(b)),
            _ => Some(same_keys(ps, *r, a, b)),
        };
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
                    (Some(g), Some(from), Some(to)) if g.ty.alike_keyed(&f.ty, &keys) => {
                        carried.push(CarriedPath {
                            from: Path::whole(from),
                            to: Path::whole(to),
                        });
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
            routes.push(Route::new(s, Some(c), carried));
        }
        let image = Image::new(Structural::Merge, t, sources, &[c], routes, named);
        Ok(Image { tags, ..image })
    }

    /// Returns the image of a nest of `sources` of type `t`, named in the order of `named`, into
    /// `c`, whose one field holds the sum `inner`: each source's row to the value constructor of
    /// `inner` of its name, each field whole to that constructor's field of its name.
    pub(super) fn nest_image(
        &self,
        t: u64,
        sources: &[u64],
        c: u64,
        named: &[u64],
        inner: u64,
    ) -> Res<Image> {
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
                carried.push(CarriedPath {
                    from: Path::whole(f),
                    to: Path::within(field, v, g),
                });
            }
            let mut route = Route::new(s, Some(c), carried);
            route.held = Some(v);
            routes.push(route);
        }
        Ok(Image::new(
            Structural::Nest,
            t,
            sources,
            &[c],
            routes,
            named,
        ))
    }

    /// Returns the image of an unnest of `c` of type `t` into `made`, each the product of the
    /// value constructor of `inner` at its place, its fields copies of that constructor's.
    pub(super) fn unnest_image(&self, t: u64, c: u64, made: &[u64], inner: &[u64]) -> Res<Image> {
        let Some(&[field]) = self.ctors[&c].fields.as_deref() else {
            return broken("an unnested constructor without one field");
        };
        let mut routes = Vec::new();
        for (&v, &p) in inner.iter().zip(made) {
            let own = self.ctors[&p].fields.iter().flatten();
            let carried = (self.ctors[&v].fields.iter().flatten().zip(own))
                .map(|(&g, &f)| CarriedPath {
                    from: Path::within(field, v, g),
                    to: Path::whole(f),
                })
                .collect();
            let mut route = Route::new(c, Some(p), carried);
            route.held = Some(v);
            routes.push(route);
        }
        let image = Image::new(Structural::Unnest, t, &[c], made, routes, &[c]);
        Ok(Image {
            read: vec![field],
            ..image
        })
    }
}

/// Returns the one field `names` resolves the name at `at` to.
fn field_at(names: &Names, at: Span) -> Option<u64> {
    let TiedName { ids, .. } = (names.ids_within(at.range())).find(|n| n.range == at.range())?;
    match ids.iter().collect::<Vec<_>>().as_slice() {
        [
            Obj {
                space: Space::Field,
                id: f,
            },
        ] => Some(*f),
        _ => None,
    }
}

/// Returns each field of the source that the pattern of routing arm `a` fixes, by the field
/// `names` resolves it to, with the value it fixes it to.
fn fixed_fields(a: &ast::Arm, names: &Names) -> Vec<(u64, Fixed)> {
    let Some(ast::Pattern {
        kind:
            ast::PatternKind::Ctor {
                payload: Some(ast::Payload::Record(fs)),
                ..
            },
        ..
    }) = a.patterns.first()
    else {
        return Vec::new();
    };
    let fixes = |f: &ast::FieldPat| match f.usage() {
        ast::FieldUse::Fixes(v) => Some((field_at(names, f.field.span)?, Fixed::of(names, v)?)),
        _ => None,
    };
    fs.iter().filter_map(fixes).collect()
}

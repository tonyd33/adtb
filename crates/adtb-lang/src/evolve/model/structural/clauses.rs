use super::image::{CarriedPath, Image, Path};
use super::{Scoped, sel_text};
use crate::evolve::carry::Structural;
use crate::evolve::ctor::element_head;
use crate::evolve::model::indexes::{ImageIdentity, NewIndex, Part};
use crate::evolve::model::op::{Res, broken, refuse};
use crate::evolve::model::run::Built;
use crate::evolve::model::*;

/// How a structural operator rewrites the uniques and indexes of the relation variables over its
/// type.
#[derive(Default)]
pub(super) struct Rewrite {
    /// Each clause it keeps in place, in clause order.
    edits: Vec<Edit>,
    /// The positions of the clauses it removes, by relation variable.
    gone: BTreeMap<u64, BTreeSet<usize>>,
    /// The clauses it appends, by relation variable.
    added: BTreeMap<u64, Vec<NewIndex>>,
}

/// A clause kept in place, by relation variable and position, holding `elems` over `parts`, as
/// a new clause when `new`.
struct Edit {
    at: (u64, usize),
    new: bool,
    elems: Vec<Term>,
    parts: Vec<Part>,
}

/// A clause a structural operator reaches: the sources its scope reaches, whether each element
/// starts at a field of the header, and, for each pair of a source it reaches and a product, the
/// product and the source and product paths of the first route between them each element
/// starts with.
struct Reached<'i> {
    cl: Scoped,
    inside: Vec<u64>,
    header: Vec<bool>,
    taken: Vec<(u64, Vec<Taken<'i>>)>,
}

/// The source and product paths of the route that takes a clause element, `None` when none
/// does.
type Taken<'i> = Option<&'i CarriedPath>;

/// A clause over one merge source alone.
struct Alone {
    /// Its position.
    at: usize,
    source: u64,
    text: String,
    id: Option<u64>,
}

/// The clauses over one merge source alone whose images over the merged constructor are one.
struct Alike {
    relation: u64,
    kind: IndexKind,
    /// The elements as the merge maps them, printed.
    printed: Vec<String>,
    elems: Vec<Term>,
    identity: ImageIdentity,
    clauses: Vec<Alone>,
}

impl Rewrite {
    /// Returns the relation variables it appends clauses to, a split's every relation variable
    /// holding a unique or index.
    pub(super) fn appending(&self) -> Vec<u64> {
        self.added.keys().copied().collect()
    }

    /// Append `clause` to relation variable `r`. Returns its place among those appended there.
    pub(super) fn append(&mut self, r: u64, clause: NewIndex) -> usize {
        let added = self.added.entry(r).or_default();
        added.push(clause);
        added.len() - 1
    }

    fn edit(&mut self, r: u64, at: usize, new: bool, elems: Vec<Term>, parts: Vec<Part>) {
        self.edits.push(Edit {
            at: (r, at),
            new,
            elems,
            parts,
        });
    }

    fn remove(&mut self, r: u64, at: usize) {
        self.gone.entry(r).or_default().insert(at);
    }
}

impl Reached<'_> {
    /// Returns the clause's elements as the products of the pairs at `pairs` hold them, each
    /// head also held by the fields of `kept` it held; `None` when one does not hold them all.
    fn held(&self, model: &Model, pairs: &[usize], kept: &[u64]) -> Option<Vec<Term>> {
        let terms = self.cl.terms.iter().enumerate();
        terms
            .map(|(k, e)| {
                if self.header[k] {
                    return Some(e.clone());
                }
                let taken: Vec<&CarriedPath> = pairs
                    .iter()
                    .map(|&j| self.taken[j].1[k])
                    .collect::<Option<_>>()?;
                let to: Vec<&Path> = taken.iter().map(|CarriedPath { to, .. }| to).collect();
                Some(model.element(e, &taken.first()?.from, &to, kept))
            })
            .collect()
    }

    /// Returns the clause's elements as the product of the pair at `j` holds them, as printed.
    fn printed(&self, model: &Model, j: usize) -> Option<Vec<String>> {
        let held = self.held(model, &[j], &[])?;
        Some(held.iter().map(|e| e.print(model)).collect())
    }
}

impl Model {
    /// Returns how the structural operator of `image` rewrites each unique and index clause over
    /// its sources, as `built` resolves the declarations before it; `stated` when it is a split
    /// stating replacements.
    pub(super) fn clause_images(&self, built: &Built, image: &Image, stated: bool) -> Res<Rewrite> {
        let (op, sources, made) = (image.op(), image.sources(), image.products());
        let mut rw = Rewrite::default();
        let mut ones: BTreeMap<u64, Vec<(ImageIdentity, usize)>> = BTreeMap::new();
        let mut alone: Vec<Alike> = Vec::new();
        for cl in self.scoped(built, image.ty(), sources, made) {
            if op == Structural::Split {
                rw.added.entry(cl.relation).or_default();
            }
            let inside: Vec<u64> = match &cl.reached {
                None if op == Structural::Unnest => sources.to_vec(),
                None => continue,
                Some(r) => r.iter().copied().filter(|x| sources.contains(x)).collect(),
            };
            if inside.is_empty() {
                continue;
            }
            let header = cl.terms.iter().map(|e| image.is_header(self, e)).collect();
            let pairs = inside
                .iter()
                .flat_map(|&x| made.iter().map(move |&p| (x, p)));
            let taken = pairs
                .map(|(x, p)| (p, cl.terms.iter().map(|e| image.take(x, p, e)).collect()))
                .collect();
            let r = Reached {
                cl,
                inside,
                header,
                taken,
            };
            match op {
                Structural::Split => self.split_clause(image, &r, stated, &mut ones, &mut rw)?,
                Structural::Merge => self.merge_clause(image, &r, &mut alone, &mut rw)?,
                Structural::Nest | Structural::Unnest => self.nest_clause(image, &r, &mut rw)?,
            }
        }
        self.merge_alone(image, alone, &mut rw)?;
        Ok(rw)
    }

    /// Apply `rw` to the relation variables. Returns the relation variables it changes, and the
    /// position the first clause it appends to each relation variable takes.
    pub(super) fn rewrite_clauses(&mut self, rw: Rewrite) -> (Vec<u64>, BTreeMap<u64, usize>) {
        let mut rels: BTreeSet<u64> = rw.gone.keys().chain(rw.added.keys()).copied().collect();
        for e in rw.edits {
            rels.insert(e.at.0);
            let rel = self
                .relations
                .get_mut(&e.at.0)
                .expect("a relation variable");
            if e.new {
                rel.reimage(e.at.1);
            }
            rel.carry_elems(e.at.1, e.elems);
            rel.scope_to(e.at.1, e.parts);
        }
        let changed: BTreeSet<u64> = rw.gone.keys().chain(rw.added.keys()).copied().collect();
        let (mut gone, mut added) = (rw.gone, rw.added);
        let mut base = BTreeMap::new();
        for r in changed {
            let rel = self.relations.get_mut(&r).expect("a relation variable");
            rel.remove_clauses(&gone.remove(&r).unwrap_or_default());
            base.insert(r, rel.clauses.len());
            for c in added.remove(&r).unwrap_or_default() {
                rel.push_index(c);
            }
        }
        (rels.into_iter().collect(), base)
    }

    pub(super) fn part(&self, c: u64) -> Part {
        Part::held(Space::Shared.obj(c), &self.ctors[&c].name)
    }

    /// Returns the scope of clause `at` of relation variable `r` as written.
    fn scope_written(&self, r: u64, at: usize) -> String {
        let names = self.relations[&r]
            .index_at(at)
            .map(|h| h.scope_names(self))
            .unwrap_or_default();
        sel_text(&names)
    }

    /// The split's rewrite of clause `r`: over the source and other constructors it is rescoped,
    /// or removed when it names a field a product does not keep under its name and replacements
    /// are stated; over the source alone it keeps its elements as each product holds them, as
    /// one clause over the products or one over each. An image one with another appended to
    /// its relation variable, by `ones`, is recorded as that one's.
    fn split_clause(
        &self,
        image: &Image,
        r: &Reached,
        stated: bool,
        ones: &mut BTreeMap<u64, Vec<(ImageIdentity, usize)>>,
        rw: &mut Rewrite,
    ) -> Res<()> {
        let (cl, made) = (&r.cl, image.products());

        let shown = cl.shown();
        let written = self.scope_written(cl.relation, cl.at);
        if cl.reached.as_ref().is_some_and(|x| x.len() > 1) {
            let c = image.sources()[0];
            let unkept = (cl.elems.iter().zip(&cl.terms).zip(&r.header))
                .filter(|(_, h)| !**h)
                .find_map(|((f, e), _)| {
                    let head = element_head(f);
                    let keeps = |p: u64| {
                        self.field_of(image.ty(), Some(p), head).is_some()
                            && !image.renames(self, c, p, e)
                    };
                    Some((f, *made.iter().find(|&&p| !keeps(p))?))
                });
            match (unkept, &cl.rescoped) {
                (Some((f, p)), _) if !stated => {
                    let p = &self.ctors[&p].name;
                    return refuse(format!(
                        "`{shown} in {written}` names `{f}`, which `{p}` does not keep under that name"
                    ));
                }
                (Some(_), _) => rw.remove(cl.relation, cl.at),
                (None, Some(parts)) => {
                    rw.edit(cl.relation, cl.at, true, cl.terms.clone(), parts.clone());
                }
                (None, None) => {}
            }
            return Ok(());
        }
        let unkept = |k: &usize| !r.header[*k] && r.taken.iter().all(|(_, t)| t[*k].is_none());
        if let Some(k) = (0..cl.elems.len()).rev().find(unkept)
            && !stated
        {
            return refuse(format!(
                "`{shown} in {written}` names `{}`, which no new constructor keeps; state its replacements after the routing",
                cl.elems[k]
            ));
        }
        let unnamed = || {
            refuse(format!(
                "`{shown} in {written}` has no image under the split: its products do not hold its elements under one name"
            ))
        };
        let each: Vec<usize> = (0..made.len()).collect();
        let images: Vec<Option<Vec<String>>> = each.iter().map(|&j| r.printed(self, j)).collect();
        let first = images.first().and_then(Option::as_ref);
        let one = first.filter(|f| images.iter().all(|x| x.as_ref() == Some(*f)));
        if cl.rescoped.is_none() {
            let Some(elems) = one.and(r.held(self, &each, &[])) else {
                return unnamed();
            };
            let parts = cl.parts.clone().expect("a clause over a named set");
            rw.edit(cl.relation, cl.at, false, elems, parts);
            return Ok(());
        }
        rw.remove(cl.relation, cl.at);
        let apart: Vec<Vec<usize>> = match one {
            Some(_) => vec![each],
            None if stated => return Ok(()),
            None if cl.kind != IndexKind::Unique && images.iter().all(Option::is_some) => {
                each.into_iter().map(|j| vec![j]).collect()
            }
            None => return unnamed(),
        };
        for js in apart {
            let Some(elems) = r.held(self, &js, &[]) else {
                return broken("a product holds each field the routing carries to it");
            };
            let parts: Vec<Part> = js.iter().map(|&j| self.part(made[j])).collect();
            let was = cl.id.into_iter().collect::<Vec<u64>>();
            let held = ones.entry(cl.relation).or_default();
            let x = self.image_identity(cl.relation, cl.at, &elems, parts.clone());
            let found =
                (x.as_ref()).and_then(|x| held.iter().find(|(y, _)| x.is_one(y)).map(|(_, k)| *k));
            let added = rw.added.entry(cl.relation).or_default();
            match found {
                Some(k) => added[k].also_image_of(was),
                None => {
                    if let Some(x) = x {
                        held.push((x, added.len()));
                    }
                    added.push(NewIndex::new(cl.kind, elems, Some(parts), was));
                }
            }
        }
        Ok(())
    }

    /// The merge's rewrite of clause `r`: over every source it keeps its rows over the merged
    /// constructor; over one source alone it joins `alone`; over some other sources it refuses.
    fn merge_clause(
        &self,
        image: &Image,
        r: &Reached,
        alone: &mut Vec<Alike>,
        rw: &mut Rewrite,
    ) -> Res<()> {
        let (cl, sources, c) = (&r.cl, image.sources(), image.products()[0]);

        let shown = cl.shown();
        let mut fields: Option<Vec<String>> = None;
        for (j, &x) in r.inside.iter().enumerate() {
            let uncarried = |k: &usize| !r.header[*k] && r.taken[j].1[*k].is_none();
            if let Some(k) = (0..cl.elems.len()).find(uncarried) {
                return refuse(format!(
                    "`{shown}` has no image under the merge: the routing does not carry `{}.{}` whole",
                    self.ctors[&x].name, cl.elems[k]
                ));
            }
            let fs = r.printed(self, j);
            if fields
                .as_ref()
                .is_some_and(|prev| Some(prev) != fs.as_ref())
            {
                return refuse(format!(
                    "`{shown}` has no image under the merge: its constructors' fields go to different fields"
                ));
            }
            fields = fs;
        }
        let fields = fields.unwrap_or_default();
        let reached = cl.reached.as_deref().unwrap_or_default();
        let partial = || {
            refuse(format!(
                "`{shown}` ranges over some but not all of the merged constructors and has no image under the merge"
            ))
        };
        if r.inside.len() != sources.len() {
            let ([one], 1) = (r.inside.as_slice(), reached.len()) else {
                return partial();
            };
            let Some(held) = r.held(self, &[0], &[]) else {
                return broken("the merged constructor holds each field the routing carries to it");
            };
            let Some(x) = self.image_identity(cl.relation, cl.at, &held, vec![self.part(c)]) else {
                return partial();
            };
            let clause = Alone {
                at: cl.at,
                source: *one,
                text: shown,
                id: cl.id,
            };
            match alone
                .iter_mut()
                .find(|a| a.relation == cl.relation && a.identity.is_one(&x))
            {
                Some(a) => a.clauses.push(clause),
                None => alone.push(Alike {
                    relation: cl.relation,
                    kind: cl.kind,
                    printed: fields,
                    elems: held,
                    identity: x,
                    clauses: vec![clause],
                }),
            }
            return Ok(());
        }
        let kept: Vec<u64> = (reached.iter().copied())
            .filter(|x| !sources.contains(x))
            .collect();
        let Some(elems) = r.held(self, &[0], &kept) else {
            return broken("the merged constructor holds each field the routing carries to it");
        };
        match &cl.rescoped {
            None => rw.edit(
                cl.relation,
                cl.at,
                false,
                elems,
                cl.parts.clone().expect("a scoped clause"),
            ),
            Some(parts) if fields == cl.elems => {
                rw.edit(cl.relation, cl.at, true, cl.terms.clone(), parts.clone());
            }
            Some(parts) => {
                rw.remove(cl.relation, cl.at);
                let was = cl.id.into_iter().collect();
                let parts = Some(parts.clone());
                rw.append(cl.relation, NewIndex::new(cl.kind, elems, parts, was));
            }
        }
        Ok(())
    }

    /// Replace in `rw` each group of `alone`, alike clauses over one source alone, by one clause
    /// over the merged constructor keyed by the discriminator, refusing a group missing a source.
    fn merge_alone(&self, image: &Image, mut alone: Vec<Alike>, rw: &mut Rewrite) -> Res<()> {
        let (sources, c) = (image.sources(), image.products().first());
        alone.sort_by(|a, b| {
            (a.relation, a.kind, &a.printed).cmp(&(b.relation, b.kind, &b.printed))
        });
        for Alike {
            relation: r,
            kind,
            elems: held,
            clauses,
            ..
        } in alone
        {
            let each = sources
                .iter()
                .all(|s| clauses.iter().any(|Alone { source: one, .. }| one == s));
            if !each || (kind == IndexKind::Unique && image.told().is_empty()) {
                return refuse(format!(
                    "`{} in {}` ranges over some but not all of the merged constructors and has no image under the merge",
                    clauses[0].text, self.ctors[&clauses[0].source].name
                ));
            }
            let mut elems = held;
            if kind == IndexKind::Unique {
                for &f in image.told().iter().rev() {
                    if !elems.iter().any(|e| e.is_name_of(Space::Field.obj(f))) {
                        elems.insert(0, Term::name(Space::Field.obj(f), &self.fields[&f].name));
                    }
                }
            }
            for Alone { at, .. } in &clauses {
                rw.remove(r, *at);
            }
            let was = clauses.iter().filter_map(|a| a.id).collect();
            let parts = c.map(|&c| vec![self.part(c)]);
            rw.append(r, NewIndex::new(kind, elems, parts, was));
        }
        Ok(())
    }

    /// The nest's or unnest's rewrite of clause `r`: an element read through the nesting field
    /// reads the product's fields, and every other is of the header. A nest maps the elements of
    /// a clause over one nested constructor alone, keeping the scope of a named set; an unnest
    /// scopes a clause to the one product its elements read.
    fn nest_clause(&self, image: &Image, r: &Reached, rw: &mut Rewrite) -> Res<()> {
        let (cl, nest) = (&r.cl, image.op() == Structural::Nest);
        let shown = cl.shown();
        let unimaged = || {
            let op = if nest { "nest" } else { "unnest" };
            refuse(format!("`{shown}` has no image under the {op}"))
        };
        let reached = cl.reached.as_ref();
        let usable = !nest || (r.inside.len() == 1 && reached.is_some_and(|x| x.len() == 1));
        let mut target: Option<u64> = None;
        let mut elems = Vec::new();
        for (k, e) in cl.terms.iter().enumerate() {
            if r.header[k] {
                elems.push(e.clone());
                continue;
            }
            let hit = (r.taken.iter())
                .filter(|_| usable)
                .find_map(|(p, t)| Some((*p, t[k]?)));
            let Some((p, CarriedPath { from, to })) = hit else {
                return unimaged();
            };
            if target.is_some_and(|x| x != p) {
                return unimaged();
            }
            target = Some(p);
            elems.push(self.element(e, from, &[to], &[]));
        }
        let (new, parts) = match (target, &cl.rescoped) {
            (None, None) => return Ok(()),
            (None, Some(parts)) => {
                if nest && r.inside.len() != image.sources().len() {
                    return refuse(format!(
                        "`{shown}` ranges over some but not all of the nested constructors and has no image under the nest"
                    ));
                }
                (true, parts.clone())
            }
            (Some(p), _) if !nest => {
                if reached.is_some_and(|x| x.len() != 1) {
                    return unimaged();
                }
                (true, vec![self.part(p)])
            }
            (Some(_), None) => (false, cl.parts.clone().expect("a scoped clause")),
            (Some(_), Some(parts)) => (true, parts.clone()),
        };
        rw.edit(cl.relation, cl.at, new, elems, parts);
        Ok(())
    }
}

impl Scoped {
    /// Returns the clause as a refusal names it: its kind and elements.
    fn shown(&self) -> String {
        format!("{} ({})", self.kind.word(), self.elems.join(", "))
    }
}

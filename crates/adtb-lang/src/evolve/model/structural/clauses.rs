use super::image::Image;
use super::split::kind_word;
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
    /// Each clause it keeps in place, by relation variable and position, in clause order.
    edits: Vec<(u64, usize, Edit)>,
    /// The positions of the clauses it removes, by relation variable.
    gone: BTreeMap<u64, BTreeSet<usize>>,
    /// The clauses it appends, by relation variable.
    added: BTreeMap<u64, Vec<NewIndex>>,
    /// The relation variables to lift again from the build after it.
    rels: Vec<u64>,
}

/// What a structural operator does to one clause it keeps in place.
enum Edit {
    /// Hold its elements as these, keeping its scope and id.
    Elems(Vec<Term>),
    /// Scope it to these parts, as a new clause.
    Rescope(Vec<Part>),
    /// Hold its elements and scope as these, as a new clause when `new`.
    Set {
        new: bool,
        elems: Vec<Term>,
        parts: Vec<Part>,
    },
}

/// A clause over one merge source alone: its position, the source, its text and its id.
type Alone = (usize, u64, String, Option<u64>);

/// The clauses over one merge source alone whose images over the merged constructor are one:
/// their relation variable, kind, elements as the merge maps them and the image's identity, and
/// the clauses.
type Alike = (u64, IndexKind, Vec<String>, ImageIdentity, Vec<Alone>);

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

    /// Returns the relation variables to lift again from the build after it.
    pub(super) fn relations(&self) -> Vec<u64> {
        self.rels.clone()
    }

    fn edit(&mut self, (r, at): (u64, usize), edit: Edit) {
        self.edits.push((r, at, edit));
    }

    fn remove(&mut self, (r, at): (u64, usize)) {
        self.gone.entry(r).or_default().insert(at);
    }
}

impl Model {
    /// Returns how the structural operator of `image` rewrites each unique and index clause over
    /// its sources, as `built` resolves the declarations before it; `stated` when it is a split
    /// stating replacements.
    pub(super) fn clause_images(&self, built: &Built, image: &Image, stated: bool) -> Res<Rewrite> {
        match image.op() {
            Structural::Split => self.split_images(built, image, stated),
            Structural::Merge => self.merge_images(built, image),
            Structural::Nest => self.nest_images(built, image),
            Structural::Unnest => self.unnest_images(built, image),
        }
    }

    /// Apply `rw` to the relation variables. Returns the position the first clause it appends to
    /// each relation variable takes.
    pub(super) fn rewrite_clauses(&mut self, rw: Rewrite) -> BTreeMap<u64, usize> {
        for (r, at, edit) in rw.edits {
            let rel = self.relations.get_mut(&r).expect("a relation variable");
            match edit {
                Edit::Elems(elems) => rel.carry_elems(at, elems),
                Edit::Rescope(parts) => rel.rescope(at, parts),
                Edit::Set { new, elems, parts } => {
                    if new {
                        rel.reimage(at);
                    }
                    rel.carry_elems(at, elems);
                    rel.scope_to(at, parts);
                }
            }
        }
        let rels: BTreeSet<u64> = rw.gone.keys().chain(rw.added.keys()).copied().collect();
        let (mut gone, mut added) = (rw.gone, rw.added);
        let mut base = BTreeMap::new();
        for r in rels {
            let rel = self.relations.get_mut(&r).expect("a relation variable");
            rel.remove_clauses(&gone.remove(&r).unwrap_or_default());
            base.insert(r, rel.clauses.len());
            for c in added.remove(&r).unwrap_or_default() {
                rel.push_index(c);
            }
        }
        base
    }

    pub(super) fn part(&self, c: u64) -> Part {
        Part::held((Space::Shared, c), &self.ctors[&c].name)
    }

    /// Returns the scope of clause `at` of relation variable `r` as written.
    fn scope_written(&self, r: u64, at: usize) -> String {
        let names = self.relations[&r]
            .index_at(at)
            .map(|h| h.scope_names(self))
            .unwrap_or_default();
        sel_text(&names)
    }

    /// Returns the elements `elems` of a clause as each of `products` holds them, `None` for one
    /// that holds not every one.
    fn per_product(&self, image: &Image, elems: &[String]) -> Vec<Option<Vec<String>>> {
        image
            .products()
            .iter()
            .map(|&p| {
                let routes = image.to(p);
                elems.iter().map(|f| image.take(self, &routes, f)).collect()
            })
            .collect()
    }

    /// The split's rewrite: a clause over the source and other constructors is rescoped, or
    /// removed when it names a field a product does not keep under its name and replacements are
    /// stated; one over the source alone keeps its elements as each product holds them, as one
    /// clause over the products or one over each.
    fn split_images(&self, built: &Built, image: &Image, stated: bool) -> Res<Rewrite> {
        let (t, c, made) = (image.ty(), image.sources()[0], image.products());
        let is_header = |f: &str| image.is_header(self, f);
        let mut rw = Rewrite::default();
        let mut rescoped = Vec::new();
        let mut ones: BTreeMap<u64, Vec<(ImageIdentity, usize)>> = BTreeMap::new();
        for cl in self.scoped(built, t, &[c], made) {
            let at = (cl.relation, cl.at);
            rw.added.entry(cl.relation).or_default();
            let Some(reached) = &cl.reached else { continue };
            if !reached.contains(&c) {
                continue;
            }
            if reached.len() > 1 {
                if self.split_wider(image, &cl, stated, &mut rw)? {
                    rescoped.push(cl.relation);
                }
                continue;
            }
            let shown = cl.shown();
            let written = self.scope_written(cl.relation, cl.at);
            let routes = image.from(c);
            let lost = cl
                .elems
                .iter()
                .rev()
                .find(|f| !is_header(f) && image.take(self, &routes, f).is_none());
            if let Some(f) = lost
                && !stated
            {
                return refuse(format!(
                    "`{shown} in {written}` names `{f}`, which no new constructor keeps; state its replacements after the routing"
                ));
            }
            let unnamed = || {
                refuse(format!(
                    "`{shown} in {written}` has no image under the split: its products do not hold its elements under one name"
                ))
            };
            let images = self.per_product(image, &cl.elems);
            if cl.rescoped.is_none() {
                let Some(Some(first)) = images.first() else {
                    return unnamed();
                };
                if images.iter().any(|x| x.as_ref() != Some(first)) {
                    return unnamed();
                }
                let Some(elems) = self.product_elems(t, &cl.terms, first, (made, &[])) else {
                    return unnamed();
                };
                rw.edit(at, Edit::Elems(elems));
                continue;
            }
            rw.remove(at);
            let apart: Vec<(Vec<String>, Vec<u64>)> = match images.first() {
                Some(Some(fs)) if images.iter().all(|x| x.as_ref() == Some(fs)) => {
                    vec![(fs.clone(), made.to_vec())]
                }
                _ if stated => continue,
                _ if cl.kind != IndexKind::Unique && images.iter().all(Option::is_some) => images
                    .into_iter()
                    .flatten()
                    .zip(made)
                    .map(|(fs, &p)| (fs, vec![p]))
                    .collect(),
                _ => return unnamed(),
            };
            for (fs, ids) in apart {
                let held = ones.entry(cl.relation).or_default();
                self.split_apart(t, &cl, (&fs, &ids), held, &mut rw)?;
            }
        }
        rw.rels = rw.added.keys().copied().chain(rescoped).collect();
        Ok(rw)
    }

    /// Rewrite split clause `cl`, over the source and other constructors, into `rw`: rescoped, or
    /// removed when it names a field a product does not keep under its name and replacements are
    /// stated. Returns whether it rescoped it.
    fn split_wider(&self, image: &Image, cl: &Scoped, stated: bool, rw: &mut Rewrite) -> Res<bool> {
        let (c, made) = (image.sources()[0], image.products());
        let unkept = cl
            .elems
            .iter()
            .filter(|f| !image.is_header(self, f))
            .find_map(|f| {
                let head = element_head(f).0;
                let keeps = |p: u64| self.has_field(p, head) && !image.renames(self, (c, p), head);
                Some((f, *made.iter().find(|&&p| !keeps(p))?))
            });
        if let Some((f, p)) = unkept {
            if !stated {
                return refuse(format!(
                    "`{} in {}` names `{f}`, which `{}` does not keep under that name",
                    cl.shown(),
                    self.scope_written(cl.relation, cl.at),
                    self.ctors[&p].name
                ));
            }
            rw.remove((cl.relation, cl.at));
        } else if let Some(parts) = &cl.rescoped {
            rw.edit((cl.relation, cl.at), Edit::Rescope(parts.clone()));
            return Ok(true);
        }
        Ok(false)
    }

    /// Append to `rw` the image of split clause `cl` holding fields `fs` over products `ids`, or
    /// add `cl` to an image already appended that `held` shows is one with it.
    fn split_apart(
        &self,
        t: u64,
        cl: &Scoped,
        (fs, ids): (&[String], &[u64]),
        held: &mut Vec<(ImageIdentity, usize)>,
        rw: &mut Rewrite,
    ) -> Res<()> {
        let at = (cl.relation, cl.at);
        let was = cl.id.into_iter().collect::<Vec<u64>>();
        let Some(elems) = self.product_elems(t, &cl.terms, fs, (ids, &[])) else {
            return broken("a product holds each field the routing carries to it");
        };
        let parts = ids.iter().map(|&p| self.part(p)).collect::<Vec<_>>();
        let one = self.image_identity(at, &elems, parts.clone());
        let found = one
            .as_ref()
            .and_then(|x| held.iter().find(|(y, _)| x.is_one(y)).map(|(_, k)| *k));
        let added = rw.added.entry(cl.relation).or_default();
        match found {
            Some(k) => added[k].also_image_of(was),
            None => {
                if let Some(x) = one {
                    held.push((x, added.len()));
                }
                added.push(NewIndex::new(cl.kind, elems, Some(parts), was));
            }
        }
        Ok(())
    }

    /// The merge's rewrite: a clause over every source keeps its rows over the merged
    /// constructor; clauses alike over each source alone become one over it keyed by the
    /// discriminator; any other clause over some sources refuses.
    fn merge_images(&self, built: &Built, image: &Image) -> Res<Rewrite> {
        let (t, sources, c) = (image.ty(), image.sources(), image.products()[0]);
        let mut rw = Rewrite::default();
        let mut touched = BTreeSet::new();
        let mut alone: Vec<Alike> = Vec::new();
        let partial = |shown: &str| {
            refuse(format!(
                "`{shown}` ranges over some but not all of the merged constructors and has no image under the merge"
            ))
        };
        for cl in self.scoped(built, t, sources, &[c]) {
            let at = (cl.relation, cl.at);
            let Some(reached) = &cl.reached else { continue };
            let inside: Vec<u64> = reached
                .iter()
                .copied()
                .filter(|x| sources.contains(x))
                .collect();
            if inside.is_empty() {
                continue;
            }
            let shown = cl.shown();
            let fields = self.merged_fields(image, &cl.elems, &inside, &shown)?;
            if inside.len() != sources.len() {
                let ([one], 1) = (inside.as_slice(), reached.len()) else {
                    return partial(&shown);
                };
                let Some(held) = self.product_elems(t, &cl.terms, &fields, (&[c], &[])) else {
                    return broken(
                        "the merged constructor holds each field the routing carries to it",
                    );
                };
                let over = vec![self.part(c)];
                let Some(x) = self.image_identity(at, &held, over) else {
                    return partial(&shown);
                };
                let clause = (cl.at, *one, shown, cl.id);
                match alone
                    .iter_mut()
                    .find(|a| a.0 == cl.relation && a.3.is_one(&x))
                {
                    Some(a) => a.4.push(clause),
                    None => alone.push((cl.relation, cl.kind, fields, x, vec![clause])),
                }
                continue;
            }
            let kept: Vec<u64> = reached
                .iter()
                .copied()
                .filter(|x| !sources.contains(x))
                .collect();
            let Some(elems) = self.product_elems(t, &cl.terms, &fields, (&[c], &kept)) else {
                return broken("the merged constructor holds each field the routing carries to it");
            };
            touched.insert(cl.relation);
            match &cl.rescoped {
                None => rw.edit(at, Edit::Elems(elems)),
                Some(parts) if fields == cl.elems => rw.edit(at, Edit::Rescope(parts.clone())),
                Some(parts) => {
                    rw.remove(at);
                    let was = cl.id.into_iter().collect();
                    rw.append(
                        cl.relation,
                        NewIndex::new(cl.kind, elems, Some(parts.clone()), was),
                    );
                }
            }
        }
        self.merge_alone(image, alone, &mut rw, &mut touched)?;
        rw.rels = touched.into_iter().collect();
        Ok(rw)
    }

    /// Returns the fields merge clause `shown`'s elements `elems` name over the merged
    /// constructor, one list for every source in `inside`.
    fn merged_fields(
        &self,
        image: &Image,
        elems: &[String],
        inside: &[u64],
        shown: &str,
    ) -> Res<Vec<String>> {
        let mut fields: Option<Vec<String>> = None;
        for &x in inside {
            let routes = image.from(x);
            let mut fs = Vec::new();
            for f in elems {
                let Some(g) = image.take(self, &routes, f) else {
                    return refuse(format!(
                        "`{shown}` has no image under the merge: the routing does not carry `{}.{f}` whole",
                        self.ctors[&x].name
                    ));
                };
                fs.push(g);
            }
            match &fields {
                None => fields = Some(fs),
                Some(prev) if *prev == fs => {}
                Some(_) => {
                    return refuse(format!(
                        "`{shown}` has no image under the merge: its constructors' fields go to different fields"
                    ));
                }
            }
        }
        Ok(fields.unwrap_or_default())
    }

    /// Replace in `rw` each group of `alone`, alike clauses over one source alone, by one clause
    /// over the merged constructor keyed by the discriminator, refusing a group missing a source.
    fn merge_alone(
        &self,
        image: &Image,
        mut alone: Vec<Alike>,
        rw: &mut Rewrite,
        touched: &mut BTreeSet<u64>,
    ) -> Res<()> {
        let (sources, c) = (image.sources(), image.products()[0]);
        alone.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
        let told: Vec<&str> = image
            .told()
            .iter()
            .map(|f| self.fields[f].name.as_str())
            .collect();
        for (r, kind, fields, _, held) in alone {
            let each = sources
                .iter()
                .all(|s| held.iter().any(|(_, one, _, _)| one == s));
            let keyed = kind != IndexKind::Unique || !told.is_empty();
            if !each || !keyed {
                return refuse(format!(
                    "`{} in {}` ranges over some but not all of the merged constructors and has no image under the merge",
                    held[0].2, self.ctors[&held[0].1].name
                ));
            }
            let mut fs = fields;
            if kind == IndexKind::Unique {
                for f in told.iter().rev() {
                    if !fs.iter().any(|x| x == f) {
                        fs.insert(0, (*f).to_string());
                    }
                }
            }
            touched.insert(r);
            for (at, ..) in &held {
                rw.remove((r, *at));
            }
            let parts = vec![self.part(c)];
            let was = held.iter().filter_map(|(_, _, _, id)| *id).collect();
            let elems = fs.iter().map(|f| Term::text(f)).collect();
            rw.append(r, NewIndex::new(kind, elems, Some(parts), was));
        }
        Ok(())
    }

    /// The nest's rewrite: a clause over one nested constructor alone reads its fields through
    /// the nesting field; one over several reads only the header.
    fn nest_images(&self, built: &Built, image: &Image) -> Res<Rewrite> {
        let (t, sources, c) = (image.ty(), image.sources(), image.products()[0]);
        let mut rw = Rewrite::default();
        for cl in self.scoped(built, t, sources, &[c]) {
            let Some(reached) = &cl.reached else { continue };
            let inside: Vec<u64> = reached
                .iter()
                .copied()
                .filter(|x| sources.contains(x))
                .collect();
            if inside.is_empty() {
                continue;
            }
            let shown = cl.shown();
            let mut fs = Vec::new();
            let mut same = true;
            for (g, e) in cl.elems.iter().zip(&cl.terms) {
                if image.is_header(self, g) {
                    fs.push(e.clone());
                } else if let ([one], 1) = (inside.as_slice(), reached.len())
                    && let Some(nested) = image.take(self, &image.from(*one), g)
                {
                    same = false;
                    fs.push(Term::text(&nested));
                } else {
                    return refuse(format!("`{shown}` has no image under the nest"));
                }
            }
            let parts = match &cl.rescoped {
                None if same => continue,
                None => cl.parts.clone().expect("a scoped clause"),
                Some(parts) => {
                    if same && inside.len() != sources.len() {
                        return refuse(format!(
                            "`{shown}` ranges over some but not all of the nested constructors and has no image under the nest"
                        ));
                    }
                    parts.clone()
                }
            };
            let new = cl.rescoped.is_some();
            rw.edit(
                (cl.relation, cl.at),
                Edit::Set {
                    new,
                    elems: fs,
                    parts,
                },
            );
            rw.rels.push(cl.relation);
        }
        Ok(rw)
    }

    /// The unnest's rewrite: a clause reading the fields of one value constructor through the
    /// nesting field ranges over its product alone.
    fn unnest_images(&self, built: &Built, image: &Image) -> Res<Rewrite> {
        let (t, c, made) = (image.ty(), image.sources()[0], image.products());
        let mut rw = Rewrite::default();
        for cl in self.scoped(built, t, &[c], made) {
            if cl.reached.as_ref().is_some_and(|r| !r.contains(&c)) {
                continue;
            }
            let shown = cl.shown();
            let unimaged = || refuse(format!("`{shown}` has no image under the unnest"));
            let mut target: Option<u64> = None;
            let mut fs = Vec::new();
            for (g, e) in cl.elems.iter().zip(&cl.terms) {
                if image.is_header(self, g) {
                    fs.push(e.clone());
                    continue;
                }
                let hit = made
                    .iter()
                    .find_map(|&p| Some((p, image.take(self, &image.to(p), g)?)));
                let Some((p, leaf)) = hit else {
                    return unimaged();
                };
                if target.is_some_and(|x| x != p) {
                    return unimaged();
                }
                target = Some(p);
                fs.push(Term::text(&leaf));
            }
            let parts = match (target, &cl.reached) {
                (Some(p), reached) if reached.as_ref().is_none_or(|r| r.len() == 1) => {
                    vec![self.part(p)]
                }
                (Some(_), _) => return unimaged(),
                (None, None) => continue,
                (None, Some(_)) => match &cl.rescoped {
                    None => continue,
                    Some(parts) => parts.clone(),
                },
            };
            rw.edit(
                (cl.relation, cl.at),
                Edit::Set {
                    new: true,
                    elems: fs,
                    parts,
                },
            );
            rw.rels.push(cl.relation);
        }
        Ok(rw)
    }
}

impl Scoped {
    /// Returns the clause as a refusal names it: its kind and elements.
    fn shown(&self) -> String {
        format!("{} ({})", kind_word(self.kind), self.elems.join(", "))
    }
}

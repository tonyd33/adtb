use std::ops::Range;

use super::image::Image;
use super::split::Pruned;
use super::{ctor_in, def_in};
use crate::ast;
use crate::canon::catalog_id;
use crate::check::{self, Ref};
use crate::elab::FileRef;
use crate::evolve::Cx;
use crate::evolve::carry::Structural;
use crate::evolve::model::op::{Res, broken, refuse};
use crate::evolve::model::reselect::{Edit, reselected, sel_range};
use crate::evolve::model::run::{Built, Run};
use crate::evolve::model::*;
use crate::schema::{CheckDef, FieldRef, Schema};
use crate::span::{DiagKind, FileId, Span};
use crate::types::{CheckIdx, RelId};

/// The length of a check's header, and the ranges of its selection and its predicate in its text
/// without the header.
struct Written {
    h: usize,
    sel: Range<usize>,
    pred: Range<usize>,
}

impl Written {
    /// Returns the range in the text without the header of `span`, of the check's file when
    /// `ours`, when it lies in the predicate.
    fn in_pred(&self, ours: bool, span: &Span) -> Option<Range<usize>> {
        let at = (span.start as usize).checked_sub(self.h)?..span.end as usize - self.h;
        (ours && self.pred.start <= at.start && at.end <= self.pred.end).then_some(at)
    }
}

/// A read of a source field in a check's predicate: its range in the text without the header,
/// and what the carried predicate writes in its place.
type Rename = (Range<usize>, Term);

/// A read of a field in a check's predicate.
#[derive(Clone, Debug)]
struct Read {
    /// Its range in the text without the header.
    range: Range<usize>,
    /// Whether the name is also the bound value.
    pun: bool,
    field: u64,
}

/// The reads a carried predicate renames, and the match it is carried under.
type Carried = (Vec<Rename>, Option<Matched>);

/// A read of a field under a split.
#[derive(Clone, Debug)]
struct Routed {
    read: Read,
    /// The product fields the reads of source fields at its place are carried to.
    carried: Vec<u64>,
    /// The fields of other constructors read there.
    others: Vec<u64>,
}

/// A predicate under a match on field `on`: each arm's pattern and whether the check ranges over
/// its rows, the predicate parenthesised when `paren`.
struct Matched {
    on: u64,
    arms: Vec<(Term, bool)>,
    paren: bool,
}

/// A check as its declaration writes it.
struct CheckText<'a> {
    decl: &'a ast::CheckDecl,
    /// The names of its selection.
    names: &'a [ast::Ident],
    written: Written,
}

impl Model {
    /// Returns the edits that carry each check over a source of `image` to its products, as
    /// `built` resolves the declarations, judging each by the constructors it ranges over, every
    /// one when it has no selection. A split or unnest puts its products in place of the source
    /// in the selection. A merge or nest puts its product in place of the sources. A check with no
    /// selection, and one a revert restates, is left as written. A split holds each source field
    /// the predicate reads by the product fields every route carries it to whole. A merge renames
    /// each source field the predicate reads to the product field the routing carries it to whole,
    /// under a match on the discriminator when the check ranges over some of the sources. A nest
    /// leaves the predicate of a check over every constructor as written, and puts that of any
    /// other check under a match on the nesting field. Either match has `true` for the sources the
    /// check does not range over.
    ///
    /// Refuse a check a split, merge, nest or unnest has no image of.
    pub(super) fn carried_checks(
        &self,
        run: &mut Run,
        built: &Built,
        image: &Image,
    ) -> Res<Vec<Edit>> {
        let schema = built.schema();
        let (op, t, sources) = (image.op(), image.ty(), image.sources());
        let def = def_in(schema, t);
        let src_ix: Vec<u32> = sources.iter().map(|&c| ctor_in(schema, c)).collect();
        let over = Cx::relations_of(schema, def);
        let rels: Vec<RelId> = over.iter().map(|r| r.rel).collect();
        let every = (0..).take(schema.ty(def).ctors().len()).collect();
        let (mut pruned, mut refs) = (None, None);
        let mut edits = Vec::new();
        for chk in &schema.checks {
            let item = self.decls[chk.file.get() as usize].item;
            if self.restating.iter().any(|(i, _)| *i == item) || !rels.contains(&chk.relation) {
                continue;
            }
            let cs = chk.scope.named().unwrap_or(&every);
            let inside = cs.iter().filter(|c| src_ix.contains(c)).count();
            if inside == 0 {
                continue;
            }
            let (partial, kept, all) = (inside < src_ix.len(), inside < cs.len(), *cs == every);
            let unkept = match op {
                Structural::Merge if partial && kept => {
                    "; drop or rewrite it in this or an earlier migration"
                }
                Structural::Nest if kept && !all => ": it ranges over a constructor the nest keeps",
                _ => "",
            };
            if !unkept.is_empty() {
                return refuse(format!(
                    "check `{}` has no image under {}{unkept}",
                    chk.name,
                    op.the()
                ));
            }
            let refs = &*refs.get_or_insert_with(|| check::schema_refs(schema));
            for FileRef { file, to: r, .. } in refs.iter().filter(|_| op == Structural::Unnest) {
                if *file == chk.file
                    && let Some(o) = catalog_id(schema, r).filter(|o| o.space == Space::Field)
                    && sources.contains(&self.fields[&o.id].owner)
                {
                    return refuse(format!(
                        "check `{}` has no image under the unnest: it reads field `{}`",
                        chk.name, self.fields[&o.id].name
                    ));
                }
            }
            let Some(text) = self.written(built, chk) else {
                continue;
            };
            let (cd, idents, w) = (text.decl, text.names, text.written);
            let sets = |rs: &[RelId]| {
                let mut sets = rs.iter().flat_map(|&r| &schema.relation(r).sets);
                sets.any(|s| idents.iter().any(|x| s.name == x.text))
            };
            let inside: Vec<bool> = src_ix.iter().map(|c| cs.contains(c)).collect();
            let in_place = |c: u64| -> Res<Option<Term>> {
                let mut ids = Vec::new();
                for &k in cs {
                    let id = match catalog_id(schema, &Ref::Ctor(def, k)) {
                        _ if src_ix.contains(&k) => c,
                        Some(o) if o.space == Space::Shared => o.id,
                        _ => return broken("a constructor a check ranges over without an id"),
                    };
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
                Ok((!sets(&rels)).then(|| self.selection(&ids)))
            };
            let product = image.products().first().copied();
            let (selection, predicate) = match (op, product) {
                (Structural::Split | Structural::Unnest, _) => {
                    let renamed =
                        self.split_reads(run, &mut pruned, schema, image, chk, &w, refs)?;
                    (self.rescoped(image, idents, sets(&[chk.relation])), renamed)
                }
                (Structural::Merge, Some(c)) => {
                    let read = self.check_reads(run, &mut pruned, schema, refs, chk.file, t);
                    let read = read.as_ref().map_err(String::as_str);
                    let renamed = self.carried_reads(schema, image, c, chk, &w, refs, read)?;
                    let matched = (partial.then(|| self.told_apart(image, c, chk, cd, inside)))
                        .transpose()?;
                    (in_place(c)?, Some((renamed, matched)))
                }
                (Structural::Nest, Some(c)) if all => (in_place(c)?, None),
                (Structural::Nest, Some(c)) => {
                    let nested = self.nested(schema, image, c, chk, &w, refs, inside)?;
                    (Some(self.selection(&[c])), Some(nested))
                }
                (_, None) => return broken("a merge or nest without its product"),
            };
            let j = chk.file.get() as usize;
            edits.extend(selection.map(|s| Edit::new(j, w.sel.clone(), s)));
            if let Some((renamed, matched)) = predicate {
                let carried = self.carried_term(j, &w, renamed, matched.as_ref())?;
                edits.push(Edit::new(j, w.pred, carried));
            }
        }
        Ok(edits)
    }

    /// Returns the match on the field that tells the sources of the merge of `image` into `c`
    /// apart that check `chk`, declared as `cd`, carries its predicate under: an arm for each
    /// source, `inside` saying which the check ranges over, the predicate parenthesised when it
    /// holds a match.
    ///
    /// Refuse when no one field tells them apart or a source gives it no value.
    fn told_apart(
        &self,
        image: &Image,
        c: u64,
        chk: &CheckDef,
        cd: &ast::CheckDecl,
        inside: Vec<bool>,
    ) -> Res<Matched> {
        let Some((on, values)) = image.tag() else {
            return refuse(format!(
                "check `{}` has no image under the merge: no one field of `{}` tells its constructors apart",
                chk.name, self.ctors[&c].name
            ));
        };
        let mut paren = false;
        crate::visit::each_expr(&cd.predicate, &mut |x| {
            paren |= matches!(x.kind, ast::ExprKind::Match(..));
        });
        let arms = values.into_iter().cloned().zip(inside).collect();
        Ok(Matched { on, arms, paren })
    }

    /// Returns the reads that the predicate of check `chk`, written `w`, makes of the fields of the
    /// sources of the nest of `image` into `c`, each written as the variable of its name, and the
    /// match on the nesting field it is carried under: an arm for each source binding the fields
    /// of the value the source's rows are wrapped in, `inside` saying which the check ranges over.
    fn nested(
        &self,
        schema: &Schema,
        image: &Image,
        c: u64,
        chk: &CheckDef,
        w: &Written,
        refs: &[FileRef],
        inside: Vec<bool>,
    ) -> Res<Carried> {
        let Some(&[on]) = self.ctors[&c].fields.as_deref() else {
            return broken("a nesting constructor without one field");
        };
        let sources = image.sources();
        let patterns: Vec<Term> = (sources.iter())
            .map(|&s| self.row_pattern(image, s))
            .collect::<Res<_>>()?;
        let matched = Matched {
            on,
            arms: patterns.into_iter().zip(inside).collect(),
            paren: true,
        };
        let reads = self.field_reads(schema, image.ty(), chk, w, refs)?;
        let bound = (reads.into_iter())
            .filter(|r| sources.contains(&self.fields[&r.field].owner))
            .map(
                |Read {
                     range: at,
                     field: f,
                     ..
                 }| (at, Term::text(&self.fields[&f].name)),
            )
            .collect();
        Ok((bound, Some(matched)))
    }

    /// Returns each read in the predicate of check `chk`, written `w`, of a field of a source
    /// of `image` that every route carries whole, held by the fields the routes carry it to and
    /// the fields of other constructors read there, under their one name; `None` when there is
    /// none.
    ///
    /// Where `run` is new text, refuse when a route does not carry whole a source field the check
    /// reads, directly or through the functions it calls, when the products hold one under
    /// different names or under another name than a constructor beside the source in the check's
    /// scope, and when the check's reads could not be judged and some source field is not carried
    /// whole. Otherwise return `None` for each of those. Returns `None` for an unnest.
    fn split_reads(
        &self,
        run: &mut Run,
        pruned: &mut Option<Pruned>,
        schema: &Schema,
        image: &Image,
        chk: &CheckDef,
        w: &Written,
        refs: &[FileRef],
    ) -> Res<Option<Carried>> {
        if image.op() == Structural::Unnest {
            return Ok(None);
        }
        // Only text the log does not hold is refused: a stored split these rules refuse replays
        // with the check's predicate as written.
        let read = run
            .is_new_text()
            .then(|| self.check_reads(run, pruned, schema, refs, chk.file, image.ty()));
        let read = read.as_ref().map(|r| r.as_ref().map_err(String::as_str));
        let no_image = |why: String| match read {
            Some(_) => refuse(format!(
                "check `{}` has no image under the split: {why}",
                chk.name
            )),
            None => Ok(None),
        };
        let whole =
            |f: u64| -> Option<Vec<u64>> { image.routes().iter().map(|r| r.carries(f)).collect() };
        let uncarried = |f: u64| {
            let held = &self.fields[&f];
            let s = &self.ctors[&held.owner].name;
            format!("the routing does not carry `{s}.{}` whole", held.name)
        };
        let sources = image.sources();
        let mut spans: BTreeMap<(usize, usize), Routed> = BTreeMap::new();
        for read in self.field_reads(schema, image.ty(), chk, w, refs)? {
            let f = read.field;
            let source = sources.contains(&self.fields[&f].owner);
            let at = (read.range.start, read.range.end);
            let seen = spans.entry(at).or_insert(Routed {
                read,
                carried: vec![],
                others: vec![],
            });
            match (source, whole(f)) {
                (true, Some(to)) => seen.carried.extend(to),
                (true, None) => return no_image(uncarried(f)),
                (false, _) => seen.others.push(f),
            }
        }
        let def = def_in(schema, image.ty());
        let src_ix: Vec<u32> = sources.iter().map(|&c| ctor_in(schema, c)).collect();
        for (fr, _) in schema.ty(def).field_refs().filter(|_| read.is_some()) {
            if !fr.ctor().is_some_and(|c| src_ix.contains(&c)) {
                continue;
            }
            let Some(f) = schema.ids().field_id(fr).map(u64::from) else {
                return broken("a field of a split constructor without an id");
            };
            match (read, whole(f)) {
                (Some(Ok(r)), None) if r.contains(&fr) => return no_image(uncarried(f)),
                (Some(Err(why)), None) => {
                    return no_image(format!("its reads could not be judged, as {why}"));
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for routed in spans.into_values() {
            let (read, held, beside) = (routed.read, routed.carried, routed.others);
            let Some(&first) = held.first() else {
                continue;
            };
            let (read_as, name) = (&self.fields[&read.field].name, &self.fields[&first].name);
            if held.iter().any(|g| self.fields[g].name != *name) {
                return no_image(format!(
                    "its products hold its field `{read_as}` under different names"
                ));
            }
            if let Some(g) = beside.iter().find(|g| self.fields[g].name != *name) {
                let c = &self.ctors[&self.fields[g].owner].name;
                return no_image(format!(
                    "its products hold its field `{read_as}` as `{name}`, and `{c}` in its scope as `{}`",
                    self.fields[g].name
                ));
            }
            let mut to = held;
            to.extend(beside);
            to.sort_unstable();
            to.dedup();
            let held = match read.pun {
                true => Term::pun(Space::Field.obj(to[0]), read_as),
                false => Term::name(Space::Field.obj(to[0]), name),
            };
            out.push((
                read.range,
                (to[1..].iter()).fold(held, |t, &g| t.aliased(Space::Field, to[0], g)),
            ));
        }
        Ok((!out.is_empty()).then_some((out, None)))
    }

    /// Returns the selection of `idents` with the products of the split or unnest of `image` in
    /// place of its source; `None` when it names a named set, if `set`, or no source.
    fn rescoped(&self, image: &Image, idents: &[ast::Ident], set: bool) -> Option<Term> {
        let names: Vec<u64> = (idents.iter())
            .map(|x| self.ctor_named(image.ty(), &x.text))
            .collect::<Option<_>>()?;
        let out = reselected(&names, image.sources(), image.products(), false).flatten()?;
        (!set && !out.is_empty()).then(|| self.selection(&out))
    }

    /// Returns the declaration of check `chk` as `built` resolves it, the names of its selection
    /// and its text; `None` when it is not a check with a selection.
    fn written<'a>(&self, built: &'a Built, chk: &CheckDef) -> Option<CheckText<'a>> {
        let Some(ast::Decl::Check(cd)) = built.decl(chk.file) else {
            return None;
        };
        let idents = cd.on.sel.as_ref()?.idents();
        let h = format!("module {}\n", self.decls[chk.file.get() as usize].module).len();
        let (r, p) = (sel_range(built.text(chk.file), idents), cd.predicate.span);
        let w = Written {
            h,
            sel: r.start - h..r.end - h,
            pred: p.start as usize - h..p.end as usize - h,
        };
        Some(CheckText {
            decl: cd,
            names: idents,
            written: w,
        })
    }

    /// Returns each read in the predicate of check `chk`, written `w`, of a field of a
    /// constructor of type `t`.
    fn field_reads(
        &self,
        schema: &Schema,
        t: u64,
        chk: &CheckDef,
        w: &Written,
        refs: &[FileRef],
    ) -> Res<Vec<Read>> {
        let def = def_in(schema, t);
        let mut out = Vec::new();
        for FileRef { file, span, to: r } in refs {
            let Ref::Field {
                def: d,
                ctor: Some(_),
                pun,
                ..
            } = r
            else {
                continue;
            };
            let Some(at) = w.in_pred(*file == chk.file, span).filter(|_| *d == def) else {
                continue;
            };
            let Some(Obj {
                space: Space::Field,
                id: f,
            }) = catalog_id(schema, r)
            else {
                return broken("a field the checker resolved without an id");
            };
            out.push(Read {
                range: at,
                pun: *pun,
                field: f,
            });
        }
        Ok(out)
    }

    /// Returns each read in the predicate of check `chk`, written `w`, of a source field of the
    /// merge of `image`, with the field of `product` the merge carries it to whole, held by its
    /// id.
    ///
    /// Refuse when the routing does not carry whole a source field the predicate names or
    /// `read` holds, or carries the fields one name in the predicate names to fields of different
    /// names, or the predicate names a source; when `read` is why the check's reads could not be
    /// judged, refuse with it unless the routing carries every field of every source whole.
    fn carried_reads(
        &self,
        schema: &Schema,
        image: &Image,
        product: u64,
        chk: &CheckDef,
        w: &Written,
        refs: &[FileRef],
        read: Result<&BTreeSet<FieldRef>, &str>,
    ) -> Res<Vec<Rename>> {
        let refused =
            |why: String| format!("check `{}` has no image under the merge: {why}", chk.name);
        let sources = image.sources();
        let src_ix: Vec<u32> = sources.iter().map(|&c| ctor_in(schema, c)).collect();
        let carried = |f: u64| -> Res<u64> {
            let held = &self.fields[&f];
            if !sources.contains(&held.owner) {
                return Ok(f);
            }
            image.carried_to(self, f, product).map_or_else(
                || {
                    let s = &self.ctors[&held.owner].name;
                    refuse(refused(format!(
                        "the routing does not carry `{s}.{}` whole",
                        held.name
                    )))
                },
                Ok,
            )
        };
        let mut spans: BTreeMap<(usize, usize), (Read, u64)> = BTreeMap::new();
        for Read {
            range: at,
            pun,
            field: f,
        } in self.field_reads(schema, image.ty(), chk, w, refs)?
        {
            let g = carried(f)?;
            let seen = spans.entry((at.start, at.end)).or_insert((
                Read {
                    range: at,
                    pun,
                    field: f,
                },
                g,
            ));
            if self.fields[&seen.1].name != self.fields[&g].name {
                return refuse(refused(format!(
                    "its constructors' field `{}` goes to different fields",
                    self.fields[&f].name
                )));
            }
        }
        let def = def_in(schema, image.ty());
        for (fr, _) in schema.ty(def).field_refs() {
            if !fr.ctor().is_some_and(|c| src_ix.contains(&c)) {
                continue;
            }
            let Some(f) = schema.ids().field_id(fr).map(u64::from) else {
                return broken("a field of a merged constructor without an id");
            };
            match (read, carried(f)) {
                (Ok(r), Err(e)) if r.contains(&fr) => return Err(e),
                (Err(why), Err(_)) => {
                    return refuse(refused(format!("its reads could not be judged, as {why}")));
                }
                _ => {}
            }
        }
        for FileRef { file, span, to: r } in refs {
            if let (Ref::Ctor(..), Some(_)) = (r, w.in_pred(*file == chk.file, span))
                && let Some(Obj {
                    space: Space::Shared,
                    id: c,
                }) = catalog_id(schema, r)
                && sources.contains(&c)
            {
                return refuse(refused(format!(
                    "its predicate names the merged constructor `{}`",
                    self.ctors[&c].name
                )));
            }
        }
        let renamed = spans
            .into_values()
            .filter(|(Read { field: f, .. }, g)| f != g);
        Ok(renamed
            .map(
                |(
                    Read {
                        range: at,
                        pun,
                        field: f,
                    },
                    g,
                )| {
                    let to = match pun {
                        true => Term::pun(Space::Field.obj(g), &self.fields[&f].name),
                        false => Term::name(Space::Field.obj(g), &self.fields[&g].name),
                    };
                    (at, to)
                },
            )
            .collect())
    }

    /// Returns the predicate of check declaration `j`, written `w`, as the model holds it, with
    /// the text of each read of `renamed` replaced by what it gives, under `matched`.
    fn carried_term(
        &self,
        j: usize,
        w: &Written,
        mut renamed: Vec<Rename>,
        matched: Option<&Matched>,
    ) -> Res<Term> {
        let Item::Check(c) = self.decls[j].item else {
            return broken("a check the model declares as no check");
        };
        let printed = self.print_mapped(j);
        let Some(held) = printed.terms().first().filter(|r| r.start <= w.pred.start) else {
            return broken("a check whose predicate the model does not hold");
        };
        let (from, to) = (w.pred.start - held.start, w.pred.end - held.start);
        let mut body = self.denials[&c].rest.clone();
        body.replace(self, to..held.len(), Term::default())
            .and_then(|()| body.replace(self, 0..from, Term::default()))
            .or_else(broken)?;
        renamed.sort_by_key(|(at, _)| std::cmp::Reverse(at.start));
        for (at, with) in renamed {
            let at = at.start - w.pred.start..at.end - w.pred.start;
            body.replace(self, at, with).or_else(broken)?;
        }
        let Some(m) = matched else { return Ok(body) };
        let body = match m.paren {
            true => Term::concat([Term::text("("), body, Term::text(")")]),
            false => body,
        };
        let mut out = Term::text("match ");
        out.append(Term::name(Space::Field.obj(m.on), &self.fields[&m.on].name));
        for (pattern, inside) in &m.arms {
            out.push(" | ");
            out.append(pattern.clone());
            out.push(" -> ");
            out.append(match inside {
                true => body.clone(),
                false => Term::text("true"),
            });
        }
        Ok(out)
    }

    /// Returns the pattern of the value the nest of `image` wraps the rows of source `s` in,
    /// binding each of its fields by name.
    fn row_pattern(&self, image: &Image, s: u64) -> Res<Term> {
        let Some((v, fields)) = image.wrapped(s) else {
            return broken("a nested constructor without the value it is wrapped in");
        };
        let mut out = Term::name(Space::Shared.obj(v), &self.ctors[&v].name);
        for (k, g) in fields.iter().enumerate() {
            out.push(if k == 0 { " { " } else { ", " });
            out.append(Term::pun(Space::Field.obj(*g), &self.fields[g].name));
        }
        if !fields.is_empty() {
            out.push(" }");
        }
        Ok(out)
    }

    /// Returns the fields of type `t` that the check declared in `file` reads in its predicate,
    /// through the functions it calls, every field of `t` when it uses a row of `t` whole; else
    /// why its reads could not be judged in `pruned`, this model without what does not check,
    /// built under `run` when `None`.
    /// `schema` and `refs` are what this model builds and the names its declarations resolve.
    fn check_reads(
        &self,
        run: &mut Run,
        pruned: &mut Option<Pruned>,
        schema: &Schema,
        refs: &[FileRef],
        file: FileId,
        t: u64,
    ) -> Result<BTreeSet<FieldRef>, String> {
        let Pruned {
            model,
            removed,
            compiled,
        } = &*pruned.get_or_insert_with(|| self.clone().without_dependents(run));
        let unchecked = |shown: String| format!("{shown} does not check here");
        let compiled = match compiled {
            Ok(c) => c,
            Err(ds) => {
                let at = ds
                    .iter()
                    .filter(|d| d.diag.kind != DiagKind::Poisoned)
                    .map(|d| d.file.get() as usize)
                    .find(|&i| i < model.decls.len());
                return Err(unchecked(
                    at.map_or_else(|| "the schema".to_string(), |i| model.shown_decl(i)),
                ));
            }
        };
        let j = file.get() as usize;
        let Some(at) = model.decl_at(self.decls[j].item) else {
            let used = used_files(schema, refs, file);
            let gone = removed.iter().find_map(|&i| {
                let k = self.decl_at(i)?;
                used.contains(&FileId::at(k)).then(|| self.shown_decl(k))
            });
            return Err(unchecked(gone.unwrap_or_else(|| self.shown_decl(j))));
        };
        let in_pruned = FileId::at(at);
        let compiled_schema = compiled.schema();
        let Some(pred) = compiled_schema
            .checks
            .iter()
            .position(|c| c.file == in_pruned)
            .and_then(|i| compiled.program().check_predicate(CheckIdx::at(i)))
        else {
            return Err(unchecked(self.shown_decl(j)));
        };
        let read = crate::reads::of(compiled, pred)
            .map_err(|_| "judging them passes this build's limits".to_string())?;
        let def = def_in(compiled_schema, t);
        let fields = compiled_schema.ty(def).field_refs().map(|(f, _)| f);
        Ok(if read.rows().contains(&def) {
            fields.collect()
        } else {
            fields.filter(|f| read.fields().contains_key(f)).collect()
        })
    }
}

/// Returns the declaration file `from` and the files of the functions and aggregates it calls,
/// through their bodies, as `refs` resolves the names of `schema`.
fn used_files(schema: &Schema, refs: &[FileRef], from: FileId) -> BTreeSet<FileId> {
    let mut seen = BTreeSet::from([from]);
    let mut todo = vec![from];
    while let Some(f) = todo.pop() {
        for FileRef { to: r, .. } in refs.iter().filter(|a| a.file == f) {
            let next = match r {
                Ref::Function(id) => schema.function(*id).file,
                Ref::Aggregate(a) => schema.aggregates[*a as usize].file,
                _ => continue,
            };
            if seen.insert(next) {
                todo.push(next);
            }
        }
    }
    seen
}

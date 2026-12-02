use std::ops::Range;

use super::image::Image;
use super::split::Pruned;
use super::{ctor_in, def_in, sel_text};
use crate::ast;
use crate::canon::catalog_id;
use crate::check::{self, Ref};
use crate::evolve::Cx;
use crate::evolve::carry::Structural;
use crate::evolve::model::op::{Res, broken, refuse};
use crate::evolve::model::reselect::{Edit, reselected, sel_range};
use crate::evolve::model::run::{Built, Run};
use crate::evolve::model::*;
use crate::schema::{CheckDef, FieldRef, Schema};
use crate::span::{DiagKind, FileId, Span};
use crate::types::{CheckIdx, RelId};

/// A check's text without its header, the header's length, and the ranges of the selection and
/// the predicate in the text.
struct Written<'a> {
    text: &'a str,
    h: usize,
    sel: Range<usize>,
    pred: Range<usize>,
}

/// A read of a source field in a check's predicate: its range in the text without the header,
/// whether the name is also the bound value, the field read and the field it is carried to.
type Rename = (Range<usize>, bool, u64, u64);

/// A predicate under a match on field `on`: each arm's pattern and whether the check ranges over
/// its rows, the predicate parenthesised when `paren`.
struct Matched {
    on: u64,
    arms: Vec<(String, bool)>,
    paren: bool,
}

impl Model {
    /// Returns the edits that carry each check over a source of `image` to its products, as
    /// `built` resolves the declarations, judging each by the constructors it ranges over, every
    /// one when it has no selection. A split or unnest puts its products in place of the source
    /// in the selection. A merge or nest puts its product in place of the sources. A check with no
    /// selection, and one a revert restates, is left as written. A merge renames each source field
    /// the predicate reads to the product field the routing carries it to whole, under a match on
    /// the discriminator when the check ranges over some of the sources. A nest leaves the
    /// predicate of a check over every constructor as written, and puts that of any other check
    /// under a match on the nesting field. Either match has `true` for the sources the check does
    /// not range over.
    ///
    /// Refuse a check a merge or nest has no image of.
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
        let rels: Vec<RelId> = Cx::relations_of(schema, def)
            .into_iter()
            .map(|(r, _, _)| r)
            .collect();
        let every = (0..).take(schema.ty(def).ctors().len()).collect();
        let (mut pruned, mut refs) = (None, None);
        let mut edits = Vec::new();
        for chk in &schema.checks {
            let item = self.decls[chk.file.0 as usize].item;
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
                    "check `{}` has no image under the {}{unkept}",
                    chk.name,
                    op.name()
                ));
            }
            let Some((cd, idents, w)) = self.written(built, chk) else {
                continue;
            };
            let sets = |rs: &[RelId]| {
                let mut sets = rs.iter().flat_map(|&r| &schema.relation(r).sets);
                sets.any(|s| idents.iter().any(|x| s.name == x.text))
            };
            let inside: Vec<bool> = src_ix.iter().map(|c| cs.contains(c)).collect();
            let in_place = |c: u64| {
                let mut names = Vec::new();
                for &k in cs {
                    let n = match src_ix.contains(&k) {
                        true => &self.ctors[&c].name,
                        false => &schema.ty(def).ctors()[k as usize].name,
                    };
                    if !names.contains(n) {
                        names.push(n.clone());
                    }
                }
                (!sets(&rels)).then(|| Term::text(&sel_text(&names)))
            };
            let product = image.products().first().copied();
            let (selection, predicate) = match (op, product) {
                (Structural::Split | Structural::Unnest, _) => {
                    (self.rescoped(image, idents, sets(&[chk.relation])), None)
                }
                (Structural::Merge, Some(c)) => {
                    let pruned = pruned.get_or_insert_with(|| self.clone().without_dependents(run));
                    let refs = refs.get_or_insert_with(|| check::schema_refs(schema));
                    let read = self.check_reads(pruned, (schema, refs), chk.file, t);
                    let read = read.as_ref().map_err(String::as_str);
                    let renamed = self.carried_reads(schema, (image, c), (chk, &w), refs, read)?;
                    let matched = (partial.then(|| self.told_apart((image, c), (chk, cd), inside)))
                        .transpose()?;
                    (in_place(c), Some((renamed, matched)))
                }
                (Structural::Nest, Some(c)) if all => (in_place(c), None),
                (Structural::Nest, Some(c)) => {
                    let Some(&[on]) = self.ctors[&c].fields.as_deref() else {
                        return broken("a nesting constructor without one field");
                    };
                    let matched = Matched {
                        on,
                        arms: sources
                            .iter()
                            .map(|s| self.row_pattern(s))
                            .zip(inside)
                            .collect(),
                        paren: true,
                    };
                    let n = Term::text(&self.ctors[&c].name);
                    (Some(n), Some((Vec::new(), Some(matched))))
                }
                (_, None) => return broken("a merge or nest without its product"),
            };
            let j = chk.file.0 as usize;
            edits.extend(selection.map(|s| Edit::new(j, w.sel.clone(), s)));
            if let Some((renamed, matched)) = predicate {
                let text = self.carried_text(&w, &renamed, matched.as_ref());
                edits.push(Edit::new(j, w.pred, Term::text(&text)));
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
        (image, c): (&Image, u64),
        (chk, cd): (&CheckDef, &ast::CheckDecl),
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
        let arms = values.iter().map(|v| v.print(self)).zip(inside).collect();
        Ok(Matched { on, arms, paren })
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
    fn written<'a>(
        &self,
        built: &'a Built,
        chk: &CheckDef,
    ) -> Option<(&'a ast::CheckDecl, &'a [ast::Ident], Written<'a>)> {
        let Some(ast::Decl::Check(cd)) = built.decl(chk.file) else {
            return None;
        };
        let idents = cd.on.sel.as_ref()?.idents();
        let h = format!("module {}\n", self.decls[chk.file.0 as usize].module).len();
        let (r, p) = (sel_range(built.text(chk.file), idents), cd.predicate.span);
        let w = Written {
            text: &built.text(chk.file)[h..],
            h,
            sel: r.start - h..r.end - h,
            pred: p.start as usize - h..p.end as usize - h,
        };
        Some((cd, idents, w))
    }

    /// Returns each read of a source field in the predicate of check `chk`, written `w`, with
    /// the field of `product` the merge of `image` carries it to whole; each read of another field
    /// carried to itself.
    ///
    /// Refuse when the routing does not carry whole a source field the predicate names or
    /// `read` holds, or carries the fields one name in the predicate names to fields of different
    /// names, or the predicate names a source; when `read` is why the check's reads could not be
    /// judged, refuse with it unless the routing carries every field of every source whole.
    fn carried_reads(
        &self,
        schema: &Schema,
        (image, product): (&Image, u64),
        (chk, w): (&CheckDef, &Written),
        refs: &[(FileId, Span, Ref)],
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
        let def = def_in(schema, image.ty());
        let in_pred = |file: &FileId, span: &Span| {
            let at = (span.start as usize).checked_sub(w.h)?..span.end as usize - w.h;
            let within = *file == chk.file && w.pred.start <= at.start && at.end <= w.pred.end;
            within.then_some(at)
        };
        let mut spans: BTreeMap<(usize, usize), Rename> = BTreeMap::new();
        for (file, span, r) in refs {
            let Ref::Field {
                def: d,
                ctor: Some(_),
                pun,
                ..
            } = r
            else {
                continue;
            };
            let Some(at) = in_pred(file, span).filter(|_| *d == def) else {
                continue;
            };
            let Some((Space::Field, f)) = catalog_id(schema, r) else {
                return broken("a field the checker resolved without an id");
            };
            let g = carried(f)?;
            let seen = spans.entry((at.start, at.end)).or_insert((at, *pun, f, g));
            if self.fields[&seen.3].name != self.fields[&g].name {
                return refuse(refused(format!(
                    "its constructors' field `{}` goes to different fields",
                    self.fields[&f].name
                )));
            }
        }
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
        for (file, span, r) in refs {
            if let (Ref::Ctor(..), Some(_)) = (r, in_pred(file, span))
                && let Some((Space::Shared, c)) = catalog_id(schema, r)
                && sources.contains(&c)
            {
                return refuse(refused(format!(
                    "its predicate names the merged constructor `{}`",
                    self.ctors[&c].name
                )));
            }
        }
        Ok(spans.into_values().collect())
    }

    /// Returns the predicate of `w` with each read of `renamed` written as the field it is
    /// carried to, under `matched`.
    fn carried_text(&self, w: &Written, renamed: &[Rename], matched: Option<&Matched>) -> String {
        let old = &w.text[w.pred.clone()];
        let mut body = String::new();
        let mut from = 0;
        for (at, pun, f, g) in renamed {
            let (name, to) = (&self.fields[f].name, &self.fields[g].name);
            if name == to {
                continue;
            }
            body.push_str(&old[from..at.start - w.pred.start]);
            if *pun {
                body.push_str(name);
                body.push_str(": ");
            }
            body.push_str(to);
            from = at.end - w.pred.start;
        }
        body.push_str(&old[from..]);
        let Some(m) = matched else { return body };
        let body = if m.paren { format!("({body})") } else { body };
        let arms: Vec<String> = (m.arms.iter())
            .map(|(p, inside)| {
                let e = if *inside { body.as_str() } else { "true" };
                format!("{p} -> {e}")
            })
            .collect();
        format!("match {} | {}", self.fields[&m.on].name, arms.join(" | "))
    }

    /// Returns the pattern of the rows of source `s` binding each of its fields by name.
    fn row_pattern(&self, s: &u64) -> String {
        let s = &self.ctors[s];
        let fields: Vec<&str> = (s.fields.iter().flatten())
            .map(|x| self.fields[x].name.as_str())
            .collect();
        if fields.is_empty() {
            s.name.clone()
        } else {
            format!("{} {{ {} }}", s.name, fields.join(", "))
        }
    }

    /// Returns the fields of type `t` that the check declared in `file` reads in its predicate,
    /// through the functions it calls, every field of `t` when it uses a row of `t` whole; else
    /// why its reads could not be judged in `pruned`, this model without what does not check.
    /// `schema` and `refs` are what this model builds and the names its declarations resolve.
    fn check_reads(
        &self,
        (model, removed, compiled): &Pruned,
        (schema, refs): (&Schema, &[(FileId, Span, Ref)]),
        file: FileId,
        t: u64,
    ) -> Result<BTreeSet<FieldRef>, String> {
        let unchecked = |shown: String| format!("{shown} does not check here");
        let compiled = match compiled {
            Ok(c) => c,
            Err(ds) => {
                let at = ds
                    .iter()
                    .filter(|d| d.diag.kind != DiagKind::Poisoned)
                    .map(|d| d.file.0 as usize)
                    .find(|&i| i < model.decls.len());
                return Err(unchecked(
                    at.map_or_else(|| "the schema".to_string(), |i| model.shown_decl(i)),
                ));
            }
        };
        let j = file.0 as usize;
        let Some(at) = model.decl_at(self.decls[j].item) else {
            let used = used_files(schema, refs, file);
            let gone = removed.iter().find_map(|&i| {
                let k = self.decl_at(i)?;
                used.contains(&FileId(u32::try_from(k).ok()?))
                    .then(|| self.shown_decl(k))
            });
            return Err(unchecked(gone.unwrap_or_else(|| self.shown_decl(j))));
        };
        let in_pruned = FileId(u32::try_from(at).expect("fewer than 2^32 declarations"));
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
fn used_files(schema: &Schema, refs: &[(FileId, Span, Ref)], from: FileId) -> BTreeSet<FileId> {
    let mut seen = BTreeSet::from([from]);
    let mut todo = vec![from];
    while let Some(f) = todo.pop() {
        for (_, _, r) in refs.iter().filter(|(x, _, _)| *x == f) {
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

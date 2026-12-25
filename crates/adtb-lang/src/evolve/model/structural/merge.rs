use super::Restructured;
use super::image::Tag;
use super::restructure::Restructure;
use super::{SelectedCtors, ctor_in, def_in};
use crate::ast::{self, CtorSel};
use crate::evolve::carry::Structural;
use crate::evolve::model::op::{Fail, Res, broken, refuse_at};
use crate::evolve::model::reselect::Mode;
use crate::evolve::model::run::Run;
use crate::evolve::model::*;
use crate::evolve::{FieldTaken, Merged, RowMap};
use crate::ids::{CatCtorId, CatFieldId};
use crate::schema::{FieldDef, Schema, TypeDefKind};
use crate::types::Ty;

/// Returns the constructor routing arm `a` matches and the fields its body gives, when it
/// matches one constructor and writes out a constructor with its fields.
fn written_out(a: &ast::Arm) -> Option<(&str, &[(ast::Ident, ast::Expr)])> {
    let (
        Some(ast::PatternKind::Ctor { path, ctor, .. }),
        ast::ExprKind::Ctor {
            record: Some(ast::RecordExpr::Fields(given, _)),
            ..
        },
    ) = (a.patterns.first().map(|p| &p.kind), &a.body.kind)
    else {
        return None;
    };
    Some((&ctor.as_ref().unwrap_or(&path.name).text, given))
}

/// A discriminator field's name and the constructor of its sum each merged source takes.
type Discriminator = (String, Vec<CatCtorId>);

/// Returns the one field of `mfields` typed by a declared nullary sum whose constructors are
/// exactly `sources`, in `after`, with the id of the constructor of that sum named as each of
/// `sources`.
fn named_disc(
    after: &Schema,
    mfields: &[FieldDef],
    into: &ast::CtorDef,
    sources: &[String],
) -> Res<Discriminator> {
    let m = &into.name.text;
    let wanted: BTreeSet<&str> = sources.iter().map(String::as_str).collect();
    let discs: Vec<&FieldDef> = mfields
        .iter()
        .filter(|f| match &f.ty {
            Ty::Data { def: d, args, .. } if args.is_empty() => {
                let s = after.ty(*d);
                matches!(s.kind, TypeDefKind::Sum { record: false, .. })
                    && s.ctors().iter().all(|c| c.fields.is_empty())
                    && s.ctors()
                        .iter()
                        .map(|c| c.name.as_str())
                        .collect::<BTreeSet<_>>()
                        == wanted
            }
            _ => false,
        })
        .collect();
    match discs.as_slice() {
        [one] => {
            let Ty::Data { def, .. } = &one.ty else {
                return broken("a discriminator not typed by a sum");
            };
            let sum = after.ty(*def);
            let tags = sources
                .iter()
                .map(|s| {
                    sum.ctor_index(s)
                        .and_then(|k| sum.ctor_at(k))
                        .and_then(|c| after.ids().ctor_id(c))
                        .ok_or_else(|| {
                            Fail::Broken("a discriminator constructor without an id".into())
                        })
                })
                .collect::<Res<_>>()?;
            Ok((one.name.clone(), tags))
        }
        [] => refuse_at(
            into.name.span,
            format!(
                "the merged constructor `{m}` has no discriminator: a field typed by a nullary sum whose constructors are exactly {}",
                sources.join(", ")
            ),
        ),
        _ => refuse_at(
            into.name.span,
            format!("the merged constructor `{m}` has more than one discriminator field"),
        ),
    }
}

/// Refuse an arm that does not give discriminator `disc` as its own constructor name.
fn own_names(arms: &[ast::Arm], disc: &str) -> Res<()> {
    for arm in arms {
        let ok = written_out(arm).is_some_and(|(from, given)| {
            given.iter().any(|(g, e)| {
                g.text == disc
                    && matches!(&e.kind, ast::ExprKind::Ctor { path: p, ctor: None, record: None } if p.name.text == from)
            })
        });
        if !ok {
            return refuse_at(
                arm.body.span,
                format!(
                    "the routing gives the discriminator `{disc}` as each row's own constructor name"
                ),
            );
        }
    }
    Ok(())
}

impl Model {
    /// Merge constructors `sel` of `ty` into `into`. With `derived`, the values the routing's arms
    /// fix tell the merged constructors apart, and no field need be a discriminator.
    pub(in crate::evolve::model) fn merge(
        &mut self,
        run: &mut Run,
        t: u64,
        sel: &CtorSel,
        into: &ast::CtorDef,
        arms: Option<&[ast::Arm]>,
        given: &[ast::ArmClause],
        derived: bool,
    ) -> Res<Restructured> {
        let built = self.schema_now(run)?;
        let schema = built.schema();
        let SelectedCtors {
            declared: sources,
            named,
        } = self.sources(t, sel)?;
        self.fresh_ctor(t, into)?;
        let names: Vec<String> = sources.iter().map(|c| self.ctors[c].name.clone()).collect();
        let def = def_in(schema, t);
        let src_ix: Vec<u32> = sources.iter().map(|&c| ctor_in(schema, c)).collect();
        self.paths_image(t, &sources, "the merge")?;
        let c = self.new_ctor(run, t, &into.name, into.record.as_deref());
        self.reselect_products(run, t, &sources, &[c], Mode::structural("the merge", true))?;
        let (probed, mfields) = self.probed(run, t, c)?;
        let disc = named_disc(probed.schema(), &mfields, into, &names);
        let disc = match arms {
            Some(_) if derived => None,
            _ => Some(disc?),
        };
        if let (Some(a), Some((d, _))) = (arms, &disc) {
            own_names(a, d)?;
        }
        let tags = match (&disc, arms) {
            (Some((d, tags)), _) => {
                let d = self.field_of(t, Some(c), d);
                let named = sources.iter().zip(&names).zip(tags);
                named
                    .filter_map(|((&s, n), x)| {
                        Some(Tag {
                            source: s,
                            field: d?,
                            value: Term::name(Space::Shared.obj(x.raw()), n),
                        })
                    })
                    .collect()
            }
            (None, a) => self.fixed_tags(run.text(), a.unwrap_or_default(), t, &sources, c),
        };
        let image = match arms {
            Some(a) => self.routed_image(Structural::Merge, t, &sources, &[c], &named, a, tags),
            None => {
                let ps = probed.schema();
                self.by_name_image(t, ps, &sources, c, &named, &mfields, tags)?
            }
        };
        let map = match (arms, &disc) {
            (None, Some((d, tags))) => {
                let (discriminator, rows) = self.merged_rows(c, &sources, &src_ix, d, tags)?;
                Some(RowMap::Merge {
                    def,
                    into: cat_ctor(c),
                    discriminator,
                    rows,
                })
            }
            _ => None,
        };
        let r = Restructure::new(built, image, arms, given, map);
        self.apply_structural(run, r)
    }

    /// Returns the discriminator field `disc` of merged constructor `c` and how the rows of each
    /// of `sources`, at `src_ix` before the merge, become rows of `c`, the discriminator holding
    /// the tag of `tags` at the source's position.
    fn merged_rows(
        &self,
        c: u64,
        sources: &[u64],
        src_ix: &[u32],
        disc: &str,
        tags: &[CatCtorId],
    ) -> Res<(CatFieldId, Vec<Merged>)> {
        let own = |c: u64| self.ctors[&c].fields.clone().unwrap_or_default();
        let Some(&d) = own(c).iter().find(|f| self.fields[f].name == disc) else {
            return broken("a merged constructor without its discriminator");
        };
        let rows = sources
            .iter()
            .zip(src_ix)
            .zip(tags)
            .map(|((&s, &from), &tag)| {
                let fields = own(c)
                    .into_iter()
                    .filter(|&g| g != d)
                    .filter_map(|g| {
                        let name = &self.fields[&g].name;
                        let f = own(s).into_iter().find(|f| self.fields[f].name == *name)?;
                        Some(FieldTaken {
                            field: cat_field(g),
                            from: cat_field(f),
                        })
                    })
                    .collect();
                Merged::new(from, tag, fields)
            })
            .collect();
        Ok((cat_field(d), rows))
    }

    /// Returns the values the arms of a derived merge, in `text`, give fields of `c` without
    /// reading the row, for the rows of each of `sources` of type `t` they match.
    fn fixed_tags(
        &self,
        text: &str,
        arms: &[ast::Arm],
        t: u64,
        sources: &[u64],
        c: u64,
    ) -> Vec<Tag> {
        let mut out = Vec::new();
        for (from, given) in arms.iter().filter_map(written_out) {
            let Some(&s) = sources.iter().find(|s| self.ctors[s].name == from) else {
                continue;
            };
            for (g, e) in given {
                if matches!(e.kind, ast::ExprKind::Field(..) | ast::ExprKind::Name(_)) {
                    continue;
                }
                if let Some(f) = self.field_of(t, Some(c), &g.text) {
                    out.push(Tag {
                        source: s,
                        field: f,
                        value: Term::text(&text[e.span.range()]),
                    });
                }
            }
        }
        out
    }
}

use super::image::Tag;
use super::{ctor_in, def_in};
use crate::ast::{self, CtorSel};
use crate::evolve::carry::Structural;
use crate::evolve::model::field::Applied;
use crate::evolve::model::op::{Fail, Res, broken, refuse, refuse_at};
use crate::evolve::model::reselect::Mode;
use crate::evolve::model::run::{Late, Run};
use crate::evolve::model::*;
use crate::evolve::{Clause, Merged, Resolved, RowMap};
use crate::ids::{CatCtorId, CatFieldId};
use crate::schema::{FieldDef, Schema, TypeDefKind};
use crate::span::FileId;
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
    #[expect(clippy::too_many_lines, reason = "split it below the threshold")]
    #[expect(clippy::too_many_arguments, reason = "group its arguments")]
    pub(in crate::evolve::model) fn merge(
        &mut self,
        run: &mut Run,
        (t, sel): (u64, &CtorSel),
        into: &ast::CtorDef,
        arms: Option<&[ast::Arm]>,
        given: &[ast::ArmClause],
        derived: bool,
    ) -> Res<Applied> {
        let built = self.schema_now(run)?;
        let schema = built.schema();
        let sources = self.sources(t, sel)?;
        self.fresh_ctor(t, into)?;
        let m = into.name.text.clone();
        let names: Vec<String> = sources.iter().map(|c| self.ctors[c].name.clone()).collect();
        let def = def_in(schema, t);
        let src_ix: Vec<u32> = sources.iter().map(|&c| ctor_in(schema, c)).collect();
        self.paths_image(t, &sources, "the merge")?;
        let (mfields, disc) = self.merged_shape(run, t, into, &names)?;
        let disc = match arms {
            Some(_) if derived => None,
            _ => Some(disc?),
        };
        if let (Some(a), Some((d, _))) = (arms, &disc) {
            own_names(a, d)?;
        }
        let c = self.new_ctor(run, t, &m, into.record.as_deref());
        let tags = match (&disc, arms) {
            (Some((d, tags)), _) => {
                let d = self.field_of(t, Some(c), d);
                let named = sources.iter().zip(&names).zip(tags);
                named
                    .filter_map(|((&s, n), x)| {
                        Some((s, d?, Term::name((Space::Shared, x.raw()), n)))
                    })
                    .collect()
            }
            (None, a) => self.fixed_tags(run.text(), a.unwrap_or_default(), t, (&sources, c)),
        };
        let named: Vec<u64> = (sel.idents().iter())
            .filter_map(|x| self.ctor_named(t, &x.text))
            .collect();
        let image = match arms {
            Some(a) => self.routed_image((Structural::Merge, t), (&sources, &[c]), &named, a, tags),
            None => {
                let td = schema.ty(def);
                self.by_name_image((t, td), (&sources, c), &named, &mfields, tags)?
            }
        };
        let stages = self.restated(&built, t, &sources, true)?;
        self.defaults_image(&built, &image, "the merge")?;
        let merged = match (arms, &disc) {
            (None, Some((d, tags))) => Some(self.merged_rows(c, &sources, &src_ix, d, tags)?),
            _ => None,
        };
        let plan = self.carry_plan(run, &built, Structural::Merge, t, (&sources, &[c]));
        let mut edits = self.carried_checks(run, &built, &image)?;
        edits.extend(self.reselect_rows(&built, t, (&sources, &[c]), "the merge", true)?);
        let rewrite = self.clause_images(&built, &image, false)?;
        let (arm_edits, written) = self.arm_writes(run, &built, t, (&sources, &sources), given)?;
        edits.extend(arm_edits);
        edits.extend(self.reselect(
            &built,
            t,
            &sources,
            &[c],
            Mode::structural("the merge", true),
        )?);
        let routing = match arms {
            Some(a) => Some(self.routing(run, &built, (t, &sources, &[c]), (a, given), true)?),
            None => None,
        };
        let members: Vec<Clause> = named.iter().map(|&ctor| Clause::Member { ctor }).collect();
        let before = self.clone();
        self.edit_decls(edits)?;
        let (rels, _) = self.rewrite_clauses(rewrite);
        self.replace_ctors(t, &sources, &[c]);
        self.rebind(&before);
        self.indexes_hold(&before)?;
        self.restate(&[c], &stages);
        let file = FileId(self.decl_at(Item::Type(t)).expect("the type") as u32);
        let mut clauses = members;
        let after = self.rebuilt(run, t, &rels)?;
        clauses.extend(self.arm_clauses(run, after.as_ref().map_err(Vec::as_slice), written)?);
        let after = after.ok();
        let record = into.record.is_some();
        let decl = match &after {
            Some(after) => self.ctor_canonical(after, run, file, c, record)?,
            None => run.late(Late::Ctor { ctor: c, record }),
        };
        self.settle_ids(run);
        self.carry_grants(plan, &image, &[]);
        self.restructured = Some(Arc::new(image));
        let map = merged.map(|(discriminator, rows)| RowMap::Merge {
            def,
            into: cat_ctor(c),
            discriminator,
            rows,
        });
        let (routing_text, map) = match routing {
            Some(r) => (
                Some(r.text),
                RowMap::Route {
                    def,
                    from: src_ix,
                    routing: r.rows,
                },
            ),
            None => (None, map.expect("a merge without routing")),
        };
        Ok((
            Resolved::Merge {
                ctor: c,
                decl,
                routing: routing_text,
            },
            clauses,
            Ok(vec![map]),
        ))
    }

    /// Returns the fields merged constructor `into` of type `t` declares, merging constructors
    /// `names`, and its discriminator.
    fn merged_shape(
        &self,
        run: &mut Run,
        t: u64,
        into: &ast::CtorDef,
        names: &[String],
    ) -> Res<(Vec<FieldDef>, Res<Discriminator>)> {
        let mut probe = self.clone();
        let pc = probe.new_ctor(run, t, &into.name.text, into.record.as_deref());
        if let TypeBody::Ctors(cs) = &mut probe.types.get_mut(&t).expect("the type").body {
            cs.push(pc);
        }
        let probed = match probe.built(&[], &run.ahead(&probe)) {
            Ok((b, _)) => b,
            Err(ds) => return refuse(ds[0].diag.message.clone()),
        };
        let ps = probed.schema();
        let mfields: Vec<FieldDef> = ps.ty(def_in(ps, t)).ctors()[ctor_in(ps, pc) as usize]
            .fields
            .clone();
        let disc = named_disc(ps, &mfields, into, names);
        Ok((mfields, disc))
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
                        Some((cat_field(g), cat_field(f)))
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
        (sources, c): (&[u64], u64),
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
                    out.push((s, f, Term::text(&text[e.span.range()])));
                }
            }
        }
        out
    }
}

use super::Restructured;
use super::clauses::Rewrite;
use super::split::{Stated, replacements};
use super::{Image, Routing, Stages, ctor_in, def_in};
use crate::ast::{self, SplitClause};
use crate::evolve::carry::{Plan, Structural};
use crate::evolve::ctor::deciding;
use crate::evolve::model::arms::ArmM;
use crate::evolve::model::op::{Res, broken};
use crate::evolve::model::reselect::{Edit, Mode};
use crate::evolve::model::run::{Built, Late, Run};
use crate::evolve::model::*;
use crate::evolve::{Clause, Resolved, RowMap};
use crate::span::FileId;

/// A structural operator's image, with what the operator states beside it.
pub(super) struct Restructure<'a> {
    /// The declarations before the operator.
    built: Built,
    image: Image,
    /// The routing's arms, of a split and of a merge with `by`.
    routing: Option<&'a [ast::Arm]>,
    /// The `arm` clauses written into the matches over the sources.
    arms: Vec<ast::ArmClause>,
    /// A split's clauses as written.
    given: &'a [SplitClause],
    /// The uniques and indexes a split's clauses state.
    stated: Vec<Stated>,
    /// The row map of a merge without routing.
    map: Option<RowMap>,
}

impl<'a> Restructure<'a> {
    /// Returns the restructure of `image`, routed by `routing` when given, writing `arms`.
    pub(super) fn new(
        built: Built,
        image: Image,
        (routing, arms): (Option<&'a [ast::Arm]>, &[ast::ArmClause]),
        map: Option<RowMap>,
    ) -> Restructure<'a> {
        Restructure {
            built,
            image,
            routing,
            arms: arms.to_vec(),
            given: &[],
            stated: Vec::new(),
            map,
        }
    }

    /// Returns the restructure of a split's `image`, routed by `routing`, with the clauses
    /// `given` written in `run`.
    pub(super) fn split(
        run: &mut Run,
        built: Built,
        image: Image,
        routing: &'a [ast::Arm],
        given: &'a [SplitClause],
    ) -> Restructure<'a> {
        let (stated, arms) = replacements(run, given);
        let r = Restructure::new(built, image, (Some(routing), &arms), None);
        Restructure { given, stated, ..r }
    }
}

/// The edits of a structural operator: of the declarations, of the uniques and indexes, the
/// arms it writes, and the relation variable its stated clauses go to with their places there.
type Edits = (Vec<Edit>, Rewrite, Vec<ArmM>, (Option<u64>, Vec<usize>));

impl Model {
    /// Apply the structural operator of `r`: carry its sources' defaults, checks, uniques,
    /// indexes, selections, arms and grants to its products, and put the products in place of
    /// the sources.
    pub(super) fn apply_structural(&mut self, run: &mut Run, r: Restructure) -> Res<Restructured> {
        let (image, built) = (&r.image, &r.built);
        let (op, t) = (image.op(), image.ty());
        let (sources, products) = (image.sources(), image.products());
        let whole = matches!(op, Structural::Merge | Structural::Nest);
        let stages = self.restated(built, t, sources, whole)?;
        self.defaults_image(built, image, op.the())?;
        let mode = Mode::structural(op.the(), whole);
        if op == Structural::Split {
            self.reselect_products(run, t, sources, products, mode)?;
        }
        let plan = self.carry_plan(run, built, op, t, (sources, products));
        let mut edits = self.carried_checks(run, built, image)?;
        let mut rows = Some(self.reselect_rows(built, t, (sources, products), op.the(), whole));
        if matches!(op, Structural::Split | Structural::Merge)
            && let Some(rows) = rows.take()
        {
            edits.extend(rows?);
        }
        let mut rewrite = self.clause_images(built, image, !r.stated.is_empty())?;
        let replaced = self.stated_clauses(built, (t, products), &r.stated, &mut rewrite)?;
        let (arm_edits, written) = self.arm_writes(run, built, t, (sources, sources), &r.arms)?;
        edits.extend(arm_edits);
        if let Some(rows) = rows {
            edits.extend(rows?);
        }
        edits.extend(self.reselect(built, t, sources, products, mode)?);
        let routing = match r.routing {
            Some(a) => {
                Some(self.routing(run, built, (t, sources, products), (a, &r.arms), whole)?)
            }
            None => None,
        };
        let decided = match (&routing, op, sources) {
            (Some(routing), Structural::Split, &[c]) => decided(self, (t, c), routing),
            _ => Vec::new(),
        };
        let carried = (stages, plan, routing, decided);
        self.commit(run, r, (edits, rewrite, written, replaced), carried)
    }

    /// Apply `edits` of the structural operator of `r`, put its products in place of its sources
    /// with the write states `stages`, and carry the grants across it by `plan` with the source
    /// fields `decided` its routing decides by.
    /// Returns its resolved form, its clauses, its row map and its image.
    fn commit(
        &mut self,
        run: &mut Run,
        r: Restructure,
        (edits, rewrite, written, (first, replaced_at)): Edits,
        (stages, plan, routing, decided): (Stages, Plan, Option<Routing>, Vec<u64>),
    ) -> Res<Restructured> {
        let mut image = r.image;
        if let (Some(arms), Some(x)) = (r.routing, &routing) {
            image.fix(arms, &x.names);
        }
        let (op, t) = (image.op(), image.ty());
        let (sources, products) = (image.sources(), image.products());
        let Some(&source) = sources.first() else {
            return broken("a structural operator without a source");
        };
        let ends = products.first().zip(products.last());
        let record = ends
            .and_then(|e| self.ctors.get(e.1))
            .is_some_and(|c| c.fields.is_some());
        let before = self.clone();
        self.edit_decls(edits)?;
        let (rels, base) = self.rewrite_clauses(rewrite);
        let replaced_at: Vec<usize> = first
            .and_then(|r| base.get(&r))
            .map(|b| replaced_at.iter().map(|k| b + k).collect())
            .unwrap_or_default();
        if op == Structural::Split {
            self.identify();
        }
        self.replace_ctors(t, sources, products);
        self.rebind(&before);
        self.indexes_hold(&before)?;
        self.restate(products, &stages);
        let after = self.rebuilt(run, t, &rels)?;
        let armed = self.arm_clauses(run, after.as_ref().map_err(Vec::as_slice), written)?;
        let after = after.ok();
        if after.is_none() && !replaced_at.is_empty() {
            run.late(Late::Unresolved);
        }
        let file = FileId(self.decl_at(Item::Type(t)).expect("the type") as u32);
        let text = routing.as_ref().map(|x| x.text.clone());
        let resolved = match (op, ends, text) {
            (Structural::Unnest, ..) => Resolved::Unnest { ctor: source },
            (Structural::Split, Some((&first, &last)), Some(routing)) => {
                let decl = match &after {
                    Some(after) => (self.ctors_written(after, file, (first, last), record)?)
                        .unwrap_or_else(|| run.late(Late::Unresolved)),
                    None => run.late(Late::Ctors {
                        first,
                        last,
                        record,
                    }),
                };
                Resolved::Split {
                    ctor: source,
                    decl,
                    routing,
                }
            }
            (Structural::Merge | Structural::Nest, Some((&ctor, _)), routing) => {
                let decl = match &after {
                    Some(after) => self.ctor_canonical(after, run, file, ctor, record)?,
                    None => run.late(Late::Ctor { ctor, record }),
                };
                match op {
                    Structural::Merge => Resolved::Merge {
                        ctor,
                        decl,
                        routing,
                    },
                    _ => Resolved::Nest { ctor, decl },
                }
            }
            _ => return broken("a structural operator's resolved form it does not state"),
        };
        let clauses = match (op, &after) {
            (Structural::Split, Some(after)) => {
                self.split_resolved(run, after, armed, r.given, (first, replaced_at))?
            }
            (Structural::Merge | Structural::Nest, _) => (image.named().iter())
                .map(|&ctor| Clause::Member { ctor })
                .chain(armed)
                .collect(),
            _ => armed,
        };
        self.settle_ids(run);
        self.carry_grants(plan, &image, &decided);
        let schema = r.built.schema();
        let map = match (routing, r.map) {
            (Some(x), None) => RowMap::Route {
                def: def_in(schema, t),
                from: sources.iter().map(|&c| ctor_in(schema, c)).collect(),
                routing: x.rows,
            },
            (None, Some(map)) => map,
            (None, None) => image.held_map(schema)?,
            _ => return broken("a structural operator with two row maps"),
        };
        Ok(((resolved, clauses, Ok(vec![map])), image))
    }
}

/// Returns the fields of source `c` of type `t` in `before` that `routing` decides by.
fn decided(before: &Model, (t, c): (u64, u64), routing: &Routing) -> Vec<u64> {
    let schema = &routing.rows.schema;
    let from = [ctor_in(schema, c)];
    let field = |n: &String| (before.field_of(t, None, n)).or(before.field_of(t, Some(c), n));
    (deciding(schema, def_in(schema, t), &from, &routing.reads).iter())
        .filter_map(field)
        .collect()
}

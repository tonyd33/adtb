use super::Restructured;
use super::clauses::Rewrite;
use super::split::{Stated, replacements};
use super::{Image, Routing, Stages, ctor_in, def_in, sel_text};
use crate::ast::{self, SplitClause};
use crate::evolve::carry::{Plan, Structural};
use crate::evolve::ctor::deciding;
use crate::evolve::model::arms::ArmM;
use crate::evolve::model::field::Applied;
use crate::evolve::model::op::{Res, broken, refuse};
use crate::evolve::model::reselect::{Edit, Mode};
use crate::evolve::model::run::{Built, Late, Run};
use crate::evolve::model::*;
use crate::evolve::{Clause, Resolved, ResolvedCtor, RowMap};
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
        routing: Option<&'a [ast::Arm]>,
        arms: &[ast::ArmClause],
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
        let r = Restructure::new(built, image, Some(routing), &arms, None);
        Restructure { given, stated, ..r }
    }

    pub(super) fn built(&self) -> &Built {
        &self.built
    }

    pub(super) fn image(&self) -> &Image {
        &self.image
    }

    pub(super) fn arms(&self) -> &[ast::ArmClause] {
        &self.arms
    }
}

/// The edits of a structural operator.
struct Edits {
    decls: Vec<Edit>,
    clauses: Rewrite,
    /// The arms it writes.
    written: Vec<ArmM>,
    /// The relation variable its stated clauses go to.
    first: Option<u64>,
    /// The places of its stated clauses there.
    replaced_at: Vec<usize>,
}

/// What a structural operator carries from its sources to its products.
struct Carried {
    /// The write states.
    stages: Stages,
    /// How the grants go across.
    plan: Plan,
    routing: Option<Routing>,
    /// The source fields the routing decides by.
    decided: Vec<u64>,
}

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
        let plan = self.carry_plan(run, built, op, t, sources, products);
        let mut edits = self.carried_checks(run, built, image)?;
        let mut rows = Some(self.reselect_rows(built, t, sources, products, op.the(), whole));
        if matches!(op, Structural::Split | Structural::Merge)
            && let Some(rows) = rows.take()
        {
            edits.extend(rows?);
        }
        let mut rewrite = self.clause_images(built, image, !r.stated.is_empty())?;
        let (first, replaced_at) =
            self.stated_clauses(built, t, products, &r.stated, &mut rewrite)?;
        if self.replaying.is_none() {
            self.stated_refused(&r, first)?;
        }
        let (arm_edits, written) = self.arm_writes(run, built, t, sources, sources, &r.arms)?;
        edits.extend(arm_edits);
        if let Some(rows) = rows {
            edits.extend(rows?);
        }
        edits.extend(self.reselect(built, t, sources, products, mode)?);
        let routing = match r.routing {
            Some(a) => Some(self.routing(run, &r, a, whole)?),
            None => None,
        };
        let decided = match (&routing, op, sources) {
            (Some(routing), Structural::Split, &[c]) => decided(self, t, c, routing),
            _ => Vec::new(),
        };
        let edits = Edits {
            decls: edits,
            clauses: rewrite,
            written,
            first,
            replaced_at,
        };
        let carried = Carried {
            stages,
            plan,
            routing,
            decided,
        };
        self.commit(run, r, edits, carried)
    }

    /// Refuse a unique or index the split of `r` states whose scope names the constructor split, or
    /// that replaces none, `first` the relation variable the stated clauses go to.
    fn stated_refused(&self, r: &Restructure, first: Option<u64>) -> Res<()> {
        let sources = r.image.sources();
        for x in &r.stated {
            let names: Vec<&str> = x.scope.iter().map(|n| n.text.as_str()).collect();
            let why = if sources
                .iter()
                .any(|c| names.contains(&self.ctors[c].name.as_str()))
            {
                "names the constructor the split replaces"
            } else if first.is_none() {
                "replaces nothing: no relation variable over the type holds a unique or index; add it by an operator of its own"
            } else {
                continue;
            };
            let (kind, elems) = (x.kind.word(), x.elems.print(self));
            return refuse(format!("`{kind} ({elems}) in {}` {why}", sel_text(&names)));
        }
        Ok(())
    }

    /// Apply `edits` of the structural operator of `r`, put its products in place of its sources
    /// and carry what `carried` holds across it.
    /// Returns its resolved form, its clauses, its row map and its image.
    fn commit(
        &mut self,
        run: &mut Run,
        r: Restructure,
        edits: Edits,
        carried: Carried,
    ) -> Res<Restructured> {
        let routing = carried.routing;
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
        self.edit_decls(edits.decls)?;
        let (rels, base) = self.rewrite_clauses(edits.clauses);
        let replaced_at: Vec<usize> = edits
            .first
            .and_then(|r| base.get(&r))
            .map(|b| edits.replaced_at.iter().map(|k| b + k).collect())
            .unwrap_or_default();
        if op == Structural::Split {
            self.identify();
        }
        self.replace_ctors(t, sources, products);
        self.rebind(&before);
        self.indexes_hold(&before)?;
        self.restate(products, &carried.stages);
        let after = self.rebuilt(run, t, &rels)?;
        let armed = self.arm_clauses(run, after.as_ref().map_err(Vec::as_slice), edits.written)?;
        let after = after.ok();
        let file = FileId::at(self.decl_at(Item::Type(t)).expect("the type"));
        let text = routing.as_ref().map(|x| x.text.clone());
        let resolved = match (op, ends, text) {
            (Structural::Unnest, ..) => Resolved::Ctor(ResolvedCtor::Unnest { ctor: source }),
            (Structural::Split, Some((&first, &last)), Some(routing)) => {
                let decl = match &after {
                    Some(after) => (self.ctors_written(after, file, first, last, record)?)
                        .unwrap_or_else(|| run.late(Late::Unresolved)),
                    None => run.late(Late::Ctors {
                        first,
                        last,
                        record,
                    }),
                };
                Resolved::Ctor(ResolvedCtor::Split {
                    ctor: source,
                    decl,
                    routing,
                })
            }
            (Structural::Merge | Structural::Nest, Some((&ctor, _)), routing) => {
                let decl = match &after {
                    Some(after) => self.ctor_canonical(after, run, file, ctor, record)?,
                    None => run.late(Late::Ctor { ctor, record }),
                };
                match op {
                    Structural::Merge => Resolved::Ctor(ResolvedCtor::Merge {
                        ctor,
                        decl,
                        routing,
                    }),
                    _ => Resolved::Ctor(ResolvedCtor::Nest { ctor, decl }),
                }
            }
            _ => return broken("a structural operator's resolved form it does not state"),
        };
        let clauses = match op {
            Structural::Split => {
                let after = after.as_ref();
                self.split_resolved(run, after, armed, r.given, edits.first, replaced_at)?
            }
            Structural::Merge | Structural::Nest => (image.named().iter())
                .map(|&ctor| Clause::Member { ctor })
                .chain(armed)
                .collect(),
            Structural::Unnest => armed,
        };
        self.settle_ids(run);
        let told = if run.inverts() {
            Vec::new()
        } else {
            image.told()
        };
        self.carry_grants(carried.plan, &image, &carried.decided, &told);
        let schema = r.built.schema();
        let map = match (routing, r.map) {
            (Some(x), None) => RowMap::Route {
                def: def_in(schema, t),
                from: sources.iter().map(|&c| ctor_in(schema, c)).collect(),
                routing: Arc::new(x.rows),
            },
            (None, Some(map)) => map,
            (None, None) => image.held_map(schema)?,
            _ => return broken("a structural operator with two row maps"),
        };
        let applied = Applied {
            resolved,
            clauses,
            maps: Ok(vec![map]),
        };
        Ok((applied, image))
    }
}

/// Returns the fields of source `c` of type `t` in `before` that `routing` decides by.
fn decided(before: &Model, t: u64, c: u64, routing: &Routing) -> Vec<u64> {
    let schema = &routing.rows.schema;
    let from = [ctor_in(schema, c)];
    let field = |n: &String| (before.field_of(t, None, n)).or(before.field_of(t, Some(c), n));
    (deciding(schema, def_in(schema, t), &from, &routing.reads).iter())
        .filter_map(field)
        .collect()
}

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use adtb_lang::ast::{MigrationFile, Operator};
use adtb_lang::evolve::{self, OpSteps, RowMap, Step};
use adtb_lang::ids::{CatCtorId, CatIndexId};
use adtb_lang::schema::Schema;
use adtb_lang::textual::key_names;
use adtb_lang::translate::operator_text;

use crate::key::Value;

use super::ids::{CatRelId, ctor_id, type_ctor_id};
use super::{Broken, Data, Error, ctor_count, ctor_index, ctor_relations, relation};
use crate::exec;

/// Returns the schema `step` of operator `op` leaves, `text` the migration's text, or `None`
/// when that schema does not build and the step moves no rows; refuses the migration, naming the
/// operator, when it does not build and the step moves rows.
///
/// A step whose schema does not build and moves no rows folds into the next step that builds.
pub(super) fn built(step: &Step, op: &Operator, text: &str) -> Result<Option<Schema>, Error> {
    match step.after.schema() {
        Ok(schema) => Ok(Some(schema)),
        Err(_) if step.maps.is_empty() => Ok(None),
        Err(ds) => {
            let shown = operator_text(text, op);
            Err(Error::Refused(
                ds.into_iter()
                    .map(|d| {
                        format!(
                            "`{shown}` moves rows into a schema that does not build: {}",
                            d.diag.message
                        )
                    })
                    .collect(),
            ))
        }
    }
}

/// Each operator of a migration in order with its steps, each step with the schema [`built`]
/// returns for it, a step it folds left out, and the step of an operator that only adds left out
/// before another that only adds: it moves no row, and the next holds what it adds.
pub(super) struct Stepped<'a> {
    ops: Vec<Op<'a>>,
}

struct Op<'a> {
    op: &'a Operator,
    steps: Vec<(&'a Step, Schema)>,
    /// The step left out for the next, with its schema once asked for.
    folded: Option<(&'a Step, OnceCell<Option<Schema>>)>,
}

impl Op<'_> {
    /// Returns the schema after the operator, `None` when it takes no step that builds.
    fn after(&self) -> Option<&Schema> {
        let folded = || {
            let (step, schema) = self.folded.as_ref()?;
            schema.get_or_init(|| step.after.schema().ok()).as_ref()
        };
        self.steps.last().map(|(_, s)| s).or_else(folded)
    }
}

impl<'a> Stepped<'a> {
    /// Returns each operator in order with its steps.
    pub(super) fn ops(&self) -> impl Iterator<Item = (&'a Operator, &[(&'a Step, Schema)])> + '_ {
        self.ops.iter().map(|o| (o.op, o.steps.as_slice()))
    }

    /// Returns the position of the operator the next step of operator `k` holds that `adds` is
    /// true of, given each step left out before it with its operator; `k` when there is none.
    pub(super) fn adding(&self, k: usize, adds: impl Fn(&Operator, &Step) -> bool) -> usize {
        let folded = self.ops[..k].iter().enumerate().rev();
        let mut folded = folded.map_while(|(j, o)| Some((j, o.op, o.folded.as_ref()?.0)));
        folded
            .find(|(_, op, step)| adds(op, step))
            .map_or(k, |(j, ..)| j)
    }
}

/// The constructors of the rows of each relation a migration rewrites, by the relation's id and
/// the values of a row's key fields, in one state of the migration.
pub(super) type Placed = HashMap<(CatRelId, Vec<Value>), BTreeSet<CatCtorId>>;

/// A row of a relation a migration rewrites: its constructor and where [`Placed`] finds it.
pub(super) type PlacedRow = (CatCtorId, (CatRelId, Vec<Value>));

/// Returns the constructor of each row of `data`, rows of `schema`.
pub(super) fn placed(schema: &Schema, data: &Data) -> Placed {
    let mut out = Placed::new();
    for (&rid, ctors) in data {
        for (&cid, rows) in ctors {
            for row in rows {
                if let Some(key) = row_key(schema, rid, cid, row) {
                    out.entry((rid, key)).or_default().insert(cid);
                }
            }
        }
    }
    out
}

/// Returns the values of the key fields of `row`, a row of constructor `cid` of relation `rid`
/// of `schema`, or `None` when `schema` holds no such constructor.
pub(super) fn row_key(
    schema: &Schema,
    rid: CatRelId,
    cid: CatCtorId,
    row: &[Value],
) -> Option<Vec<Value>> {
    let r = relation(schema, rid)?;
    let fields = exec::row(schema, r, ctor_index(schema, r, cid)?);
    (key_names(schema, r).iter())
        .map(|k| Some(row.get(fields.iter().position(|(f, _)| f == k)?)?.clone()))
        .collect()
}

impl Stepped<'_> {
    /// Returns the operator to blame for `rows` that share a key of unique `id` at the
    /// migration's end, `before` the schema before it and `placed` the constructors of the rows
    /// before each operator and at the end: the last operator after which, in every later state,
    /// the unique reaches the constructors of two of those rows, a row `placed` does not find
    /// being of every constructor it may have been of. Returns `None` when it reached them before
    /// the migration.
    pub(super) fn widened(
        &self,
        before: &Schema,
        id: CatIndexId,
        rows: &[PlacedRow],
        placed: &[Rc<Placed>],
    ) -> Result<Option<usize>, Error> {
        let mut ids = BTreeSet::from([id]);
        let mut was: Vec<BTreeSet<CatCtorId>> =
            rows.iter().map(|(c, _)| BTreeSet::from([*c])).collect();
        let mut held = vec![false; self.ops.len()];
        for (k, Op { steps, .. }) in self.ops.iter().enumerate().rev() {
            let after = self.after(k).unwrap_or(before);
            held[k] = collide(after, &ids, &was);
            for (i, (step, _)) in steps.iter().enumerate().rev() {
                let prior = match i {
                    0 => self.after_before(k).unwrap_or(before),
                    _ => &steps[i - 1].1,
                };
                ids = back_ids(prior, step, &ids);
                was = was.iter().map(|cs| back(prior, step, cs)).collect();
            }
            for (cs, (_, key)) in was.iter_mut().zip(rows) {
                if let Some(at) = placed.get(k).and_then(|p| p.get(key)) {
                    cs.clone_from(at);
                }
            }
        }
        if collide(before, &ids, &was) {
            return Ok(None);
        }
        match evolve::blamed(held.len(), |k| held[k]) {
            Some(k) => Ok(Some(k)),
            None => Err(Error::Internal(Box::new(Broken::UnreachedShared(id)))),
        }
    }

    /// Returns the schema after operator `k`, the last of a step before it when it has none.
    fn after(&self, k: usize) -> Option<&Schema> {
        self.ops[..=k].iter().rev().find_map(Op::after)
    }

    /// Returns the schema before operator `k`, when a step before it has one.
    fn after_before(&self, k: usize) -> Option<&Schema> {
        k.checked_sub(1).and_then(|j| self.after(j))
    }
}

/// Returns whether in `schema` the uniques of `ids` reach every constructor two rows of `rows`
/// may be of, each row by the constructors it may be of.
fn collide(schema: &Schema, ids: &BTreeSet<CatIndexId>, rows: &[BTreeSet<CatCtorId>]) -> bool {
    let reach = unique_reach(schema);
    let held: BTreeSet<&CatCtorId> = ids
        .iter()
        .filter_map(|id| reach.get(id))
        .flatten()
        .collect();
    rows.iter()
        .filter(|cs| cs.iter().all(|c| held.contains(c)))
        .count()
        > 1
}

/// Returns the uniques before `step`, which applies to `prior`, that those of `ids` after it may
/// be the image of.
fn back_ids(prior: &Schema, step: &Step, ids: &BTreeSet<CatIndexId>) -> BTreeSet<CatIndexId> {
    unique_reach(prior)
        .into_keys()
        .filter(|o| ids.contains(o) || ids.iter().any(|i| step.is_image_of(*i, *o)))
        .collect()
}

/// Returns the constructors before `step`, which applies to `prior`, whose rows a row of a
/// constructor of `ctors` after it may be the image of.
fn back(prior: &Schema, step: &Step, ctors: &BTreeSet<CatCtorId>) -> BTreeSet<CatCtorId> {
    let kept: BTreeSet<CatCtorId> = ctor_relations(prior)
        .into_iter()
        .map(|(r, c)| ctor_id(prior, r, c))
        .collect();
    let new = |t: &CatCtorId| !kept.contains(t);
    let mut out: BTreeSet<CatCtorId> = ctors.iter().filter(|t| kept.contains(t)).copied().collect();
    for map in &step.maps {
        let from: Vec<u32> = match map {
            RowMap::Route { from, .. } if ctors.iter().any(new) => from.clone(),
            RowMap::Merge { into, rows, .. } if ctors.contains(into) => {
                rows.iter().map(evolve::Merged::from).collect()
            }
            RowMap::Nest { into, from, .. } if ctors.contains(into) => {
                from.iter().map(|(c, _)| *c).collect()
            }
            RowMap::Unnest { from, products, .. }
                if products
                    .iter()
                    .any(|u| ctors.contains(&u.inner) || ctors.contains(&u.product)) =>
            {
                vec![*from]
            }
            RowMap::Route { .. }
            | RowMap::Merge { .. }
            | RowMap::Nest { .. }
            | RowMap::Unnest { .. }
            | RowMap::Fill { .. }
            | RowMap::Copy { .. }
            | RowMap::Rekey { .. } => Vec::new(),
        };
        if let Some(def) = map.def() {
            out.extend(from.into_iter().map(|c| type_ctor_id(prior, def, c)));
        }
    }
    out
}

/// Returns the constructors each key and unique of `schema` reaches, by its catalog id.
fn unique_reach(schema: &Schema) -> BTreeMap<CatIndexId, BTreeSet<CatCtorId>> {
    let all = |r| (0..ctor_count(schema, r)).map(move |c| ctor_id(schema, r, c));
    let keys = schema.ids().key_ids().map(|(r, id)| (id, all(r).collect()));
    let uniques = schema.ids().index_ids().filter_map(|((r, i), id)| {
        let def = &schema.relation(r).indexes[i];
        let ctors: BTreeSet<CatCtorId> = match &def.scope {
            Some(cs) => cs.iter().map(|&c| ctor_id(schema, r, c)).collect(),
            None => all(r).collect(),
        };
        def.unique.then_some((id, ctors))
    });
    keys.chain(uniques).collect()
}
/// Returns `steps`, the steps of each operator of `file` in order, `text` its text, each with
/// its schema.
///
/// Fail as [`built`] does, with [`Error::Refused`] at the first operator whose steps fail, and
/// with [`Broken::Unstepped`] unless `steps` holds one entry for each operator.
pub(super) fn stepped<'a>(
    steps: &'a [OpSteps],
    file: &'a MigrationFile,
    text: &str,
) -> Result<Stepped<'a>, Error> {
    if steps.len() != file.operators.len() {
        return Err(Broken::Unstepped {
            operators: file.operators.len(),
            stepped: steps.len(),
        }
        .into());
    }
    let mut ops = Vec::with_capacity(steps.len());
    for (k, (op, steps)) in file.operators.iter().zip(steps).enumerate() {
        let steps = steps
            .as_ref()
            .map_err(|ds| Error::Refused(ds.iter().map(|d| d.message.clone()).collect()))?;
        let next = file.operators.get(k + 1);
        let folds = op.kind.only_adds() && next.is_some_and(|next| next.kind.only_adds());
        let mut held = Op {
            op,
            steps: Vec::new(),
            folded: None,
        };
        match steps.as_slice() {
            [step] if folds => held.folded = Some((step, OnceCell::new())),
            steps => {
                for step in steps {
                    if let Some(schema) = built(step, op, text)? {
                        held.steps.push((step, schema));
                    }
                }
            }
        }
        ops.push(held);
    }
    Ok(Stepped { ops })
}

#[cfg(test)]
mod tests {
    use adtb_lang::evolve::{CopiedField, RowMap, Source, SourceDecl, Step};
    use adtb_lang::parse::{Options, parse_migration};
    use adtb_lang::types::TypeId;

    use super::super::Error;
    use super::built;

    const TEXT: &str = "module app\nadd type Pair = { a: I64 }\n";

    fn unbuilt(maps: Vec<RowMap>) -> Step {
        let after = Source::default().with_decls(vec![SourceDecl {
            module: "app".to_string(),
            text: "type Pair = { a: Missing }\n".to_string(),
        }]);
        Step::new(after.into(), maps, None, std::collections::BTreeMap::new())
    }

    #[test]
    fn a_step_moving_rows_into_a_schema_that_does_not_build_refuses_naming_its_operator() {
        let file = parse_migration(TEXT, Options::default())
            .ok()
            .expect("the migration parses");
        let pair = Source::new(vec![SourceDecl {
            module: "app".to_string(),
            text: "type Pair = { a: I64 }\n".to_string(),
        }])
        .expect("the source builds");
        let schema = pair.schema().expect("the source builds");
        let (_, a) = schema.ids().field_ids().next().expect("`a` has an id");
        let step = unbuilt(vec![RowMap::Copy {
            def: TypeId(0),
            copied: vec![CopiedField {
                ctor: 0,
                from: a,
                to: a,
            }],
        }]);
        match built(&step, &file.operators[0], TEXT) {
            Err(Error::Refused(why)) => assert_eq!(
                vec![
                    "`add type Pair = { a: I64 }` moves rows into a schema that does not build: \
                     no type `Missing`"
                ],
                why
            ),
            other => panic!("refused, not {other:?}"),
        }
    }

    #[test]
    fn a_step_moving_no_rows_into_a_schema_that_does_not_build_folds_into_the_next() {
        let file = parse_migration(TEXT, Options::default())
            .ok()
            .expect("the migration parses");
        match built(&unbuilt(Vec::new()), &file.operators[0], TEXT) {
            Ok(None) => {}
            other => panic!("folded, not {other:?}"),
        }
    }
}

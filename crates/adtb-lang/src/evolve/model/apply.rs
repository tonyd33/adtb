use super::field::{Applied, Maps};
use super::lift::Lifting;
use super::op::{CtorOp, Fail, FieldOp, Op, Refused, Res, Resolving, broken, refuse, refuse_each};
use super::run::{Built, Gave, Late, Run, judged_in_migration};
use super::structural::Restructured;
use super::*;
use crate::ast::{CtorOperator, FieldOperator, MigrationFile, OperatorKind};
use crate::canon::Names;
use crate::check::{Compiled, check_schema};
use crate::evolve::grant::IdKind;
use crate::evolve::{
    Clause, Kept, Resolved, ResolvedBody, ResolvedCtor, ResolvedField, ResolvedOp,
};
use crate::schema::Schema;
use crate::span::{Diag, FileDiag, FileId, Span};

/// An operator as it was resolved before it applied, with the image it left when it is
/// structural.
#[derive(Clone)]
pub(super) struct Input {
    pub(super) op: Op,
    pub(super) image: Option<Arc<structural::Image>>,
}

/// A migration applied to a model.
pub(in crate::evolve) struct Migrated {
    /// The model before the migration's first operator.
    start: Model,
    model: Model,
    /// For each operator applied, its resolved form, or why it was refused.
    ops: Vec<Result<ResolvedOp, Refused>>,
    /// For each operator applied, the operator as it was resolved before it applied, with the
    /// image it left when it is structural, when it applied.
    inputs: Vec<Option<Input>>,
    /// For each operator applied, the row maps of its one step, or why they fail.
    maps: Vec<Maps>,
    /// For each operator applied, its steps when it is a `revert`.
    steps: Vec<Option<revert::Steps>>,
    /// For each operator applied, the model it leaves.
    afters: Vec<Model>,
    /// Whether the result checks.
    checks: bool,
    /// The result checked, until taken.
    compiled: Option<Compiled<Schema>>,
    /// The names of the migration's text, when they were asked for, or the copies a later
    /// operator rewrote before they were named.
    names: Option<Result<Names, Vec<Diag>>>,
    /// For each structural operator that cannot carry a grant no later grant operator states,
    /// every such grant's refusal.
    uncarried: BTreeMap<usize, Vec<Diag>>,
    /// The declarations each of whose failures in the declarations the migration leaves a
    /// refusal of `ops` reports.
    covered: BTreeSet<Item>,
}

impl Migrated {
    /// Returns, for each operator applied, its resolved form, or why it was refused.
    pub(super) fn ops(&self) -> &[Result<ResolvedOp, Refused>] {
        &self.ops
    }

    /// Returns, for each operator applied, the model it leaves.
    pub(super) fn afters(&self) -> &[Model] {
        &self.afters
    }

    /// Returns the model before the migration's first operator.
    pub(super) fn start(&self) -> &Model {
        &self.start
    }

    /// Returns, for each operator applied, the operator as it was resolved before it applied,
    /// with the image it left when it is structural, when it applied.
    pub(super) fn inputs(&self) -> &[Option<Input>] {
        &self.inputs
    }

    /// Returns the names of the migration's text, when they were asked for.
    pub(in crate::evolve) fn names(&self) -> Option<&Result<Names, Vec<Diag>>> {
        self.names.as_ref()
    }

    /// Returns why each operator of `m` that does not apply is refused, at its span, with the
    /// operator's index.
    pub(in crate::evolve) fn refusals(&self, m: &MigrationFile) -> Vec<(usize, Diag)> {
        self.ops
            .iter()
            .zip(&m.operators)
            .enumerate()
            .flat_map(|(k, (o, op))| {
                let ds = match (o, self.uncarried.get(&k)) {
                    (Err(_), Some(ds)) => ds.clone(),
                    (Err(r), None) if r.reported() => {
                        let first = r.diag(op.span);
                        let more = r.more().iter();
                        let more =
                            more.map(|(at, why)| Diag::new(at.unwrap_or(op.span), why.clone()));
                        std::iter::once(first).chain(more).collect()
                    }
                    _ => Vec::new(),
                };
                ds.into_iter().map(move |d| (k, d))
            })
            .collect()
    }

    /// Returns the index of the operator each of `refusals` is blamed on, and for each of
    /// `recheck`, failures of the declarations the migration leaves, the index of the operator it
    /// is blamed on, or `None` when a refusal already reports it.
    ///
    /// Postconditions:
    /// - A refusal of operator `k` reports a failure of another declaration when that
    ///   declaration failed with its message, or with the failure the refusal repeats, in the
    ///   model before `k`; it is blamed as that failure is. Any other refusal is blamed on `k`.
    /// - A recheck failure is reported by a refusal giving its message when its declaration
    ///   failed with that message in the model before the refused operator.
    /// - A failure is blamed on the first operator from which every model after it holds it, or
    ///   on the first operator when the model before the migration holds it too.
    pub(in crate::evolve) fn ledger(
        &self,
        refusals: &[(usize, Diag)],
        recheck: &[FileDiag],
    ) -> (Vec<usize>, Vec<Option<usize>>) {
        let held: Vec<BTreeSet<(Item, String)>> = std::iter::once(&self.start)
            .chain(&self.afters)
            .map(failures)
            .collect();
        let last = self.ops.len().saturating_sub(1);
        let blame = |key: &(Item, String)| {
            let since = held.iter().rposition(|f| !f.contains(key));
            since.unwrap_or(0).min(last)
        };
        let refused = refusals
            .iter()
            .map(|(k, d)| {
                let why = self.repeated(*k, d);
                held[*k]
                    .iter()
                    .find(|(_, held)| held == why)
                    .map_or(*k, blame)
            })
            .collect();
        let rechecked = recheck
            .iter()
            .map(|d| {
                let Some(item) = self.model.decls.get(d.file.get() as usize).map(|x| x.item) else {
                    return Some(last);
                };
                let key = (item, d.diag.message.clone());
                let reported = refusals
                    .iter()
                    .any(|(k, r)| r.message == d.diag.message && held[*k].contains(&key))
                    || self.covered.contains(&item);
                (!reported).then(|| blame(&key))
            })
            .collect();
        (refused, rechecked)
    }

    /// Returns the failure of a declaration refusal `d` of operator `k` reports.
    fn repeated<'a>(&'a self, k: usize, d: &'a Diag) -> &'a str {
        match &self.ops[k] {
            Err(r) if r.why() == d.message => r.repeated(),
            _ => &d.message,
        }
    }

    /// Returns the diagnostic at `at` of why the declarations the migration leaves do not check,
    /// `None` when they do.
    pub(in crate::evolve) fn unchecked(&self, at: Span) -> Option<Diag> {
        self.model.unchecked(at)
    }

    /// Returns whether every operator applied and the result checks.
    /// Returns the index of the first operator whose steps fail, and why they do at its span.
    pub(in crate::evolve) fn failing_steps(&self, m: &MigrationFile) -> Option<(usize, Diag)> {
        m.operators
            .iter()
            .zip(self.maps.iter().zip(&self.steps))
            .enumerate()
            .find_map(|(k, (op, step))| {
                let why = match step {
                    (_, Some(Err(why))) | (Err(why), None) => Some(why.clone()),
                    (Ok(maps), None) => unbuilt_move(maps, &self.afters[k]),
                    (_, Some(Ok(steps))) => {
                        let last = steps.len().saturating_sub(1);
                        steps.iter().enumerate().find_map(|(j, s)| {
                            let after = if j == last {
                                &self.afters[k]
                            } else {
                                s.after()
                            };
                            unbuilt_move(s.maps(), after)
                        })
                    }
                };
                why.map(|why| (k, Diag::new(op.span, why)))
            })
    }

    pub(in crate::evolve) fn applies(&self) -> bool {
        self.checks && self.ops.iter().all(Result::is_ok)
    }

    /// Returns the source the migration leaves, with the relation variables its operators add.
    pub(in crate::evolve) fn source(&self) -> Source {
        self.model.replay_source()
    }

    /// Returns the declarations the migration leaves with their checked program, once, `None` when
    /// they do not check as declaration text does.
    pub(in crate::evolve) fn take_compiled(&mut self) -> Option<Compiled<Schema>> {
        self.compiled.take()
    }

    /// Returns the model [`super::lift::source`] gives of the source the migration leaves, `None` when only
    /// lifting every declaration tells it.
    pub(in crate::evolve) fn lifted(&self) -> Option<Arc<Declared>> {
        self.model.lifted_after(&self.start).map(Arc::new)
    }

    /// Returns the operators resolved.
    pub(in crate::evolve) fn resolved(&self) -> Vec<ResolvedOp> {
        self.ops.iter().flatten().cloned().collect()
    }

    /// Returns the steps of each operator of `m` in order, ending at the first operator whose
    /// steps fail.
    ///
    /// Preconditions:
    /// - Every operator of `m` applied.
    pub(in crate::evolve) fn op_steps(&mut self, m: &MigrationFile) -> Vec<crate::evolve::OpSteps> {
        let mut out = Vec::new();
        let maps = std::mem::take(&mut self.maps);
        let steps = std::mem::take(&mut self.steps);
        for (k, ((op, maps), steps)) in m.operators.iter().zip(maps).zip(steps).enumerate() {
            let after = &self.afters[k];
            let failed = |why: String| Err(vec![Diag::new(op.span, why)]);
            let stepped = match (steps, maps) {
                (Some(Ok(steps)), _) if steps.is_empty() => Ok(vec![crate::evolve::Step::new(
                    after.after(),
                    Vec::new(),
                    None,
                    after.step_images(),
                )]),
                (Some(Ok(steps)), _) => {
                    let last = steps.len() - 1;
                    Ok(steps
                        .into_iter()
                        .enumerate()
                        .map(|(j, s)| s.into_step((j == last).then_some(after)))
                        .collect())
                }
                (Some(Err(why)), _) | (None, Err(why)) => failed(why),
                (None, Ok(maps)) => match &self.ops[k] {
                    Ok(resolved) => Ok(vec![crate::evolve::Step::new(
                        after.after(),
                        maps,
                        Some(resolved.clone()),
                        after.step_images(),
                    )]),
                    Err(r) => failed(r.why().to_string()),
                },
            };
            let stop = stepped.is_err();
            out.push(stepped);
            if stop {
                break;
            }
        }
        out
    }
}

/// An operator resolved and applied.
struct OperatorRun {
    input: Input,
    op: ResolvedOp,
    maps: Maps,
}

/// What applying an operator gives.
pub(super) struct OperatorGave {
    pub(super) op: ResolvedOp,
    pub(super) maps: Maps,
    /// The image it leaves, when it is structural.
    pub(super) image: Option<structural::Image>,
}

impl Model {
    /// Apply migration `m`, whose text is `text`, numbered one past the model's version, putting
    /// back after each operator every constraint and check of `kept` it drops, with its catalog
    /// id, keeping each unique of `kept` through a `drop unique`, and with a `revert` refusing a fill no inverse takes when `new_text`; naming its text
    /// when `naming`.
    pub(in crate::evolve) fn migrate_keeping(
        &self,
        m: &MigrationFile,
        text: &str,
        kept: &[Kept],
        new_text: bool,
        naming: bool,
    ) -> Result<Migrated, String> {
        let module = m.module.text.as_str();
        let mut run = Run::new(m, text).new_text(new_text);
        let mut model = self.clone();
        model.version += 1;
        model.lifted.clear();
        model.expecting(m);
        model.naming = Arc::default();
        model.kept = Kept::uniques(kept);
        let mut ops = Vec::new();
        let mut inputs = Vec::new();
        let mut maps = Vec::new();
        let mut steps = Vec::new();
        let mut afters = Vec::new();
        let mut rekeyed = Vec::new();
        for (k, op) in m.operators.iter().enumerate() {
            // Each operator's step is bounded by the migration's whole allowance and charges the
            // migration nothing; the check of the source the migration leaves is charged.
            crate::limit::afresh(|| -> Result<(), String> {
                let by = Adder::Operator(k);
                model.mark(by, Added::Applying);
                run.begin(k, op.span);
                let mut next = Model {
                    naming: std::mem::take(&mut model.naming),
                    ..model.clone()
                };
                next.images.clear();
                let applied = next.operator_as(&mut run, &op.kind).and_then(|x| {
                    next.hold_indexes(&model, &mut run)?;
                    next.principal_holds(&model, &run, &op.kind)?;
                    if renames(&op.kind) {
                        next.faithful(&model, &mut run)?;
                    }
                    next.identify();
                    next.ids_fit().map(|()| x)
                });
                match applied {
                    Ok(OperatorRun {
                        input,
                        op: r,
                        maps: m,
                    }) => {
                        inputs.push(Some(input));
                        if let OperatorKind::Rekey { relation, .. } = &op.kind {
                            rekeyed.push((k, relation.clone(), op.span));
                        }
                        maps.push(m);
                        if let Resolved::AddRelation { relation, .. } = r.op {
                            next.mark(by, Added::As(relation));
                            next.hold_added(by, relation);
                            Arc::make_mut(&mut next.naming).added(by, relation);
                        }
                        next.keep(&model, kept);
                        next.rebind(&model);
                        if naming {
                            next.name_copies(&model, &mut run);
                        }
                        steps.push(run.keep());
                        model = next;
                        ops.push(Ok(r));
                    }
                    Err(Fail::Refused(why)) => {
                        // Nothing names the text of a migration that is refused.
                        model.naming = next.naming;
                        inputs.push(None);
                        maps.push(Ok(Vec::new()));
                        steps.push(None);
                        run.discard();
                        model.mark(by, Added::Refused);
                        if let Some((name, kind)) = crate::evolve::expected::poisons(&op.kind) {
                            model.ahead.push(AheadM {
                                module: module.into(),
                                name: name.into(),
                                typed: false,
                                by,
                                added: Added::Refused,
                                kind,
                            });
                        }
                        ops.push(Err(why.or_at(op.span)));
                    }
                    Err(Fail::Broken(why)) => return Err(why),
                }
                afters.push(model.left(m.folds(k)));
                Ok(())
            })?;
        }
        model.ahead.retain(|a| a.added == Added::Refused);
        let covered = model.refuse_gone(m, &mut ops, &afters)?;
        let mut uncarried: BTreeMap<usize, Vec<Diag>> = BTreeMap::new();
        for u in std::mem::take(&mut model.unstated) {
            if let Some(k) = m.operators.iter().position(|op| op.span == u.span) {
                uncarried
                    .entry(k)
                    .or_default()
                    .push(Diag::new(u.span, u.message()));
                ops[k] = Err(Refused::at(u.span, u.message()));
            }
        }
        let late = run.take_late();
        let mut unresolved = Vec::new();
        let resolved = late.is_empty() || model.resolve_late(&late, &mut ops, &mut unresolved)?;
        let compiled = resolved.then(|| model.compiled()).flatten();
        let checks = compiled.is_some() || resolved && model.checks();
        // A name a refused operator would have declared is poisoned in the source.
        let poisons_nothing = model.ahead.is_empty();
        if checks && !rekeyed.is_empty() {
            let Ok((built, _)) = model.built(&[], &[]) else {
                return Err("declarations that check and do not build".into());
            };
            for (k, relation, span) in &rekeyed {
                if let Err(d) =
                    rekey_leaves_no_old_reference(built.schema(), module, relation, *span)
                {
                    ops[*k] = Err(Refused::at(d.span, d.message));
                }
            }
        }
        if checks {
            for k in unresolved {
                if ops[k].is_ok() {
                    ops[k] = Err(Refused::at(m.operators[k].span, UNRESOLVED.into()));
                }
            }
        }
        if checks && ops.iter().all(Result::is_ok) {
            Arc::make_mut(&mut model.log).push(LogM {
                number: model.version,
                module: module.to_string(),
                text: text.to_string(),
                operators: m.operators.len(),
            });
        }
        let names = (naming && checks).then(|| {
            model.name_late(run.is_new_text());
            let copied = Arc::unwrap_or_clone(std::mem::take(&mut model.naming)).into_names()?;
            let mut names = run.take_noted();
            names.extend(copied);
            Ok(names)
        });
        Ok(Migrated {
            start: self.clone(),
            model,
            ops,
            inputs,
            maps,
            steps,
            afters,
            checks,
            compiled: compiled.filter(|_| poisons_nothing),
            names,
            uncarried,
            covered,
        })
    }

    /// Returns this model as an operator leaves it, without its last build when nothing asks for its
    /// schema, as when the step `folds` into the next.
    fn left(&self, folds: bool) -> Model {
        let mut left = Model {
            naming: Arc::default(),
            ..self.clone()
        };
        if folds {
            left.last = extend::LastBuild::default();
        }
        left
    }

    /// Returns the declarations checked as declaration text, `None` when they do not check.
    fn compiled(&self) -> Option<Compiled<Schema>> {
        let built = (!self.dropped_names()).then(|| self.schema(&[]));
        check_schema(built?.ok()?).ok()
    }

    /// Refuse, for each relation variable with a unique or index naming a set or a function the
    /// migration dropped, the operator [`crate::evolve::blamed`] blames, `afters` the model after
    /// each operator, naming the first such clause. Returns those relation variables'
    /// declarations, whose every failure the refusals report.
    fn refuse_gone(
        &self,
        m: &MigrationFile,
        ops: &mut [Result<ResolvedOp, Refused>],
        afters: &[Model],
    ) -> Result<BTreeSet<Item>, String> {
        let mut covered = BTreeSet::new();
        for g in self.named_gone() {
            let r = g.relation();
            if !covered.insert(Item::Relation(r)) {
                continue;
            }
            let holds = |k: usize| {
                afters[k]
                    .relations
                    .get(&r)
                    .is_some_and(|x| x.names_gone_key(g.keys()))
            };
            let Some(k) = crate::evolve::blamed(afters.len(), holds) else {
                return Err(
                    "a unique or index names an object no state after an operator names".into(),
                );
            };
            ops[k] = Err(Refused::at(m.operators[k].span, g.refusal()));
        }
        Ok(covered)
    }

    /// Refuse as [`Model::indexes_hold`] does, and remove each unique it returns.
    fn hold_indexes(&mut self, prior: &Model, run: &mut Run) -> Res<()> {
        for id in self.indexes_hold(prior)? {
            self.drop_index_id(id);
            self.settle_ids(run);
        }
        Ok(())
    }

    /// Put back each constraint and check of `kept` that `prior` declares and this model does not.
    fn keep(&mut self, prior: &Model, kept: &[Kept]) {
        for k in kept {
            let Kept::Rule(id) = k else { continue };
            let id = id.raw();
            let held = prior
                .decls
                .iter()
                .find(|d| matches!(d.item, Item::Constraint(x) | Item::Check(x) if x == id));
            let Some(d) = held else { continue };
            if !self.denials.contains_key(&id) {
                self.denials.insert(id, prior.denials[&id].clone());
                self.decls.push(d.clone());
            }
        }
    }

    /// Returns what `built`, the build at the migration's end, gives unique or index `index` of
    /// relation variable `relation`, or what the first build after it gave the clause when an
    /// operator removed it since, `None` when none did.
    fn gave(&self, built: &Built, relation: u64, index: u64) -> Option<Gave> {
        let held = self
            .relations
            .get(&relation)
            .and_then(|x| x.index_position(index));
        match held {
            Some(at) => Some(Gave::new(
                self.index_canonical(built, relation, at),
                self.index_scope(relation, at),
            )),
            None => self.gave_clauses.get(&Space::Index.obj(index)).cloned(),
        }
    }

    /// Lift again each declaration of `late` from the declarations as the migration leaves them,
    /// and give the operator that wrote it, or a field of it, the canonical form it has there.
    /// Returns false when the declarations do not build or a held one does not resolve. Add to
    /// `unresolved` each operator that wrote what no build gives a canonical form.
    fn resolve_late(
        &mut self,
        late: &[(usize, Late)],
        ops: &mut [Result<ResolvedOp, Refused>],
        unresolved: &mut Vec<usize>,
    ) -> Result<bool, String> {
        let Ok(built) = self.build_adopting(&[], &[]) else {
            return Ok(false);
        };
        let broken = Fail::reason;
        for &(k, late) in late {
            let canonical = match late {
                Late::Decl(item) => match self.late_decl(&built, item)? {
                    Some(canonical) => canonical,
                    None => continue,
                },
                Late::Held(key) => {
                    let Some(&item) = self.lifted.get(&key) else {
                        return Ok(false);
                    };
                    let Some(canonical) = self.late_decl(&built, item)? else {
                        continue;
                    };
                    let Some(canonical) = canonical else {
                        return Ok(false);
                    };
                    let (op, clauses) = self.added(item, canonical);
                    if let Some(Ok(r)) = ops.get_mut(k) {
                        *r = ResolvedOp { op, clauses };
                    }
                    continue;
                }
                Late::Field { field, action_only } => {
                    let Some(t) = self.field_type(field) else {
                        continue;
                    };
                    let owner = self.fields[&field].owner;
                    let ctor = self.ctors.get(&owner).map(|c| c.name.clone());
                    let i = self.decl_at(Item::Type(t)).expect("a declared type");
                    Self::field_canonical(
                        &built,
                        FileId::at(i),
                        ctor.as_deref(),
                        &self.fields[&field].name,
                        action_only,
                    )
                    .map_err(broken)?
                }
                Late::Ctor { ctor, record } => {
                    let Some(t) = self.ctors.get(&ctor).map(|c| c.ty) else {
                        continue;
                    };
                    let Some(i) = self.decl_at(Item::Type(t)) else {
                        continue;
                    };
                    self.ctor_written(&built, FileId::at(i), ctor, record)
                        .map_err(broken)?
                }
                Late::Default { relation, default } => {
                    let held = self
                        .relations
                        .get(&relation)
                        .is_some_and(|x| x.defaults.holds(default));
                    match (held, self.gave_clauses.get(&Space::Default.obj(default))) {
                        (true, _) => self.default_canonical(&built, relation, default),
                        (false, Some(gave)) => gave.canonical().cloned(),
                        (false, None) => continue,
                    }
                }
                Late::Computed { relation, computed } => {
                    let held = self.relations.get(&relation).is_some_and(|x| {
                        x.clauses.iter().any(|c| {
                            matches!(c, ClauseM::Computed { id: Some(id), .. } if *id == computed)
                        })
                    });
                    match (held, self.gave_computed.get(&computed)) {
                        (true, _) => self.computed_canonical(&built, relation, computed),
                        (false, Some(canonical)) => canonical.clone(),
                        (false, None) => None,
                    }
                }
                Late::Ctors {
                    first,
                    last,
                    record,
                } => {
                    let Some(t) = self.ctors.get(&first).map(|c| c.ty) else {
                        continue;
                    };
                    let Some(i) = self.decl_at(Item::Type(t)) else {
                        continue;
                    };
                    if !self.ctors.contains_key(&last) {
                        continue;
                    }
                    self.ctors_written(&built, FileId::at(i), first, last, record)
                        .map_err(broken)?
                }
                Late::Arm { key, nth } => {
                    let arm = match self.arms_written.get(&key) {
                        Some(Ok(Some(arm))) => arm.clone(),
                        Some(Err(e)) => return Err(e.clone()),
                        _ => {
                            unresolved.push(k);
                            continue;
                        }
                    };
                    let held = ops
                        .get_mut(k)
                        .and_then(|op| op.as_mut().ok())
                        .and_then(|op| {
                            op.clauses
                                .iter_mut()
                                .filter_map(|c| match c {
                                    Clause::Arm { arm, .. } => Some(arm),
                                    _ => None,
                                })
                                .nth(nth)
                        });
                    if let Some(held) = held {
                        *held = arm;
                    }
                    continue;
                }
                Late::Index { relation, index } => {
                    let gave = self.gave(&built, relation, index).map(Gave::into_parts);
                    let Some(Ok(op)) = ops.get_mut(k) else {
                        continue;
                    };
                    let (canonical, clauses) = gave.unwrap_or_default();
                    match (replacement(op, index), canonical) {
                        (Some(fields), Some(canonical)) => {
                            *fields = canonical;
                            continue;
                        }
                        (Some(_), None) => None,
                        (None, canonical) => {
                            op.clauses = clauses;
                            canonical
                        }
                    }
                }
                Late::Unresolved => None,
            };
            let Some(canonical) = canonical else {
                unresolved.push(k);
                continue;
            };
            if let Some(Ok(op)) = ops.get_mut(k) {
                set_decl(&mut op.op, canonical);
            }
        }
        Ok(true)
    }

    /// Lift declaration `item` again from `built`, the declarations as the migration leaves them.
    /// Returns its canonical form there, `None` inside when a name of it does not resolve there
    /// while the declarations do not check, and `None` when no declaration is `item`.
    ///
    /// Fail when a name of it does not resolve there while the declarations check.
    fn late_decl(&mut self, built: &Built, item: Item) -> Result<Option<Option<String>>, String> {
        let Some(i) = self.decl_at(item) else {
            return Ok(None);
        };
        let file = FileId::at(i);
        let d = built
            .decl(file)
            .ok_or("a declaration the model printed does not parse")?;
        let (names, fine) = (built.names(file), self.origins_at(i));
        Lifting::new(
            built.schema(),
            file,
            built.text(file),
            &names,
            &[],
            &self.decls[i].module.clone(),
        )
        .copying(&fine)
        .decl(self, d)?;
        self.decls.pop();
        match built.canonical(file).map_err(Fail::reason)? {
            Ok(canonical) => Ok(Some(Some(canonical))),
            Err(u) if self.checks() => Err(format!("in a declaration that checks, {u}")),
            Err(_) => Ok(Some(None)),
        }
    }

    /// Resolve operator `op` and apply it. Returns it resolved.
    ///
    /// Apply a refusal for new text only where `run.is_new_text()` holds.
    pub(super) fn operator(&mut self, run: &mut Run, op: &OperatorKind) -> Res<(ResolvedOp, Maps)> {
        self.operator_as(run, op)
            .map(|OperatorRun { op: r, maps: m, .. }| (r, m))
    }

    /// Resolve operator `op` and apply it. Returns it as resolved before and after applying it.
    fn operator_as(&mut self, run: &mut Run, op: &OperatorKind) -> Res<OperatorRun> {
        if matches!(
            op,
            OperatorKind::Ctor(
                CtorOperator::Rename(..)
                    | CtorOperator::Enable(_)
                    | CtorOperator::Disable(_)
                    | CtorOperator::Deprecate(_)
            )
        ) {
            self.schema_now(run)?;
        }
        let resolving = Resolving::of(self, run);
        let resolved = resolving.op(op)?;
        resolving.tie_rest(op);
        for from in resolving.take_copied() {
            run.copied(from);
        }
        let ties = resolving.into_ties();
        let OperatorGave {
            op: r,
            maps: m,
            image,
        } = self.apply(run, resolved.clone())?;
        if run.is_copying() {
            let after = Resolving::of(self, run);
            after.tie_declared(op);
            let mut ties = ties;
            ties.extend(after.into_ties());
            run.note_names(ties);
        }
        Ok(OperatorRun {
            input: Input {
                op: resolved,
                image: image.map(Arc::new),
            },
            op: r,
            maps: m,
        })
    }

    /// Apply operator `op`. Returns it resolved, and the image it leaves when it is structural.
    pub(super) fn apply(&mut self, run: &mut Run, op: Op) -> Res<OperatorGave> {
        let plain = |(resolved, clauses)| unmoved(resolved, clauses);
        let mut image = None;
        let Applied {
            resolved: out,
            clauses,
            maps,
        } = match op {
            Op::AddModule(m) => plain(self.add_module(&m)?),
            Op::DropModule(m) => plain(self.drop_module(&m)?),
            Op::Add {
                kind,
                name,
                span,
                decl,
            } => plain(self.add(run, kind, &name, span, &decl)?),
            Op::RedefineFn {
                function,
                rest,
                from,
                name,
            } => {
                let naming = Arc::make_mut(&mut self.naming);
                naming.hold(Holder::Decl(Item::Fn(function)), [from]);
                naming.declare_in(name, run.module());
                plain(self.redefine_fn(run, function, rest)?)
            }
            Op::Drop(item) => plain(self.drop(run, item)?),
            Op::Rename { obj, to } => plain(self.rename(run, obj, &to)?),
            Op::Ctor(op) => {
                let (applied, left) = self.apply_ctor(run, op)?;
                image = left;
                applied
            }
            Op::Field(op) => self.apply_field(run, op)?,
            Op::AddIndex {
                kind,
                relation,
                elems,
                on,
            } => self.add_index(run, kind, relation, elems, &on)?,
            Op::DropIndex {
                kind,
                relation,
                fields,
                on,
            } => self.drop_index(run, kind, relation, &fields, &on)?,
            Op::Rekey {
                relation,
                key,
                carry,
            } => self.rekey(run, relation, &key, &carry)?,
            Op::Grant(g) => self.grant(run, &g)?,
            Op::Revoke(r) => self.revoke(run, &r)?,
            Op::Script(w) => self.script(run, &w)?,
            Op::Install {
                name,
                version,
                from,
            } => self.install(run, &name, &version, &from)?,
            Op::Uninstall(m) => self.uninstall(&m)?,
            Op::AdoptTzdb { release, from } => self.adopt_tzdb(&release, &from)?,
            Op::Revert { migration, fills } => self.revert(run, &migration, &fills)?,
        };
        self.settle();
        Ok(OperatorGave {
            op: ResolvedOp { op: out, clauses },
            maps,
            image,
        })
    }

    /// Apply operator `op` on constructors. Returns it applied, and the image it leaves when it is
    /// structural.
    fn apply_ctor(
        &mut self,
        run: &mut Run,
        op: CtorOp,
    ) -> Res<(Applied, Option<structural::Image>)> {
        let left = |(applied, image): Restructured| (applied, Some(image));
        Ok(match op {
            CtorOp::Stage {
                key,
                to,
                verb,
                shown,
            } => {
                let (resolved, clauses) = self.stage(run, key, to, verb, &shown)?;
                (unmoved(resolved, clauses), None)
            }
            CtorOp::Add {
                ty,
                path,
                record,
                place,
                joins,
                arms,
            } => {
                let added = self.add_constructor(
                    run,
                    ty,
                    &path,
                    record.as_deref(),
                    place.as_ref(),
                    &joins,
                    &arms,
                )?;
                (added, None)
            }
            CtorOp::Remove { ty, ctor } => (self.remove_constructor(run, ty, ctor)?, None),
            CtorOp::Split {
                ty,
                ctor,
                into,
                arms,
                clauses,
            } => left(self.split(run, ty, ctor, &into, &arms, &clauses)?),
            CtorOp::Merge {
                ty,
                sel,
                into,
                arms,
                clauses,
            } => left(self.merge(run, ty, &sel, &into, arms.as_deref(), &clauses, false)?),
            CtorOp::Nest {
                ty,
                sel,
                into,
                clauses,
            } => left(self.nest(run, ty, &sel, &into, &clauses)?),
            CtorOp::Unnest {
                ty,
                ctor,
                path,
                clauses,
            } => left(self.unnest(run, ty, ctor, &path, &clauses)?),
        })
    }

    fn apply_field(&mut self, run: &mut Run, op: FieldOp) -> Res<Applied> {
        match op {
            FieldOp::Add {
                part,
                name,
                ty,
                action,
                fill,
                from,
            } => self.add_field(run, part, &name, from, ty, action, &fill),
            FieldOp::Drop(f) => self.drop_field(f),
            FieldOp::Alter {
                field,
                part,
                name,
                action,
            } => self.alter_field(run, field, part.ctor, &name, action),
            FieldOp::AddDefault {
                relation,
                ctor,
                field,
                value,
            } => self.add_default(run, relation, ctor.as_ref(), &field, value),
            FieldOp::DropDefault {
                relation,
                ctor,
                field,
            } => self.drop_default(run, relation, ctor.as_ref(), &field),
            FieldOp::AddComputed {
                relation,
                field,
                ty,
                expr,
            } => self.add_computed(run, relation, &field, ty, expr),
            FieldOp::RedefineComputed {
                relation,
                field,
                ty,
                expr,
            } => self.redefine_computed(run, relation, &field, ty, expr),
            FieldOp::DropComputed { relation, field } => self.drop_computed(run, relation, &field),
            FieldOp::Move {
                field,
                part,
                path,
                sel,
                fill,
            } => self.move_field(run, field, part, &path, sel.as_ref(), fill.as_ref()),
        }
    }

    /// Forget the write states and grants of objects that are gone.
    fn settle(&mut self) {
        let gone = |CtorOf { relation, ctor }: &CtorOf| {
            !(self.relations.contains_key(relation) || self.stores.contains_key(relation))
                || !self.holds_ctor(*ctor)
        };
        let gone: Vec<CtorOf> = self.states.keys().copied().filter(gone).collect();
        if !gone.is_empty() {
            Arc::make_mut(&mut self.states).retain(|k, _| !gone.contains(k));
        }
        let ctors = &self.ctors;
        if !self.value_states.keys().all(|c| ctors.contains_key(c)) {
            Arc::make_mut(&mut self.value_states).retain(|c, _| ctors.contains_key(c));
        }
        let live = |k: IdKind, x: u64| match k {
            IdKind::Relation => self.relations.contains_key(&x) || self.stores.contains_key(&x),
            IdKind::Ctor => self.ctors.contains_key(&x),
            IdKind::Set => self.sets.contains_key(&x),
            IdKind::Field => self.fields.contains_key(&x),
            IdKind::Function => self.functions.contains_key(&x),
        };
        self.grants = crate::evolve::carry::pruned(&self.grants, &live);
    }
}

/// Returns an operator that moves no row, applied.
fn unmoved(resolved: Resolved, clauses: Vec<Clause>) -> Applied {
    Applied {
        resolved,
        clauses,
        maps: Ok(Vec::new()),
    }
}

/// Give `op`, an operator adding a declaration, the canonical form `decl`.
fn set_decl(op: &mut Resolved, decl: String) {
    match op {
        Resolved::AddType { decl: d, .. }
        | Resolved::AddRelation { decl: d, .. }
        | Resolved::Body(
            ResolvedBody::DefineFn { decl: d, .. }
            | ResolvedBody::DefineAggregate { decl: d, .. }
            | ResolvedBody::Store { decl: d, .. }
            | ResolvedBody::AddConstraint { body: d, .. }
            | ResolvedBody::AddCheck { body: d, .. },
        )
        | Resolved::Field(
            ResolvedField::Add { decl: d, .. }
            | ResolvedField::Alter { action: d, .. }
            | ResolvedField::AddComputed { decl: d, .. }
            | ResolvedField::RedefineComputed { decl: d, .. }
            | ResolvedField::AddDefault { value: d, .. },
        )
        | Resolved::AddUnique { fields: d, .. }
        | Resolved::AddIndex { fields: d, .. }
        | Resolved::Ctor(
            ResolvedCtor::Add { decl: d, .. }
            | ResolvedCtor::Merge { decl: d, .. }
            | ResolvedCtor::Nest { decl: d, .. }
            | ResolvedCtor::Split { decl: d, .. },
        ) => *d = decl,
        _ => {}
    }
}

/// Returns the elements of the replacement `op`, a split, states as index `index`, if it does.
fn replacement(op: &mut ResolvedOp, index: u64) -> Option<&mut String> {
    op.clauses.iter_mut().find_map(|c| match c {
        Clause::Replacement {
            index: i, fields, ..
        } if *i == index => Some(fields),
        _ => None,
    })
}

/// The refusal of an operator for what it wrote while the declarations did not build, which a later
/// operator removed before they did.
const UNRESOLVED: &str =
    "a name it writes resolves in none of the versions that keep what it states";

/// Returns why a step moving rows by `maps` into the declarations `after` holds fails: they do
/// not build while it moves rows.
fn unbuilt_move(maps: &[crate::evolve::RowMap], after: &Model) -> Option<String> {
    if maps.is_empty() {
        return None;
    }
    let ds = after.replay_source().built().err()?;
    let first = ds.first()?;
    Some(format!(
        "the operator moves rows into a schema that does not build: {}",
        first.diag.message
    ))
}

/// Returns each failure of the declarations `model` holds, by the declaration it is in and its
/// message.
fn failures(model: &Model) -> BTreeSet<(Item, String)> {
    let Err(ds) = model
        .replay_source()
        .schema()
        .and_then(|s| judged_in_migration(&s))
    else {
        return BTreeSet::new();
    };
    ds.into_iter()
        .filter(|d| d.diag.kind != crate::span::DiagKind::Poisoned)
        .filter_map(|d| Some((model.decls.get(d.file.get() as usize)?.item, d.diag.message)))
        .collect()
}

impl Model {
    /// Returns each name of every declaration as the model prints it, with the objects it
    /// holds.
    fn named(&self) -> Vec<(String, Vec<Obj>)> {
        let mut out = Vec::new();
        self.each_term(&mut |t| out.extend(t.named(self)));
        out
    }

    /// Refuse when a name of an object `before` names otherwise resolves otherwise in the build
    /// of a declaration that can bind names: a name a local binder of its spelling captures,
    /// naming the declaration and the binder. Accept declarations that did not build before the
    /// rename either. Refuse a type renamed to a name the build refuses it.
    ///
    /// Fail with a model fault on such a name the build resolves to other objects, and on
    /// declarations that built before the rename and do not after it.
    fn faithful(&self, before: &Model, run: &mut Run) -> Res<()> {
        let all = self.named();
        let was: Vec<&(String, Vec<Obj>)> = all
            .iter()
            .filter(|(n, ids)| {
                ids.iter()
                    .any(|&o| before.name(o).is_some_and(|b| b != n.as_str()))
            })
            .collect();
        if was.is_empty() {
            return Ok(());
        }
        let built = match self.built(&[], &run.ahead(self)) {
            Ok((built, _)) => built,
            Err(_) if before.built(&[], &run.ahead(before)).is_err() => return Ok(()),
            Err(ds) => {
                let renamed = |item: Item| {
                    let Item::Type(t) = item else { return None };
                    let obj = Space::Shared.obj(t);
                    self.name(obj).filter(|n| before.name(obj) != Some(n))
                };
                let taken = |d: &Arc<Decl>| crate::schema::type_name_taken(renamed(d.item)?);
                if let Some(why) = self.decls.iter().find_map(taken) {
                    return refuse(why);
                }
                let of_renamed = |d: &&FileDiag| {
                    let decl = self.decls.get(d.file.get() as usize);
                    decl.is_some_and(|d| renamed(d.item).is_some())
                };
                let own: Vec<FileDiag> = ds.iter().filter(of_renamed).cloned().collect();
                if own.is_empty() {
                    return broken("a rename leaves declarations that built unbuilt");
                }
                return refuse_each(&own);
            }
        };
        for i in 0..self.decls.len() {
            if matches!(
                self.decls[i].item,
                Item::Type(_) | Item::Set(_) | Item::Held(..)
            ) {
                continue;
            }
            let mut lifted = self.clone();
            lifted.relift(&built, self.decls[i].item)?;
            let now = lifted.named();
            for (name, ids) in was.iter().copied() {
                let count = |m: &[(String, Vec<Obj>)], same: bool| {
                    m.iter()
                        .filter(|(n, x)| n == name && (!same || x == ids))
                        .count()
                };
                if count(&now, true) >= count(&all, true) {
                    continue;
                }
                if count(&now, false) >= count(&all, false) {
                    return broken(format!(
                        "`{name}` in {} resolves to other objects than it names",
                        self.shown_decl(i)
                    ));
                }
                return refuse(format!(
                    "`{name}` in {} would name the local binder `{name}`",
                    self.shown_decl(i)
                ));
            }
        }
        Ok(())
    }
}

/// Refuse a rekey of `relation` whose relation's own type keeps a field typed by its key outside
/// the new key.
fn rekey_leaves_no_old_reference(
    schema: &Schema,
    module: &str,
    relation: &ast::QName,
    span: Span,
) -> Result<(), Diag> {
    let m = relation.module.as_ref().map_or(module, |m| m.text.as_str());
    let Some(mid) = schema.module_named(m) else {
        return Ok(());
    };
    let Some(&crate::schema::ValueDef::Relation(rel)) =
        schema.module(mid).values.get(&*relation.name.text)
    else {
        return Ok(());
    };
    let r = schema.relation(rel);
    let t = schema.ty(r.elem_def);
    for (c, f) in t
        .ctors()
        .iter()
        .flat_map(|c| c.fields.iter().map(move |f| (Some(&c.name), f)))
        .chain(t.header().iter().map(|f| (None, f)))
    {
        if matches!(f.ty, crate::types::Ty::Key { rel: own, .. } if own == crate::types::RelRef::Declared(rel))
            && !r.key.contains(&f.name)
        {
            let path = match c {
                Some(c) if t.ctors().len() > 1 => format!("{}.{c}.{}", t.name, f.name),
                _ => format!("{}.{}", t.name, f.name),
            };
            return Err(Diag::new(
                span,
                format!(
                    "field `{path}` of `{}`'s own type is typed `Key {}` and is outside the new key; drop it in the same migration",
                    r.name, r.name
                ),
            ));
        }
    }
    Ok(())
}

fn renames(op: &OperatorKind) -> bool {
    matches!(
        op,
        OperatorKind::RenameType(..)
            | OperatorKind::RenameRelation(..)
            | OperatorKind::RenameSet(..)
            | OperatorKind::Ctor(CtorOperator::Rename(..))
            | OperatorKind::Field(FieldOperator::Rename(..))
    )
}

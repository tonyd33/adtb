use super::field::{Applied, Maps};
use super::op::{Fail, Refused, Res, StateKey, broken, refuse, refuse_at};
use super::run::Run;
use super::undo::{Readded, Restructuring};
use super::*;
use crate::ast::{self, CtorOperator, FieldOperator, Fill, OperatorKind};
use crate::canon::Names;
use crate::evolve::ids::QualifiedName;
use crate::evolve::logged::Resolution;
use crate::evolve::model::inverse::Replayed;
use crate::evolve::model::inverse::{
    DeclOf, Inverse, Inverted, Late as Gone, PutBack, Recreated, Term, UNHELD, holding, recreate,
};
use crate::evolve::resolved::Reached;
use crate::evolve::{
    Clause, Cx, Failed, Logged, Replaying, Resolved, ResolvedField, ResolvedOp, Written,
};
use crate::parse::{Options, parse_migration};
use crate::schema::KeyKind;
use crate::span::{Diag, Span};

/// How a step of an inverse applies an operator of its text.
#[derive(Clone, Copy)]
pub(super) enum How<'a> {
    Written,
    /// A merge whose arms' fixed values tell its constructors apart.
    Derived,
    /// A move to the header of the field of each of these constructors.
    UpFrom(&'a [u64]),
}

/// What a revert's steps gather as they apply: each step, or why the first operator of their
/// texts that has no row maps has none, and the canonical form of the fill each `add field` or
/// move to the header among them takes, by the field.
pub(super) struct Undone {
    steps: Result<Vec<Stepped>, String>,
    fills: BTreeMap<u64, String>,
}

/// One step of a revert: the model after it, how it moves rows, and the operator it applies,
/// as its module, the text holding it and the operator, when it applies one.
#[derive(Debug)]
pub(super) struct Stepped {
    after: Model,
    maps: Vec<crate::evolve::RowMap>,
    applied: Option<ResolvedOp>,
}

impl Stepped {
    pub(super) fn after(&self) -> &Model {
        &self.after
    }

    pub(super) fn maps(&self) -> &[crate::evolve::RowMap] {
        &self.maps
    }

    /// Returns the step as a source step, `after` in place of its own model when given.
    pub(super) fn into_step(self, after: Option<&Model>) -> crate::evolve::Step {
        let after = after.unwrap_or(&self.after);
        crate::evolve::Step::new(after.after(), self.maps, self.applied, after.step_images())
    }
}

/// The steps of a revert, or why the first operator of its inverses that has no row maps has
/// none.
pub(super) type Steps = Result<Vec<Stepped>, String>;

impl Default for Undone {
    fn default() -> Undone {
        Undone {
            steps: Ok(Vec::new()),
            fills: BTreeMap::new(),
        }
    }
}

impl Undone {
    /// Add a step leaving `after` that moves rows as `maps` and applies `applied`; keep the
    /// first failure.
    fn step(&mut self, after: &Model, maps: Maps, applied: Option<ResolvedOp>) {
        let Ok(steps) = &mut self.steps else {
            return;
        };
        match maps {
            Ok(maps) => steps.push(Stepped {
                after: after.clone(),
                maps,
                applied,
            }),
            Err(why) => self.steps = Err(why),
        }
    }

    /// Add the steps of a revert applied among the steps; keep the first failure.
    fn append(&mut self, more: Steps) {
        match (&mut self.steps, more) {
            (Ok(all), Ok(more)) => all.extend(more),
            (Ok(_), Err(why)) => self.steps = Err(why),
            (Err(_), _) => {}
        }
    }

    /// Add a step leaving `after` that moves no rows and applies no operator.
    pub(super) fn unmapped(&mut self, after: &Model) {
        self.step(after, Ok(Vec::new()), None);
    }
}

/// A migration of the log applied again by the model.
pub(in crate::evolve) struct Replay {
    /// The model before its first operator, as the source before it is read.
    first: Model,
    /// The names of its text, or the copies a later operator rewrote before they were named.
    pub(in crate::evolve) names: Result<Names, Vec<Diag>>,
    pub(in crate::evolve) got: Migrated,
}

impl Replay {
    /// Returns the source before its first operator and after each.
    pub(in crate::evolve) fn states(&self) -> Vec<Source> {
        std::iter::once(&self.first)
            .chain(self.got.afters())
            .map(Model::replay_source)
            .collect()
    }
}

/// Returns the migration file of `logged`.
pub(in crate::evolve) fn logged_file(logged: &Logged) -> MigrationFile {
    MigrationFile {
        module: ast::Ident {
            text: logged.module().to_string(),
            span: Span::default(),
        },
        operators: logged.operators().to_vec(),
    }
}

impl Logged {
    /// Returns the migration applied again to the source before it, as
    /// [`Source::resolved`] and [`Logged::names`] give it, applying it once for this migration
    /// and every clone of it.
    pub(in crate::evolve) fn resolution(&self) -> Replaying<Resolution> {
        self.resolved_once(|| {
            let Replay { names, got, .. } = replay(self)?;
            Ok((got.resolved(), names?))
        })
    }
}

impl Source {
    /// Returns the operators of migration `number` of the log in ordinal order, each resolved as
    /// the migration applies again to the source before it.
    ///
    /// Fail with the operators whose data the source lacks, at their spans, or with the operands
    /// whose names do not resolve, or when the log holds no migration `number`.
    pub fn resolved(&self, number: u64) -> Replaying<Vec<ResolvedOp>> {
        self.resolving(number).map(|(ops, _)| ops)
    }

    /// Returns every object the operators of migration `number` name: as an operand, in a clause,
    /// or in a text they copy into the schema. A `revert k` of a migration `k` at a position of
    /// the log up to `upto` names what migration `k` named and created; one of a later migration
    /// names nothing.
    ///
    /// Fail as [`Source::resolved`] does.
    pub(in crate::evolve) fn named_by(
        &self,
        number: u64,
        upto: usize,
    ) -> Replaying<BTreeSet<Reached>> {
        let (ops, names) = self.resolving(number)?;
        let mut out: BTreeSet<Reached> = ops
            .iter()
            .flat_map(ResolvedOp::operands)
            .chain(
                names
                    .ids()
                    .map(|Obj { space, id }| Reached::Object(space, id)),
            )
            .collect();
        for op in &ops {
            if let Resolved::Revert { migration } = op.op {
                let k = self.at(migration)?;
                if k <= upto {
                    out.extend(self.named_by(migration, upto)?);
                    out.extend(self.created(k));
                }
            }
        }
        Ok(out)
    }

    /// Returns the position of migration `number` in the log.
    ///
    /// Fail when the log holds no migration `number`.
    fn at(&self, number: u64) -> Result<usize, Vec<Diag>> {
        self.log
            .iter()
            .position(|l| l.number() == number)
            .ok_or_else(|| {
                vec![Diag::new(
                    Span::default(),
                    format!("migration {number} is not in the log"),
                )]
            })
    }

    /// Returns the position in the log of the migration whose number `migration` spells.
    pub(in crate::evolve) fn logged_at(&self, migration: &str) -> Option<usize> {
        self.at(migration.parse().ok()?).ok()
    }

    /// Resolve migration `number` as [`Source::resolved`] does. Returns its operators resolved and
    /// the names of its text.
    fn resolving(&self, number: u64) -> Replaying<Resolution> {
        let logged = &self.log[self.at(number)?];
        let unavailable = self.unavailable(logged.operators());
        if !unavailable.is_empty() {
            return Err(Failed::Refused(unavailable));
        }
        logged.resolution()
    }

    /// Returns why each of `ops` that adopts release data this source lacks cannot be resolved.
    pub(in crate::evolve) fn unavailable(&self, ops: &[ast::Operator]) -> Vec<Diag> {
        ops.iter()
            .filter_map(|op| match &op.kind {
                OperatorKind::AdoptTzdb { from, .. } if !self.packages.contains_key(from) => {
                    Some(Diag::new(
                        op.span,
                        format!("the release data `{from}` is not available"),
                    ))
                }
                _ => None,
            })
            .collect()
    }
}

/// Apply migration `logged` again to the source before it.
///
/// Fail with the refusals of its operators that do not apply.
///
/// Fail with an internal diagnostic when the source before it does not lift or the model fails
/// on it.
pub(in crate::evolve) fn replay(logged: &Logged) -> Replaying<Replay> {
    let m = logged_file(logged);
    let got = migrated(logged.before(), &m, logged.text(), true).map_err(Failed::Broken)?;
    let refused: Vec<Diag> = got.refusals(&m).into_iter().map(|(_, d)| d).collect();
    if !refused.is_empty() || got.ops().iter().any(Result::is_err) {
        return Err(Failed::Refused(refused));
    }
    let mut first = got.start().clone();
    first.version += 1;
    first.expecting(&m);
    let names = match got.names() {
        Some(names) => names.clone(),
        None => Err(vec![Diag::new(
            Span::default(),
            "the logged migration does not check",
        )]),
    };
    Ok(Replay { first, names, got })
}

/// Returns the sources migration `logged` passes through as the model applies its operators
/// again, and the names of its text, each operand naming an object tied to its id; a refusal of
/// one of them is at `span`.
fn replayed(logged: &Logged, span: Span) -> Res<Replayed> {
    let replay = match replay(logged) {
        Ok(r) => r,
        Err(Failed::Broken(d)) => return Err(Fail::Broken(d.message)),
        Err(Failed::Refused(ds)) => {
            let why = ds
                .first()
                .map_or("an operator does not apply", |d| d.message.as_str());
            return refuse_at(span, format!("the log does not replay: {why}"));
        }
    };
    let states = replay.states();
    let Replay { names, got, .. } = replay;
    let models = std::iter::once(got.start().clone())
        .chain(got.afters().iter().cloned())
        .collect();
    let ops = got.inputs().iter().flatten().cloned().collect();
    Ok(Replayed {
        states,
        models,
        ops,
        spelling: names.map_err(Failed::Refused),
    })
}

/// Returns the refusal of the first of `ds`.
fn refused<T>(ds: &[Diag]) -> Res<T> {
    match ds.first() {
        Some(d) => Err(Fail::Refused(Refused::at(d.span, d.message.clone()))),
        None => broken("a refusal with no reason"),
    }
}

impl Model {
    /// Apply `revert migration`, with fills `fills`, as the inverses of the migration's
    /// operators, last first, through the model's own operators.
    pub(super) fn revert(
        &mut self,
        run: &mut Run,
        migration: &str,
        fills: &[(ast::FieldPath, Fill)],
    ) -> Res<Applied> {
        let mut src = self.source();
        let number = src.logged_at(migration).map(|pos| src.log[pos].number());
        let inverted = {
            let cx = Cx {
                src: &mut src,
                module: run.module().to_string(),
                text: run.text(),
                span: run.span(),
                copying: true,
                replaying: self.replaying.is_some(),
            };
            let failed = std::cell::RefCell::new(None);
            let inverted = cx.inverted_with(migration, fills, |logged| {
                replayed(logged, run.span()).map_err(|e| {
                    failed.replace(Some(e));
                    Failed::Refused(Vec::new())
                })
            });
            if let Some(e) = failed.into_inner() {
                return Err(e);
            }
            inverted
        };
        let Inverted {
            steps,
            late: gone,
            linked,
            filled,
        } = match inverted {
            Ok(i) => i,
            Err(Failed::Broken(d)) => return Err(Fail::Broken(d.message)),
            Err(Failed::Refused(ds)) => return refused(&ds),
        };
        let number = number.expect("a reverted migration is in the log");
        let ahead = self.ahead.clone();
        self.ahead.extend(linked.iter().map(AheadM::of));
        let mut undone = Undone::default();
        let applied = self.undo_all(run, steps, &gone, &mut undone);
        self.ahead = ahead;
        applied?;
        if let Err(why) = &undone.steps {
            return refuse(why.clone());
        }
        let after = self.ids().unwrap_or_else(|_| self.named_keys());
        let mut clauses = Vec::new();
        for key in &filled {
            let Some(key) = key else { continue };
            let Some(&field) = after.get(key).or_else(|| src.ids.get(key)) else {
                continue;
            };
            let Some(fill) = undone.fills.get(&field) else {
                return broken("a revert fill no operator of its inverses resolves");
            };
            clauses.push(Clause::Fill {
                field,
                fill: fill.clone(),
            });
        }
        run.reverted(undone.steps);
        Ok(Applied {
            resolved: Resolved::Revert { migration: number },
            clauses,
            maps: Ok(Vec::new()),
        })
    }

    /// Apply the steps of the inverse of each run of operators of a migration, last run first,
    /// `gone` holding the objects of the source after the reverted migration.
    fn undo_all(
        &mut self,
        run: &mut Run,
        steps: Vec<inverse::Undoing>,
        gone: &Gone,
        undone: &mut Undone,
    ) -> Res<()> {
        let mut again = self.replaying.clone().unwrap_or_default();
        let held = holding(&self.ids_now());
        for (s, (step, removed)) in steps.into_iter().enumerate().rev() {
            for (j, inv) in step.into_iter().enumerate() {
                let stepping = !matches!(
                    inv,
                    Inverse::Restructure { .. }
                        | Inverse::Apply { .. }
                        | Inverse::RestoreIndex { .. }
                        | Inverse::Rename { .. }
                        | Inverse::DropSet { .. }
                        | Inverse::AddSet { .. }
                        | Inverse::Replay { .. }
                );
                let restored = match &inv {
                    Inverse::RestoreRelation { module, name, .. } => {
                        Some((module.clone(), name.clone()))
                    }
                    _ => None,
                };
                let before = self.clone();
                self.undo(run, inv.mapped(&again), gone, undone)?;
                self.rebind(&before);
                self.settle_ids(run);
                if let Some((module, name)) = restored
                    && let Some(r) = self.relation_named(&module, &name)
                {
                    let by = Adder::Inverse(s, j);
                    self.mark(by, Added::As(r));
                    self.hold_added(by, r);
                }
                recreate(&mut again, &removed, &held, &self.ids_now());
                if stepping {
                    undone.unmapped(self);
                }
            }
        }
        self.carry_marks()
    }

    /// Returns the id of each object of the declarations by its key; of each named one alone
    /// while they do not build.
    fn ids_now(&self) -> BTreeMap<ObjectKey, u64> {
        self.ids().unwrap_or_else(|_| self.named_keys())
    }

    /// Returns the name of each named object, by the space of its id and the id.
    fn spellings(&self) -> BTreeMap<Obj, String> {
        self.named_keys()
            .into_iter()
            .filter_map(|(k, id)| {
                let name = k.name()?.to_string();
                Some((k.kind().space().obj(id), name))
            })
            .collect()
    }

    /// Returns `text` with each name spelled as the model names its object now, refusing as the
    /// inverse of operator text `of` when a later migration dropped one.
    pub(super) fn spell(&self, text: &Term, of: &str, gone: &Gone) -> Res<String> {
        self.spell_copies(text, of, gone).map(|w| w.text)
    }

    /// Returns `text` spelled as [`Model::spell`] does, with the ranges of the revert's text it
    /// copies.
    pub(super) fn spell_copies(&self, text: &Term, of: &str, gone: &Gone) -> Res<Written> {
        let now = self.spellings();
        let now: BTreeMap<Obj, &str> = now.iter().map(|(&o, n)| (o, n.as_str())).collect();
        match text.spelled(&now, gone, of) {
            Ok(w) => Ok(w),
            Err(why) => refuse(why),
        }
    }

    /// Apply one step of an inverse, `gone` holding the objects of the source after the reverted
    /// migration.
    fn undo(&mut self, run: &mut Run, inv: Inverse, gone: &Gone, undone: &mut Undone) -> Res<()> {
        self.gate(&inv, gone)?;
        match inv {
            Inverse::Restructure {
                drops,
                mut op,
                arms,
                adds,
                how,
                checks,
                of,
            } => {
                arms.into_iter().for_each(|(_, a)| op.append(a));
                let parts = Restructuring {
                    drops,
                    op,
                    adds,
                    how,
                    checks,
                };
                self.restructure(run, parts, &of, gone, undone)
            }
            Inverse::Apply { text, of } | Inverse::RestoreIndex { text, of, .. } => {
                let text = self.spell_copies(&text, &of, gone)?;
                self.undo_ops(run, run.module(), text, How::Written, &[], undone)
            }
            Inverse::Rename {
                object, word, to, ..
            } => {
                let Some(QualifiedName { module, name }) = self.spelled_obj(object) else {
                    return broken(UNHELD);
                };
                let text = format!("rename {word} {name} to {to}");
                self.undo_ops(run, &module, text.into(), How::Written, &[], undone)
            }
            Inverse::DropSet { set, .. } => {
                let Some(QualifiedName { module, name: set }) =
                    self.spelled_obj(Space::Set.obj(set))
                else {
                    return broken(UNHELD);
                };
                self.undo_ops(
                    run,
                    &module,
                    format!("drop set {set}").into(),
                    How::Written,
                    &[],
                    undone,
                )
            }
            Inverse::AddSet {
                relation,
                name,
                members,
                ..
            } => self.add_set_back(run, relation, &name, members, undone),
            Inverse::Unadd { ctor, record, .. } => self.unadd(run, ctor, record),
            Inverse::Readd {
                ty,
                ctor,
                name,
                text,
                after,
                joins,
                arms,
                of,
            } => {
                let text = self.spell(&text, &of, gone)?;
                let readded = Readded {
                    ty,
                    ctor,
                    name,
                    text,
                    after,
                    joins,
                    arms,
                };
                self.readd(run, readded, &of, gone)
            }
            Inverse::States { states, .. } => self.set_states(states),
            Inverse::Mark { rule, marking, .. } => {
                self.set_mark(rule, marking);
                Ok(())
            }
            Inverse::Grants { back, .. } => {
                crate::evolve::grant::hold(&mut self.grants, back);
                Ok(())
            }
            Inverse::Restore {
                module,
                kind,
                name,
                text,
                of,
            } => self.restore(run, &module, kind, &name, &text, &of, gone),
            Inverse::RestoreRelation {
                module,
                name,
                text,
                of,
                ..
            } => self.restore(run, &module, op::Kind::Relation, &name, &text, &of, gone),
            Inverse::Redeclare { decl, text, of } => {
                self.declare_back(decl, text.as_ref(), &of, gone)
            }
            Inverse::Module {
                name,
                present,
                installed,
                decls,
                of,
            } => {
                let mut spelled = Vec::new();
                for PutBack {
                    kind,
                    name: named,
                    text: d,
                } in decls
                {
                    spelled.push((kind, named, self.spell(&d, &of, gone)?));
                }
                self.restore_module(run, &name, present, installed, spelled)
            }
            Inverse::PlaceCtors {
                ty, order, placed, ..
            } => {
                self.place_ctors(ty, &order, &placed);
                Ok(())
            }
            Inverse::Unfilled { why, .. } => refuse(why),
            Inverse::Reorder {
                ty, ctor, order, ..
            } => self.reorder(ty, ctor, &order),
            Inverse::KeyClause { relation, text, of } => {
                let text = self.spell(&text, &of, gone)?;
                self.key_clause(relation, &text)
            }
            Inverse::Replay {
                logged,
                texts,
                again,
                of,
            } => self.replay(&logged, &texts, again, &of, gone, undone),
        }
    }

    /// Give declaration `decl` the text `text` as the inverse of operator text `of`, or remove it
    /// when it had none.
    fn declare_back(
        &mut self,
        decl: DeclOf,
        text: Option<&Term>,
        of: &str,
        gone: &Gone,
    ) -> Res<()> {
        let Some(item) = self.decl_of(decl) else {
            return broken(UNHELD);
        };
        match text {
            Some(text) => {
                let text = self.spell(text, of, gone)?;
                self.redeclare(item, &text)
            }
            None => {
                let before = self.clone();
                self.remove(item);
                self.rebind(&before);
                Ok(())
            }
        }
    }

    /// Returns the declaration of `decl`, when the model holds it.
    pub(super) fn decl_of(&self, decl: DeclOf) -> Option<Item> {
        let item = match decl {
            DeclOf::Store(v) => {
                self.stores.get(&v)?;
                Item::Store(v)
            }
            DeclOf::Object(kind, id) => {
                let candidates: &[Item] = match kind {
                    KeyKind::Type => &[Item::Type(id)],
                    KeyKind::Relation => &[Item::Relation(id)],
                    KeyKind::Set => &[Item::Set(id)],
                    KeyKind::Function => &[Item::Fn(id), Item::Aggregate(id)],
                    KeyKind::Constraint => &[Item::Constraint(id), Item::Check(id)],
                    _ => &[],
                };
                return candidates
                    .iter()
                    .copied()
                    .find(|&i| self.decl_at(i).is_some());
            }
        };
        self.decl_at(item).map(|_| item)
    }

    /// Apply operators given as text `text` in module `module` as `how` says, the revert being
    /// `run`'s operator, each declaration of `checks` taking its text within the last operator's
    /// step, before that operator first builds.
    pub(super) fn undo_ops(
        &mut self,
        run: &mut Run,
        module: &str,
        written: Written,
        how: How,
        checks: &[(Item, String)],
        undone: &mut Undone,
    ) -> Res<()> {
        let text = written.text.as_str();
        let head = format!("module {module}\n");
        let full = format!("{head}{text}");
        let m = match parse_migration(&full, Options::default()).ok() {
            Ok(m) => m,
            Err(ds) => {
                return refuse(format!(
                    "the inverse `{text}` does not apply: {}",
                    ds.first().map_or("", |d| d.message.as_str())
                ));
            }
        };
        let mut sub = Run::new(&m, &full).nested();
        let n = m.operators.len();
        for (k, op) in m.operators.iter().enumerate() {
            sub.begin(k, op.span);
            let before = self.clone();
            if k + 1 == n {
                self.restating = checks.to_vec();
            }
            let wrap = |why: &str| {
                format!(
                    "the inverse `{}` does not apply: {why}",
                    &full[op.span.range()]
                )
            };
            let applied = match (&op.kind, how) {
                (
                    OperatorKind::Ctor(CtorOperator::Merge {
                        ty,
                        sel,
                        into,
                        arms,
                        clauses,
                    }),
                    How::Derived,
                ) => op::Resolving::new(self, module)
                    .ty(ty)
                    .and_then(|t| {
                        self.merge(&mut sub, t, sel, into, arms.as_deref(), clauses, true)
                    })
                    .map(
                        |(
                            Applied {
                                resolved: op,
                                clauses,
                                maps,
                            },
                            _,
                        )| (ResolvedOp { op, clauses }, maps),
                    ),
                (
                    OperatorKind::Field(FieldOperator::Move { path, fill, .. }),
                    How::UpFrom(from),
                ) => self.move_up_from(&mut sub, path, from, fill.as_ref()).map(
                    |Applied {
                         resolved: op,
                         clauses,
                         maps,
                     }| (ResolvedOp { op, clauses }, maps),
                ),
                (kind, _) => self.operator(&mut sub, kind),
            };
            let (resolved, maps) = match applied {
                Ok(x) => x,
                Err(Fail::Refused(r)) => return refuse(wrap(r.why())),
                Err(other) => return Err(other),
            };
            sub.keep();
            if let Resolved::Field(
                ResolvedField::Add { field, fill, .. }
                | ResolvedField::Move {
                    field,
                    fill: Some(fill),
                    ..
                },
            ) = &resolved.op
            {
                undone.fills.insert(*field, fill.clone());
            }
            self.restate_held()?;
            self.rebind(&before);
            undone.step(self, maps.map_err(|why| wrap(&why)), Some(resolved));
        }
        let noted = sub.take_noted();
        let mut copied = Names::default();
        for (o, from) in &written.copies {
            let at = head.len() + o;
            copied.copy(&noted, at..at + from.len(), from.start);
        }
        run.note_names(copied);
        Ok(())
    }

    /// Add set `name` of relation variable `relation` with constructors `members` back.
    fn add_set_back(
        &mut self,
        run: &mut Run,
        relation: u64,
        name: &str,
        members: Vec<u64>,
        undone: &mut Undone,
    ) -> Res<()> {
        let (Some(rel), Some(module)) = (
            self.relations.get(&relation),
            self.module_of(Space::Shared.obj(relation)),
        ) else {
            return broken(UNHELD);
        };
        let (rel, module) = (rel.name.clone(), module.to_string());
        let mut ctors = Vec::new();
        for c in members {
            let Some(ctor) = self.ctors.get(&c) else {
                return broken(UNHELD);
            };
            ctors.push(ctor.name.clone());
        }
        let text = format!("add set {name} of {rel} = {}", ctors.join(" | "));
        self.undo_ops(run, &module, text.into(), How::Written, &[], undone)
    }

    /// Returns the module of object `obj` and its name as an operator naming it by its
    /// qualified name writes it, `None` when the model does not hold it.
    pub(super) fn spelled_obj(&self, obj: Obj) -> Option<QualifiedName> {
        let ty = |t: u64| -> Option<QualifiedName> {
            let m = self.module_of(Space::Shared.obj(t))?.to_string();
            let q = format!("{m}::{}", self.types.get(&t)?.name);
            Some(QualifiedName { module: m, name: q })
        };
        match obj {
            Obj {
                space: Space::Shared,
                id: x,
            } if self.types.contains_key(&x) => ty(x),
            Obj {
                space: Space::Shared,
                id: x,
            } if self.ctors.contains_key(&x) => {
                let c = &self.ctors[&x];
                let QualifiedName { module: m, name: t } = ty(c.ty)?;
                Some(QualifiedName {
                    module: m,
                    name: format!("{t}.{}", c.name),
                })
            }
            Obj {
                space: Space::Shared,
                id: x,
            } => {
                let r = self.relations.get(&x)?;
                let m = self.module_of(obj)?.to_string();
                Some(QualifiedName {
                    module: m.clone(),
                    name: format!("{m}::{}", r.name),
                })
            }
            Obj {
                space: Space::Set,
                id: x,
            } => {
                let set = self.sets.get(&x)?;
                let QualifiedName { module: m, name: r } =
                    self.spelled_obj(Space::Shared.obj(set.relation))?;
                Some(QualifiedName {
                    module: m,
                    name: format!("{} of {r}", set.name),
                })
            }
            Obj {
                space: Space::Field,
                id: x,
            } => {
                let f = self.fields.get(&x)?;
                let t = self.field_type(x)?;
                let QualifiedName { module: m, name: q } = ty(t)?;
                Some(match self.ctors.get(&f.owner) {
                    Some(c) if !matches!(self.types[&t].body, TypeBody::Record { .. }) => {
                        QualifiedName {
                            module: m,
                            name: format!("{q}.{}.{}", c.name, f.name),
                        }
                    }
                    _ => QualifiedName {
                        module: m,
                        name: format!("{q}.{}", f.name),
                    },
                })
            }
            _ => None,
        }
    }

    /// Set each write state of `states` to what it states.
    fn set_states(&mut self, states: Vec<(StateKey, Option<State>)>) -> Res<()> {
        let held = |s: &StateKey| match *s {
            StateKey::Relation(r, c) => {
                (self.relations.contains_key(&r) || self.stores.contains_key(&r))
                    && self.holds_ctor(c)
            }
            StateKey::Value(c) => self.ctors.contains_key(&c),
        };
        if !states.iter().all(|(s, _)| held(s)) {
            return broken(UNHELD);
        }
        for (s, state) in states {
            match (s, state) {
                (StateKey::Relation(r, c), Some(v)) => {
                    Arc::make_mut(&mut self.states).insert(
                        CtorOf {
                            relation: r,
                            ctor: c,
                        },
                        v,
                    );
                }
                (StateKey::Relation(r, c), None) => {
                    Arc::make_mut(&mut self.states).remove(&CtorOf {
                        relation: r,
                        ctor: c,
                    });
                }
                (StateKey::Value(c), Some(v)) => {
                    Arc::make_mut(&mut self.value_states).insert(c, v);
                }
                (StateKey::Value(c), None) => {
                    Arc::make_mut(&mut self.value_states).remove(&c);
                }
            }
        }
        Ok(())
    }

    /// Add declaration `text` of kind `kind` named `name` to module `module`, refusing while the
    /// module declares that name.
    fn restore(
        &mut self,
        run: &mut Run,
        module: &str,
        kind: op::Kind,
        name: &str,
        text: &Term,
        of: &str,
        gone: &Gone,
    ) -> Res<()> {
        if self.find(module, kind, name).is_some() {
            return refuse(format!(
                "module `{module}` already declares {} `{name}`",
                kind.word()
            ));
        }
        let text = self.spell(text, of, gone)?;
        self.push_decl(run, module, kind, name, text)
    }

    /// Add declaration `text`, of kind `kind` named `name`, to module `module` after the others:
    /// lifted when the declarations build with it, else held.
    fn push_decl(
        &mut self,
        run: &mut Run,
        module: &str,
        kind: op::Kind,
        name: &str,
        text: String,
    ) -> Res<()> {
        let decl = crate::evolve::SourceDecl {
            module: module.to_string(),
            text,
        };
        let at = crate::span::FileId::at(self.decls.len());
        match self.build_adopting(std::slice::from_ref(&decl), &run.ahead(self)) {
            Ok(built) => {
                let Some(d) = built.decl(at) else {
                    return broken("a restored declaration that does not parse alone");
                };
                let names = built.names(at);
                let ahead = built.ahead_ranges(at);
                lift::Lifting::new(built.schema(), at, built.text(at), &names, &ahead, module)
                    .decl(self, d)
                    .map_err(Fail::Broken)?;
                Ok(())
            }
            Err(_) => {
                self.hold_text(module, kind, name, decl.text, false);
                Ok(())
            }
        }
    }

    /// Set each declaration [`Model::restating`] holds that is still declared to its text.
    pub(super) fn restate_held(&mut self) -> Res<()> {
        for (item, text) in std::mem::take(&mut self.restating) {
            if self.decl_at(item).is_some() {
                self.redeclare(item, &text)?;
            }
        }
        Ok(())
    }

    /// Set declaration `item` to text `text`, its terms lifted again once the declarations
    /// build.
    pub(super) fn redeclare(&mut self, item: Item, text: &str) -> Res<()> {
        let body = match item {
            Item::Fn(f) | Item::Aggregate(f) => self.functions.get_mut(&f),
            Item::Constraint(c) | Item::Check(c) => self.denials.get_mut(&c),
            _ => return broken("a declaration other than a body set back by a revert"),
        };
        let Some(body) = body else {
            return broken("a body the model does not hold");
        };
        let Some(at) = name_end(text, &body.name) else {
            return broken("a body set back whose text does not name it");
        };
        body.rest = Term::text(&text[at..]);
        if !self.unlifted.contains(&item) {
            self.unlifted.push(item);
        }
        Ok(())
    }

    /// Add module `name` with declarations `decls`, each its kind, name and text, or without
    /// `present` remove it, as the inverse of adding, dropping, installing or uninstalling it.
    fn restore_module(
        &mut self,
        run: &mut Run,
        name: &str,
        present: bool,
        installed: bool,
        decls: Vec<(op::Kind, String, String)>,
    ) -> Res<()> {
        if present {
            self.modules.insert(name.to_string());
            for (kind, named, t) in decls {
                self.push_decl(run, name, kind, &named, t)?;
            }
            if installed {
                self.installed.insert(name.to_string());
            }
            return Ok(());
        }
        if installed {
            let _uninstalled = self.uninstall(&ast::Ident {
                text: name.to_string(),
                span: run.span(),
            })?;
            return Ok(());
        }
        if self.decls.iter().any(|d| d.module == name) {
            return refuse(format!(
                "`drop module {name}` is refused while the module holds a declaration"
            ));
        }
        self.modules.remove(name);
        self.installed.remove(name);
        Ok(())
    }

    /// Apply a logged migration's operators again as text `text`, its module header included,
    /// `again` mapping each object a `revert` among them names to the id the inverted operator
    /// created it again under.
    fn replay(
        &mut self,
        logged: &Logged,
        texts: &[Term],
        again: Recreated,
        of: &str,
        gone: &Gone,
        undone: &mut Undone,
    ) -> Res<()> {
        let ahead = self.ahead.clone();
        self.expecting(&logged_file(logged));
        let replaying = self.replaying.replace(again);
        let mut out = Ok(());
        for (k, spelled) in texts.iter().enumerate() {
            let text = match self.spell(spelled, of, gone) {
                Ok(t) => t,
                Err(e) => {
                    out = Err(e);
                    break;
                }
            };
            let m = match parse_migration(&text, Options::default()).ok() {
                Ok(m) => m,
                Err(ds) => {
                    let shown: Vec<String> = ds.into_iter().map(|d| d.message).collect();
                    out = refuse(format!(
                        "the inverse of `{of}` does not parse: {}",
                        shown.join("; ")
                    ));
                    break;
                }
            };
            let Some(op) = m.operators.first() else {
                out = broken("a replayed operator's text holds no operator");
                break;
            };
            let mut sub = Run::new(&m, &text).nested();
            sub.begin(k, op.span);
            let before = self.clone();
            match self.operator(&mut sub, &op.kind) {
                Ok((r, maps)) => {
                    if let Resolved::AddRelation { relation, .. } = &r.op {
                        let relation = *relation;
                        self.mark(Adder::Operator(k), Added::As(relation));
                        self.hold_added(Adder::Operator(k), relation);
                    }
                    self.rebind(&before);
                    match sub.keep() {
                        Some(steps) => undone.append(steps),
                        None => undone.step(self, maps, Some(r)),
                    }
                }
                Err(e) => {
                    out = Err(e);
                    break;
                }
            }
        }
        self.replaying = replaying;
        self.ahead = ahead;
        out
    }

    /// Put each constructor of `placed` of type `ty`, in turn, after the nearest constructor
    /// before it in `order` the type holds, else first.
    fn place_ctors(&mut self, ty: u64, order: &[u64], placed: &[u64]) {
        let Some(TypeBody::Ctors(list)) = self.types.get_mut(&ty).map(|t| &mut t.body) else {
            return;
        };
        for x in placed {
            let (Some(at), Some(k)) = (
                list.iter().position(|c| c == x),
                order.iter().position(|c| c == x),
            ) else {
                continue;
            };
            let c = list.remove(at);
            let anchor = order[..k]
                .iter()
                .rev()
                .find_map(|y| list.iter().position(|c| c == y));
            list.insert(anchor.map_or(0, |p| p + 1), c);
        }
    }

    /// Put the fields of constructor `ctor` of type `ty`, or of its header, in `order`.
    fn reorder(&mut self, ty: u64, ctor: Option<u64>, order: &[u64]) -> Res<()> {
        if ctor.is_some_and(|c| !self.ctors.contains_key(&c)) {
            return Ok(());
        }
        let fields: Vec<u64> = order
            .iter()
            .copied()
            .filter(|f| self.fields.contains_key(f))
            .collect();
        if !self.types.contains_key(&ty) {
            return broken(UNHELD);
        }
        let part = match (&self.types[&ty].body, ctor) {
            (TypeBody::Record { ctor }, _) => Some(*ctor),
            (_, c) => c,
        };
        let list = match part {
            Some(c) => &mut self.ctors.get_mut(&c).expect("the constructor").fields,
            None => &mut self.types.get_mut(&ty).expect("the type").header,
        };
        if let Some(list) = list {
            list.sort_by_key(|f| fields.iter().position(|x| x == f).unwrap_or(usize::MAX));
        }
        Ok(())
    }
}

/// Returns the offset in declaration text `text` just past its name `name`.
fn name_end(text: &str, name: &str) -> Option<usize> {
    let toks = crate::lex::lex(text).0;
    toks.iter()
        .find(|t| &text[t.span.range()] == name)
        .map(|t| t.span.end as usize)
}

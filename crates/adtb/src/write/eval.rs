use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use adtb_file::Record;
use adtb_lang::capability::RootKind;
use adtb_lang::kernel::{CaseArm, Form, Kind, Terms, Tm, Valid, ValidTerms, Var};
use adtb_lang::limit::Purse;
use adtb_lang::schema::{Committed, Generator, Schema, Stage};
use adtb_lang::types::{RelId, Ty, TypeId};

use crate::exec::ctors;
use crate::exec::{self, Footprint, Held, Val, from_stored_row, to_key};
use crate::plan::Node;
use crate::plan::{IndexId, repr};
use crate::runtime::{Instant, Runtime};

use super::apply::UndoLog;
use super::change::{ChangeSet, RowCounts};
use super::fresh::{self, Occurrences};
use super::held::{HeldTerm, HeldTerms, Planning, Runs};
use super::input::{self, Input, Local, temp_key};
use super::keyed::KeyRow;
use super::schema::{FoundBy, RefField, Rel};
use super::violation::{Violations, refuse, violate_key};
use super::{Broken, Counts, Database, Done, Error, Rejection, TermKind, Txn};
use adtb_sys::lock::Lock;

pub(super) type Env = BTreeMap<Var, Val>;

/// One effect of a write.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Eff {
    Ins(RelId, Val),
    Del(RelId, Val),
    Rep(RelId, Val, Val),
}

impl Eff {
    fn rel(&self) -> RelId {
        match self {
            Eff::Ins(r, _) | Eff::Del(r, _) | Eff::Rep(r, ..) => *r,
        }
    }
}

impl Footprint for Eff {
    fn footprint(&self) -> usize {
        match self {
            Eff::Ins(r, v) | Eff::Del(r, v) => r.footprint() + v.footprint(),
            Eff::Rep(r, v, n) => r.footprint() + v.footprint() + n.footprint(),
        }
    }
}

/// The effects of a statement's writes, held in the grant of its rows.
pub(super) type Effects = Held<BTreeSet<Eff>>;

/// Rows of a relation by key, each with its constructor, held in a statement's grant.
pub(super) type Referring = Held<BTreeMap<Val, (u32, Val)>>;

/// The arena a term belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Arena {
    Statement,
    /// The normal program, in a root of the kind given.
    Program(RootKind),
}

impl Footprint for Arena {
    fn footprint(&self) -> usize {
        size_of::<Arena>()
    }
}

/// A term planned with the variables bound around it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PlanKey {
    arena: Arena,
    term: Tm,
    bound: Vec<Var>,
}

/// One statement of a transaction.
pub(super) struct Stmt<'a, R: Runtime> {
    pub db: &'a Database<R>,
    pub tx: &'a Txn,
    /// The database's schema, or one extending it with the transaction's temp relations.
    schema: &'a Committed,
    terms: ValidTerms,
    /// The kind of root the statement's terms were normalised as.
    kind: RootKind,
    /// The normal program of each earlier version a read of the past in the statement was
    /// typed at.
    pasts: crate::plan::Pasts<'a>,
    /// What each variable standing for a temp relation's rows or a file scan stands for.
    inputs: BTreeMap<Var, Input>,
    /// The records of each file scan.
    scans: RefCell<BTreeMap<Var, Vec<Record<Val>>>>,
    /// Why each file scan holding a record that does not convert fails.
    unconverted: RefCell<BTreeMap<Var, exec::Error>>,
    /// What the transaction holds outside the file, while the statement runs.
    local: RefCell<Local>,
    fresh: Occurrences,
    root: Tm,
    clock: i64,
    caller: Option<Val>,
    tally: Option<Arc<super::QueryTally>>,
    pub options: exec::Options,
    pub stop: super::Stop,
    /// The grant the statement's reads and executions take their memory from.
    grant: Arc<exec::Grant>,
    /// The grant the statement holds the rows it touches in: its call's, or one of no limit.
    rows_in: Arc<exec::Grant>,
    /// The spill file of the statement's own reads.
    spill: exec::Spill<R>,
    pub store: Arc<exec::Store<R>>,
    drawn: RefCell<Held<Drawn>>,
    /// The values the runs of its item keep, and the item's position.
    kept: Option<(Arc<Kept>, usize)>,
    load: Cell<Option<i64>>,
    /// The position of the record of a file its rows are computed for, while each is on its own.
    pub(super) record: Cell<Option<i64>>,
    pub undo: RefCell<UndoLog>,
    plans: RefCell<HashMap<PlanKey, Arc<exec::Program>>>,
    planning: Planning<'a>,
    /// What the plans of its own terms pay from, `None` where no text pays.
    purse: Option<&'a Purse>,
    /// What each write and block term did over its runs, when the statement is metered.
    meters: Option<exec::Meters<Tm>>,
    /// The rows it writes, kept when it began while a compaction keeps commits' changes.
    changes: RefCell<super::compacting::StmtRows>,
}

impl Rel {
    /// Returns the key of `row`, a row of this relation variable.
    pub(super) fn key_of(&self, row: &Val) -> Result<Val, Error> {
        let at = &self.ctors[row.ctor_of()? as usize].key_at;
        let fs = row.fields()?;
        Ok(if self.single_key {
            fs[at[0]].clone()
        } else {
            Val::record(at.iter().map(|i| fs[*i].clone()).collect())
        })
    }
}

/// The value drawn for each placeholder of each arena.
type Drawn = BTreeMap<(Arena, Val), Val>;

/// The values the items of a text drew, each by its item and its placeholder, which a rerun of the
/// text draws again.
#[derive(Debug, Default)]
pub(crate) struct Kept(Lock<BTreeMap<usize, Drawn>>);

impl Kept {
    /// Returns the value of placeholder `p` of `arena` kept for item `item`, else what `draw`
    /// draws, kept for it from now on.
    fn drawn<R: Runtime>(
        &self,
        rt: &R,
        item: usize,
        arena: Arena,
        p: Val,
        draw: impl FnOnce() -> Result<Val, Error>,
    ) -> Result<Val, Error> {
        let key = (arena, p);
        let kept = self
            .0
            .lock(rt)
            .get(&item)
            .and_then(|d| d.get(&key).cloned());
        if let Some(v) = kept {
            return Ok(v);
        }
        let v = draw()?;
        let mut items = self.0.lock(rt);
        let kept = items.entry(item).or_default().entry(key).or_insert(v);
        Ok(kept.clone())
    }
}

impl<'a, R: Runtime> Stmt<'a, R> {
    pub(super) fn new(
        db: &'a Database<R>,
        tx: &'a Txn,
        text: super::Text<'a>,
        root: Tm,
        options: exec::Options,
        stop: super::Stop,
        grant: Arc<exec::Grant>,
        rows: Arc<exec::Grant>,
    ) -> Result<Self, Error> {
        let schema = text.schema;
        let mut terms = Terms::extending(Arc::clone(text.terms));
        let mut fresh = Occurrences::new();
        let root = fresh::rewrite(
            schema,
            &mut terms,
            root,
            &[],
            text.items.by_record(),
            &mut fresh,
        );
        let (root, inputs) = input::rewrite(schema, &mut terms, root);
        let free = text
            .params
            .iter()
            .map(|(v, _)| *v)
            .chain(inputs.keys().copied())
            .collect();
        let terms = ValidTerms::new(schema, terms, &[(root, free)]).map_err(Broken::IllTyped)?;
        let scans_files = (inputs.values()).any(|i| matches!(i, Input::File { .. }));
        let rows_in = if scans_files {
            super::grant::unbounded()
        } else {
            rows
        };
        Ok(Stmt {
            db,
            tx,
            schema,
            terms,
            kind: text.items.kind(),
            pasts: text.items.pasts(),
            inputs,
            scans: RefCell::default(),
            unconverted: RefCell::default(),
            local: RefCell::default(),
            fresh,
            root,
            clock: text.clock,
            caller: text.caller.cloned(),
            tally: tx.tally(),
            options,
            spill: exec::Spill::new(
                db.pager.drives(),
                grant.clone(),
                options.spill_bytes,
                stop.halt(),
            ),
            stop,
            grant,
            store: db.store(tx),
            drawn: RefCell::new(rows_in.held()),
            kept: None,
            undo: RefCell::new(UndoLog::new(&rows_in)),
            changes: RefCell::new(super::compacting::StmtRows::of(db)),
            rows_in,
            load: Cell::default(),
            record: Cell::default(),
            plans: RefCell::default(),
            planning: match text.items.origin() {
                super::Origin::AdHoc(_) => Planning::Fresh,
                super::Origin::Registered(runs) => Planning::Held(runs),
            },
            purse: match text.items.origin() {
                super::Origin::AdHoc(purse) => Some(purse),
                super::Origin::Registered(_) => None,
            },
            meters: None,
        })
    }

    /// Returns the statement tallying what each of its operators does as it runs.
    pub(super) fn metering(self) -> Self {
        Stmt {
            meters: Some(exec::Meters::default()),
            ..self
        }
    }

    /// Returns the statement drawing the values `kept` holds for item `item` and keeping there each
    /// other one it draws.
    pub(super) fn keeping(self, kept: Arc<Kept>, item: usize) -> Self {
        Stmt {
            kept: Some((kept, item)),
            ..self
        }
    }

    pub(super) fn metered(&self) -> bool {
        self.meters.is_some()
    }

    /// Add to the tally of write term `t` a run that started at `since` and added `rows` effects.
    fn meter(&self, t: Tm, since: Instant, rows: usize) {
        if let Some(m) = &self.meters {
            m.add(
                &self.db.rt,
                t,
                rows,
                self.db.rt.now().saturating_since(since),
            );
        }
    }

    /// Returns `n`, the operators of write term `t`, with what `t` did when the statement is
    /// metered.
    pub(super) fn ran(&self, mut n: Node, t: Tm) -> Node {
        if let Some(m) = &self.meters {
            n.actual = Some(m.read(&self.db.rt).get(&t).actual());
        }
        n
    }

    /// Returns the grant the statement's reads and executions take their memory from.
    pub(super) fn grant(&self) -> &Arc<exec::Grant> {
        &self.grant
    }

    /// Returns the grant the statement holds the rows it touches in.
    pub(super) fn rows_in(&self) -> &Arc<exec::Grant> {
        &self.rows_in
    }

    /// Returns a statement that only reads, under `grant`.
    pub(super) fn reader(db: &'a Database<R>, tx: &'a Txn, grant: Arc<exec::Grant>) -> Self {
        let (terms, root) = ValidTerms::unit(&db.schema);
        Stmt {
            db,
            tx,
            schema: &db.schema,
            terms,
            kind: RootKind::Adhoc,
            pasts: crate::plan::Pasts::default(),
            inputs: BTreeMap::new(),
            scans: RefCell::default(),
            unconverted: RefCell::default(),
            local: RefCell::default(),
            fresh: Occurrences::new(),
            root,
            clock: 0,
            caller: None,
            tally: None,
            options: db.options,
            stop: super::Stop::unwaiting(),
            spill: exec::Spill::new(
                db.pager.drives(),
                grant.clone(),
                db.options.spill_bytes,
                exec::Stop::default(),
            ),
            drawn: RefCell::new(grant.held()),
            kept: None,
            undo: RefCell::new(UndoLog::new(&grant)),
            rows_in: grant.clone(),
            grant,
            store: db.store(tx),
            load: Cell::default(),
            record: Cell::default(),
            plans: RefCell::default(),
            planning: Planning::Fresh,
            purse: None,
            meters: None,
            changes: RefCell::new(super::compacting::StmtRows::none()),
        }
    }

    pub(super) fn rel(&self, r: RelId) -> &'a Rel {
        self.db
            .rels
            .get(&r)
            .unwrap_or_else(|| panic!("the catalog describes relation {r:?}"))
    }

    fn arena(&self, a: Arena) -> Valid<'_> {
        match a {
            Arena::Statement => self.terms.valid(),
            Arena::Program(_) => self.db.program.valid(),
        }
    }

    /// Run the statement, each variable of `params` bound, over `local`, what its transaction
    /// holds outside the file.
    ///
    /// On an `Err`, `local` may hold scans of the statement and changes to temp relations of
    /// its writes, and the statement's effects on the file are left for [`undo`](Stmt::undo).
    pub(super) fn run(&self, params: &[(Var, Val)], local: &mut Local) -> Result<Done, Error> {
        std::mem::swap(&mut *self.local.borrow_mut(), local);
        let out = self.run_here(params);
        std::mem::swap(&mut *self.local.borrow_mut(), local);
        out
    }

    fn run_here(&self, params: &[(Var, Val)]) -> Result<Done, Error> {
        let mut env: Env = params.iter().cloned().collect();
        let _inputs = self.bind_inputs(&mut env)?;
        let mut effects: Effects = self.rows_in.held();
        let t = self.root;
        let result = match self.terms.kind(t).as_transact() {
            Some((b, _)) => {
                let since = self.db.rt.now();
                let v = self.block(b, &env, &mut effects)?;
                self.meter(t, since, effects.len());
                v
            }
            None if *self.terms.ty(t) == Ty::Change => {
                self.write(t, &env, &mut effects)?;
                self.grant.hold(Val::record(Vec::new()))?
            }
            None => {
                return Ok(Done {
                    result: self.eval(Arena::Statement, t, &env)?,
                    inserted: Counts::new(),
                    deleted: Counts::new(),
                    rows: super::compacting::Taken::default(),
                });
            }
        };
        let temps = effects.split_off_where(|e| self.schema.temp_id(e.rel()).is_some());
        let RowCounts {
            mut inserted,
            mut deleted,
        } = self.boundary(effects)?;
        self.local.borrow_mut().apply(self.schema, temps.iter())?;
        let mut set = ChangeSet::new(&self.rows_in);
        for e in temps {
            match e {
                Eff::Ins(r, v) => set.insert(r, v)?,
                Eff::Del(r, v) => set.delete(r, v)?,
                Eff::Rep(r, v, n) => {
                    set.delete(r, v)?;
                    set.insert(r, n)?;
                }
            }
        }
        set.normalise();
        let RowCounts {
            inserted: plus,
            deleted: minus,
        } = set.counts();
        inserted.extend(plus);
        deleted.extend(minus);
        Ok(Done {
            result,
            inserted,
            deleted,
            rows: self.changes.borrow_mut().take(),
        })
    }

    /// Bind in `env` the variable of each read of a temp relation to its rows, and of each file
    /// scan to its rows when every record converts. Returns the rows bound, held in the grant of
    /// the statement's rows.
    fn bind_inputs(&self, env: &mut Env) -> Result<Vec<Held<Val>>, Error> {
        let bound: BTreeSet<Var> = env.keys().copied().collect();
        let mut facts = crate::plan::Facts::default();
        let mut held = Vec::new();
        let mut hold = |env: &mut Env, v: Var, rows: BTreeSet<Val>| -> Result<(), Error> {
            let rows = self.rows_in.hold(Val::set(rows))?;
            env.insert(v, (*rows).clone());
            held.push(rows);
            Ok(())
        };
        for (v, input) in &self.inputs {
            match input {
                Input::Temp { id, ctors, .. } => {
                    let rows = self.local.borrow().rows(*id, ctors.as_ref())?;
                    hold(env, *v, rows)?;
                }
                Input::Volatile { rel, ctors } => {
                    let mut rows = BTreeSet::new();
                    for row in self.db.volatile_rows(*rel)? {
                        let c = row.ctor_of()?;
                        if ctors.as_ref().is_none_or(|s| s.contains(&c)) {
                            rows.insert(row);
                        }
                    }
                    hold(env, *v, rows)?;
                }
                Input::File {
                    format,
                    path,
                    row,
                    pins,
                } => {
                    if !(facts.free(&self.terms, *path).iter()).all(|v| bound.contains(v)) {
                        return Err(Error::Exec(exec::Error::Unsupported(
                            "a file scan whose path depends on a row".into(),
                        )));
                    }
                    let Val::Text(at) = self.eval(Arena::Statement, *path, env)?.into_inner()
                    else {
                        return Err(Broken::ScanPathNotText.into());
                    };
                    let named = match pins {
                        Some(v) => Some(input::named_at(self.schema, &self.db.source, *v, &at)?),
                        None => None,
                    };
                    let records = self.local.borrow_mut().scan(
                        named.as_ref().unwrap_or(self.schema),
                        &self.db.files,
                        self.stop.confined,
                        *format,
                        &at,
                        row,
                    )?;
                    let mut rows = BTreeSet::new();
                    let mut failed = None;
                    for r in &records {
                        match &r.row {
                            Ok(x) => {
                                rows.insert(x.clone());
                            }
                            Err(detail) => {
                                failed = Some(exec::Error::Rejected {
                                    source: r.source.clone(),
                                    line: r.line,
                                    detail: detail.clone(),
                                });
                                break;
                            }
                        }
                    }
                    match failed {
                        Some(why) => {
                            self.unconverted.borrow_mut().insert(*v, why);
                        }
                        None => hold(env, *v, rows)?,
                    }
                    self.scans.borrow_mut().insert(*v, records);
                }
            }
        }
        Ok(held)
    }

    /// Returns the value of term `t` of arena `a` in `env`, its placeholders filled, held in the
    /// statement's grant.
    pub(super) fn eval(&self, a: Arena, t: Tm, env: &Env) -> Result<Held<Val>, Error> {
        if a == Arena::Statement {
            let unconverted = self.unconverted.borrow();
            let mut facts = crate::plan::Facts::default();
            if let Some(why) = unconverted
                .iter()
                .find_map(|(v, why)| facts.mentions(&self.terms, t, &[*v]).then_some(why))
            {
                return Err(Error::Exec(why.clone()));
            }
        }
        let params: Vec<Var> = env.keys().copied().collect();
        let key = PlanKey {
            arena: a,
            term: t,
            bound: params,
        };
        let cached = self.plans.borrow().get(&key).cloned();
        let program = match cached {
            Some(p) => p,
            None => {
                let x = match a {
                    Arena::Statement => self.statement_program(t)?,
                    Arena::Program(kind) => {
                        let x = (self.db).program(
                            self.schema,
                            self.arena(a),
                            t,
                            kind,
                            self.pasts,
                            &self.stop,
                        )?;
                        Arc::new(if self.metered() { x.metered() } else { x })
                    }
                };
                self.plans.borrow_mut().insert(key, x.clone());
                x
            }
        };
        let mut draws = Arc::new(exec::Draws::default());
        loop {
            let mut call = self
                .db
                .call(&self.store, self.options, &self.stop, &self.grant)?
                .drawing(draws.clone());
            if let (Arena::Statement, Some(tally)) = (a, &self.tally) {
                let heaps = program.reads().heaps.iter().copied();
                let reads =
                    super::query_stats::HeapReads::new(self.db.rt.clone(), tally.clone(), heaps);
                call = call.counting(Arc::new(reads));
            }
            let bound = (program.clone()).bind(self.caller.clone(), |v| env.get(&v).cloned())?;
            let v = exec::execute(self.db.rt.clone(), bound, call);
            let undrawn = draws.undrawn();
            if undrawn.is_empty() {
                return v?.try_map(|v| self.fill(a, v));
            }
            let mut next = draws.restarted();
            for p in undrawn {
                let value = self.fill(a, p.clone())?;
                next.draw(p, value);
            }
            draws = Arc::new(next);
        }
    }

    /// Returns the program the statement ran term `t` of its own arena with, else the one it
    /// would run it with.
    pub(super) fn program_of(&self, t: Tm) -> Result<Arc<exec::Program>, Error> {
        let ran = (self.plans.borrow().iter())
            .find(
                |(
                    PlanKey {
                        arena: a, term: at, ..
                    },
                    _,
                )| *a == Arena::Statement && *at == t,
            )
            .map(|(_, p)| p.clone());
        if let Some(p) = ran {
            return Ok(p);
        }
        self.statement_program(t)
    }

    /// Returns the plan and program of term `t` of the statement's own arena, its text paying for
    /// them. Every other plan the statement makes is of terms the schema holds, and no text pays.
    fn own_term(&self, t: Tm) -> Result<HeldTerm, Error> {
        let terms = self.arena(Arena::Statement);
        let plan = || {
            let plan = (self.db).plan(self.schema, terms, t, self.kind, self.pasts)?;
            self.db.held_term(self.schema, plan, &self.stop)
        };
        match self.purse {
            Some(purse) => purse.pay(plan),
            None => plan(),
        }
    }

    /// Plan term `t` of the statement's own arena into what it holds, or keep the error planning it
    /// fails with, when it holds what it plans and holds nothing for `t` yet.
    pub(super) fn hold_term(&self, t: Tm) {
        let Planning::Holding(terms) = &self.planning else {
            return;
        };
        if terms.borrow().contains_key(&t) {
            return;
        }
        let held = self.own_term(t);
        terms.borrow_mut().insert(t, held);
    }

    /// Keep the plan and program of each term of its own arena it plans from now on, or the
    /// error planning it fails with.
    pub(super) fn hold_plans(&mut self) {
        self.planning = Planning::Holding(RefCell::default());
    }

    /// Returns what it kept of the terms it planned since [`Stmt::hold_plans`], `None` when it
    /// kept nothing, and keep nothing more.
    pub(super) fn take_held(&mut self) -> Option<HeldTerms> {
        match std::mem::replace(&mut self.planning, Planning::Fresh) {
            Planning::Holding(terms) => Some(terms.into_inner()),
            other => {
                self.planning = other;
                None
            }
        }
    }

    /// Returns the program of term `t` of the statement's own arena: the one its registered
    /// call holds, else one it plans, metered when the statement is.
    ///
    /// Fail with `Broken::Unheld` when its call holds no program of `t`, and with the error its
    /// planning failed with when its call has no plan.
    fn statement_program(&self, t: Tm) -> Result<Arc<exec::Program>, Error> {
        match &self.planning {
            Planning::Held(Runs::Held(held)) => {
                let held = held.term(t)?;
                if self.metered() {
                    let program = (self.db).compiled(self.schema, held.plan(), &self.stop)?;
                    return Ok(Arc::new(program.metered()));
                }
                Ok(held.program().clone())
            }
            Planning::Held(Runs::Unplanned(e)) => Err(e.clone()),
            Planning::Holding(terms) => {
                self.hold_term(t);
                let terms = terms.borrow();
                let held = terms.get(&t).ok_or(Broken::Unreachable)?;
                held.as_ref()
                    .map(|h| h.program().clone())
                    .map_err(Error::clone)
            }
            Planning::Fresh => {
                let program = self.own_term(t)?.into_program();
                Ok(match self.metered() {
                    true => Arc::new(
                        Arc::try_unwrap(program)
                            .map_err(|_| Broken::Unreachable)?
                            .metered(),
                    ),
                    false => program,
                })
            }
        }
    }

    pub(super) fn schema(&self) -> &'a Committed {
        self.schema
    }

    pub(super) fn terms(&self) -> &Terms {
        &self.terms
    }

    pub(super) fn root(&self) -> Tm {
        self.root
    }

    pub(super) fn input(&self, v: &Var) -> Option<&Input> {
        self.inputs.get(v)
    }

    /// Returns the terms of its own arena the statement evaluates from: its root and the path
    /// of each file it scans.
    pub(super) fn sources(&self) -> impl Iterator<Item = Tm> + '_ {
        let paths = self.inputs.values().filter_map(|i| match i {
            Input::File { path, .. } => Some(*path),
            Input::Temp { .. } | Input::Volatile { .. } => None,
        });
        std::iter::once(self.root).chain(paths)
    }

    /// Returns the records file scan `scan` read.
    pub(super) fn scan_records(&self, scan: Var) -> Result<Vec<Record<Val>>, Error> {
        let scans = self.scans.borrow();
        Ok(scans.get(&scan).cloned().ok_or(Broken::ScanUnread)?)
    }

    pub(super) fn local(&self) -> &RefCell<Local> {
        &self.local
    }

    /// Returns the `load` the statement drew, `None` until it draws one.
    pub(super) fn drawn_load(&self) -> &Cell<Option<i64>> {
        &self.load
    }

    /// Returns `v`, a value of arena `a`, with every placeholder replaced by its drawn value.
    fn fill(&self, a: Arena, v: Val) -> Result<Val, Error> {
        let occurrences = match a {
            Arena::Statement => &self.fresh,
            Arena::Program(_) => &self.db.program_fresh,
        };
        let mut draw = |occ: u32, p: &Val, row: Option<&Val>| {
            let of = occurrences[&occ];
            let p = of.drawn_by(p, row, self.record.get())?;
            let key = (a, p.clone());
            if let Some(v) = self.drawn.borrow().get(&key) {
                return Ok(v.clone());
            }
            let (g, r) = (of.generator, of.rel);
            let v = match &self.kept {
                Some((kept, item)) => kept.drawn(&self.db.rt, *item, a, p, || self.draw(g, r))?,
                None => self.draw(g, r)?,
            };
            self.drawn.borrow_mut().insert(key, v.clone())?;
            Ok(v)
        };
        fresh::fill(v, &mut draw)
    }

    fn draw(&self, g: Generator, r: RelId) -> Result<Val, Error> {
        Ok(match g {
            Generator::Clock => Val::Instant(self.clock),
            Generator::Sequence => Val::Int(self.db.next_sequence(r)?),
            Generator::Uuidv7 => {
                let ms = self.clock.div_euclid(1000) as u64;
                let n = self.db.uuids.fetch_add(1, Ordering::Relaxed);
                let mut b = [0u8; 16];
                b[..6].copy_from_slice(&ms.to_be_bytes()[2..]);
                let rand = self.db.rt.next_u64();
                b[6] = 0x70 | (rand as u8 & 0x0f);
                b[7] = (rand >> 8) as u8;
                b[8..].copy_from_slice(&n.to_be_bytes());
                b[8] = 0x80 | (b[8] & 0x3f);
                Val::Bytes(Arc::from(b.as_slice()))
            }
        })
    }

    pub(super) fn set(&self, t: Tm, env: &Env) -> Result<Held<BTreeSet<Val>>, Error> {
        let v = self.eval(Arena::Statement, t, env)?;
        if !matches!(*v, Val::Set(_)) {
            return Err(Broken::RowsNotSet(v.into_inner()).into());
        }
        Ok(v.into_set()?)
    }

    /// Returns the value of `t`, which a `let` binds. When rows an insert is of reach `reject`,
    /// computes them again by record, to name the one that does.
    fn let_value(&self, t: Tm, env: &Env) -> Result<Held<Val>, Error> {
        match self.eval(Arena::Statement, t, env) {
            Err(Error::Exec(exec::Error::Rejected { source, .. }))
                if source.is_empty() && matches!(self.terms.ty(t), Ty::Set(_)) =>
            {
                Ok(self.records(t, env, None)?.into_value()?)
            }
            v => v,
        }
    }

    /// Evaluate block term `t`, adding the effects of its writes to `out`. Returns its result.
    fn block(&self, t: Tm, env: &Env, out: &mut Effects) -> Result<Held<Val>, Error> {
        let (mut t, mut env) = (t, env.clone());
        let mut bound = Vec::new();
        loop {
            t = match self.terms.kind(t).form() {
                Form::Block(w, k) => {
                    self.write(w, &env, out)?;
                    k
                }
                Form::LetBang(x, w, k) => {
                    let (since, before) = (self.db.rt.now(), out.len());
                    let v = self.bind_write(w, &env, out)?;
                    self.meter(w, since, out.len() - before);
                    env = bind(&env, x, (*v).clone());
                    bound.push(v);
                    k
                }
                Form::Let(x, e, k) => {
                    let v = self.let_value(e, &env)?;
                    env = bind(&env, x, (*v).clone());
                    bound.push(v);
                    k
                }
                Form::Empty
                | Form::One(_)
                | Form::Union(..)
                | Form::For(..)
                | Form::If(..)
                | Form::Case(..)
                | Form::Whole => {
                    return self.eval(Arena::Statement, t, &env);
                }
            };
        }
    }

    /// Evaluate write `t`, adding its effects to `out`.
    pub(super) fn write(&self, t: Tm, env: &Env, out: &mut Effects) -> Result<(), Error> {
        let (since, before) = (self.db.rt.now(), out.len());
        self.write_of(t, env, out)?;
        self.meter(t, since, out.len() - before);
        Ok(())
    }

    fn write_of(&self, t: Tm, env: &Env, out: &mut Effects) -> Result<(), Error> {
        match self.terms.kind(t).clone() {
            Kind::Skip => Ok(()),
            Kind::Insert(r, rows) => {
                for v in self.records(rows, env, None)? {
                    out.insert(Eff::Ins(r, v))?;
                }
                Ok(())
            }
            Kind::Delete(r, rows) => {
                for v in self.set(rows, env)? {
                    if self.in_snapshot(r, &v)? {
                        out.insert(Eff::Del(r, v))?;
                    }
                }
                Ok(())
            }
            Kind::Replace(..) | Kind::Upsert { .. } | Kind::Rejects { .. } => {
                self.bind_write(t, env, out).map(drop)
            }
            Kind::Par(ws) => ws.iter().try_for_each(|w| self.write(*w, env, out)),
            Kind::Fail(m) => {
                let Val::Text(message) = self.eval(Arena::Statement, m, env)?.into_inner() else {
                    return Err(Broken::FailNotText.into());
                };
                Err(Error::Rejected(Rejection::UserError {
                    message: message.to_string(),
                }))
            }
            Kind::If(c, a, b) => {
                let w = if self.eval(Arena::Statement, c, env)?.truth()? {
                    a
                } else {
                    b
                };
                self.write(w, env, out)
            }
            Kind::Case { scrutinee, arms } => {
                let v = self.eval(Arena::Statement, scrutinee, env)?;
                let c = v.ctor_of()?;
                let CaseArm {
                    var: x, body: w, ..
                } = arms.iter().find(|a| a.ctor == c).ok_or(Broken::NoArm(c))?;
                self.write(*w, &bind(env, *x, (*v).clone()), out)
            }
            Kind::Let(x, e, w) => {
                let v = self.let_value(e, env)?;
                self.write(w, &bind(env, x, (*v).clone()), out)
            }
            Kind::Unreachable => Err(Broken::Unreachable.into()),
            k @ (Kind::Var(_)
            | Kind::Const(_)
            | Kind::Prim(..)
            | Kind::Record(_)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Call { .. }
            | Kind::Caller
            | Kind::Key(_)
            | Kind::KeyOf(..)
            | Kind::Deref { .. }
            | Kind::Tag(_)
            | Kind::Try(_)
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::Restrict(..)
            | Kind::EmptySet
            | Kind::Singleton(_)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(_)
            | Kind::Exists(_)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::Only(_)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..)) => Err(Broken::NotAWrite(TermKind(k)).into()),
        }
    }

    /// Evaluate a `Replace` or `Upsert`, adding its effects to `out`. Returns the value a `let`
    /// binds to it.
    fn bind_write(&self, t: Tm, env: &Env, out: &mut Effects) -> Result<Held<Val>, Error> {
        match self.terms.kind(t).clone() {
            Kind::Replace(r, rows, f) => {
                let Kind::Lam(x, body) = *self.terms.kind(f) else {
                    return Err(Broken::ReplaceNotLam.into());
                };
                let mut news: Held<BTreeSet<Val>> = self.rows_in.held();
                for v in self.set(rows, env)? {
                    let n = self.eval(Arena::Statement, body, &bind(env, x, v.clone()))?;
                    if self.key_of(r, &n)? != self.key_of(r, &v)? {
                        return Err(Error::Rejected(Rejection::KeyChanged { relation: r }));
                    }
                    if *n != v && self.in_snapshot(r, &v)? {
                        out.insert(Eff::Rep(r, v, (*n).clone()))?;
                    }
                    news.insert(n.into_inner())?;
                }
                Ok(news.into_value()?)
            }
            Kind::Upsert { rows, .. } => {
                let rows = self.records(rows, env, None)?;
                self.upsert(t, rows, env, out)
            }
            Kind::Rejects { into, insert } => self.rejects(into, insert, env, out),
            k @ (Kind::Var(_)
            | Kind::Const(_)
            | Kind::Prim(..)
            | Kind::Record(_)
            | Kind::Field(..)
            | Kind::Ctor { .. }
            | Kind::Case { .. }
            | Kind::If(..)
            | Kind::Let(..)
            | Kind::Lam(..)
            | Kind::App(..)
            | Kind::Call { .. }
            | Kind::Caller
            | Kind::Key(_)
            | Kind::KeyOf(..)
            | Kind::Deref { .. }
            | Kind::Tag(_)
            | Kind::Try(_)
            | Kind::Rel(..)
            | Kind::Transition(..)
            | Kind::Restrict(..)
            | Kind::EmptySet
            | Kind::Singleton(_)
            | Kind::Union(..)
            | Kind::For(..)
            | Kind::IsEmpty(_)
            | Kind::Exists(_)
            | Kind::Agg { .. }
            | Kind::Group { .. }
            | Kind::Top { .. }
            | Kind::Fix(..)
            | Kind::Fresh(..)
            | Kind::Placeholder { .. }
            | Kind::Only(_)
            | Kind::At { .. }
            | Kind::AtApart { .. }
            | Kind::Present { .. }
            | Kind::Reject(_)
            | Kind::Unreachable
            | Kind::Skip
            | Kind::Insert(..)
            | Kind::Delete(..)
            | Kind::Par(_)
            | Kind::Fail(_)
            | Kind::LetBang(..)
            | Kind::Block(..)
            | Kind::Transact(..)) => Err(Broken::NotABoundWrite(TermKind(k)).into()),
        }
    }

    /// Returns the key of `row`, a row of `rel`.
    pub(super) fn key_of(&self, rel: RelId, row: &Val) -> Result<Val, Error> {
        if self.schema.temp_id(rel).is_some() {
            return temp_key(self.schema, rel, row);
        }
        self.rel(rel).key_of(row)
    }

    /// Returns stored row `stored` of constructor `c` of `rel`.
    pub(super) fn row(
        &self,
        rel: RelId,
        c: u32,
        stored: &[crate::key::Value],
    ) -> Result<Val, exec::Error> {
        let ctor = &self.rel(rel).ctors[c as usize];
        Ok(Val::ctor(c, from_stored_row(&ctor.convs, stored)?))
    }

    /// Fail with what stops the statement, if it is stopped.
    pub(super) fn stopped(&self) -> Result<(), exec::Error> {
        self.stop.check(self.db.rt.now())
    }

    /// Returns the entries of index `id` as [`exec::Store::probe`] does, bounded by the statement.
    pub(super) fn probe(
        &self,
        id: IndexId,
        prefix: &[crate::key::Value],
        routes: &exec::Routes,
    ) -> Result<Held<Vec<exec::Named>>, exec::Error> {
        let bounds = exec::ProbeBounds {
            grant: &self.grant,
            check: &|| self.stopped(),
        };
        self.store.probe(id, prefix, routes, bounds)
    }

    /// Returns every row of `rel` the statement's reads see, of the constructors `of`, or all,
    /// held in the statement's grant.
    pub(super) fn rows(
        &self,
        rel: RelId,
        of: Option<&[u32]>,
    ) -> Result<Held<Vec<(u32, Val)>>, Error> {
        let mut out: Held<Vec<(u32, Val)>> = self.grant.held();
        self.each_row(rel, of, |c, row| out.push((c, row)))?;
        Ok(out)
    }

    /// Call `each` with every row of `rel` the statement reads, of the constructors `of` or of
    /// every one, with its constructor, scanning a morsel at a time.
    pub(crate) fn each_row<E: From<exec::Error>>(
        &self,
        rel: RelId,
        of: Option<&[u32]>,
        mut each: impl FnMut(u32, Val) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut failed = None;
        let r = self.rel(rel);
        for (c, ctor) in r.ctors.iter().enumerate() {
            let c = c as u32;
            if of.is_some_and(|s| !s.contains(&c)) {
                continue;
            }
            let listing = self.store.pages(ctor.heap)?;
            let morsel = self.options.morsel_rows;
            self.store
                .scan(ctor.heap, listing, morsel, &self.grant, &self.spill, |b| {
                    self.stopped()?;
                    for i in 0..b.len() {
                        if failed.is_none()
                            && let Err(e) = each(c, self.row(rel, c, &b.row(i))?)
                        {
                            failed = Some(e);
                        }
                    }
                    Ok(ControlFlow::Continue(()))
                })?;
            if let Some(e) = failed {
                return Err(e);
            }
        }
        Ok(())
    }

    /// Returns whether `v` is a row of `rel` the statement's reads see.
    fn in_snapshot(&self, rel: RelId, v: &Val) -> Result<bool, Error> {
        let k = self.key_of(rel, v)?;
        if let Some(id) = self.schema.temp_id(rel) {
            return Ok(self.local.borrow().by_key(id, &k) == Some(v));
        }
        Ok(self
            .by_key(rel, &k)?
            .is_some_and(|KeyRow { row: u, .. }| u == *v))
    }

    /// Returns the relations with a reference field into one of `targets`, with those fields
    /// by constructor.
    pub(super) fn referrers(
        &self,
        targets: &BTreeSet<RelId>,
    ) -> Vec<(RelId, Vec<Vec<&'a RefField>>)> {
        self.db
            .rels
            .values()
            .filter_map(|r| {
                let fields: Vec<Vec<&RefField>> = r
                    .ctors
                    .iter()
                    .map(|c| {
                        c.refs
                            .iter()
                            .filter(|f| targets.contains(&f.target))
                            .collect()
                    })
                    .collect();
                fields
                    .iter()
                    .any(|fs: &Vec<&RefField>| !fs.is_empty())
                    .then_some((r.id, fields))
            })
            .collect()
    }

    /// Returns each row of `rel` the statement's reads see in which a field of `fields`, by
    /// constructor, names a key of `keys`, each with its target, found by probing the field's
    /// index, or by one scan of the constructors holding a field no index finds them by. The rows
    /// are held in the statement's grant, by key.
    pub(super) fn referring(
        &self,
        rel: RelId,
        fields: &[Vec<&RefField>],
        keys: &BTreeSet<(RelId, Val)>,
    ) -> Result<Referring, Error> {
        let r = self.rel(rel);
        let mut probed = BTreeSet::new();
        let mut out: Referring = self.grant.held();
        for (c, fs) in fields.iter().enumerate() {
            for f in fs {
                let index = match f.found {
                    FoundBy::Index(index) => index,
                    FoundBy::Scan => continue,
                    FoundBy::Unindexed => {
                        return Err(Broken::ReferenceUnindexed {
                            relation: r.qualified.clone(),
                            field: f.name.clone(),
                        }
                        .into());
                    }
                };
                let targets = keys.iter().filter(|(t, _)| *t == f.target).map(|(_, k)| k);
                let at = (!f.header).then_some(c);
                if !probed.insert((at, f.name.as_str())) {
                    continue;
                }
                let routes = if f.header {
                    r.routes(r.all_ctors())
                } else {
                    r.routes([c as u32])
                };
                let types = self.store.key_types(index)?;
                for k in targets {
                    let value = if f.optional {
                        Val::some(k.clone())
                    } else {
                        k.clone()
                    };
                    let prefix = [to_key(&types[0], &value)?];
                    for n in self.probe(index, &prefix, &routes)? {
                        let d = n.ctor;
                        let Some((_, stored)) = self.store.fetch(r.ctors[d as usize].heap, &n)?
                        else {
                            continue;
                        };
                        let v = self.row(rel, d, &stored)?;
                        if f.names(&v)?.as_ref() == Some(k) {
                            out.insert(self.key_of(rel, &v)?, (d, v))?;
                        }
                    }
                }
            }
            let scanned = |f: &&&RefField| matches!(f.found, FoundBy::Scan);
            if !fs.iter().any(|f| scanned(&f)) {
                continue;
            }
            self.each_row(rel, Some(&[c as u32]), |c, v| -> Result<(), Error> {
                for f in fs.iter().filter(scanned) {
                    if let Some(k) = f.names(&v)?
                        && keys.contains(&(f.target, k))
                    {
                        out.insert(self.key_of(rel, &v)?, (c, v))?;
                        break;
                    }
                }
                Ok(())
            })?;
        }
        Ok(out)
    }

    /// Apply change set `set` and check it at the statement boundary. Returns how many rows of
    /// each constructor it inserts, then deletes.
    pub(super) fn settle(&self, set: ChangeSet) -> Result<RowCounts, Error> {
        self.check_open(&set)?;
        let set = self.check_sizes(set)?;
        let mut viol = Violations::new(&self.rows_in);
        let mut keys: Held<BTreeSet<(RelId, Val)>> = self.rows_in.held();
        for ((r, _), v) in set.plus() {
            let k = self.key_of(*r, v)?;
            if !keys.insert((*r, k.clone()))? {
                let name = format!("{}.key", self.rel(*r).qualified);
                violate_key(&mut viol, &name, *r, k)?;
            }
        }
        drop(keys);
        self.apply(&set, &mut viol)?;
        self.check(set.change(), &mut viol)?;
        let refused = refuse(viol);
        if let Err(Error::Rejected(by)) = &refused {
            self.undo.borrow_mut().refused = match by {
                Rejection::Violated { constraint, .. } => Some((constraint.clone(), None)),
                Rejection::KeyViolation { relation, key } => {
                    let name = format!("{}.key", self.rel(*relation).qualified);
                    Some((name, Some(key.clone())))
                }
                _ => None,
            };
        }
        refused?;
        self.inserted(set.change())?;
        self.changes.borrow_mut().record(&set);
        Ok(set.change().counts())
    }

    /// Refuse an inserted or retagged row in a constructor not open for writes, and a stored
    /// value of a value-level constructor not open for writes that the pre-state row of its key
    /// does not hold at the same path.
    fn check_open(&self, set: &ChangeSet) -> Result<(), Error> {
        let schema = &self.db.schema;
        if schema.all_enabled() {
            return Ok(());
        }
        let closed = |s: Stage| match s {
            Stage::Enabled => None,
            s => Some(s),
        };
        for ((r, c), v) in set.plus() {
            let rel = self.rel(*r);
            let pre = self
                .by_key(*r, &self.key_of(*r, v)?)?
                .map(|KeyRow { row: u, .. }| u);
            if let Some(stage) = closed(schema.stage(*r, *c))
                && pre.as_ref().map(Val::ctor_of).transpose()? != Some(*c)
            {
                return Err(Error::Rejected(Rejection::NotOpen {
                    ctor: format!("{}.{}", rel.name, rel.ctors[*c as usize].name),
                    stage,
                }));
            }
            let mut stored = Vec::new();
            self.sum_values(v, &rel.elem, &mut Vec::new(), &mut stored)?;
            for (path, def, ctor, value) in stored {
                let Some(stage) = closed(schema.value_stage(def, ctor)) else {
                    continue;
                };
                let held = pre.as_ref().and_then(|u| at(u, &path)) == Some(&value);
                if !held {
                    let sum = schema.ty(def);
                    return Err(Error::Rejected(Rejection::NotOpen {
                        ctor: format!("{}.{}", sum.name, sum.ctors()[ctor as usize].name),
                        stage,
                    }));
                }
            }
        }
        Ok(())
    }

    /// Add to `out` every value of a declared sum inside `v`, of type `ty`, below the top,
    /// with its path of field positions, its sum and its constructor.
    fn sum_values(
        &self,
        v: &Val,
        ty: &Ty,
        path: &mut Vec<usize>,
        out: &mut Vec<(Vec<usize>, TypeId, u32, Val)>,
    ) -> Result<(), Error> {
        let schema = &self.db.schema;
        let t = repr(schema, ty);
        let fields: Vec<Ty> = match (&t, v) {
            (Ty::Record(fs), Val::Record(_)) => fs.iter().map(|(_, t)| t.clone()).collect(),
            (Ty::Data { def, .. }, Val::Ctor(c, _)) => {
                if !path.is_empty() {
                    out.push((path.clone(), *def, *c, v.clone()));
                }
                ctors(schema, &t).expect("a sum")[*c as usize]
                    .iter()
                    .map(|(_, t)| t.clone())
                    .collect()
            }
            (Ty::Sum { .. }, Val::Ctor(c, _)) => ctors(schema, &t).expect("a sum")[*c as usize]
                .iter()
                .map(|(_, t)| t.clone())
                .collect(),
            _ => return Ok(()),
        };
        for (i, (x, t)) in v.fields()?.iter().zip(fields).enumerate() {
            path.push(i);
            self.sum_values(x, &t, path, out)?;
            path.pop();
        }
        Ok(())
    }
}

fn at<'v>(v: &'v Val, path: &[usize]) -> Option<&'v Val> {
    path.iter().try_fold(v, |x, i| match x {
        Val::Ctor(_, fs) | Val::Record(fs) => fs.get(*i),
        _ => None,
    })
}

pub(super) fn bind(env: &Env, x: Var, v: Val) -> Env {
    let mut e = env.clone();
    e.insert(x, v);
    e
}

impl<R: Runtime> Database<R> {
    /// Call `each` with every row of constructor `ctor` of `rel` that `tx` reads, in ascending
    /// order, holding at most an eighth of `grant` of them in memory and the rest in sorted runs
    /// of a spill file of no bound.
    pub(crate) fn each_sorted_row<E: From<Error>>(
        &self,
        tx: &Txn,
        rel: RelId,
        ctor: u32,
        grant: &Arc<exec::Grant>,
        mut each: impl FnMut(Val) -> Result<(), E>,
    ) -> Result<(), E> {
        let stmt = Stmt::reader(self, tx, grant.clone());
        let spill = exec::Spill::new(
            self.pager.drives(),
            grant.clone(),
            usize::MAX,
            exec::Stop::default(),
        );
        let mut sorted = exec::Distinct::new(grant);
        let scanned = stmt.each_row(rel, Some(&[ctor]), |_, row| sorted.insert(row, &spill));
        tx.noted(scanned.map_err(Error::from))?;
        let mut merged = tx.noted(sorted.merge(&spill).map_err(Error::from))?;
        while let Some(row) = tx.noted(merged.pop().map_err(Error::from))? {
            each(row)?;
        }
        Ok(())
    }

    /// Returns the plan of term `t` of `terms`, in a root of `kind`.
    pub(super) fn plan(
        &self,
        schema: &Schema,
        terms: Valid<'_>,
        t: Tm,
        kind: RootKind,
        pasts: crate::plan::Pasts<'_>,
    ) -> Result<crate::plan::Plan, Error> {
        let usable = self.usable_catalog();
        crate::plan::plan(
            schema,
            crate::plan::Programs::new(&self.normal, pasts),
            usable.as_deref().unwrap_or(&self.catalog),
            terms,
            t,
            kind,
            crate::plan::Options::default(),
        )
        .map_err(|e| match e.broken() {
            Ok(b) => Broken::StatementPlan(b).into(),
            Err(crate::plan::Error::Spent(spent)) => Error::Spent(spent),
            Err(e) => Error::Exec(exec::Error::Unsupported(e.to_string())),
        })
    }

    /// Returns the program of term `t` of `terms`, in a root of `kind`, its host functions
    /// bound.
    pub(super) fn program(
        &self,
        schema: &Schema,
        terms: Valid<'_>,
        t: Tm,
        kind: RootKind,
        pasts: crate::plan::Pasts<'_>,
        stop: &super::Stop,
    ) -> Result<exec::Program, Error> {
        let plan = self.plan(schema, terms, t, kind, pasts)?;
        self.compiled(schema, &plan, stop)
    }

    /// Returns the program of `plan`, planned against `schema`, its host functions bound. Fail with
    /// what `stop` stops the statement with, when it does.
    pub(super) fn compiled(
        &self,
        schema: &Schema,
        plan: &crate::plan::Plan,
        stop: &super::Stop,
    ) -> Result<exec::Program, Error> {
        let stop = || stop.check(self.rt.now());
        let mut program = exec::compile(schema, &self.catalog, plan, &stop)?;
        program.shared.hosts = self.hosts.clone();
        Ok(program)
    }
}

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ops::ControlFlow;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use adtb_lang::schema::ctor;
use adtb_sys::fatal::{contain, reraise};
use adtb_sys::lock::{Changes, Lock};

use crate::batch::Batch;
use crate::key::{Tid, Value};
use crate::mvcc::StopsEarly;
use crate::plan::{HeapId, IndexId};
use crate::ranks;
use crate::runtime::{FatalIo, Instant, Runtime};
use crate::storage::Pid;

use super::code::Catch;
use super::frame::{Frame, Sel};
use super::ir::{
    ApartArg, At, Chain, End, Eval, Expr, Fetch, Fix, Lookup, Pipeline, Program, Query, Sink,
    Source, Spine, Step,
};
use super::join::{Deferred, Probed, Table};
use super::memory::{Grant, Held};
use super::sched::Scheduler;
use super::spill::{Distinct, Spill};
use super::store::{Listing, Named, ProbeBounds, Routes, Store, from_stored_row, to_key};
use super::value::Val;
use super::{Broken, Error, Exceeded, Fault, Options};

/// Everything the evaluations of one statement share.
pub(super) struct Ctx<R: Runtime> {
    pub rt: R,
    pub program: Arc<Program>,
    /// What every evaluation of this call shares.
    pub shared: super::code::Shared,
    pub store: Arc<Store<R>>,
    pub grant: Arc<Grant>,
    pub options: Options,
    pub pool: Option<Arc<Scheduler<R>>>,
    /// The call's spill file, which also holds what stops the call.
    pub spill: Spill<R>,
}

/// One evaluation of a query.
pub(super) struct Run {
    pub(super) query: Arc<Query>,
    pub(super) env: Arc<Frame>,
    pub(super) builds: Vec<Lock<Option<Arc<Table>>>>,
    /// The values the finished tasks emitted, held until the query's sink reads them.
    emitted: Lock<Option<Distinct>>,
    pub(super) deferred: Lock<Deferred>,
    error: Lock<Option<Error>>,
    /// The fatal I/O failure a task raised, raised again on the thread that runs the query.
    fatal: Lock<Option<FatalIo>>,
    failed: AtomicBool,
    pending: AtomicUsize,
    /// Set once one value decides the sink, when no remaining row could abort.
    stopped: Option<Arc<AtomicBool>>,
}

impl Run {
    pub(super) fn new(query: Arc<Query>, env: Arc<Frame>) -> Run {
        let builds = query
            .builds
            .iter()
            .map(|_| Lock::ranked(ranks::BUILD, None))
            .collect();
        let stops = query.total && matches!(query.sink, Sink::Exists | Sink::IsEmpty);
        Run {
            query,
            env,
            builds,
            emitted: Lock::ranked(ranks::EMITTED, None),
            deferred: Lock::ranked(ranks::DEFERRED, Deferred::new()),
            error: Lock::new(None),
            fatal: Lock::new(None),
            failed: AtomicBool::new(false),
            pending: AtomicUsize::new(0),
            stopped: stops.then(|| Arc::new(AtomicBool::new(false))),
        }
    }

    /// Returns an empty set for values the query's pipelines emit.
    pub(super) fn out(&self, grant: &Arc<Grant>) -> Distinct {
        Distinct::stopping(grant, self.stopped.clone())
    }

    pub(super) fn stopped(&self) -> bool {
        self.stopped
            .as_ref()
            .is_some_and(|s| s.load(Ordering::Acquire))
    }

    /// Returns the judgement that the query stops early, once one value decided its sink.
    pub(super) fn stops_early(&self) -> Option<StopsEarly> {
        self.stopped().then(StopsEarly::judged)
    }

    /// Merge what a task emitted into the query's values.
    fn emit<R: Runtime>(&self, rt: &R, sp: &Spill<R>, out: Distinct) -> Result<(), Error> {
        let mut slot = self.emitted.lock(rt);
        match &mut *slot {
            None => *slot = Some(out),
            Some(d) => d.absorb(out, sp)?,
        }
        Ok(())
    }

    fn fail<R: Runtime>(&self, rt: &R, e: Error) {
        self.failed.store(true, Ordering::Release);
        self.error.lock(rt).get_or_insert(e);
    }

    fn halt<R: Runtime>(&self, rt: &R, failure: FatalIo) {
        self.failed.store(true, Ordering::Release);
        self.fatal.lock(rt).get_or_insert(failure);
    }
}

fn faulted(e: Error, row: u32, catch: &mut Catch) -> Result<(), Error> {
    match e {
        Error::Fault(f) => catch.fault(row, f),
        other => Err(other),
    }
}

impl<R: Runtime> Ctx<R> {
    pub(super) fn sh(&self) -> &super::code::Shared {
        &self.shared
    }

    /// Count `rows` rows the call read of heap `heap`, when something counts them.
    fn counted(&self, heap: HeapId, rows: usize) {
        if let Some(r) = self.shared.reads() {
            r.read(heap, rows);
        }
    }

    /// Returns the instant a run of an operator starts at, when the program is metered.
    pub(super) fn since(&self) -> Option<Instant> {
        self.program.meters().map(|_| self.rt.now())
    }

    /// Add to the tally of operator `op` a run that started at `since` and passed on `rows` rows.
    pub(super) fn meter<T: 'static>(&self, op: &T, since: Option<Instant>, rows: usize) {
        if let (Some(m), Some(since)) = (self.program.meters(), since) {
            m.add(
                &self.rt,
                super::meter::op(op),
                rows,
                self.rt.now().saturating_since(since),
            );
        }
    }

    /// Returns the value of the plan's root in `env`.
    pub(super) fn root(self: &Arc<Self>, env: &Frame) -> Result<Val, Error> {
        let program = self.program.clone();
        self.eval_env(program.root(), env, true)
    }

    fn row(&self, heap: HeapId, fields: &[Value]) -> Result<Val, Error> {
        let info = self.program.heap(heap);
        Ok(Val::ctor(info.ctor, from_stored_row(&info.fields, fields)?))
    }

    fn batch_rows(&self, heap: HeapId, b: &Batch) -> Result<Vec<Val>, Error> {
        let info = self.program.heap(heap);
        (0..b.len())
            .map(|i| {
                Ok(Val::ctor(
                    info.ctor,
                    from_stored_row(&info.fields, &b.row(i))?,
                ))
            })
            .collect()
    }

    pub(super) fn check_cancel(&self) -> Result<(), Error> {
        self.spill.stopped()
    }

    pub(super) fn eval_env(
        self: &Arc<Self>,
        e: &Eval,
        env: &Frame,
        par: bool,
    ) -> Result<Val, Error> {
        let mut f = env.copy()?;
        let mut sel = vec![0];
        let mut v = self.eval_rows(e, &mut f, &mut sel, &mut Catch::off(), par)?;
        Ok(v.pop().expect("an evaluation with no catch has a value").1)
    }

    /// Evaluate `codes` in turn at the rows of `sel`. Returns each remaining row's values.
    pub(super) fn eval_keys(
        &self,
        codes: &[Expr],
        f: &mut Frame,
        sel: &mut Sel,
        catch: &mut Catch,
    ) -> Result<HashMap<u32, Vec<Val>>, Error> {
        let mut out: HashMap<u32, Vec<Val>> = sel.iter().map(|r| (*r, Vec::new())).collect();
        for c in codes {
            for (r, v) in c.eval(f, sel, catch, self.sh())? {
                out.get_mut(&r).expect("a row of the selection").push(v);
            }
        }
        out.retain(|_, vs| vs.len() == codes.len());
        Ok(out)
    }

    /// Evaluate `e` at the rows of `sel`, removing rows that fault when `catch` is on. `par`
    /// lets a query it evaluates run on the scheduler.
    pub(super) fn eval_rows(
        self: &Arc<Self>,
        e: &Eval,
        f: &mut Frame,
        sel: &mut Sel,
        catch: &mut Catch,
        par: bool,
    ) -> Result<Vec<(u32, Val)>, Error> {
        if sel.is_empty() {
            return Ok(Vec::new());
        }
        let since = self.since();
        let out = self.eval_sel(e, f, sel, catch, par)?;
        self.meter(e, since, out.len());
        Ok(out)
    }

    fn eval_sel(
        self: &Arc<Self>,
        e: &Eval,
        f: &mut Frame,
        sel: &mut Sel,
        catch: &mut Catch,
        par: bool,
    ) -> Result<Vec<(u32, Val)>, Error> {
        match e {
            Eval::Expr(c) => c.eval(f, sel, catch, self.sh()),
            Eval::Let(x, a, b) => {
                let v = self.eval_rows(a, f, sel, catch, par)?;
                f.bind(*x, v)?;
                self.eval_rows(b, f, sel, catch, par)
            }
            Eval::If(c, a, b) => {
                let vs = c.eval(f, sel, catch, self.sh())?;
                let (mut t, mut e): (Sel, Sel) = (Vec::new(), Vec::new());
                for (r, v) in vs {
                    if v.truth()? { t.push(r) } else { e.push(r) }
                }
                let since = catch.faults().len();
                let mut out = self.eval_rows(a, f, &mut t, catch, par)?;
                out.extend(self.eval_rows(b, f, &mut e, catch, par)?);
                catch.drop_faulted(since, sel);
                Ok(out)
            }
            Eval::Case(s, arms) => {
                let vs = s.eval(f, sel, catch, self.sh())?;
                let mut by: BTreeMap<u32, Vec<(u32, Val)>> = BTreeMap::new();
                for (r, v) in vs {
                    by.entry(v.ctor_of()?).or_default().push((r, v));
                }
                let since = catch.faults().len();
                let mut out = Vec::new();
                for (c, rows) in by {
                    let (var, arm) = super::arm(arms.by(), c)?;
                    let mut s: Sel = rows.iter().map(|(r, _)| *r).collect();
                    f.bind(*var, rows)?;
                    out.extend(self.eval_rows(arm, f, &mut s, catch, par)?);
                }
                catch.drop_faulted(since, sel);
                Ok(out)
            }
            Eval::Try(a) => {
                let mut inner = Catch::on();
                let mut s = sel.clone();
                let mut out: Vec<(u32, Val)> = self
                    .eval_rows(a, f, &mut s, &mut inner, par)?
                    .into_iter()
                    .map(|(r, v)| (r, Val::ctor(ctor::OK, vec![v])))
                    .collect();
                out.extend(
                    inner
                        .faults()
                        .iter()
                        .map(|(r, x)| (*r, Val::ctor(ctor::ERR, vec![Val::tag(x.ctor())]))),
                );
                Ok(out)
            }
            Eval::Lookup(l) => {
                let keys = self.eval_keys(&l.key, f, sel, catch)?;
                let since = catch.faults().len();
                let mut out = Vec::new();
                for &r in sel.iter() {
                    match self.lookup(l, &keys[&r]) {
                        Ok(v) => out.push((r, v)),
                        Err(e) => faulted(e, r, catch)?,
                    }
                }
                catch.drop_faulted(since, sel);
                Ok(out)
            }
            Eval::Query(q) => {
                let since = catch.faults().len();
                let mut out = Vec::new();
                for &r in sel.iter() {
                    match self.query(q, f.row(r)?, par && f.len() == 1) {
                        Ok(v) => out.push((r, v)),
                        Err(e) => faulted(e, r, catch)?,
                    }
                }
                catch.drop_faulted(since, sel);
                Ok(out)
            }
            Eval::GroupRows(groups, key) => {
                let ks: HashMap<u32, Val> =
                    key.eval(f, sel, catch, self.sh())?.into_iter().collect();
                let mut out = Vec::new();
                for (r, g) in groups.eval(f, sel, catch, self.sh())? {
                    let Some(k) = ks.get(&r) else { continue };
                    out.push((r, group_rows(&g, k)?));
                }
                Ok(out)
            }
            Eval::Fix(fx) => {
                let since = catch.faults().len();
                let mut out = Vec::new();
                for &r in sel.iter() {
                    match self.fix(fx, &f.row(r)?, par && f.len() == 1) {
                        Ok(v) => out.push((r, v)),
                        Err(e) => faulted(e, r, catch)?,
                    }
                }
                catch.drop_faulted(since, sel);
                Ok(out)
            }
            Eval::At(a) => {
                let points = a.point.eval(f, sel, catch, self.sh())?;
                let since = catch.faults().len();
                let mut out = Vec::new();
                for (r, at) in points {
                    match self.at(a, &at, &f.row(r)?) {
                        Ok(v) => out.push((r, v)),
                        Err(e) => faulted(e, r, catch)?,
                    }
                }
                catch.drop_faulted(since, sel);
                Ok(out)
            }
            Eval::Typed(_) => Err(Broken::ApartOutsidePast.into()),
        }
    }

    /// Returns the value of `a`'s body in `env` at the state `point` names, read on the calling
    /// thread.
    fn at(self: &Arc<Self>, a: &At, point: &Val, env: &Frame) -> Result<Val, Error> {
        let Some(past) = self.store.past_reads() else {
            return Err(Broken::NestedPast.into());
        };
        let store = past.store(point, a.instant, a.pins, &a.reads)?;
        let (program, body, env) = match &a.body {
            Eval::Typed(t) => {
                let mut inner = Frame::unit(&self.grant);
                for ApartArg { var, at, value } in t.args() {
                    let mut row = env.copy()?;
                    let vs = value.eval(&mut row, &mut vec![0], &mut Catch::off(), self.sh())?;
                    let Some((_, x)) = vs.into_iter().next() else {
                        return Err(Broken::ApartArg(*var).into());
                    };
                    if let Some(at) = at {
                        inner.bind_one(*at, x)?;
                    }
                }
                (t.program().clone(), t.program().root(), inner)
            }
            body => (self.program.clone(), body, env.copy()?),
        };
        let cx = Arc::new(Ctx {
            rt: self.rt.clone(),
            options: self.options.fitting(&program, &self.grant),
            program,
            shared: self.shared.clone(),
            store,
            grant: self.grant.clone(),
            pool: None,
            spill: Spill::new(
                self.store.pager().drives(),
                self.grant.clone(),
                self.options.spill_bytes,
                self.spill.stop().clone(),
            ),
        });
        cx.eval_env(body, &env, false)
    }

    /// Returns the row whose key index entry has key `key`, from the heap of its constructor.
    fn lookup(&self, l: &Lookup, key: &[Val]) -> Result<Val, Error> {
        let types = self.store.key_types(l.index)?;
        let k: Vec<Value> = types
            .iter()
            .zip(key)
            .map(|(t, v)| to_key(t, v))
            .collect::<Result<_, _>>()?;
        let routes: Routes = l.routes.iter().map(|r| (r.ctor, r.heap)).collect();
        let check = || self.check_cancel();
        let bounds = ProbeBounds {
            grant: &self.grant,
            check: &check,
        };
        for n in self.store.probe(l.index, &k, &routes, bounds)? {
            let Some(route) = l.routes.iter().find(|r| r.ctor == n.ctor) else {
                unreachable!("the store returns only entries of routed constructors");
            };
            let since = self.since();
            let fetched = self.fetch(route, &n, key)?;
            self.meter(route, since, usize::from(fetched.is_some()));
            if let Some((_, v)) = fetched {
                return Ok(v);
            }
        }
        let heaps: Vec<(u32, HeapId)> = l.routes.iter().map(|r| (r.ctor, r.heap)).collect();
        if let Some((heap, row)) = self.store.fetch_past(l.index, &k, &heaps, bounds)? {
            return self.row(heap, &row);
        }
        Err(Error::Fault(Fault::NoSuchRow))
    }

    /// Returns the visible version the chain from the TID `named` names reaches in `route`'s
    /// heap, with its TID, when its key fields still equal `key`. The plan rechecks every other
    /// key element.
    fn fetch(
        &self,
        route: &Fetch,
        named: &Named,
        key: &[Val],
    ) -> Result<Option<(Tid, Val)>, Error> {
        let Some((at, row)) = self.store.fetch(route.heap, named)? else {
            return Ok(None);
        };
        self.counted(route.heap, 1);
        let v = self.row(route.heap, &row)?;
        let fields = v.fields()?;
        let same = key
            .iter()
            .zip(&*route.key_at)
            .all(|(k, i)| i.is_none_or(|i| &fields[i] == k));
        Ok(same.then_some((at, v)))
    }

    fn fix(self: &Arc<Self>, fx: &Fix, env: &Frame, par: bool) -> Result<Val, Error> {
        let n = fx.binds.len();
        let with = |cur: &[Held<Val>], deltas: &[Held<Val>]| {
            let mut e = env.copy()?;
            for (i, b) in fx.binds.iter().enumerate() {
                e.bind_one(b.var, (*cur[i]).clone())?;
                e.bind_one(b.delta, (*deltas[i]).clone())?;
            }
            Ok::<_, Error>(e)
        };
        let held = |e: &Eval, inner: &Frame| self.grant.hold(self.eval_env(e, inner, par)?);
        let limit = self.options.fix_rounds;
        let mut cur = (0..n)
            .map(|_| self.grant.hold(Val::empty_set()))
            .collect::<Result<Vec<_>, _>>()?;
        let mut rounds = 0;
        let steps: Option<Vec<&Eval>> = fx.binds.iter().map(|b| b.step.as_ref()).collect();
        if let Some(steps) = steps {
            let inner = with(&cur, &cur)?;
            let mut deltas = (fx.binds.iter())
                .map(|b| held(&b.body, &inner))
                .collect::<Result<Vec<_>, _>>()?;
            drop(inner);
            cur = (deltas.iter())
                .map(|d| self.grant.hold((**d).clone()))
                .collect::<Result<Vec<_>, _>>()?;
            while any_rows(&deltas)? {
                rounds += 1;
                if rounds > limit {
                    return Err(Error::StatementLimit(Exceeded::Rounds { limit }));
                }
                self.check_cancel()?;
                let inner = with(&cur, &deltas)?;
                let mut found = Vec::with_capacity(n);
                for step in &steps {
                    found.push(held(step, &inner)?);
                }
                drop(inner);
                for (i, f) in found.into_iter().enumerate() {
                    let empty = self.grant.hold(Val::empty_set())?;
                    let mut all = std::mem::replace(&mut cur[i], empty).into_set()?;
                    let mut new: Held<BTreeSet<Val>> = self.grant.held();
                    for x in f.into_set()? {
                        if !all.contains(&x) {
                            new.insert(x.clone())?;
                            all.insert(x)?;
                        }
                    }
                    cur[i] = all.into_value()?;
                    deltas[i] = new.into_value()?;
                }
            }
            return self.eval_env(&fx.body, &with(&cur, &cur)?, par);
        }
        loop {
            let inner = with(&cur, &cur)?;
            let next = (fx.binds.iter())
                .map(|b| held(&b.body, &inner))
                .collect::<Result<Vec<_>, _>>()?;
            if next.iter().zip(&cur).all(|(a, b)| **a == **b) {
                return self.eval_env(&fx.body, &inner, par);
            }
            rounds += 1;
            if rounds > limit {
                return Err(Error::StatementLimit(Exceeded::Rounds { limit }));
            }
            self.check_cancel()?;
            cur = next;
        }
    }

    /// Pass each pipeline `s` selects to `each` with its environment, which holds the bindings of
    /// `s` around that pipeline alone. Returns how many there were.
    pub(super) fn spine(
        self: &Arc<Self>,
        s: &Spine,
        env: &Arc<Frame>,
        par: bool,
        each: &mut EachPipeline<'_>,
    ) -> Result<usize, Error> {
        let since = self.since();
        let selected = self.spine_of(s, env, par, each)?;
        self.meter(s, since, selected);
        Ok(selected)
    }

    fn spine_of(
        self: &Arc<Self>,
        s: &Spine,
        env: &Arc<Frame>,
        par: bool,
        each: &mut EachPipeline<'_>,
    ) -> Result<usize, Error> {
        match s {
            Spine::Pipeline(p) => each(p, env).map(|()| 1),
            Spine::Union(ss) => {
                let mut selected = 0;
                for s in ss {
                    selected += self.spine(s, env, par, each)?;
                }
                Ok(selected)
            }
            Spine::If(c, a, b) => {
                let v = c.eval_one(&mut env.copy()?, self.sh())?;
                self.spine(if v.truth()? { a } else { b }, env, par, each)
            }
            Spine::Case(sc, arms) => {
                let mut f = env.copy()?;
                let v = sc.eval_one(&mut f, self.sh())?;
                let c = v.ctor_of()?;
                let (var, arm) = super::arm(arms.by(), c)?;
                f.bind_one(*var, v)?;
                self.spine(arm, &Arc::new(f), par, each)
            }
            Spine::Let(x, e, b) => {
                let v = self.eval_env(e, env, par)?;
                let mut f = env.copy()?;
                f.bind_one(*x, v)?;
                self.spine(b, &Arc::new(f), par, each)
            }
        }
    }

    fn query(self: &Arc<Self>, q: &Arc<Query>, env: Frame, par: bool) -> Result<Val, Error> {
        let since = self.since();
        let count = match &q.sink {
            Sink::Top { count, .. } => Some(self.eval_env(count, &env, par)?),
            _ => None,
        };
        if q.total
            && let Some(c) = &count
            && c.int()? <= 0
        {
            let v = self.sink(&q.sink, Distinct::new(&self.grant), &env, count)?;
            self.meter(&**q, since, 0);
            return Ok(v);
        }
        let env = Arc::new(env);
        let run = Arc::new(Run::new(q.clone(), env.clone()));
        match &self.pool {
            Some(pool) if par => {
                let chosen = self.chosen(&q.spine, &env, par)?;
                self.parallel(pool, &run, chosen)?;
            }
            _ => {
                let mut out = run.out(&self.grant);
                self.spine(&q.spine, &env, par, &mut |p, e| {
                    self.pipeline(&run, p, e, None, &mut out)
                })?;
                run.emit(&self.rt, &self.spill, out)?;
            }
        }
        let mut set = run.out(&self.grant);
        self.drain(&run, &mut set)?;
        for b in &run.builds {
            b.lock(&self.rt).take();
        }
        let emitted = run.emitted.lock(&self.rt).take();
        if let Some(o) = emitted {
            set.absorb(o, &self.spill)?;
        }
        let v = self.sink(&q.sink, set, &env, count)?;
        let rows = match &v {
            Val::Set(s) => s.len(),
            Val::List(l) => l.len(),
            _ => 1,
        };
        self.meter(&**q, since, rows);
        Ok(v)
    }

    /// Returns the pipelines `s` selects, each with its environment.
    pub(super) fn chosen(
        self: &Arc<Self>,
        s: &Spine,
        env: &Arc<Frame>,
        par: bool,
    ) -> Result<Vec<Chosen>, Error> {
        let mut out = Vec::new();
        self.spine(s, env, par, &mut |p, e| {
            out.push((p.clone(), e.clone()));
            Ok(())
        })?;
        Ok(out)
    }

    fn parallel(
        self: &Arc<Self>,
        pool: &Arc<Scheduler<R>>,
        run: &Arc<Run>,
        chosen: Vec<Chosen>,
    ) -> Result<(), Error> {
        let mut small = Vec::new();
        let mut scans = Vec::new();
        let mut jobs: Vec<Job<R>> = Vec::new();
        for (p, env) in chosen {
            let Source::Scan { heap, .. } = &p.source else {
                small.push((p, env, None));
                continue;
            };
            let listing = self.store.pages(*heap)?;
            if listing.pages().len() <= self.options.pack_pages {
                small.push((p, env, Some(listing)));
                continue;
            }
            let read = Arc::new(Lock::new(Vec::new()));
            for range in listing.pages().chunks(self.options.range_pages.max(1)) {
                let (p, env, range, read) = (p.clone(), env.clone(), range.to_vec(), read.clone());
                jobs.push(Box::new(move |cx, run| {
                    cx.range_task(run, &p, &env, &range, &read)
                }));
            }
            scans.push((listing, read));
        }
        let small = Arc::new(Lock::new(small));
        if !small.lock(&self.rt).is_empty() {
            let small = small.clone();
            jobs.push(Box::new(move |cx, run| {
                let mut out = run.out(&cx.grant);
                let taken = std::mem::take(&mut *small.lock(&cx.rt));
                for (p, env, listing) in taken {
                    cx.pipeline(run, &p, &env, listing, &mut out)?;
                }
                run.emit(&cx.rt, &cx.spill, out)?;
                Ok(())
            }));
        }
        self.fan_out(pool, run, jobs);
        // A task the run skipped left its listings unread.
        let skipped = std::mem::take(&mut *small.lock(&self.rt));
        for (_, _, listing) in skipped {
            if let (Some(listing), Some(early)) = (listing, run.stops_early()) {
                listing.stopped(early, &[]);
            }
        }
        for (listing, read) in scans {
            if let Some(early) = run.stops_early() {
                let read = std::mem::take(&mut *read.lock(&self.rt));
                listing.stopped(early, &read);
            }
        }
        let fatal = run.fatal.lock(&self.rt).take();
        if let Some(failure) = fatal {
            reraise(failure);
        }
        let error = run.error.lock(&self.rt).take();
        error.map_or(Ok(()), Err)
    }

    /// Run `jobs` as work of `run`, skipping those left once it has failed: the calling thread
    /// runs them in turn beside a task of each but one, or of as many as the workers the grant
    /// lets the call occupy but one, each task running jobs in turn until none is left. Returns
    /// once every job has ended.
    ///
    /// The calling thread runs no other call's work meanwhile, whose program's code would wait
    /// for what this one holds.
    fn fan_out(self: &Arc<Self>, pool: &Arc<Scheduler<R>>, run: &Arc<Run>, jobs: Vec<Job<R>>) {
        let bound = self.grant.workers();
        let tasks = bound
            .unwrap_or(jobs.len())
            .min(jobs.len())
            .saturating_sub(1);
        run.pending.store(jobs.len(), Ordering::Release);
        let left = Arc::new(Lock::new(VecDeque::from(jobs)));
        let next = |rt: &R, left: &Lock<VecDeque<Job<R>>>| left.lock(rt).pop_front();
        for _ in 0..tasks {
            // A task that finds no job left outlives the call, whose grant it must not hold.
            let (rt, left) = (self.rt.clone(), left.clone());
            let (of, ending) = (
                (Arc::downgrade(self), Arc::downgrade(run)),
                pool.ending().clone(),
            );
            pool.submit(Box::new(move || {
                while let Some(job) = next(&rt, &left) {
                    let (Some(cx), Some(run)) = (of.0.upgrade(), of.1.upgrade()) else {
                        unreachable!("a run waits for each of its jobs");
                    };
                    cx.job(&ending, &run, job);
                    if bound.is_none() {
                        return;
                    }
                }
            }));
        }
        while let Some(job) = next(&self.rt, &left) {
            self.job(pool.ending(), run, job);
        }
        let ended = || (run.pending.load(Ordering::Acquire) == 0).then_some(());
        pool.ending().park(&self.rt, ended);
    }

    /// Run `job` of `run`, unless that has failed or stopped, and count it as ended, announcing the
    /// last to `ending`.
    fn job(self: &Arc<Self>, ending: &Changes, run: &Arc<Run>, job: Job<R>) {
        if !run.failed.load(Ordering::Acquire) && !run.stopped() {
            let r = contain(AssertUnwindSafe(|| {
                self.check_cancel().and_then(|()| job(self, run))
            }));
            match r {
                Ok(Ok(())) => {}
                Ok(Err(e)) => run.fail(&self.rt, e),
                Err(failure) => run.halt(&self.rt, failure),
            }
        }
        if run.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
            ending.announce(&self.rt);
        }
    }

    /// Run `p` over the rows on `pages`, a range of its heap's pages, adding the pages it read to
    /// `read`.
    fn range_task(
        self: &Arc<Self>,
        run: &Arc<Run>,
        p: &Arc<Pipeline>,
        env: &Frame,
        pages: &[Pid],
        read: &Lock<Vec<Pid>>,
    ) -> Result<(), Error> {
        let Source::Scan { heap, .. } = &p.source else {
            unreachable!("a range task scans")
        };
        let mut out = run.out(&self.grant);
        let (since, mut rows) = (self.since(), 0);
        let flow =
            self.store
                .scan_pages(*heap, pages, self.options.morsel_rows, &self.grant, |b| {
                    rows += b.len();
                    self.morsel(run, p, env, &b, &mut out)
                })?;
        self.meter(&**p, since, rows);
        let n = match flow {
            ControlFlow::Break((_, n)) => n,
            ControlFlow::Continue(()) => pages.len(),
        };
        read.lock(&self.rt).extend_from_slice(&pages[..n]);
        run.emit(&self.rt, &self.spill, out)
    }

    /// Run `p` in `env`, its scan, when it has one, over the pages of `listing` when it is
    /// given.
    pub(super) fn pipeline(
        self: &Arc<Self>,
        run: &Run,
        p: &Pipeline,
        env: &Frame,
        listing: Option<Listing>,
        out: &mut Distinct,
    ) -> Result<(), Error> {
        if let Some(early) = run.stops_early() {
            if let Some(listing) = listing {
                listing.stopped(early, &[]);
            }
            return Ok(());
        }
        let since = self.since();
        let rows = match &p.source {
            Source::Unit => {
                self.check_cancel()?;
                self.meter(&p.source, since, 1);
                self.chain(run, StepAt::start(&p.chain), env.copy()?, vec![0], out)?;
                1
            }
            Source::Scan { heap, .. } => {
                let listing = match listing {
                    Some(listing) => listing,
                    None => self.store.pages(*heap)?,
                };
                let mut rows = 0;
                self.store.scan(
                    *heap,
                    listing,
                    self.options.morsel_rows,
                    &self.grant,
                    &self.spill,
                    |b| {
                        rows += b.len();
                        self.morsel(run, p, env, &b, out)
                    },
                )?;
                rows
            }
        };
        self.meter(p, since, rows);
        Ok(())
    }

    pub(super) fn morsel(
        self: &Arc<Self>,
        run: &Run,
        p: &Pipeline,
        env: &Frame,
        b: &Batch,
        out: &mut Distinct,
    ) -> Result<ControlFlow<StopsEarly>, Error> {
        self.check_cancel()?;
        if let Some(early) = run.stops_early() {
            return Ok(ControlFlow::Break(early));
        }
        let Source::Scan { heap, var } = &p.source else {
            unreachable!("a morsel is of a scan")
        };
        self.meter(&p.source, self.since(), b.len());
        self.counted(*heap, b.len());
        let rows = self.batch_rows(*heap, b)?;
        let _held = self.grant.take(rows.iter().map(Val::size).sum())?;
        let mut f = env.widen(rows.len())?;
        f.bind_all(*var, rows)?;
        let sel = f.all();
        self.chain(run, StepAt::start(&p.chain), f, sel, out)?;
        Ok(match run.stops_early() {
            Some(early) => ControlFlow::Break(early),
            None => ControlFlow::Continue(()),
        })
    }

    /// Pass the rows of `sel` through the steps of a chain from `at` on, then its end.
    ///
    /// Precondition: `f` holds at most `morsel_rows` rows.
    pub(super) fn chain(
        self: &Arc<Self>,
        run: &Run,
        at: StepAt<'_>,
        f: Frame,
        sel: Sel,
        out: &mut Distinct,
    ) -> Result<(), Error> {
        self.check_cancel()?;
        if at.step > 0 {
            return self.steps(run, at, f, sel, out);
        }
        let (since, rows) = (self.since(), sel.len());
        self.steps(run, at, f, sel, out)?;
        self.meter(&**at.chain, since, rows);
        Ok(())
    }

    fn steps(
        self: &Arc<Self>,
        run: &Run,
        at: StepAt<'_>,
        mut f: Frame,
        mut sel: Sel,
        out: &mut Distinct,
    ) -> Result<(), Error> {
        debug_assert!(
            f.len() <= self.options.morsel_rows.max(1),
            "a frame of {} rows passed to a chain, past `morsel_rows` {}",
            f.len(),
            self.options.morsel_rows
        );
        let off = &mut Catch::off();
        let c = at.chain;
        for (i, step) in c.steps.iter().enumerate().skip(at.step) {
            let next = StepAt {
                chain: c,
                step: i + 1,
            };
            if sel.is_empty() {
                return Ok(());
            }
            let since = self.since();
            match step {
                Step::Filter(code) => {
                    sel = holding(code.eval(&mut f, &mut sel, off, self.sh())?)?;
                    self.meter(step, since, sel.len());
                }
                Step::Bind(x, e) => {
                    let vs = self.eval_rows(e, &mut f, &mut sel, off, false)?;
                    f.bind(*x, vs)?;
                    self.meter(step, since, sel.len());
                }
                Step::Unnest(x, s) => {
                    let sets = s.eval(&mut f, &mut sel, off, self.sh())?;
                    let mut rows = Expand::new(&f, *x, self.options.morsel_rows);
                    let mut n = 0;
                    for (r, v) in sets {
                        for e in v.as_set()? {
                            n += 1;
                            if let Some((g, s)) = rows.push(r, e.clone())? {
                                self.chain(run, next, g, s, out)?;
                            }
                        }
                    }
                    if let Some((g, s)) = rows.rest()? {
                        self.chain(run, next, g, s, out)?;
                    }
                    self.meter(step, since, n);
                    return Ok(());
                }
                Step::Probe { build, key, var } => {
                    let table = self.table(run, *build)?;
                    let keys = self.eval_keys(key, &mut f, &mut sel, off)?;
                    let input = Probed {
                        f: &f,
                        sel: &sel,
                        keys: &keys,
                        var: *var,
                    };
                    return self.probe(run, StepAt { chain: c, step: i }, &table, &input, out);
                }
            }
        }
        self.end(run, &c.end, f, sel, out)
    }

    fn end(
        self: &Arc<Self>,
        run: &Run,
        end: &End,
        f: Frame,
        sel: Sel,
        out: &mut Distinct,
    ) -> Result<(), Error> {
        if sel.is_empty() {
            return Ok(());
        }
        let (since, rows) = (self.since(), sel.len());
        self.end_of(run, end, f, sel, out)?;
        self.meter(end, since, rows);
        Ok(())
    }

    fn end_of(
        self: &Arc<Self>,
        run: &Run,
        end: &End,
        mut f: Frame,
        mut sel: Sel,
        out: &mut Distinct,
    ) -> Result<(), Error> {
        let off = &mut Catch::off();
        match end {
            End::Nothing => Ok(()),
            End::Emit(t) => {
                for (_, v) in t.eval(&mut f, &mut sel, off, self.sh())? {
                    out.insert(v, &self.spill)?;
                }
                Ok(())
            }
            End::Fork(cs) => {
                for c in cs {
                    self.chain(run, StepAt::start(c), f.copy()?, sel.clone(), out)?;
                }
                Ok(())
            }
            End::If(c, a, b) => {
                let (mut t, mut e) = (Vec::new(), Vec::new());
                for (r, v) in c.eval(&mut f, &mut sel, off, self.sh())? {
                    if v.truth()? { t.push(r) } else { e.push(r) }
                }
                self.chain(run, StepAt::start(a), f.copy()?, t, out)?;
                self.chain(run, StepAt::start(b), f, e, out)
            }
            End::Case(s, arms) => {
                let mut by: BTreeMap<u32, Vec<(u32, Val)>> = BTreeMap::new();
                for (r, v) in s.eval(&mut f, &mut sel, off, self.sh())? {
                    by.entry(v.ctor_of()?).or_default().push((r, v));
                }
                for (c, rows) in by {
                    let (var, arm) = super::arm(arms.by(), c)?;
                    let s: Sel = rows.iter().map(|(r, _)| *r).collect();
                    let mut g = f.copy()?;
                    g.bind(*var, rows)?;
                    self.chain(run, StepAt::start(arm), g, s, out)?;
                }
                Ok(())
            }
            End::Index {
                index,
                key,
                var,
                routes,
            } => {
                let keys = self.eval_keys(key, &mut f, &mut sel, off)?;
                let ctors: Routes = routes.iter().map(|(r, _)| (r.ctor, r.heap)).collect();
                let check = || self.check_cancel();
                let bounds = ProbeBounds {
                    grant: &self.grant,
                    check: &check,
                };
                let found = |_: u32, prefix: &[Value], each: &mut Each<'_>| {
                    self.store.probe_each(*index, prefix, &ctors, bounds, each)
                };
                let at = IndexEnd {
                    index: *index,
                    keys: &keys,
                    var: *var,
                    routes,
                };
                self.routed(run, &at, &f, &sel, found, out)
            }
            End::Range {
                index,
                key,
                lo,
                hi,
                var,
                routes,
            } => {
                let keys = self.eval_keys(key, &mut f, &mut sel, off)?;
                let types = self.store.key_types(*index)?;
                let next = &types[key.len()];
                let mut bound =
                    |b: &Option<(Expr, bool)>| -> Result<HashMap<u32, (Value, bool)>, Error> {
                        let Some((e, inclusive)) = b else {
                            return Ok(HashMap::new());
                        };
                        let mut out = HashMap::new();
                        for (r, v) in e.eval(&mut f, &mut sel, off, self.sh())? {
                            out.insert(r, (to_key(next, &v)?, *inclusive));
                        }
                        Ok(out)
                    };
                let (los, his) = (bound(lo)?, bound(hi)?);
                let ctors: Routes = routes.iter().map(|(r, _)| (r.ctor, r.heap)).collect();
                let check = || self.check_cancel();
                let bounds = ProbeBounds {
                    grant: &self.grant,
                    check: &check,
                };
                let found = |r: u32, prefix: &[Value], each: &mut Each<'_>| {
                    let (lo, hi) = (los.get(&r).cloned(), his.get(&r).cloned());
                    self.store
                        .range_each(*index, prefix, lo, hi, &ctors, bounds, each)
                };
                let at = IndexEnd {
                    index: *index,
                    keys: &keys,
                    var: *var,
                    routes,
                };
                self.routed(run, &at, &f, &sel, found, out)
            }
        }
    }

    /// Fetch the rows of the entries `found` returns for each row of `sel` and its key prefix,
    /// and pass each to the chain of its constructor's route, a morsel at a time.
    fn routed(
        self: &Arc<Self>,
        run: &Run,
        at: &IndexEnd,
        f: &Frame,
        sel: &Sel,
        mut found: impl FnMut(u32, &[Value], &mut Each<'_>) -> Result<(), Error>,
        out: &mut Distinct,
    ) -> Result<(), Error> {
        let types = self.store.key_types(at.index)?;
        let mut hits: Vec<Expand<'_>> = at
            .routes
            .iter()
            .map(|_| Expand::new(f, at.var, self.options.morsel_rows))
            .collect();
        for &r in sel {
            let k = &at.keys[&r];
            let prefix: Vec<Value> = types
                .iter()
                .zip(k)
                .map(|(t, v)| to_key(t, v))
                .collect::<Result<_, _>>()?;
            let mut seen: Held<BTreeSet<Tid>> = self.grant.held();
            found(r, &prefix, &mut |n| {
                let Some(i) = at.routes.iter().position(|(rt, _)| rt.ctor == n.ctor) else {
                    unreachable!("the store returns only entries of routed constructors");
                };
                let Some((t, v)) = self.fetch(&at.routes[i].0, &n, k)? else {
                    return Ok(());
                };
                if seen.insert(t)?
                    && let Some((g, s)) = hits[i].push(r, v)?
                {
                    self.chain(run, StepAt::start(&at.routes[i].1), g, s, out)?;
                }
                Ok(())
            })?;
        }
        for (rows, (_, chain)) in hits.into_iter().zip(at.routes) {
            if let Some((g, s)) = rows.rest()? {
                self.chain(run, StepAt::start(chain), g, s, out)?;
            }
        }
        Ok(())
    }
}

/// What an index end passes each entry it reads to.
type Each<'a> = dyn FnMut(Named) -> Result<(), Error> + 'a;

/// What takes each pipeline a spine selects, with its environment.
type EachPipeline<'a> = dyn FnMut(&Arc<Pipeline>, &Arc<Frame>) -> Result<(), Error> + 'a;

/// A pipeline a spine selects, with its environment.
pub(super) type Chosen = (Arc<Pipeline>, Arc<Frame>);

/// One part of a parallel run's work.
type Job<R> = Box<dyn FnOnce(&Arc<Ctx<R>>, &Arc<Run>) -> Result<(), Error> + Send>;

/// Step `step` of `chain`, where rows passed to it continue.
#[derive(Clone, Copy)]
pub(super) struct StepAt<'c> {
    pub chain: &'c Arc<Chain>,
    pub step: usize,
}

impl<'c> StepAt<'c> {
    /// Returns the first step of `chain`.
    pub(super) fn start(chain: &'c Arc<Chain>) -> Self {
        StepAt { chain, step: 0 }
    }
}

/// An index end's probe: its index, each row's key values, its variable and its routes.
struct IndexEnd<'a> {
    index: IndexId,
    keys: &'a HashMap<u32, Vec<Val>>,
    var: u32,
    routes: &'a [(Fetch, Arc<Chain>)],
}

/// Returns the `rows` of the group of `groups`, a set of `{ key, rows }` records, whose key is
/// `key`, or the empty set when none is.
fn group_rows(groups: &Val, key: &Val) -> Result<Val, Error> {
    let first = Val::record(vec![key.clone(), Val::empty_set()]);
    match groups.as_set()?.range(first..).next() {
        Some(Val::Record(fs)) if fs.len() == 2 => Ok(match &fs[0] == key {
            true => fs[1].clone(),
            false => Val::empty_set(),
        }),
        Some(other) => Err(super::value::mistyped("a group record", other)),
        None => Ok(Val::empty_set()),
    }
}

/// Rows expanded from the rows of a frame, each bound to a value of `var`, cut into frames of
/// at most `per` rows.
pub(super) struct Expand<'a> {
    f: &'a Frame,
    var: u32,
    per: usize,
    from: Vec<u32>,
    elems: Vec<Val>,
}

impl<'a> Expand<'a> {
    pub(super) fn new(f: &'a Frame, var: u32, per: usize) -> Expand<'a> {
        Expand {
            f,
            var,
            per: per.max(1),
            from: Vec::new(),
            elems: Vec::new(),
        }
    }

    /// Add a copy of row `r` with `var` bound to `v`. Returns the frame of the rows added so far
    /// once they fill one.
    pub(super) fn push(&mut self, r: u32, v: Val) -> Result<Option<(Frame, Sel)>, Error> {
        self.from.push(r);
        self.elems.push(v);
        (self.from.len() >= self.per)
            .then(|| self.take())
            .transpose()
    }

    fn take(&mut self) -> Result<(Frame, Sel), Error> {
        let mut g = self.f.gather(&std::mem::take(&mut self.from))?;
        g.bind_all(self.var, std::mem::take(&mut self.elems))?;
        let s = g.all();
        Ok((g, s))
    }

    /// Returns the frame of the rows added since the last one returned, if any.
    pub(super) fn rest(mut self) -> Result<Option<(Frame, Sel)>, Error> {
        (!self.from.is_empty()).then(|| self.take()).transpose()
    }
}

/// Returns whether any of `sets` holds a row.
fn any_rows(sets: &[Held<Val>]) -> Result<bool, Error> {
    for s in sets {
        if !s.as_set()?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Returns the rows of `vs` whose value is `True`.
pub(super) fn holding(vs: Vec<(u32, Val)>) -> Result<Sel, Error> {
    let mut sel = Vec::new();
    for (r, v) in vs {
        if v.truth()? {
            sel.push(r);
        }
    }
    Ok(sel)
}

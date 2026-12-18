use adtb_lang::capability::RootKind;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Waker;
use std::time::Duration;

use crate::exec::{self, Entry, Exceeded, Priority, Resumable, Scheduler, Step, Stopped, Val};
use crate::mvcc::{Cause, Watch, Xid};
use crate::runtime::{FatalIo, Instant, Io, Op, Runtime, ThreadId, Threads};
use crate::write::{self, Awaited, Bounds, Database, Deferral, Failed, Local, Text, Txn};
use crate::{CallOptions, CreateOptions, Log as SchemaLog, OpenOptions, Registration};
use crate::{TxnCallOptions, TxnOptions, Value};
use adtb_lang::check::check_adhoc;
use adtb_lang::kernel::{Terms, Tm};
use adtb_lang::norm;
use adtb_lang::parse::{Options, parse_adhoc};
use adtb_lang::schema::Committed;
use adtb_sim::{Config, Outcome, SimRuntime};
use adtb_testkit::fixture::Fixture;

use crate::test_world::write_path::{self, WritePath};
use adtb_testkit::seeds::sweep;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
    Ran(&'static str),
    Waiting(&'static str),
    Done(&'static str),
    Stopped(&'static str, Stopped),
    Failed(&'static str, write::Error),
}

/// What the calls of one test did, waking the thread that made it on each event.
struct Log<R: Runtime> {
    rt: R,
    main: ThreadId,
    events: Mutex<Vec<Event>>,
}

impl<R: Runtime> Log<R> {
    fn new(rt: &R) -> Arc<Log<R>> {
        Arc::new(Log {
            rt: rt.clone(),
            main: rt.current(),
            events: Mutex::new(Vec::new()),
        })
    }

    fn push(&self, e: Event) {
        self.events.lock().unwrap().push(e);
        self.rt.unpark(self.main);
    }

    fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    fn count(&self, f: impl Fn(&Event) -> bool) -> usize {
        self.events.lock().unwrap().iter().filter(|e| f(e)).count()
    }

    /// Park the calling thread, the one that made the log, until `done` holds of the events.
    fn until(&self, done: impl Fn(&[Event]) -> bool) {
        while !done(&self.events.lock().unwrap()) {
            self.rt.park();
        }
    }

    fn has(&self, e: &Event) -> bool {
        self.events.lock().unwrap().contains(e)
    }
}

fn sleep<R: Runtime>(rt: &R, d: Duration) {
    let mut io = rt.io();
    let ticket = io.submit(Op::Timer { at: rt.now() + d });
    loop {
        if let Some(c) = io.poll() {
            assert_eq!(ticket, c.ticket);
            return;
        }
        rt.park();
    }
}

fn entry(priority: Priority, start: u64, bytes: usize, deadline: Option<Instant>) -> Entry {
    Entry {
        priority,
        rank: 0,
        start: Instant::from_nanos(start),
        bytes,
        deadline,
    }
}

fn plain(start: u64) -> Entry {
    entry(Priority::Regular, start, 0, None)
}

/// A call that records that it ran, and finishes.
struct Note<R: Runtime> {
    name: &'static str,
    log: Arc<Log<R>>,
}

impl<R: Runtime> Resumable for Note<R> {
    fn run(&mut self, _: &Waker) -> Step {
        self.log.push(Event::Ran(self.name));
        self.log.push(Event::Done(self.name));
        Step::Done
    }

    fn fatal(self: Box<Self>, failure: FatalIo) {
        panic!("a test call raised no fatal I/O failure, not {failure}");
    }

    fn stop(self: Box<Self>, why: Stopped) {
        self.log.push(Event::Stopped(self.name, why));
    }
}

fn note<R: Runtime>(name: &'static str, log: &Arc<Log<R>>) -> Box<Note<R>> {
    Box::new(Note {
        name,
        log: log.clone(),
    })
}

const SEEDS: Range<u64> = 0..4;

fn sim_seeds(name: &str, body: impl Fn(&SimRuntime)) {
    sim_seeds_in(name, SEEDS, ONE, body);
}

/// Run `body` in a simulator of each seed of `seeds` holding the items `rows`.
fn sim_seeds_in(name: &str, seeds: Range<u64>, rows: &'static str, body: impl Fn(&SimRuntime)) {
    *SIM_ROWS.lock().unwrap() = rows;
    for seed in sweep(seeds) {
        let mut sim = write_path::sim(
            seed,
            Config {
                switch_rate: 0.3,
                ..Config::default()
            },
            &items_fixture(rows),
        );
        let outcome = sim.run(|rt| body(&rt));
        assert_eq!(Outcome::Finished, outcome, "{name}, seed {seed}");
    }
}
const ITEMS: &str =
    "type Item = { id: Key items, n: I64 }\nrelation items : Item key id generate sequence\n";
const ONE: &str = "[Item { id: items.key(1), n: 0 }]";
const TWO: &str = "[Item { id: items.key(1), n: 0 }, Item { id: items.key(2), n: 10 }]";
const BUMP: &str = "update i in items set { i with n: i.n + 1 }";
const BUMP_FIRST: &str = "update i in items where i.id == items.key(1) set { i with n: i.n + 1 }";
const BUMP_SECOND: &str = "update i in items where i.id == items.key(2) set { i with n: i.n + 1 }";
const INSERT_THEN_BUMP: &str =
    "insert items { id: items.key(9), n: 5 }\nupdate i in items set { i with n: i.n + 1 }";
const READ: &str = "from i in items select i.n";
const IDS: &str = "from i in items select i.id";
const TEXTS: [&str; 6] = [BUMP, BUMP_FIRST, BUMP_SECOND, INSERT_THEN_BUMP, READ, IDS];

/// Statements ready for the engine.
struct Prepared {
    terms: Arc<Terms>,
    items: Vec<Tm>,
}

fn prepare<R: Runtime>(w: &WritePath<R>, text: &str) -> Prepared {
    let items = parse_adhoc(text, Options::default())
        .ok()
        .unwrap_or_else(|_| panic!("`{text}` does not parse"));
    let adhoc = check_adhoc(w.compiled(), &items, &BTreeMap::new())
        .unwrap_or_else(|ds| panic!("`{text}` does not check: {ds:?}"));
    let normal = norm::adhoc(w.compiled(), &adhoc)
        .unwrap_or_else(|e| panic!("`{text}` has no normal form: {e:?}"));
    let (terms, items, ..) = normal.into_parts();
    Prepared {
        items,
        terms: Arc::new(terms),
    }
}

/// A database of the items `rows`, with each of [`TEXTS`] prepared over it.
struct Items<R: Runtime> {
    schema: Arc<Committed>,
    db: Database<R>,
    texts: BTreeMap<&'static str, Prepared>,
}

/// Returns the fixture of the items `rows`.
fn items_fixture(rows: &str) -> Fixture {
    let mut f = Fixture::new(ITEMS);
    f.rows("items", rows);
    f
}

/// The rows the simulator [`sim_seeds_in`] made holds.
static SIM_ROWS: Mutex<&str> = Mutex::new("");

/// A runtime the calls run on, making the database of the items it is given.
trait Holds: Runtime {
    /// Returns the write path over the items `rows`.
    fn write_path(&self, rows: &'static str) -> WritePath<Self>;
}

impl Holds for SimRuntime {
    /// Preconditions: the simulator is the one [`sim_seeds_in`] made for `rows`.
    fn write_path(&self, rows: &'static str) -> WritePath<SimRuntime> {
        assert_eq!(
            *SIM_ROWS.lock().unwrap(),
            rows,
            "the simulator holds the items"
        );
        WritePath::loaded(self, &items_fixture(rows), None)
    }
}

fn items<R: Holds>(rt: &R, rows: &'static str) -> Arc<Items<R>> {
    let w = rt.write_path(rows);
    Arc::new(Items {
        texts: TEXTS.into_iter().map(|t| (t, prepare(&w, t))).collect(),
        schema: w.schema().clone(),
        db: w.into_db(),
    })
}

impl<R: Runtime> Items<R> {
    fn text<'a>(&'a self, src: &str) -> Text<'a> {
        let p = &self.texts[src];
        Text {
            schema: &self.schema,
            terms: &p.terms,
            items: write::Items::new(&p.items, RootKind::Adhoc),
            params: &[],
            clock: 0,
            caller: None,
        }
    }

    fn run(&self, tx: &Txn, src: &str, bounds: Bounds) -> Result<Vec<write::Outcome>, Failed> {
        self.db.statements(
            super::super::Leave::system(),
            tx,
            self.text(src),
            &mut Local::default(),
            bounds,
        )
    }

    fn bump(&self, tx: &Txn) {
        self.run(tx, BUMP, Bounds::default()).unwrap();
    }

    /// Returns the set `src` reads in a transaction of its own.
    fn read(&self, src: &str) -> Val {
        let tx = self.db.begin_read(false).unwrap();
        let mut out = self.run(&tx, src, Bounds::default()).unwrap();
        self.db.commit(tx).unwrap();
        out.remove(0).result
    }

    fn values(&self) -> Val {
        self.read(READ)
    }
}

fn ints(ns: &[i64]) -> Val {
    Val::set(ns.iter().map(|n| Val::Int(*n)).collect())
}

/// A call that runs `src` as the statements of one transaction, suspending at transaction
/// waits, then commits.
struct Write<R: Runtime> {
    name: &'static str,
    items: Arc<Items<R>>,
    src: &'static str,
    bounds: Bounds,
    /// The transaction, begun at the first step when `None`.
    tx: Option<Txn>,
    /// The transaction the waker is registered on, with the waker.
    watched: Option<(Xid, Waker)>,
    log: Arc<Log<R>>,
}

fn write<R: Runtime>(
    name: &'static str,
    src: &'static str,
    items: &Arc<Items<R>>,
    log: &Arc<Log<R>>,
) -> Write<R> {
    Write {
        name,
        items: items.clone(),
        src,
        bounds: Bounds::default(),
        tx: None,
        watched: None,
        log: log.clone(),
    }
}

impl<R: Runtime> Write<R> {
    fn failed(&mut self, error: write::Error) -> Step {
        let tx = self.tx.take().expect("a failing write has its transaction");
        self.items.db.abort(tx).unwrap();
        self.log.push(Event::Failed(self.name, error));
        Step::Done
    }
}

impl<R: Runtime> Resumable for Write<R> {
    fn run(&mut self, waker: &Waker) -> Step {
        self.log.push(Event::Ran(self.name));
        self.watched = None;
        let items = self.items.clone();
        let tx = self
            .tx
            .get_or_insert_with(|| items.db.begin().expect("a transaction"));
        loop {
            let bounds = Bounds {
                suspend: true,
                ..self.bounds.clone()
            };
            match items.run(tx, self.src, bounds) {
                Ok(_) => {
                    let tx = self.tx.take().expect("a write has its transaction");
                    items.db.commit(tx).unwrap();
                    self.log.push(Event::Done(self.name));
                    return Step::Done;
                }
                Err(Failed {
                    error: write::Error::Blocked { on, rerun },
                    ..
                }) => {
                    self.bounds.rerun = Some(rerun);
                    let watched = match on {
                        Awaited::Writer { xid, heap } => {
                            items.db.watch(tx.xid(), (xid, heap), waker)
                        }
                        Awaited::Gate(gate) => Ok(items.db.watch_gate(tx.xid(), gate, waker)),
                    };
                    match watched {
                        Ok(Watch::Ended) => {}
                        Ok(Watch::Pending) => {
                            self.watched = Some((on.xid(), waker.clone()));
                            self.log.push(Event::Waiting(self.name));
                            return Step::Wait;
                        }
                        Err(f) => return self.failed(f.into()),
                    }
                }
                Err(Failed { error, .. }) => return self.failed(error),
            }
        }
    }

    fn fatal(self: Box<Self>, failure: FatalIo) {
        panic!("a test call raised no fatal I/O failure, not {failure}");
    }

    fn stop(mut self: Box<Self>, why: Stopped) {
        if let Some(tx) = self.tx.take() {
            if let Some((on, w)) = &self.watched {
                self.items.db.withdraw(tx.xid(), *on, w);
            }
            self.items.db.abort(tx).unwrap();
        }
        self.log.push(Event::Stopped(self.name, why));
    }
}

/// A call that commits or aborts a transaction another thread began.
struct Finish<R: Runtime> {
    items: Arc<Items<R>>,
    tx: Option<Txn>,
    commit: bool,
    log: Arc<Log<R>>,
}

impl<R: Runtime> Resumable for Finish<R> {
    fn run(&mut self, _: &Waker) -> Step {
        let tx = self.tx.take().expect("a finish runs once");
        if self.commit {
            self.items.db.commit(tx).unwrap();
        } else {
            self.items.db.abort(tx).unwrap();
        }
        self.log.push(Event::Done("finish"));
        Step::Done
    }

    fn fatal(self: Box<Self>, failure: FatalIo) {
        panic!("a test call raised no fatal I/O failure, not {failure}");
    }

    fn stop(self: Box<Self>, why: Stopped) {
        self.log.push(Event::Stopped("finish", why));
    }
}

const BUMPS: [&str; 4] = ["b0", "b1", "b2", "b3"];

/// Four bumps wait on a transaction holding the item, on two workers; a queued call then ends
/// that transaction. Returns the log.
fn bumps_behind<R: Holds>(rt: &R, commit: bool) -> (Arc<Items<R>>, Arc<Log<R>>) {
    let items = items(rt, ONE);
    let pool = Scheduler::start(rt.clone(), 2);
    let log = Log::new(rt);
    let t0 = items.db.begin().unwrap();
    items.bump(&t0);
    for (i, name) in BUMPS.into_iter().enumerate() {
        pool.admit(
            plain(10 + i as u64),
            Box::new(write(name, BUMP, &items, &log)),
        )
        .unwrap();
    }
    log.until(|es| BUMPS.iter().all(|n| es.contains(&Event::Waiting(n))));
    let finish = Finish {
        items: items.clone(),
        tx: Some(t0),
        commit,
        log: log.clone(),
    };
    pool.admit(entry(Priority::AdHoc, 20, 0, None), Box::new(finish))
        .unwrap();
    log.until(|es| {
        es.contains(&Event::Done("finish"))
            && BUMPS.iter().all(|n| {
                es.iter()
                    .any(|e| matches!(e, Event::Done(m) | Event::Failed(m, _) if m == n))
            })
    });
    pool.shutdown();
    (items, log)
}

fn a_queued_commit_runs_while_every_write_waits<R: Holds>(rt: &R) {
    let (items, log) = bumps_behind(rt, true);
    for n in BUMPS {
        assert!(
            log.events().iter().any(
                |e| matches!(e, Event::Failed(m, write::Error::Serialization { .. }) if *m == n)
            ),
            "{n}: {:?}",
            log.events()
        );
    }
    assert_eq!(ints(&[1]), items.values());
}

#[test]
fn a_queued_commit_runs_while_every_write_waits_sim() {
    sim_seeds(
        "queued commit",
        a_queued_commit_runs_while_every_write_waits,
    );
}

fn waiting_writes_resume_after_an_abort<R: Holds>(rt: &R) {
    let (items, log) = bumps_behind(rt, false);
    let done = log.count(|e| matches!(e, Event::Done(n) if n.starts_with('b')));
    assert_eq!(1, done, "{:?}", log.events());
    assert_eq!(ints(&[1]), items.values());
}

#[test]
fn waiting_writes_resume_after_an_abort_sim() {
    sim_seeds("queued abort", waiting_writes_resume_after_an_abort);
}

#[test]
fn a_cancelled_waiting_write_leaves_the_others_waiting() {
    sim_seeds("cancel write", |rt| {
        let items = items(rt, ONE);
        let pool = Scheduler::start(rt.clone(), 1);
        let log = Log::new(rt);
        let t0 = items.db.begin().unwrap();
        items.bump(&t0);
        let b0 = pool
            .admit(plain(0), Box::new(write("b0", BUMP, &items, &log)))
            .unwrap();
        pool.admit(plain(1), Box::new(write("b1", BUMP, &items, &log)))
            .unwrap();
        log.until(|es| es.contains(&Event::Waiting("b0")) && es.contains(&Event::Waiting("b1")));
        b0.cancel();
        log.until(|es| es.contains(&Event::Stopped("b0", Stopped::Cancelled)));
        items.db.abort(t0).unwrap();
        log.until(|es| es.contains(&Event::Done("b1")));
        assert!(!log.has(&Event::Done("b0")));
        assert_eq!(ints(&[1]), items.values());
        pool.shutdown();
    });
}

/// A call of two statements suspends at its second, and once woken reruns both, the first's
/// insert undone in between.
fn a_two_statement_call_suspends_and_resumes<R: Holds>(rt: &R) {
    let items = items(rt, ONE);
    let pool = Scheduler::start(rt.clone(), 1);
    let log = Log::new(rt);
    let t0 = items.db.begin().unwrap();
    items.bump(&t0);
    pool.admit(
        plain(0),
        Box::new(write("two", INSERT_THEN_BUMP, &items, &log)),
    )
    .unwrap();
    log.until(|es| es.contains(&Event::Waiting("two")));
    items.db.abort(t0).unwrap();
    log.until(|es| {
        es.iter()
            .any(|e| matches!(e, Event::Done(_) | Event::Failed(..)))
    });
    assert_eq!(
        vec![
            Event::Ran("two"),
            Event::Waiting("two"),
            Event::Ran("two"),
            Event::Done("two"),
        ],
        log.events()
    );
    assert_eq!(ints(&[1, 6]), items.values());
    assert_eq!(2, items.read(IDS).as_set().unwrap().len());
    pool.shutdown();
}

#[test]
fn a_two_statement_call_suspends_and_resumes_sim() {
    sim_seeds("two statements", a_two_statement_call_suspends_and_resumes);
}

/// A write waiting for a transaction stops at its deadline, aborting its own.
fn a_waiting_write_stops_at_its_deadline<R: Holds>(rt: &R) {
    let items = items(rt, ONE);
    let pool = Scheduler::start(rt.clone(), 1);
    let log = Log::new(rt);
    let t0 = items.db.begin().unwrap();
    items.bump(&t0);
    let deadline = rt.now() + Duration::from_millis(100);
    pool.admit(
        entry(Priority::Regular, 0, 0, Some(deadline)),
        Box::new(write("late", BUMP, &items, &log)),
    )
    .unwrap();
    log.until(|es| es.iter().any(|e| matches!(e, Event::Stopped(..))));
    let stopped = Event::Stopped("late", Stopped::DeadlineExceeded);
    let events = log.events();
    assert!(
        events == [Event::Ran("late"), Event::Waiting("late"), stopped.clone()]
            || events == [stopped],
        "a waiting or a queued call stops at its deadline: {events:?}"
    );
    items.db.commit(t0).unwrap();
    pool.admit(plain(1), Box::new(write("next", BUMP, &items, &log)))
        .unwrap();
    log.until(|es| es.contains(&Event::Done("next")));
    assert_eq!(ints(&[2]), items.values());
    pool.shutdown();
}

#[test]
fn a_waiting_write_stops_at_its_deadline_sim() {
    sim_seeds("waiting deadline", a_waiting_write_stops_at_its_deadline);
}

/// A suspended wait counts toward the statement's time limit: the rerun fails once the limit
/// from the first run has passed.
#[test]
fn a_rerun_keeps_the_statement_limit_of_its_first_run() {
    sim_seeds("rerun limit", |rt| {
        let items = items(rt, ONE);
        let pool = Scheduler::start(rt.clone(), 1);
        let log = Log::new(rt);
        let t0 = items.db.begin().unwrap();
        items.bump(&t0);
        let after = Duration::from_millis(30);
        let mut w = write("limited", BUMP, &items, &log);
        w.bounds.limit = Some(after);
        pool.admit(plain(0), Box::new(w)).unwrap();
        log.until(|es| es.contains(&Event::Waiting("limited")));
        sleep(rt, after * 2);
        items.db.abort(t0).unwrap();
        log.until(|es| {
            es.iter()
                .any(|e| matches!(e, Event::Done(_) | Event::Failed(..)))
        });
        assert_eq!(
            Some(&Event::Failed(
                "limited",
                write::Error::from(exec::Error::StatementLimit(Exceeded::Time { after }))
            )),
            log.events().last()
        );
        assert_eq!(ints(&[0]), items.values());
        pool.shutdown();
    });
}

/// A rerun runs the statements before the one that suspended without the statement limit: a
/// wait past the limit fails the suspended statement, not an earlier one.
#[test]
fn a_rerun_limits_only_the_statement_that_suspended() {
    sim_seeds("rerun limit item", |rt| {
        let items = items(rt, ONE);
        let t0 = items.db.begin().unwrap();
        items.bump(&t0);
        let after = Duration::from_millis(30);
        let tx = items.db.begin().unwrap();
        let bounds = Bounds {
            limit: Some(after),
            suspend: true,
            ..Bounds::default()
        };
        let Err(Failed {
            item: 1,
            error: write::Error::Blocked { rerun, .. },
            ..
        }) = items.run(&tx, INSERT_THEN_BUMP, bounds.clone())
        else {
            panic!("the second statement suspends")
        };
        sleep(rt, after * 2);
        items.db.abort(t0).unwrap();
        let rerun = Bounds {
            rerun: Some(rerun),
            ..bounds
        };
        assert_eq!(
            Err(Failed::new(
                1,
                exec::Error::StatementLimit(Exceeded::Time { after }).into()
            )),
            items.run(&tx, INSERT_THEN_BUMP, rerun)
        );
        items.db.abort(tx).unwrap();
    });
}

/// A wait shorter than the limit leaves the rerun of the earlier statements out of the
/// suspended statement's limit.
#[test]
fn a_rerun_within_the_limit_finishes() {
    sim_seeds("rerun within limit", |rt| {
        let items = items(rt, ONE);
        let t0 = items.db.begin().unwrap();
        items.bump(&t0);
        let after = Duration::from_millis(30);
        let tx = items.db.begin().unwrap();
        let bounds = Bounds {
            limit: Some(after),
            suspend: true,
            ..Bounds::default()
        };
        let Err(Failed {
            error: write::Error::Blocked { rerun, .. },
            ..
        }) = items.run(&tx, INSERT_THEN_BUMP, bounds.clone())
        else {
            panic!("the second statement suspends")
        };
        sleep(rt, after / 3);
        items.db.abort(t0).unwrap();
        let rerun = Bounds {
            rerun: Some(rerun),
            ..bounds
        };
        let ran = items
            .run(&tx, INSERT_THEN_BUMP, rerun)
            .unwrap_or_else(|f| panic!("the rerun fails: {f:?}"));
        assert_eq!(2, ran.len());
        items.db.commit(tx).unwrap();
        assert_eq!(ints(&[1, 6]), items.values());
    });
}

/// Of two transactions each holding the item the other next writes, the second to wait fails
/// with a deadlock and the first goes on, whether the waits suspend or block.
fn a_deadlock_fails_the_second_waiter<R: Holds>(rt: &R, suspend: bool, settle: Duration) {
    let items = items(rt, TWO);
    let log = Log::new(rt);
    let t1 = items.db.begin().unwrap();
    items.run(&t1, BUMP_FIRST, Bounds::default()).unwrap();
    let t2 = items.db.begin().unwrap();
    items.run(&t2, BUMP_SECOND, Bounds::default()).unwrap();
    let mut first = write("first", BUMP_SECOND, &items, &log);
    first.tx = Some(t1);
    let mut second = write("second", BUMP_FIRST, &items, &log);
    second.tx = Some(t2);
    let finished = |es: &[Event]| {
        es.iter()
            .filter(|e| matches!(e, Event::Done(_) | Event::Failed(..)))
            .count()
            == 2
    };
    if suspend {
        let pool = Scheduler::start(rt.clone(), 1);
        pool.admit(plain(0), Box::new(first)).unwrap();
        log.until(|es| es.contains(&Event::Waiting("first")));
        pool.admit(plain(1), Box::new(second)).unwrap();
        log.until(finished);
        pool.shutdown();
    } else {
        let a = rt.spawn("first", move || blocking(first));
        sleep(rt, settle);
        let b = rt.spawn("second", move || blocking(second));
        log.until(finished);
        rt.join(a);
        rt.join(b);
    }
    let ends: Vec<Event> = log
        .events()
        .into_iter()
        .filter(|e| matches!(e, Event::Done(_) | Event::Failed(..)))
        .collect();
    assert!(
        matches!(
            &ends[..],
            [
                Event::Failed(
                    "second",
                    write::Error::Exec(exec::Error::Serialization(f))
                        | write::Error::Serialization { conflict: f, .. }
                ),
                Event::Done("first"),
            ] if f.cause() == Cause::Deadlock
        ),
        "{ends:?}"
    );
    assert_eq!(ints(&[1, 11]), items.values());
}

/// Run `w`'s statements once, parking at transaction waits, then commit or abort.
fn blocking<R: Runtime>(mut w: Write<R>) {
    let tx =
        w.tx.take()
            .expect("a blocking write is given its transaction");
    match w.items.run(&tx, w.src, w.bounds.clone()) {
        Ok(_) => {
            w.items.db.commit(tx).unwrap();
            w.log.push(Event::Done(w.name));
        }
        Err(Failed { error, .. }) => {
            w.items.db.abort(tx).unwrap();
            w.log.push(Event::Failed(w.name, error));
        }
    }
}

#[test]
fn a_deadlock_between_suspended_calls_fails_the_second_waiter_sim() {
    sim_seeds_in("suspended deadlock", SEEDS, TWO, |rt| {
        a_deadlock_fails_the_second_waiter(rt, true, Duration::ZERO);
    });
}

#[test]
fn a_deadlock_between_blocked_writes_fails_the_second_waiter_sim() {
    sim_seeds_in("blocking deadlock", SEEDS, TWO, |rt| {
        a_deadlock_fails_the_second_waiter(rt, false, Duration::from_millis(20));
    });
}

/// A wait, suspended, for a deferrable read-only transaction's snapshot to be safe.
struct Defer {
    items: Arc<Items<SimRuntime>>,
    tx: Option<Txn>,
    /// The transaction the waker is registered on, with the waker.
    watched: Option<(Xid, Waker)>,
    log: Arc<Log<SimRuntime>>,
}

impl Resumable for Defer {
    fn run(&mut self, waker: &Waker) -> Step {
        let db = &self.items.db;
        self.watched = None;
        loop {
            let tx = self.tx.take().expect("a deferral holds its transaction");
            match db.defer(tx).unwrap() {
                Deferral::Safe(tx) => {
                    db.commit(tx).unwrap();
                    self.log.push(Event::Done("defer"));
                    return Step::Done;
                }
                Deferral::Wait { tx, on } => {
                    self.tx = Some(tx);
                    if db.watch_as_reader(on, waker) == Watch::Pending {
                        self.watched = Some((on, waker.clone()));
                        self.log.push(Event::Waiting("defer"));
                        return Step::Wait;
                    }
                }
            }
        }
    }

    fn fatal(self: Box<Self>, failure: FatalIo) {
        panic!("a test call raised no fatal I/O failure, not {failure}");
    }

    fn stop(mut self: Box<Self>, why: Stopped) {
        if let Some((on, w)) = &self.watched {
            self.items.db.withdraw(None, *on, w);
        }
        if let Some(tx) = self.tx.take() {
            self.items.db.abort(tx).unwrap();
        }
        self.log.push(Event::Stopped("defer", why));
    }
}

#[test]
fn a_deferrable_read_waits_suspended_for_a_safe_snapshot() {
    sim_seeds("deferrable", |rt| {
        let items = items(rt, ONE);
        let pool = Scheduler::start(rt.clone(), 1);
        let log = Log::new(rt);
        let writer = items.db.begin().unwrap();
        items.bump(&writer);
        let defer = Defer {
            items: items.clone(),
            tx: Some(items.db.begin_deferrable().unwrap()),
            watched: None,
            log: log.clone(),
        };
        pool.admit(plain(0), Box::new(defer)).unwrap();
        log.until(|es| es.contains(&Event::Waiting("defer")));
        pool.admit(plain(1), note("other", &log)).unwrap();
        log.until(|es| es.contains(&Event::Done("other")));
        assert!(!log.has(&Event::Done("defer")));
        items.db.commit(writer).unwrap();
        log.until(|es| es.contains(&Event::Done("defer")));
        pool.shutdown();
    });
}

const COUNTERS: &str = "module counters\nadd module counters\nadd type Counter = { id: Key counters, value: I64 }\nadd relation counters : Counter key id generate sequence\n";
const INCREMENT: &str = "import counters\nquery value () -> Set I64 = from c in counters select c.value\ntxn increment () -> () = transact update c in counters set { c with value: c.value + 1 }\n";
const UPDATE: &str = "update c in counters set { c with value: c.value + 1 }";

fn counter_options() -> OpenOptions {
    OpenOptions {
        create: Some(CreateOptions::default()),
        workers: Some(2),
        registrations: vec![Registration::new("counter", INCREMENT)],
        ..OpenOptions::default()
    }
}

fn counter_value<R: Runtime>(db: &crate::Database<R>) -> Vec<Value> {
    let calls = db.registered("counter").unwrap();
    let crate::Called::Rows(rows) = calls.call(1, &[], &CallOptions::default()).unwrap() else {
        panic!("the query returns rows")
    };
    rows.collect::<Result<_, _>>().unwrap()
}

#[test]
fn a_synchronous_call_still_blocks_on_a_transaction_sim() {
    sim_seeds_in("synchronous", 0..2, ONE, |rt| {
        let db = crate::Database::open_in(
            rt.clone(),
            "counter.adt",
            &SchemaLog::new([COUNTERS]),
            &counter_options(),
        )
        .unwrap();
        db.query_text("insert counters { value: 0 }", &[], &CallOptions::default())
            .unwrap();
        let mut txn = db.begin(&TxnOptions::default()).unwrap();
        txn.query_text(UPDATE, &[], &TxnCallOptions::default())
            .unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let calls = db.registered("counter").unwrap();
        let caller = {
            let done = done.clone();
            rt.spawn("increment", move || {
                calls.call(2, &[], &CallOptions::default()).unwrap();
                done.store(true, Ordering::Release);
            })
        };
        sleep(rt, Duration::from_millis(20));
        assert!(
            !done.load(Ordering::Acquire),
            "the call waits for the transaction"
        );
        txn.commit(None).unwrap();
        rt.join(caller);
        assert_eq!(vec![Value::Int(2)], counter_value(&db));
        db.close().unwrap();
    });
}

/// Returns the bytes charged, and the allocations, readying each statement of a text of `n`
/// reads of the items makes, on `rt`.
fn readied(rt: &SimRuntime, n: usize) -> Vec<(usize, usize)> {
    let w = rt.write_path(ONE);
    let p = prepare(&w, &vec![READ; n].join("\n"));
    assert_eq!(n, p.items.len(), "the statements of the text");
    let schema = w.schema().clone();
    let db = w.into_db();
    let tx = db.begin().expect("a transaction begins");
    let text = Text {
        schema: &schema,
        terms: &p.terms,
        items: write::Items::new(&p.items, RootKind::Adhoc),
        params: &[],
        clock: 0,
        caller: None,
    };
    let unbounded = super::super::grant::unbounded;
    let got = (p.items.iter())
        .map(|&t| {
            let (bytes, allocations) = (adtb_heap_cap::charged(), adtb_heap_cap::allocations());
            let stop = (write::Stop::default(), unbounded(), unbounded());
            let stmt = super::super::eval::Stmt::new(&db, &tx, text, t, db.options, stop)
                .unwrap_or_else(|e| panic!("statement {t:?} is ready: {e:?}"));
            let got = (
                adtb_heap_cap::charged() - bytes,
                adtb_heap_cap::allocations() - allocations,
            );
            drop(stmt);
            got
        })
        .collect();
    db.abort(tx).expect("the transaction aborts");
    got
}

#[test]
fn readying_a_statement_takes_the_same_memory_however_many_statements_share_its_text() {
    sim_seeds_in("readied", 0..1, ONE, |rt| {
        let [one] = readied(rt, 1)[..] else {
            panic!("one statement")
        };
        for n in [16, 32] {
            assert_eq!(vec![one; n], readied(rt, n), "{n} statements");
        }
    });
}

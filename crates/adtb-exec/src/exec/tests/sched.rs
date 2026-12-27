use std::convert::Infallible;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Wake, Waker};
use std::time::Duration;

use adtb_sim::SimRuntime;
use adtb_sys::os::{Backend, OsRuntime};
use adtb_testkit::scratch::Scratch;

use super::super::{
    Admission, Entry, Priority, Refusal, Refused, Resumable, Scheduler, Step, Stopped, Task,
};
use crate::mvcc::{Begun, Transactions, Waits, Watch, Xid};
use crate::runtime::{FatalIo, Instant, Runtime, ThreadId};
use crate::storage::Pager;
use crate::test_world::{entry, note, plain, sleep};
use adtb_testkit::process::{once, switching};

type Event = crate::test_world::Event<Infallible>;
type Log<R> = crate::test_world::Log<R, Infallible>;

/// The transactions of a new file.
struct World<R: Runtime> {
    pager: Pager<R>,
    txns: Transactions<R>,
}

impl<R: Runtime> World<R> {
    fn new(rt: &R) -> Arc<World<R>> {
        let options = adtb_store::test_world::options(16);
        let pager = Pager::create(rt.clone(), &options).expect("a new file");
        let txns = Transactions::create(rt.clone(), &pager).expect("its commit log");
        Arc::new(World { pager, txns })
    }

    fn waits(&self) -> &Waits<R> {
        self.txns.waits()
    }

    /// Begin a transaction. Returns its id and what ends it.
    fn begin(&self) -> (Xid, Ending) {
        let begun = self.txns.begin(&self.pager).expect("a begin");
        (begun.xid(), Arc::new(Mutex::new(Some(begun))))
    }

    /// End the transaction of `ending`.
    fn end(&self, ending: &Ending) {
        let begun = ending.lock().unwrap().take().expect("it runs");
        self.txns.abort(&self.pager, begun).expect("an abort");
    }
}

/// The guard of a transaction, until a call ends it.
type Ending = Arc<Mutex<Option<Begun>>>;

/// A call that waits for transaction `on` to end, and finishes. With `end_first`, it ends
/// `on` itself during its first step, after registering.
struct Gate<R: Runtime> {
    name: &'static str,
    on: Xid,
    world: Arc<World<R>>,
    log: Arc<Log<R>>,
    registered: Option<Waker>,
    end_first: Option<Ending>,
}

impl<R: Runtime> Resumable for Gate<R> {
    fn run(&mut self, waker: &Waker) -> Step {
        self.log.push(Event::Ran(self.name));
        match self.world.waits().watch_as_reader(self.on, waker) {
            Watch::Ended => {
                self.log.push(Event::Done(self.name));
                Step::Done
            }
            Watch::Pending => {
                self.registered = Some(waker.clone());
                if let Some(ending) = self.end_first.take() {
                    self.world.end(&ending);
                }
                self.log.push(Event::Waiting(self.name));
                Step::Wait
            }
        }
    }

    fn fatal(self: Box<Self>, failure: FatalIo) {
        panic!("a test call raised no fatal I/O failure, not {failure}");
    }

    fn stop(self: Box<Self>, why: Stopped) {
        if let Some(w) = &self.registered {
            self.world.waits().withdraw(None, self.on, w);
        }
        self.log.push(Event::Stopped(self.name, why));
    }
}

fn gate<R: Runtime>(
    name: &'static str,
    on: Xid,
    world: &Arc<World<R>>,
    log: &Arc<Log<R>>,
) -> Box<Gate<R>> {
    Box::new(Gate {
        name,
        on,
        world: world.clone(),
        log: log.clone(),
        registered: None,
        end_first: None,
    })
}

/// A call that ends a transaction, as its commit does.
struct End<R: Runtime> {
    name: &'static str,
    ending: Ending,
    world: Arc<World<R>>,
    log: Arc<Log<R>>,
}

impl<R: Runtime> Resumable for End<R> {
    fn run(&mut self, _: &Waker) -> Step {
        self.log.push(Event::Ran(self.name));
        self.world.end(&self.ending);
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

/// A task that keeps its worker until released.
pub(super) struct Hold<R: Runtime> {
    rt: R,
    state: Mutex<(bool, Option<ThreadId>)>,
}

impl<R: Runtime> Hold<R> {
    pub(super) fn new(rt: &R) -> Arc<Hold<R>> {
        Arc::new(Hold {
            rt: rt.clone(),
            state: Mutex::new((false, None)),
        })
    }

    pub(super) fn task(self: &Arc<Self>) -> Task {
        let hold = self.clone();
        Box::new(move || {
            hold.state.lock().unwrap().1 = Some(hold.rt.current());
            while !hold.state.lock().unwrap().0 {
                hold.rt.park();
            }
        })
    }

    /// Wait until a worker runs the task.
    pub(super) fn taken(&self, rt: &R) {
        while self.state.lock().unwrap().1.is_none() {
            rt.yield_now();
        }
    }

    pub(super) fn release(&self) {
        let held = {
            let mut st = self.state.lock().unwrap();
            st.0 = true;
            st.1
        };
        if let Some(t) = held {
            self.rt.unpark(t);
        }
    }
}

const SEEDS: Range<u64> = 0..4;

/// A held call counts against both bounds until its first wake lets it start, runs only then,
/// and stops as a queued one on a cancel, at its deadline and at shutdown.
fn held_calls_count_until_woken_and_stop_as_queued_ones<R: Runtime>(rt: &R) {
    let pool = Scheduler::start_with(
        rt.clone(),
        1,
        Admission {
            entries: 8,
            bytes: 200,
        },
    );
    let log = Log::new(rt);
    let held = |name, bytes, deadline| {
        pool.admit_held(
            entry(Priority::Regular, 0, bytes, deadline),
            note(name, &log),
        )
    };
    let soon = rt.now() + Duration::from_millis(10);
    let woken = held("woken", 60, None).unwrap();
    let cancelled = held("cancelled", 40, None).unwrap();
    sleep(rt, Duration::from_millis(1));
    assert_eq!(Vec::<Event>::new(), log.events());
    assert_eq!(
        Refusal::Overloaded,
        held("past the bytes", 1, None).unwrap_err().reason
    );
    cancelled.cancel();
    held("late", 0, Some(soon)).unwrap();
    held("closed", 0, None).unwrap();
    held("last", 0, None).unwrap();
    assert_eq!(
        Refusal::Overloaded,
        held("past the entries", 0, None).unwrap_err().reason
    );
    let waker = woken.waker();
    waker.wake_by_ref();
    waker.wake();
    log.until(|es| es.contains(&Event::Ran("woken")));
    held("after", 60, None).unwrap();
    log.until(|es| es.contains(&Event::Stopped("late", Stopped::DeadlineExceeded)));
    pool.shutdown();
    let mut events: Vec<String> = log.events().iter().map(|e| format!("{e:?}")).collect();
    events.sort();
    let stopped = |name, why| format!("{:?}", Event::Stopped(name, why));
    assert_eq!(
        vec![
            format!("{:?}", Event::Done("woken")),
            format!("{:?}", Event::Ran("woken")),
            stopped("after", Stopped::ShutDown),
            stopped("cancelled", Stopped::Cancelled),
            stopped("closed", Stopped::ShutDown),
            stopped("last", Stopped::ShutDown),
            stopped("late", Stopped::DeadlineExceeded),
        ],
        events
    );
}

/// A refused call is handed back; one larger than half the byte bound is refused as too large with
/// nothing queued, and every call after shutdown is refused.
fn a_call_is_refused_too_large_overloaded_or_after_shutdown<R: Runtime>(rt: &R) {
    let pool = Scheduler::start_with(
        rt.clone(),
        0,
        Admission {
            entries: 2,
            bytes: 200,
        },
    );
    let log = Log::new(rt);
    let big = pool
        .admit(entry(Priority::Regular, 0, 101, None), note("big", &log))
        .unwrap_err();
    assert_eq!(Refusal::TooLarge { most: 100 }, big.reason);
    pool.admit(plain(0), note("a", &log)).unwrap();
    let full = pool.admit(plain(0), note("b", &log)).unwrap_err();
    assert_eq!(Refusal::Overloaded, full.reason);
    pool.shutdown();
    let closed = pool.admit(plain(0), note("c", &log)).unwrap_err();
    assert_eq!(Refusal::ShutDown, closed.reason);
    assert_eq!(vec![Event::Stopped("a", Stopped::ShutDown)], log.events());
}

fn calls_run_by_priority_then_start<R: Runtime>(rt: &R) {
    let pool = Scheduler::start(rt.clone(), 1);
    let log = Log::new(rt);
    let hold = Hold::new(rt);
    pool.submit(hold.task());
    let calls = [
        ("adhoc-1", Priority::AdHoc, 1),
        ("regular-5", Priority::Regular, 5),
        ("background-0", Priority::Background, 0),
        ("regular-2", Priority::Regular, 2),
        ("regular-2b", Priority::Regular, 2),
        ("regular-1", Priority::Regular, 1),
    ];
    for (name, p, start) in calls {
        pool.admit(entry(p, start, 0, None), note(name, &log))
            .unwrap();
    }
    hold.release();
    log.until(|es| es.iter().filter(|e| matches!(e, Event::Done(_))).count() == calls.len());
    let done: Vec<&str> = log
        .events()
        .into_iter()
        .filter_map(|e| match e {
            Event::Done(n) => Some(n),
            _ => None,
        })
        .collect();
    assert_eq!(
        vec![
            "regular-1",
            "regular-2",
            "regular-2b",
            "regular-5",
            "background-0",
            "adhoc-1"
        ],
        done
    );
    pool.shutdown();
}

/// Run queued tasks on the calling thread until `done` holds of `log`.
fn help_until<R: Runtime>(pool: &Scheduler<R>, log: &Log<R>, done: impl Fn(&[Event]) -> bool) {
    while !done(&log.events()) {
        if !pool.help() {
            pool.runtime().yield_now();
        }
    }
}

fn queued_calls_stop_on_cancel_and_deadline<R: Runtime>(rt: &R) {
    let pool = Scheduler::start_with(
        rt.clone(),
        0,
        Admission {
            entries: 6,
            bytes: 200,
        },
    );
    let log = Log::new(rt);
    let soon = rt.now() + Duration::from_millis(10);
    let late = rt.now() + Duration::from_secs(3600);
    let a = pool.admit(plain(0), note("a", &log)).unwrap();
    pool.admit(entry(Priority::Regular, 0, 0, Some(soon)), note("b", &log))
        .unwrap();
    pool.admit(entry(Priority::Regular, 0, 0, Some(late)), note("c", &log))
        .unwrap();
    a.cancel();
    sleep(rt, Duration::from_millis(20));
    help_until(&pool, &log, |es| es.len() == 2);
    let mut events = log.events();
    events.sort_by_key(|e| format!("{e:?}"));
    assert_eq!(
        vec![
            Event::Stopped("a", Stopped::Cancelled),
            Event::Stopped("b", Stopped::DeadlineExceeded),
        ],
        events
    );
    pool.admit(plain(0), note("d", &log)).unwrap();
    pool.admit(plain(0), note("e", &log)).unwrap();
    assert_eq!(
        Refusal::Overloaded,
        pool.admit(plain(0), note("f", &log)).unwrap_err().reason
    );
    pool.shutdown();
}

fn waiting_calls_stop_on_cancel_and_deadline<R: Runtime>(rt: &R) {
    let pool = Scheduler::start(rt.clone(), 1);
    let log = Log::new(rt);
    let world = World::new(rt);
    let (x, ending) = world.begin();
    let soon = rt.now() + Duration::from_millis(10);
    let g1 = pool.admit(plain(0), gate("g1", x, &world, &log)).unwrap();
    pool.admit(
        entry(Priority::Regular, 0, 0, Some(soon)),
        gate("g2", x, &world, &log),
    )
    .unwrap();
    log.until(|es| {
        es.contains(&Event::Waiting("g1"))
            && (es.contains(&Event::Waiting("g2"))
                || es.contains(&Event::Stopped("g2", Stopped::DeadlineExceeded)))
    });
    g1.cancel();
    log.until(|es| es.contains(&Event::Stopped("g1", Stopped::Cancelled)));
    log.until(|es| es.contains(&Event::Stopped("g2", Stopped::DeadlineExceeded)));
    world.end(&ending);
    pool.admit(plain(1), note("after", &log)).unwrap();
    log.until(|es| es.contains(&Event::Done("after")));
    assert!(!log.has(&Event::Done("g1")));
    assert!(!log.has(&Event::Done("g2")));
    pool.shutdown();
}

struct Flag<R: Runtime> {
    rt: R,
    main: ThreadId,
    set: AtomicBool,
}

impl<R: Runtime> Wake for Flag<R> {
    fn wake(self: Arc<Self>) {
        self.set.store(true, Ordering::Release);
        self.rt.unpark(self.main);
    }
}

/// Race a registration with the end of the transaction it waits for, `rounds` times.
fn a_registration_racing_the_end_is_woken<R: Runtime>(rt: &R, rounds: usize) {
    let world = World::new(rt);
    for round in 0..rounds {
        let (x, ending) = world.begin();
        let flag = Arc::new(Flag {
            rt: rt.clone(),
            main: rt.current(),
            set: AtomicBool::new(false),
        });
        let waker = Waker::from(flag.clone());
        let ender = {
            let world = world.clone();
            rt.spawn("ender", move || world.end(&ending))
        };
        if world.waits().watch_as_reader(x, &waker) == Watch::Pending {
            while !flag.set.load(Ordering::Acquire) {
                rt.park();
            }
        }
        rt.join(ender);
        assert_eq!(
            Watch::Ended,
            world.waits().watch_as_reader(x, &waker),
            "round {round}"
        );
    }
}

/// A wake that comes while the call's step still runs runs it again.
fn a_wake_during_a_step_runs_the_call_again<R: Runtime>(rt: &R, rounds: usize) {
    let pool = Scheduler::start(rt.clone(), 2);
    let log = Log::new(rt);
    let world = World::new(rt);
    let (x, ending) = world.begin();
    let mut g = gate("self", x, &world, &log);
    g.end_first = Some(ending);
    pool.admit(plain(0), g).unwrap();
    log.until(|es| es.contains(&Event::Done("self")));
    for round in 0..rounds {
        let (on, ending) = world.begin();
        pool.admit(plain(0), gate("gate", on, &world, &log))
            .unwrap();
        pool.admit(
            plain(0),
            Box::new(End {
                name: "end",
                ending,
                world: world.clone(),
                log: log.clone(),
            }),
        )
        .unwrap();
        let want = round + 1;
        log.until(|es| {
            es.iter().filter(|e| **e == Event::Done("gate")).count() == want
                && es.iter().filter(|e| **e == Event::Done("end")).count() == want
        });
    }
    pool.shutdown();
}

/// Every worker's call waits for a transaction; the call that ends it, queued last at the lowest
/// priority, still runs.
fn a_queued_end_runs_while_every_call_waits<R: Runtime>(rt: &R) {
    let workers = 2;
    let pool = Scheduler::start(rt.clone(), workers);
    let log = Log::new(rt);
    let world = World::new(rt);
    let (x, ending) = world.begin();
    let names = ["w0", "w1", "w2", "w3"];
    for (i, name) in names.into_iter().enumerate() {
        pool.admit(plain(10 + i as u64), gate(name, x, &world, &log))
            .unwrap();
    }
    log.until(|es| {
        names
            .iter()
            .all(|n| es.contains(&Event::Waiting(n)) || es.contains(&Event::Done(n)))
    });
    pool.admit(
        entry(Priority::AdHoc, 20, 0, None),
        Box::new(End {
            name: "end",
            ending,
            world,
            log: log.clone(),
        }),
    )
    .unwrap();
    log.until(|es| {
        es.contains(&Event::Done("end")) && names.iter().all(|n| es.contains(&Event::Done(n)))
    });
    pool.shutdown();
}

/// A call whose deadline has passed when a worker would take it stops instead of running.
fn a_call_past_its_deadline_never_runs<R: Runtime>(rt: &R) {
    let pool = Scheduler::start(rt.clone(), 2);
    let log = Log::new(rt);
    let names = ["p0", "p1", "p2", "p3"];
    for name in names {
        pool.admit(
            entry(Priority::Regular, 0, 0, Some(rt.now())),
            note(name, &log),
        )
        .unwrap();
    }
    log.until(|es| {
        es.iter()
            .filter(|e| matches!(e, Event::Done(_) | Event::Stopped(..)))
            .count()
            == names.len()
    });
    for name in names {
        assert!(
            log.has(&Event::Stopped(name, Stopped::DeadlineExceeded)),
            "{name}: {:?}",
            log.events()
        );
    }
    pool.shutdown();
}

/// Shutdown stops every queued and waiting call, and a cancel after it does nothing.
fn shutdown_stops_queued_and_waiting_calls<R: Runtime>(rt: &R) {
    let log = Log::new(rt);
    let idle = Scheduler::start(rt.clone(), 0);
    let queued = idle.admit(plain(0), note("queued", &log)).unwrap();
    idle.shutdown();
    assert_eq!(
        vec![Event::Stopped("queued", Stopped::ShutDown)],
        log.events()
    );
    queued.cancel();
    assert!(!idle.help(), "a cancel after shutdown queues nothing");

    let pool = Scheduler::start(rt.clone(), 1);
    let world = World::new(rt);
    let (x, ending) = world.begin();
    let late = rt.now() + Duration::from_secs(3600);
    let waiting = pool
        .admit(
            entry(Priority::Regular, 0, 0, Some(late)),
            gate("waiting", x, &world, &log),
        )
        .unwrap();
    log.until(|es| es.contains(&Event::Waiting("waiting")));
    pool.shutdown();
    assert!(log.has(&Event::Stopped("waiting", Stopped::ShutDown)));
    waiting.cancel();
    assert!(!pool.help(), "a cancel after shutdown queues nothing");
    world.end(&ending);
    assert!(!log.has(&Event::Done("waiting")));
}

/// Admit the call `make` makes, making and admitting another while the admission queue is full.
fn admit_retrying<R: Runtime>(
    pool: &Scheduler<R>,
    entry: Entry,
    make: impl Fn() -> Box<dyn Resumable>,
) {
    while let Err(Refused { reason, .. }) = pool.admit(entry, make()) {
        assert_eq!(Refusal::Overloaded, reason);
        pool.runtime().yield_now();
    }
}

/// More calls wait than the admission bound admits.
fn waiting_calls_leave_the_admission_bound<R: Runtime>(rt: &R) {
    let pool = Scheduler::start_with(
        rt.clone(),
        2,
        Admission {
            entries: 4,
            bytes: 1 << 20,
        },
    );
    let log = Log::new(rt);
    let world = World::new(rt);
    let (x, ending) = world.begin();
    let names = ["w0", "w1", "w2", "w3", "w4", "w5"];
    for (i, name) in names.into_iter().enumerate() {
        admit_retrying(&pool, plain(i as u64), || gate(name, x, &world, &log));
    }
    log.until(|es| names.iter().all(|n| es.contains(&Event::Waiting(n))));
    admit_retrying(&pool, entry(Priority::AdHoc, 9, 0, None), || {
        Box::new(End {
            name: "end",
            ending: ending.clone(),
            world: world.clone(),
            log: log.clone(),
        })
    });
    log.until(|es| names.iter().all(|n| es.contains(&Event::Done(n))));
    pool.shutdown();
}

/// Returns a runtime over a new scratch directory, and the directory, which the runtime must not
/// outlive.
fn real() -> (Scratch, OsRuntime) {
    real_in("rt")
}

/// Returns a runtime over a new scratch directory labelled `name`, and the directory, which the
/// runtime must not outlive.
fn real_in(name: &str) -> (Scratch, OsRuntime) {
    let dir = Scratch::new("calls", name);
    let rt = OsRuntime::new(dir.path(), Backend::Pool { threads: 2 });
    (dir, rt)
}

#[test]
fn held_calls_count_until_woken_and_stop_as_queued_ones_sim() {
    sim_seeds("held", held_calls_count_until_woken_and_stop_as_queued_ones);
}

#[test]
fn a_call_is_refused_too_large_overloaded_or_after_shutdown_with_no_worker() {
    once(0, |rt| {
        a_call_is_refused_too_large_overloaded_or_after_shutdown(&rt);
    });
}

#[test]
fn calls_run_by_priority_then_start_sim() {
    sim_seeds("priority", calls_run_by_priority_then_start);
}

#[test]
fn queued_calls_stop_on_cancel_and_deadline_sim() {
    sim_seeds("queued stop", queued_calls_stop_on_cancel_and_deadline);
}

#[test]
fn waiting_calls_stop_on_cancel_and_deadline_sim() {
    sim_seeds("waiting stop", waiting_calls_stop_on_cancel_and_deadline);
}

#[test]
fn a_registration_racing_the_end_is_woken_sim() {
    sim_seeds("registration race", |rt| {
        a_registration_racing_the_end_is_woken(rt, 4);
    });
}

#[test]
fn a_registration_racing_the_end_is_woken_real() {
    let (_dir, rt) = real();
    a_registration_racing_the_end_is_woken(&rt, 200);
}

#[test]
fn a_wake_during_a_step_runs_the_call_again_sim() {
    sim_seeds("wake during step", |rt| {
        a_wake_during_a_step_runs_the_call_again(rt, 4);
    });
}

#[test]
fn a_queued_end_runs_while_every_call_waits_sim() {
    sim_seeds("queued end", a_queued_end_runs_while_every_call_waits);
}

#[test]
fn a_call_past_its_deadline_never_runs_sim() {
    sim_seeds("past deadline", a_call_past_its_deadline_never_runs);
}

#[test]
fn shutdown_stops_queued_and_waiting_calls_sim() {
    sim_seeds("shutdown", shutdown_stops_queued_and_waiting_calls);
}

#[test]
fn waiting_calls_leave_the_admission_bound_sim() {
    sim_seeds("past the bound", waiting_calls_leave_the_admission_bound);
}

/// A cancel racing shutdown stops the call once, with one of the two.
fn a_cancel_racing_shutdown_stops_once<R: Runtime>(rt: &R) {
    let pool = Scheduler::start(rt.clone(), 1);
    let log = Log::new(rt);
    let world = World::new(rt);
    let (x, _ending) = world.begin();
    let call = pool.admit(plain(0), gate("g", x, &world, &log)).unwrap();
    log.until(|es| es.contains(&Event::Waiting("g")));
    let canceller = {
        let rt2 = rt.clone();
        rt.spawn("cancel", move || {
            rt2.yield_now();
            call.cancel();
        })
    };
    pool.shutdown();
    rt.join(canceller);
    let stops = log.count(|e| matches!(e, Event::Stopped("g", _)));
    assert_eq!(1, stops, "{:?}", log.events());
}

#[test]
fn a_cancel_racing_shutdown_stops_once_sim() {
    sim_seeds("cancel shutdown", a_cancel_racing_shutdown_stops_once);
}

/// Dropping a scheduler without shutting it down stops its waiting calls.
fn a_dropped_scheduler_stops_its_calls<R: Runtime>(rt: &R) {
    let pool = Scheduler::start(rt.clone(), 1);
    let log = Log::new(rt);
    let world = World::new(rt);
    let (x, _ending) = world.begin();
    pool.admit(plain(0), gate("g", x, &world, &log)).unwrap();
    log.until(|es| es.contains(&Event::Waiting("g")));
    drop(pool);
    assert!(log.has(&Event::Stopped("g", Stopped::ShutDown)));
}

#[test]
fn a_dropped_scheduler_stops_its_calls_sim() {
    sim_seeds("dropped scheduler", a_dropped_scheduler_stops_its_calls);
}

/// A call waiting with an alarm is woken at it, though its dependency is not ready.
fn an_alarm_wakes_a_waiting_call<R: Runtime>(rt: &R) {
    let pool = Scheduler::start(rt.clone(), 1);
    let log = Log::new(rt);
    let at = rt.now() + Duration::from_millis(20);
    pool.admit(
        plain(0),
        Box::new(Alarm {
            at,
            runs: 0,
            log: log.clone(),
        }),
    )
    .unwrap();
    log.until(|es| es.contains(&Event::Done("alarm")));
    assert!(rt.now() >= at);
    assert_eq!(
        vec![
            Event::Ran("alarm"),
            Event::Ran("alarm"),
            Event::Done("alarm")
        ],
        log.events()
    );
    pool.shutdown();
}

/// A call that waits once with an alarm and no dependency, then finishes.
struct Alarm<R: Runtime> {
    at: Instant,
    runs: usize,
    log: Arc<Log<R>>,
}

impl<R: Runtime> Resumable for Alarm<R> {
    fn run(&mut self, _: &Waker) -> Step {
        self.log.push(Event::Ran("alarm"));
        self.runs += 1;
        if self.runs == 1 {
            return Step::WaitUntil(self.at);
        }
        self.log.push(Event::Done("alarm"));
        Step::Done
    }

    fn fatal(self: Box<Self>, failure: FatalIo) {
        panic!("a test call raised no fatal I/O failure, not {failure}");
    }

    fn stop(self: Box<Self>, why: Stopped) {
        self.log.push(Event::Stopped("alarm", why));
    }
}

#[test]
fn an_alarm_wakes_a_waiting_call_sim() {
    sim_seeds("alarm", an_alarm_wakes_a_waiting_call);
}

/// Run `body` in a simulator of each seed of [`SEEDS`], its threads switching often.
fn sim_seeds(name: &str, body: impl Fn(&SimRuntime)) {
    switching(name, SEEDS, &body);
}

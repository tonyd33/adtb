use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Wake, Waker};
use std::time::Duration;

use adtb_sim::{Config, Outcome, Sim, SimRuntime};
use adtb_sys::os::{Backend, OsRuntime};
use adtb_testkit::scratch::Scratch;
use adtb_testkit::seeds::sweep;

use super::super::{
    Admission, Entry, Priority, Refusal, Refused, Resumable, Scheduler, Step, Stopped, Task,
};
use crate::mvcc::{Waits, Watch, Xid};
use crate::runtime::{FatalIo, Instant, Io, Op, Runtime, ThreadId};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
    Ran(&'static str),
    Waiting(&'static str),
    Done(&'static str),
    Stopped(&'static str, Stopped),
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

/// A call that waits for transaction `on` to end, and finishes. With `end_first`, it ends
/// `on` itself during its first step, after registering.
struct Gate<R: Runtime> {
    name: &'static str,
    on: Xid,
    waits: Arc<Waits<R>>,
    log: Arc<Log<R>>,
    registered: Option<Waker>,
    end_first: bool,
}

impl<R: Runtime> Resumable for Gate<R> {
    fn run(&mut self, waker: &Waker) -> Step {
        self.log.push(Event::Ran(self.name));
        match self.waits.watch_as_reader(self.on, waker) {
            Watch::Ended => {
                self.log.push(Event::Done(self.name));
                Step::Done
            }
            Watch::Pending => {
                self.registered = Some(waker.clone());
                if std::mem::take(&mut self.end_first) {
                    self.waits.ended_tested(self.on);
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
            self.waits.withdraw(None, self.on, w);
        }
        self.log.push(Event::Stopped(self.name, why));
    }
}

fn gate<R: Runtime>(
    name: &'static str,
    on: Xid,
    waits: &Arc<Waits<R>>,
    log: &Arc<Log<R>>,
) -> Box<Gate<R>> {
    Box::new(Gate {
        name,
        on,
        waits: waits.clone(),
        log: log.clone(),
        registered: None,
        end_first: false,
    })
}

/// A call that ends transaction `on`, as its commit does.
struct End<R: Runtime> {
    name: &'static str,
    on: Xid,
    waits: Arc<Waits<R>>,
    log: Arc<Log<R>>,
}

impl<R: Runtime> Resumable for End<R> {
    fn run(&mut self, _: &Waker) -> Step {
        self.log.push(Event::Ran(self.name));
        self.waits.ended_tested(self.on);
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
struct Hold<R: Runtime> {
    rt: R,
    state: Mutex<(bool, Option<ThreadId>)>,
}

impl<R: Runtime> Hold<R> {
    fn new(rt: &R) -> Arc<Hold<R>> {
        Arc::new(Hold {
            rt: rt.clone(),
            state: Mutex::new((false, None)),
        })
    }

    fn task(self: &Arc<Self>) -> Task {
        let hold = self.clone();
        Box::new(move || {
            hold.state.lock().unwrap().1 = Some(hold.rt.current());
            while !hold.state.lock().unwrap().0 {
                hold.rt.park();
            }
        })
    }

    fn release(&self) {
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

const X: Xid = Xid(7);
const SEEDS: Range<u64> = 0..4;

fn admission_bounds_entries_and_bytes<R: Runtime>(rt: &R) {
    let pool = Scheduler::start_with(
        rt.clone(),
        0,
        Admission {
            entries: 3,
            bytes: 100,
        },
    );
    let log = Log::new(rt);
    let bytes = |n| entry(Priority::Regular, 0, n, None);
    let a = pool.admit(bytes(40), note("a", &log)).unwrap();
    pool.admit(bytes(40), note("b", &log)).unwrap();
    assert_eq!(
        Refusal::Overloaded,
        pool.admit(bytes(30), note("c", &log)).unwrap_err().reason
    );
    pool.admit(bytes(20), note("c", &log)).unwrap();
    assert_eq!(
        Refusal::Overloaded,
        pool.admit(bytes(0), note("d", &log)).unwrap_err().reason
    );
    a.cancel();
    pool.admit(bytes(40), note("e", &log)).unwrap();
    assert_eq!(
        Refusal::Overloaded,
        pool.admit(bytes(0), note("f", &log)).unwrap_err().reason
    );
    assert!(pool.help(), "the cancelled call's stop is a task");
    assert_eq!(vec![Event::Stopped("a", Stopped::Cancelled)], log.events());
    a.cancel();
    assert!(!pool.help());
    pool.shutdown();
}

/// A refused call is handed back; one larger than the byte bound is refused as too large with
/// nothing queued, and every call after shutdown is refused.
fn a_call_is_refused_too_large_overloaded_or_after_shutdown<R: Runtime>(rt: &R) {
    let pool = Scheduler::start_with(
        rt.clone(),
        0,
        Admission {
            entries: 1,
            bytes: 100,
        },
    );
    let log = Log::new(rt);
    let big = pool
        .admit(entry(Priority::Regular, 0, 101, None), note("big", &log))
        .unwrap_err();
    assert_eq!(Refusal::TooLarge, big.reason);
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
            entries: 3,
            bytes: 100,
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
    let waits = Arc::new(Waits::new(rt.clone()));
    waits.started_tested(X);
    let soon = rt.now() + Duration::from_millis(10);
    let g1 = pool.admit(plain(0), gate("g1", X, &waits, &log)).unwrap();
    pool.admit(
        entry(Priority::Regular, 0, 0, Some(soon)),
        gate("g2", X, &waits, &log),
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
    waits.ended_tested(X);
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
    for round in 0..rounds {
        let waits = Arc::new(Waits::new(rt.clone()));
        waits.started_tested(X);
        let flag = Arc::new(Flag {
            rt: rt.clone(),
            main: rt.current(),
            set: AtomicBool::new(false),
        });
        let waker = Waker::from(flag.clone());
        let ender = {
            let waits = waits.clone();
            rt.spawn("ender", move || waits.ended_tested(X))
        };
        if waits.watch_as_reader(X, &waker) == Watch::Pending {
            while !flag.set.load(Ordering::Acquire) {
                rt.park();
            }
        }
        rt.join(ender);
        assert_eq!(
            Watch::Ended,
            waits.watch_as_reader(X, &waker),
            "round {round}"
        );
    }
}

/// A wake that comes while the call's step still runs runs it again.
fn a_wake_during_a_step_runs_the_call_again<R: Runtime>(rt: &R, rounds: usize) {
    let pool = Scheduler::start(rt.clone(), 2);
    let log = Log::new(rt);
    let waits = Arc::new(Waits::new(rt.clone()));
    waits.started_tested(X);
    let mut g = gate("self", X, &waits, &log);
    g.end_first = true;
    pool.admit(plain(0), g).unwrap();
    log.until(|es| es.contains(&Event::Done("self")));
    for round in 0..rounds {
        let on = Xid(100 + round as u64);
        waits.started_tested(on);
        pool.admit(plain(0), gate("gate", on, &waits, &log))
            .unwrap();
        pool.admit(
            plain(0),
            Box::new(End {
                name: "end",
                on,
                waits: waits.clone(),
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
    let waits = Arc::new(Waits::new(rt.clone()));
    waits.started_tested(X);
    let names = ["w0", "w1", "w2", "w3"];
    for (i, name) in names.into_iter().enumerate() {
        pool.admit(plain(10 + i as u64), gate(name, X, &waits, &log))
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
            on: X,
            waits,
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
    let waits = Arc::new(Waits::new(rt.clone()));
    waits.started_tested(X);
    let late = rt.now() + Duration::from_secs(3600);
    let waiting = pool
        .admit(
            entry(Priority::Regular, 0, 0, Some(late)),
            gate("waiting", X, &waits, &log),
        )
        .unwrap();
    log.until(|es| es.contains(&Event::Waiting("waiting")));
    pool.shutdown();
    assert!(log.has(&Event::Stopped("waiting", Stopped::ShutDown)));
    waiting.cancel();
    assert!(!pool.help(), "a cancel after shutdown queues nothing");
    waits.ended_tested(X);
    assert!(!log.has(&Event::Done("waiting")));
}

/// Admit the call `make` makes, making and admitting another while the admission queue is full.
fn admit_retrying<R: Runtime>(
    pool: &Scheduler<R>,
    entry: Entry,
    make: impl Fn() -> Box<dyn Resumable>,
) {
    while let Err(Refused { reason }) = pool.admit(entry, make()) {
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
            entries: 2,
            bytes: 1 << 20,
        },
    );
    let log = Log::new(rt);
    let waits = Arc::new(Waits::new(rt.clone()));
    waits.started_tested(X);
    let names = ["w0", "w1", "w2", "w3", "w4", "w5"];
    for (i, name) in names.into_iter().enumerate() {
        admit_retrying(&pool, plain(i as u64), || gate(name, X, &waits, &log));
    }
    log.until(|es| names.iter().all(|n| es.contains(&Event::Waiting(n))));
    admit_retrying(&pool, entry(Priority::AdHoc, 9, 0, None), || {
        Box::new(End {
            name: "end",
            on: X,
            waits: waits.clone(),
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
fn admission_bounds_entries_and_bytes_with_no_worker() {
    once(admission_bounds_entries_and_bytes);
}

#[test]
fn a_call_is_refused_too_large_overloaded_or_after_shutdown_with_no_worker() {
    once(a_call_is_refused_too_large_overloaded_or_after_shutdown);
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
    let waits = Arc::new(Waits::new(rt.clone()));
    waits.started_tested(X);
    let call = pool.admit(plain(0), gate("g", X, &waits, &log)).unwrap();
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
    let waits = Arc::new(Waits::new(rt.clone()));
    waits.started_tested(X);
    pool.admit(plain(0), gate("g", X, &waits, &log)).unwrap();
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
    for seed in sweep(SEEDS) {
        let mut sim = Sim::new(
            seed,
            Config {
                switch_rate: 0.3,
                ..Config::default()
            },
        );
        let outcome = sim.run(|rt| body(&rt));
        assert_eq!(Outcome::Finished, outcome, "{name}, seed {seed}");
    }
}

/// Run `body` in one simulator.
fn once(body: impl Fn(&SimRuntime)) {
    let mut sim = Sim::new(0, Config::default());
    assert_eq!(Outcome::Finished, sim.run(|rt| body(&rt)));
}

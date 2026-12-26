//! Record what the scheduler's test calls did, and run a test body on the simulator.

#[cfg(not(test))]
mod instances;

use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::task::Waker;
use std::time::Duration;

use adtb_sim::{Config, Outcome, Sim, SimRuntime};
use adtb_testkit::seeds::sweep;

use crate::exec::{Caller, Entry, Priority, Resumable, Step, Stopped};
use crate::runtime::{FatalIo, Instant, Io, Op, Runtime, ThreadId};

/// What a test call did, with `F` the failure a call of the write path ends in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event<F> {
    Ran(&'static str),
    Waiting(&'static str),
    Done(&'static str),
    Stopped(&'static str, Stopped),
    Failed(&'static str, F),
}

/// What the calls of one test did, waking the thread that made it on each event.
#[derive(Debug)]
pub struct Log<R: Runtime, F> {
    rt: R,
    main: ThreadId,
    events: Mutex<Vec<Event<F>>>,
}

impl<R: Runtime, F: Clone + PartialEq> Log<R, F> {
    pub fn new(rt: &R) -> Arc<Log<R, F>> {
        Arc::new(Log {
            rt: rt.clone(),
            main: rt.current(),
            events: Mutex::new(Vec::new()),
        })
    }

    pub fn push(&self, e: Event<F>) {
        self.events.lock().unwrap().push(e);
        self.rt.unpark(self.main);
    }

    pub fn events(&self) -> Vec<Event<F>> {
        self.events.lock().unwrap().clone()
    }

    pub fn count(&self, f: impl Fn(&Event<F>) -> bool) -> usize {
        self.events.lock().unwrap().iter().filter(|e| f(e)).count()
    }

    /// Park the calling thread, the one that made the log, until `done` holds of the events.
    pub fn until(&self, done: impl Fn(&[Event<F>]) -> bool) {
        while !done(&self.events.lock().unwrap()) {
            self.rt.park();
        }
    }

    pub fn has(&self, e: &Event<F>) -> bool {
        self.events.lock().unwrap().contains(e)
    }
}

/// A call that records that it ran, and finishes.
#[derive(Debug)]
pub struct Note<R: Runtime, F> {
    name: &'static str,
    log: Arc<Log<R, F>>,
}

impl<R: Runtime, F: Clone + PartialEq + Send + 'static> Resumable for Note<R, F> {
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

pub fn note<R: Runtime, F>(name: &'static str, log: &Arc<Log<R, F>>) -> Box<Note<R, F>> {
    Box::new(Note {
        name,
        log: log.clone(),
    })
}

pub fn sleep<R: Runtime>(rt: &R, d: Duration) {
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

pub fn entry(priority: Priority, start: u64, bytes: usize, deadline: Option<Instant>) -> Entry {
    Entry {
        caller: Caller::Process,
        priority,
        rank: 0,
        start: Instant::from_nanos(start),
        bytes,
        deadline,
    }
}

pub fn plain(start: u64) -> Entry {
    entry(Priority::Regular, start, 0, None)
}

/// Run `body` in a simulator of each seed of `seeds`, its threads switching often.
pub fn switching(name: &str, seeds: Range<u64>, body: impl Fn(&SimRuntime)) {
    for seed in sweep(seeds) {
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
pub fn once(body: impl Fn(&SimRuntime)) {
    let mut sim = Sim::new(0, Config::default());
    assert_eq!(Outcome::Finished, sim.run(|rt| body(&rt)));
}

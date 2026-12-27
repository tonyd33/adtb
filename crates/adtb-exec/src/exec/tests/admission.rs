//! The two admission queues, searched, each judged by the model of its stated rules. Of the query
//! memory budget's: seeded interleavings of calls of mixed callers, grants, classes, stated
//! priorities, transaction starts and bundle quotas, by each answer and each step's running calls.
//! Of the scheduler's: seeded interleavings of admissions of mixed callers, starts, wakes, cancels
//! and deadlines, by each answer and the calls that left it after each step.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::task::Waker;
use std::time::Duration;

use adtb_sim::{Config, Sim, SimRuntime};

use adtb_testkit::Rng;
use adtb_testkit::admission::{self, Answer, Asks, By, Case};
use adtb_testkit::process::run;
use adtb_testkit::profile::{assert_reached, sweep};

use crate::exec::ledger::{Admission, Caller};
use crate::exec::memory::{Budget, Declined, Grant, Quota, Requested, Ticket, Turn};
use crate::exec::sched::{
    Admitted, Entry, Priority, Refusal, Refused, Resumable, Scheduler, Step, Stopped,
};
use crate::runtime::{Clock, FatalIo, Instant, Threads};
use crate::test_world::sleep;

use super::sched::Hold;

const SEEDS: std::ops::Range<u64> = 0..16;
const STEPS: usize = 400;
const LIMIT: usize = 100;
const BOUND: Admission = Admission {
    entries: 6,
    bytes: 60,
};
const GRANTS: [usize; 5] = [10, 20, 30, 40, 60];

/// The classes calls are drawn from, each with its place in the stated order, highest last.
const CLASSES: [(Priority, u8); 3] = [
    (Priority::AdHoc, 0),
    (Priority::Background, 1),
    (Priority::Regular, 2),
];

/// The bundles calls are drawn from, by key: a memory quota alone, a workers quota alone, both.
const BUNDLES: [(u32, Option<usize>, Option<usize>); 3] = [
    (0, Some(40), None),
    (1, None, Some(2)),
    (2, Some(50), Some(3)),
];

fn quota(b: usize) -> Quota {
    let (key, bytes, workers) = BUNDLES[b];
    Quota::new(key, bytes, workers)
}

/// The engine's queue beside the model's: each call by sequence, running with its grant or
/// waiting with its ticket.
struct World {
    budget: Arc<Budget>,
    model: admission::Queue,
    running: Vec<(u64, Arc<Grant>)>,
    waiting: Vec<(u64, Ticket)>,
}

impl World {
    /// Move each waiting call the queue admitted to the running calls.
    fn poll(&mut self) {
        for (seq, t) in std::mem::take(&mut self.waiting) {
            match t.poll(Waker::noop()) {
                Some(g) => self.running.push((seq, g)),
                None => self.waiting.push((seq, t)),
            }
        }
    }

    /// Check that the calls running and waiting, each running call's grant and the workers it
    /// occupies, are the model's.
    fn agrees(&self, at: &str) {
        let mut running: Vec<(u64, usize, usize)> = (self.running.iter())
            .map(|(s, g)| (*s, g.limit(), g.workers().unwrap_or(0)))
            .collect();
        running.sort_unstable();
        let mut expected = self.model.running();
        expected.sort_unstable();
        assert_eq!(expected, running, "{at}: the running calls");
        let mut waiting: Vec<u64> = self.waiting.iter().map(|(s, _)| *s).collect();
        waiting.sort_unstable();
        let mut expected = self.model.waiting();
        expected.sort_unstable();
        assert_eq!(expected, waiting, "{at}: the waiting calls");
    }
}

/// The callers calls are drawn from.
const CALLERS: [Caller; 4] = [
    Caller::Engine,
    Caller::Process,
    Caller::Session(1),
    Caller::Session(2),
];

/// Returns a caller drawn for a request asking as `asks`, the second of them half the time, and
/// its number in the model.
fn caller(rng: &mut Rng, asks: Asks) -> (Caller, By) {
    let n = if rng.below(2) == 0 { 1 } else { rng.below(4) };
    (CALLERS[n as usize], By { caller: n, asks })
}

/// A call drawn by the search: its sequence and who asks, class, rank and start, grant and bytes,
/// and bundle.
type Drawn = ((u64, By), (u8, u8, u64), (usize, usize), Option<usize>);

/// Draw a call of sequence `seq` at time `now`: its transaction started up to 50 ticks before.
fn draw(rng: &mut Rng, seq: u64, now: u64) -> (Drawn, Entry) {
    let (priority, class) = *rng.pick(&CLASSES);
    let rank = if rng.below(4) == 0 {
        rng.below(255) as u8
    } else {
        u8::MAX
    };
    let start = now - rng.below(50);
    let bytes = if rng.below(40) == 0 {
        BOUND.bytes / 2 + 1
    } else {
        rng.below(20) as usize
    };
    let bundle = rng
        .pick_some(&[None, Some(0), Some(1), Some(2)])
        .copied()
        .flatten();
    let grant = *rng.pick(&GRANTS);
    let asks = if rng.below(4) == 0 {
        Asks::Again
    } else {
        Asks::New
    };
    let (caller, by) = caller(rng, asks);
    let entry = Entry {
        caller,
        priority,
        rank,
        start: Instant::from_nanos(start),
        bytes,
        deadline: None,
    };
    let call = ((seq, by), (class, rank, start), (grant, bytes), bundle);
    (call, entry)
}

/// Request `call` of `entry` of the engine's queue and of the model, checking both answer alike.
fn request(w: &mut World, (call, entry): (Drawn, Entry), at: &str) {
    let ((seq, by), order, (grant, bytes), bundle) = call;
    let turn = match by.asks {
        Asks::Again => Turn::Again,
        _ => Turn::First,
    };
    let answer = w.model.request(seq, by, order, (grant, bytes), bundle);
    let got = w.budget.request(&entry, turn, grant, bundle.map(quota));
    match (answer, got) {
        (Answer::Runs(_), Ok(Requested::Granted(g))) => w.running.push((seq, g)),
        (Answer::Waits, Ok(Requested::Queued(t))) => w.waiting.push((seq, t)),
        (Answer::Overloaded, Err(Declined::Overloaded))
        | (Answer::TooLarge, Err(Declined::TooLarge { most: 30 })) => {}
        (want, got) => panic!("{at}: {call:?} answered {got:?}, the rules say {want:?}"),
    }
}

#[test]
fn admission_answers_and_runs_calls_as_the_queues_rules_do_over_interleaved_calls() {
    let mut met = admission::Met::default();
    for seed in sweep(SEEDS) {
        let mut rng = Rng::new(seed);
        let quotas = BUNDLES.iter().map(|(_, b, w)| (*b, *w)).collect();
        let mut w = World {
            budget: Budget::bounded(LIMIT, BOUND),
            model: admission::Queue::new(LIMIT, (BOUND.entries, BOUND.bytes), quotas),
            running: Vec::new(),
            waiting: Vec::new(),
        };
        let mut seq = 0;
        for step in 0..STEPS {
            let now = 100 + step as u64;
            let at = format!("seed {seed}, step {step}");
            match rng.below(10) {
                0..=5 => {
                    seq += 1;
                    let call = draw(&mut rng, seq, now);
                    request(&mut w, call, &at);
                }
                6..=8 if !w.running.is_empty() => {
                    let i = rng.below(w.running.len() as u64) as usize;
                    let (s, g) = w.running.swap_remove(i);
                    drop(g);
                    w.model.release(s);
                }
                _ if !w.waiting.is_empty() => {
                    let i = rng.below(w.waiting.len() as u64) as usize;
                    let (s, t) = w.waiting.swap_remove(i);
                    drop(t);
                    w.model.withdraw(s);
                }
                _ => {}
            }
            w.poll();
            w.agrees(&at);
        }
        met.add(w.model.met());
    }
    let floors = [
        ("a call waits", Case::Waits, 50),
        ("a release admits a call", Case::AdmittedOnRelease, 20),
        ("a full queue answers overloaded", Case::Overloaded, 5),
        (
            "a caller's share of the calls is full",
            Case::ShareOfCalls,
            20,
        ),
        (
            "a caller's share of the bytes is full",
            Case::ShareOfBytes,
            20,
        ),
        (
            "a call that ran waits past its share",
            Case::PastItsShare,
            5,
        ),
        (
            "a call past half the byte bound is refused",
            Case::TooLarge,
            2,
        ),
        (
            "a call passes one stating a lower priority",
            Case::LowerRankPassed,
            5,
        ),
        (
            "a call waits on its bundle's bytes",
            Case::QuotaBytesWait,
            20,
        ),
        (
            "a call waits on its bundle's workers",
            Case::QuotaWorkersWait,
            20,
        ),
        (
            "a call passes another bundle's held head",
            Case::OtherBundlePassed,
            5,
        ),
    ];
    for (what, case, floor) in floors {
        assert_reached(what, met.count(case), floor);
    }
}

/// A call that records its sequence once it runs or is stopped.
struct Marked {
    seq: u64,
    left: Arc<Mutex<BTreeSet<u64>>>,
}

impl Resumable for Marked {
    fn run(&mut self, _: &Waker) -> Step {
        self.left.lock().unwrap().insert(self.seq);
        Step::Done
    }

    fn stop(self: Box<Self>, _: Stopped) {
        self.left.lock().unwrap().insert(self.seq);
    }

    fn fatal(self: Box<Self>, failure: FatalIo) {
        panic!("a test call raised no fatal I/O failure, not {failure}");
    }
}

/// A call in the scheduler's queue.
struct InQueue {
    /// Whether it starts only once woken.
    held: bool,
    deadline: Option<Instant>,
    /// `None` for a call queued to end in steps.
    admitted: Option<Admitted<SimRuntime>>,
}

/// The scheduler's queue beside the model's, its one worker held while `hold` is set.
struct Queue<'a> {
    rt: &'a SimRuntime,
    pool: Arc<Scheduler<SimRuntime>>,
    model: admission::Unstarted,
    hold: Option<Arc<Hold<SimRuntime>>>,
    calls: BTreeMap<u64, InQueue>,
    left: Arc<Mutex<BTreeSet<u64>>>,
    expected: BTreeSet<u64>,
    seq: u64,
    ways: Ways,
}

/// How many calls left the queue each way.
#[derive(Clone, Copy, Debug, Default)]
struct Ways {
    started: usize,
    cancelled: usize,
    expired: usize,
    resumed: usize,
}

impl Ways {
    fn add(&mut self, other: Ways) {
        self.started += other.started;
        self.cancelled += other.cancelled;
        self.expired += other.expired;
        self.resumed += other.resumed;
    }
}

impl Queue<'_> {
    fn leave(&mut self, seq: u64) {
        self.calls.remove(&seq);
        self.model.leave(seq);
        self.expected.insert(seq);
    }

    /// Take the calls whose deadline passed, and those that start while the worker is free, out
    /// of the model, then wait until the scheduler's have left it.
    fn settle(&mut self, at: &str) {
        let now = self.rt.now();
        let gone = |c: &InQueue| c.deadline.is_some_and(|d| d <= now);
        let expired: Vec<u64> = (self.calls.iter().filter(|(_, c)| gone(c)))
            .map(|(seq, _)| *seq)
            .collect();
        self.ways.expired += expired.len();
        expired.into_iter().for_each(|seq| self.leave(seq));
        if self.hold.is_none() {
            let started: Vec<u64> = (self.calls.iter().filter(|(_, c)| !c.held))
                .map(|(seq, _)| *seq)
                .collect();
            self.ways.started += started.len();
            started.into_iter().for_each(|seq| self.leave(seq));
        }
        for _ in 0..10_000 {
            if *self.left.lock().unwrap() == self.expected {
                return;
            }
            if !self.pool.help() {
                self.rt.yield_now();
            }
        }
        let left = self.left.lock().unwrap();
        assert_eq!(self.expected, *left, "{at}: the calls that left the queue");
    }

    fn admit(&mut self, rng: &mut Rng, at: &str) {
        self.seq += 1;
        let seq = self.seq;
        let (asks, held) = match rng.below(12) {
            0 => (Asks::Past, false),
            1..=5 => (Asks::New, true),
            _ => (Asks::New, false),
        };
        let (caller, by) = caller(rng, asks);
        let bytes = match rng.below(20) {
            0 => BOUND.bytes / 2 + 1,
            1..=8 => 0,
            _ => rng.below(20) as usize,
        };
        let soon = Duration::from_millis(5 + rng.below(30));
        let deadline = (rng.below(4) == 0).then(|| self.rt.now() + soon);
        let entry = Entry {
            caller,
            priority: Priority::Regular,
            rank: 0,
            start: Instant::from_nanos(seq),
            bytes,
            deadline,
        };
        let call = Box::new(Marked {
            seq,
            left: self.left.clone(),
        });
        let want = self.model.admit(seq, by, bytes);
        let got = match (asks, held) {
            (Asks::Past, _) => self.pool.admit_past(entry, call),
            (_, true) => self.pool.admit_held(entry, call),
            (_, false) => self.pool.admit(entry, call),
        };
        let reason = got
            .as_ref()
            .map(|_| ())
            .map_err(|Refused { reason, .. }| *reason);
        let expected = match want {
            Answer::Overloaded => Err(Refusal::Overloaded),
            Answer::TooLarge => Err(Refusal::TooLarge { most: 30 }),
            Answer::Waits | Answer::Runs(_) => Ok(()),
        };
        assert_eq!(expected, reason, "{at}: {by:?} asks for {bytes} bytes");
        if let Ok(admitted) = got {
            let call = InQueue {
                held,
                deadline,
                admitted: Some(admitted),
            };
            self.calls.insert(seq, call);
        }
    }

    /// Queue a stopped call to end in steps, which counts for the engine past the bounds.
    fn resume(&mut self) {
        self.seq += 1;
        let seq = self.seq;
        let by = By {
            caller: 0,
            asks: Asks::Past,
        };
        assert_eq!(Answer::Waits, self.model.admit(seq, by, 0));
        self.pool.resume(Box::new(Marked {
            seq,
            left: self.left.clone(),
        }));
        let call = InQueue {
            held: false,
            deadline: None,
            admitted: None,
        };
        self.calls.insert(seq, call);
        self.ways.resumed += 1;
    }

    fn step(&mut self, rng: &mut Rng, at: &str) {
        let picked = |rng: &mut Rng, of: Vec<u64>| rng.pick_some(&of).copied();
        match rng.below(40) {
            0..=27 => self.admit(rng, at),
            28..=30 => {
                let held = self.calls.iter().filter(|(_, c)| c.held);
                if let Some(seq) = picked(rng, held.map(|(seq, _)| *seq).collect()) {
                    let call = self.calls.get_mut(&seq).expect("it is in the queue");
                    call.held = false;
                    (call.admitted.as_ref().expect("it is held").waker()).wake();
                }
            }
            31..=33 => {
                let of = self.calls.iter().filter(|(_, c)| c.admitted.is_some());
                if let Some(seq) = picked(rng, of.map(|(seq, _)| *seq).collect()) {
                    (self.calls[&seq].admitted.as_ref().expect("it was picked")).cancel();
                    self.ways.cancelled += 1;
                    self.leave(seq);
                }
            }
            34..=36 => sleep(self.rt, Duration::from_millis(5)),
            37 => self.resume(),
            _ => match self.hold.take() {
                Some(hold) => hold.release(),
                None => {
                    let hold = Hold::new(self.rt);
                    self.pool.submit(hold.task());
                    hold.taken(self.rt);
                    self.hold = Some(hold);
                }
            },
        }
    }
}

/// Contract: a call is admitted to the scheduler's queue when, with it counted, its caller's calls
/// hold at most what stays free, in calls and in bytes, whatever way the calls before it left.
#[test]
fn the_unstarted_calls_of_each_caller_keep_to_its_share_however_calls_leave() {
    let all = Mutex::new((admission::Met::default(), Ways::default()));
    for seed in sweep(SEEDS) {
        let config = Config {
            switch_rate: 0.3,
            ..Config::default()
        };
        run(&mut Sim::new(seed, config), |rt| {
            let rt = &rt;
            let mut rng = Rng::new(seed);
            let mut q = Queue {
                rt,
                pool: Scheduler::start_with(rt.clone(), 1, BOUND),
                model: admission::Unstarted::new((BOUND.entries, BOUND.bytes)),
                hold: None,
                calls: BTreeMap::new(),
                left: Arc::default(),
                expected: BTreeSet::new(),
                seq: 0,
                ways: Ways::default(),
            };
            for step in 0..STEPS {
                let at = format!("seed {seed}, step {step}");
                q.settle(&at);
                q.step(&mut rng, &at);
                q.settle(&at);
            }
            if let Some(hold) = q.hold.take() {
                hold.release();
            }
            q.pool.shutdown();
            let mut all = all.lock().unwrap();
            all.0.add(q.model.met());
            all.1.add(q.ways);
        });
    }
    let (met, ways) = all.into_inner().unwrap();
    let floors = [
        ("a caller's share of the calls is full", Case::ShareOfCalls),
        ("a caller's share of the bytes is full", Case::ShareOfBytes),
        ("the whole queue is full", Case::Overloaded),
        ("a call past half the byte bound is refused", Case::TooLarge),
    ];
    for (what, case) in floors {
        assert_reached(what, met.count(case), 20);
    }
    assert_reached("a call starts", ways.started, 20);
    assert_reached("a call is cancelled", ways.cancelled, 20);
    assert_reached("a deadline passes", ways.expired, 20);
    assert_reached("a stopped call is queued to end", ways.resumed, 20);
}

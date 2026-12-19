//! The admission queue of the query memory budget, searched: seeded interleavings of calls of
//! mixed grants, classes, stated priorities, transaction starts and bundle quotas, each answer
//! and each step's running calls judged by the model of the queue's stated rules.

use std::sync::Arc;
use std::task::Waker;

use adtb_testkit::Rng;
use adtb_testkit::admission::{self, Answer, Case};
use adtb_testkit::profile::{assert_reached, sweep};

use crate::exec::memory::{Budget, Declined, Grant, Quota, Requested, Ticket};
use crate::exec::sched::{Admission, Entry, Priority};
use crate::runtime::Instant;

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

/// A call drawn by the search: its sequence, class, rank and start, grant and bytes, and bundle.
type Drawn = (u64, (u8, u8, u64), (usize, usize), Option<usize>);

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
        BOUND.bytes + 1
    } else {
        rng.below(20) as usize
    };
    let bundle = rng
        .pick_some(&[None, Some(0), Some(1), Some(2)])
        .copied()
        .flatten();
    let grant = *rng.pick(&GRANTS);
    let entry = Entry {
        priority,
        rank,
        start: Instant::from_nanos(start),
        bytes,
        deadline: None,
    };
    ((seq, (class, rank, start), (grant, bytes), bundle), entry)
}

/// Request `call` of `entry` of the engine's queue and of the model, checking both answer alike.
fn request(w: &mut World, (call, entry): (Drawn, Entry), at: &str) {
    let (seq, order, (grant, bytes), bundle) = call;
    let answer = w.model.request(seq, order, (grant, bytes), bundle);
    let got = w.budget.request(&entry, grant, bundle.map(quota));
    match (answer, got) {
        (Answer::Runs(_), Ok(Requested::Granted(g))) => w.running.push((seq, g)),
        (Answer::Waits, Ok(Requested::Queued(t))) => w.waiting.push((seq, t)),
        (Answer::Overloaded, Err(Declined::Overloaded))
        | (Answer::TooLarge, Err(Declined::TooLarge)) => {}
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
        ("a call past the byte bound is refused", Case::TooLarge, 2),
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

//! The admission queue of the query memory budget through engine calls: registered, ad hoc and
//! interactive transactions' calls, judged by the model of the queue's stated rules.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use adtb::runtime::{Clock, Runtime, ThreadId, Threads};
use adtb::testing::Knobs;
use adtb::{
    CallOptions, Completion, Database, Error, Log, OpenOptions, Pins, Registration, RetryReason,
    Task, TxnCallOptions, TxnOptions, Value,
};
use adtb_sim::{Config, Outcome, Sim, SimRuntime};
use adtb_testkit::Rng;
use adtb_testkit::admission::{self, Answer, Asks, By, Case};
use adtb_testkit::profile::{assert_reached, deep, sweep};

use adtb_exec::exec::LARGEST_CALL;
use adtb_exec::test_world::sleep;

use super::tasks::{CALLS, Gate, SCHEMA, Seen, drive, options, read_opts, version_hash, wait_for};

/// What a call of the queue test returned: the keys it gated, or its refusal.
#[derive(Debug, PartialEq, Eq)]
enum Answered {
    Rows(BTreeSet<i64>),
    Overloaded,
    Refused(String),
}

fn answered(got: Result<Vec<adtb::DynRows>, Error>) -> Answered {
    match got {
        Ok(rows) => Answered::Rows(
            rows.into_iter()
                .flat_map(|r| r.map(|v| v.unwrap().int().unwrap()))
                .collect(),
        ),
        Err(Error::Retry {
            reason: RetryReason::Overloaded { retry_after },
        }) if retry_after == Duration::ZERO => Answered::Overloaded,
        Err(e) => Answered::Refused(format!("{e:?}")),
    }
}

/// A running or waiting call of the queue test.
enum Live<R: Runtime> {
    Task(Task<R>),
    Thread(ThreadId),
}

/// What the queue test observes of the engine's queue: the keys of the calls held at the gate,
/// the calls waiting, the bytes granted and the keys of the calls refused as overloaded.
type Observed = (BTreeSet<i64>, usize, usize, BTreeSet<i64>);

/// The budget of the queue test: four calls' grants.
const QUEUE_BUDGET: usize = 16 << 20;
const QUEUE_GRANT: usize = 4 << 20;

/// The calls of the queue test in process, one caller, and those of its one session, another.
const PROCESS: By = By {
    caller: 0,
    asks: Asks::New,
};
const SESSION: By = By {
    caller: 1,
    asks: Asks::New,
};

/// The bytes a padded ad hoc call holds while it waits, past a quarter of the queue's byte bound
/// by more than the other calls' few KiB.
const PAD: usize = 768 << 10;

/// The largest call the queue tests' databases admit, half their queues' byte bound.
const LARGEST: usize = 1 << 20;

/// The engine's calls of the queue test beside the model of the queue, each call keyed by its
/// sequence in the model.
struct Calls<'a> {
    rt: &'a SimRuntime,
    db: &'a Database<SimRuntime>,
    gate: &'a Gate,
    /// The binding of the bundle with no budget, then of the one with a memory quota.
    bindings: [adtb::RoleBinding<SimRuntime>; 2],
    keyed: u32,
    model: admission::Queue,
    outcomes: Arc<std::sync::Mutex<BTreeMap<i64, Answered>>>,
    live: BTreeMap<i64, Live<SimRuntime>>,
    /// Each interactive transaction begun and not yet calling, with its call's key and start.
    begun: Vec<(i64, u64, Arc<AtomicBool>, ThreadId)>,
    refused: BTreeSet<i64>,
    key: i64,
    /// The calls that waited, of registered queries, ad hoc texts and interactive transactions.
    waited: [usize; 3],
}

impl Calls<'_> {
    /// Spawn a caller of the ad hoc text gating `k` with a parameter of `pad` bytes, in a
    /// transaction of its own, or in an interactive one that sets `began` once begun and calls
    /// once `go` is set.
    fn spawn(
        &self,
        k: i64,
        pad: usize,
        began: Option<Arc<AtomicBool>>,
        go: Arc<AtomicBool>,
    ) -> ThreadId {
        let (db, outcomes, clock) = (self.db.clone(), self.outcomes.clone(), self.rt.clone());
        self.rt.spawn("caller", move || {
            let text = format!("from n in [{k}] where p != \"\" select gate(n)");
            let p = [(
                "p",
                adtb_lang::types::Ty::Base(adtb_lang::types::Base::Text),
                Value::text(&"x".repeat(pad.max(1))),
            )];
            let got = match began {
                None => (db.query_text(&text, &p, &CallOptions::default())).map(|r| r.items),
                Some(began) => {
                    let mut t = db.begin(&TxnOptions::default()).unwrap();
                    began.store(true, Ordering::Release);
                    wait_for(&clock, || go.load(Ordering::Acquire));
                    let got = t.query_text(&text, &p, &TxnCallOptions::default());
                    t.rollback().unwrap();
                    got
                }
            };
            outcomes.lock().unwrap().insert(k, answered(got));
        })
    }

    fn observed(&self) -> Observed {
        let (granted, waiting) = self.db.testing().granted_and_waiting();
        let outcomes = self.outcomes.lock().unwrap();
        let over = outcomes.iter().filter(|(_, a)| **a == Answered::Overloaded);
        (
            self.gate.held(),
            waiting,
            granted,
            over.map(|(k, _)| *k).collect(),
        )
    }

    /// Check that the engine's queue comes to hold what the model's does, giving it a time.
    fn judge(&self, at: &str) {
        let running = self.model.running();
        let granted = running.iter().map(|(_, g, _)| g).sum();
        let running = running.iter().map(|(k, _, _)| *k as i64).collect();
        let want = (
            running,
            self.model.waiting().len(),
            granted,
            self.refused.clone(),
        );
        let until = self.rt.now() + Duration::from_secs(2);
        while self.observed() != want && self.rt.now() < until {
            sleep(self.rt, Duration::from_millis(1));
        }
        assert_eq!(
            want,
            self.observed(),
            "{at}: held, waiting, granted, overloaded"
        );
    }

    /// Let the running call `i` of the model through the gate and check what it returned.
    fn release(&mut self, i: usize, at: &str) {
        let (seq, _, _) = self.model.running()[i];
        let k = seq as i64;
        self.gate.let_through(self.rt, k);
        self.model.release(seq);
        match self.live.remove(&k).expect("a running call is live") {
            Live::Task(t) => {
                let (rows, done) = drive(self.rt, &t);
                assert!(matches!(done, Completion::Read { .. }), "{at}: {done:?}");
                assert_eq!(vec![Value::Int(k)], rows, "{at}");
            }
            Live::Thread(t) => {
                self.rt.join(t);
                let got = self.outcomes.lock().unwrap().remove(&k);
                assert_eq!(Some(Answered::Rows([k].into())), got, "{at}");
            }
        }
    }

    /// Begin an interactive transaction at `start` whose call comes later.
    fn begin(&mut self, start: u64) {
        self.key += 1;
        let (began, go) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let t = self.spawn(self.key, 0, Some(began.clone()), go.clone());
        wait_for(self.rt, || began.load(Ordering::Acquire));
        self.begun.push((self.key, start, go, t));
    }

    /// Let the interactive transaction begun `i`th of those not yet calling make its call.
    fn go(&mut self, i: usize, at: &str) {
        let (k, start, go, t) = self.begun.remove(i);
        go.store(true, Ordering::Release);
        self.live.insert(k, Live::Thread(t));
        let order = (0, u8::MAX, start);
        let answer = (self.model).request(k as u64, PROCESS, order, (QUEUE_GRANT, 4 << 10), None);
        assert!(
            matches!(answer, Answer::Runs(_) | Answer::Waits),
            "{at}: {answer:?}"
        );
        self.waited[2] += usize::from(answer == Answer::Waits);
    }

    /// Make a call at `start`: of the bundle with no budget, of the one with a memory quota, an
    /// ad hoc call, or an ad hoc call holding `PAD` bytes, for `pick` 0, 1 or 2, 3, 4 and more.
    fn call(&mut self, pick: u64, start: u64, at: &str) {
        self.key += 1;
        let k = self.key;
        let (class, bundle, pad) = match pick {
            0 => (2, None, None),
            1 | 2 => (2, Some(0), None),
            3 => (0, None, Some(0)),
            _ => (0, None, Some(PAD)),
        };
        let live = match pad {
            None => Live::Task(
                self.bindings[usize::from(bundle.is_some())]
                    .submit(self.keyed, vec![Value::Int(k)], read_opts())
                    .unwrap(),
            ),
            Some(pad) => Live::Thread(self.spawn(k, pad, None, Arc::new(AtomicBool::new(true)))),
        };
        self.live.insert(k, live);
        let bytes = pad.map_or(512, |p| p + (4 << 10));
        let order = (class, u8::MAX, start);
        let by = pad.map_or(SESSION, |_| PROCESS);
        let answer = (self.model).request(k as u64, by, order, (QUEUE_GRANT, bytes), bundle);
        self.waited[usize::from(pad.is_some())] += usize::from(answer == Answer::Waits);
        if answer == Answer::Overloaded {
            self.refused.insert(k);
            self.judge(at);
            let Some(Live::Thread(t)) = self.live.remove(&k) else {
                panic!("{at}: only ad hoc calls are refused")
            };
            self.rt.join(t);
        }
    }

    /// Run `steps` steps drawn from `rng`, then release and call until every call has ended,
    /// judging the queue after each.
    fn run(&mut self, rng: &mut Rng, steps: u64) {
        for step in 0..steps {
            sleep(self.rt, Duration::from_millis(5));
            let at = format!("step {step}");
            let running = self.model.running().len();
            let pick = rng.below(7);
            if running > 0 && rng.below(10) < 3 {
                self.release(rng.below(running as u64) as usize, &at);
            } else if pick == 6 && !self.begun.is_empty() {
                self.go(rng.below(self.begun.len() as u64) as usize, &at);
            } else if pick == 6 {
                self.begin(step);
            } else {
                self.call(pick, step, &at);
            }
            self.judge(&at);
        }
        while !self.live.is_empty() || !self.begun.is_empty() {
            sleep(self.rt, Duration::from_millis(5));
            let at = format!("draining, {} calls live", self.live.len());
            if self.model.running().is_empty() {
                self.go(0, &at);
            } else {
                self.release(0, &at);
            }
            self.judge(&at);
        }
        assert_eq!((0, 0), self.db.testing().granted_and_waiting());
    }
}

/// Under a budget of four calls' grants, make calls of a registered query with no bundle and of one
/// under a bundle's memory quota, ad hoc calls, some holding most of a caller's share of the
/// queue's bytes while they wait, and calls of interactive transactions begun steps before, each
/// holding its grant at the gate until let through, and check each runs, waits or is refused as the
/// model of the queue's stated rules says.
#[test]
fn engine_calls_run_wait_and_are_refused_as_the_queues_rules_say() {
    let _largest = LARGEST_CALL.hold(LARGEST);
    let met = std::sync::Mutex::new((admission::Met::default(), [0; 3]));
    for seed in sweep(0..4) {
        let outcome = Sim::new(seed, Config::default()).run(|rt| {
            let (seen, gate) = (Arc::new(Seen::default()), Arc::new(Gate::default()));
            let file = format!(
                "bundle lean-1.0 pins 1 ({}) edition \"2026-10\" budget {{ memory: 0.375 }}\n{CALLS}",
                version_hash(SCHEMA)
            );
            let lean = Registration::bundle(file).expect("the bundle file parses");
            let db = Database::open_in(
                rt.clone(),
                "shop.adt",
                &Log::new([SCHEMA]),
                &OpenOptions {
                    registrations: vec![Registration::new("shop", CALLS), lean],
                    query_memory: adtb::QueryMemory::default()
                        .with_budget(Some(QUEUE_BUDGET as u64))
                        .with_per_query(Some(QUEUE_GRANT as u64)),
                    testing: Knobs::without_background_vacuum(),
                    ..options(&rt, &seen, &gate, 8)
                },
            )
            .unwrap();
            queue_run(&rt, seed, (&db, &gate), &met);
        });
        assert_eq!(Outcome::Finished, outcome, "seed {seed}");
    }
    let (met, [registered, ad_hoc, interactive]) = met.into_inner().unwrap();
    let floors = [
        ("a call waits", Case::Waits),
        ("a release admits a call", Case::AdmittedOnRelease),
        ("a caller past its share is overloaded", Case::ShareOfBytes),
        ("a call waits on its bundle's bytes", Case::QuotaBytesWait),
    ];
    for (what, case) in floors {
        assert_reached(what, met.count(case), 1);
    }
    assert_reached("a registered call waits", registered, 1);
    assert_reached("an ad hoc call waits", ad_hoc, 1);
    assert_reached("an interactive transaction's call waits", interactive, 1);
}

/// Run the queue test's calls of seed `seed` on `rt` over `db`, whose calls of `gate` hold,
/// adding what the model met and the calls that waited, by kind, to `met`.
fn queue_run(
    rt: &SimRuntime,
    seed: u64,
    (db, gate): (&Database<SimRuntime>, &Gate),
    met: &std::sync::Mutex<(admission::Met, [usize; 3])>,
) {
    let mut rng = Rng::new(seed);
    let owner = db.role_authority().session("owner").unwrap();
    let bind = |name: &str| {
        db.role_authority()
            .bind(&owner, name, &Pins::default())
            .unwrap()
    };
    // The lean bundle's quota is 0.375 of 16 MiB.
    let quota = (Some(6 << 20), None);
    let mut calls = Calls {
        rt,
        db,
        gate,
        bindings: [bind("shop"), bind("lean-1.0")],
        keyed: db.registered("shop").unwrap().ordinal("keyed").unwrap(),
        model: admission::Queue::new(QUEUE_BUDGET, (1024, 2 * LARGEST), vec![quota]),
        outcomes: Arc::default(),
        live: BTreeMap::new(),
        begun: Vec::new(),
        refused: BTreeSet::new(),
        key: 0,
        waited: [0; 3],
    };
    calls.run(&mut rng, deep(60));
    let mut met = met.lock().unwrap();
    met.0.add(calls.model.met());
    for (sum, n) in met.1.iter_mut().zip(calls.waited) {
        *sum += n;
    }
}

/// Submit through `s` a text that gates `k` and holds `pad` bytes more while it waits.
fn padded(s: &adtb::RoleSession<SimRuntime>, k: i64, pad: usize) -> Task<SimRuntime> {
    let p = [(
        "p",
        adtb_lang::types::Ty::Base(adtb_lang::types::Base::Text),
        Value::text(&"x".repeat(pad)),
    )];
    let text = format!("from n in [{k}] where p != \"\" select gate(n)");
    (s.submit_text(&text, &p, read_opts())).expect("the call is admitted")
}

/// Contract: while started calls of one session wait for a grant until its share of the queue
/// refuses it, a call of another session and one in process are admitted and answered. The share
/// of one session alone is 1 MiB, so its fourth waiting call of 288 KiB is refused.
#[test]
fn one_sessions_calls_waiting_for_grants_leave_room_for_the_others() {
    let _largest = LARGEST_CALL.hold(LARGEST);
    let outcome = Sim::new(5320, Config::default()).run(|rt| {
        let rt = &rt;
        let (seen, gate) = (Arc::new(Seen::default()), Arc::new(Gate::default()));
        let opts = OpenOptions {
            query_memory: adtb::QueryMemory::default()
                .with_budget(Some(QUEUE_GRANT as u64))
                .with_per_query(Some(QUEUE_GRANT as u64)),
            testing: Knobs::without_background_vacuum(),
            ..options(rt, &seen, &gate, 8)
        };
        let db = Database::open_in(rt.clone(), "shop.adt", &Log::new([SCHEMA]), &opts).unwrap();
        let [filler, other] = [(); 2].map(|()| db.role_authority().session("owner").unwrap());
        let waiting = |n| {
            wait_for(rt, || {
                db.testing().granted_and_waiting() == (QUEUE_GRANT, n)
            });
        };

        let mut calls = vec![(1, padded(&filler, 1, 1))];
        wait_for(rt, || gate.held() == [1].into());
        for k in 2..=4 {
            calls.push((k, padded(&filler, k, 288 << 10)));
            waiting(k as usize - 1);
        }
        let (rows, done) = drive(rt, &padded(&filler, 5, 288 << 10));
        let Completion::Failed(refused) = done else {
            panic!("{rows:?}, {done:?}")
        };
        assert_eq!(Answered::Overloaded, answered(Err(refused)));

        calls.push((6, padded(&other, 6, 288 << 10)));
        waiting(4);
        let in_process = {
            let db = db.clone();
            rt.spawn("in process", move || {
                let got = db.query_text("from n in [7] select n", &[], &CallOptions::default());
                assert_eq!(Answered::Rows([7].into()), answered(got.map(|r| r.items)));
            })
        };
        waiting(5);
        for (k, call) in &calls {
            gate.let_through(rt, *k);
            let (rows, done) = drive(rt, call);
            assert!(
                matches!(done, Completion::Read { .. }),
                "call {k}: {done:?}"
            );
            assert_eq!(vec![Value::Int(*k)], rows);
        }
        rt.join(in_process);
    });
    assert_eq!(Outcome::Finished, outcome);
}

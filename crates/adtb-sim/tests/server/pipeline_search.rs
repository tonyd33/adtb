//! Contract: requests of one interactive transaction sent without waiting for each other are
//! answered, and leave their transaction, as when each is sent once the one before it has ended.
//! A call that is refused, fails or is stopped leaves the rows, the temp relations and, when it is
//! answered `Cancelled`, the version as they were. A model that runs the texts one after another
//! gives every answer; a request stopped where the clients cannot see how far it came leaves the
//! model in each state it may have left.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;
use std::task::{Wake, Waker};
use std::time::Duration;

use adtb::runtime::{Clock, Threads};
use adtb::{
    CallOptions, Completion, ConflictOn, Database, Error, Limit, Log, Observation, OpenOptions,
    Pins, QueryMemory, Registration, RejectReason, RequestId, RetryReason, RoleBinding,
    RoleSession, Task, TaskOptions, TxnId, TxnOptions, Value,
};
use adtb_exec::exec::LARGEST_CALL;
use adtb_lang::types::{Base, Ty};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::api::{query, results};
use adtb_simkit::open::{FILE, open, options};
use adtb_testkit::Rng;
use adtb_testkit::common::sleep;
use adtb_testkit::process::{once, run};
use adtb_testkit::profile::{assert_reached, every_case, sweep};

use crate::registry::answered_begin;

const APP: &str = "module app
add module app
add type Item = { id: Key a, v: I64 }
add relation a : Item key id generate sequence
";

const CALLS: &str = "import app
query v () -> Set I64 = from x in a select x.v
";

const SEEDS: Range<u64> = 5200..5203;

/// The transactions of a seed, and the most batches of each and requests of a batch.
const TXNS: u64 = 8;
const BATCHES: u64 = 4;
const BATCH: u64 = 5;

/// The rows of `a` that stand before each transaction: one for each batch to wait on, then one no
/// transaction writes.
const STOOD: i64 = BATCHES as i64 + 1;

/// The most turns the engine has before a request is stopped.
const TURNS: u64 = 250;

/// A temp relation, its row type, and a row of it with key `k` whose `v` holds `n`.
type Temp = (&'static str, &'static str, fn(i64) -> String);

const TEMPS: [Temp; 4] = [
    ("t", "{ k: I64, v: I64 }", |n| {
        format!("{{ k: {n}, v: {n} }}")
    }),
    ("u", "{ k: I64, v: Text }", |n| {
        format!("{{ k: {n}, v: \"n{n}\" }}")
    }),
    ("w", "{ a: I64, k: I64, v: Text }", |n| {
        format!("{{ a: 0, k: {n}, v: \"n{n}\" }}")
    }),
    ("x", "{ k: I64 }", |n| format!("{{ k: {n} }}")),
];

/// Returns how the `v` of the row holding `n` of temp relation `t` prints, its `k` for `x`.
fn held(t: usize, n: i64) -> String {
    match t {
        1 | 2 => format!("{:?}", Value::Text(format!("n{n}").into())),
        _ => format!("{:?}", Value::Int(n)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Declare(usize),
    Fill(usize, i64),
    Read(usize),
    Clear(usize),
    Insert(i64),
    /// Write the row another transaction may hold.
    Bump(i64, i64),
    ReadAll,
    /// Insert the key of the row no transaction writes.
    Fail,
}

impl Item {
    fn text(self) -> String {
        match self {
            Item::Declare(t) => format!("temp relation {} : {} key k", TEMPS[t].0, TEMPS[t].1),
            Item::Fill(t, n) => format!("insert {} {}", TEMPS[t].0, (TEMPS[t].2)(n)),
            Item::Read(3) => "from r in x select r.k".to_owned(),
            Item::Read(t) => format!("from r in {} select r.v", TEMPS[t].0),
            Item::Clear(t) => format!("delete r in {}", TEMPS[t].0),
            Item::Insert(n) => format!("insert a {{ v: {n} }}"),
            Item::Bump(row, n) => {
                format!("update x in a where x.id == a.key({row}) set {{ x with v: {n} }}")
            }
            Item::ReadAll => "from x in a select x.v".to_owned(),
            Item::Fail => format!("insert a {{ id: a.key({STOOD}), v: 0 }}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Request {
    Text(Vec<Item>),
    Registered,
}

/// What stops a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    Never,
    /// Its owner, once the engine has had this many turns.
    Cancel(u64),
    /// As `Cancel`, dropping the task, whose answer nobody then sees.
    Drop(u64),
    /// The end of its session, as `Cancel`.
    Terminate(u64),
    Deadline(Duration),
    Limit(Duration),
}

/// The version the transaction runs at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum At {
    Text,
    Registered,
}

/// What a transaction holds.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct State {
    at: Option<At>,
    temps: BTreeMap<usize, BTreeSet<i64>>,
    /// The value of each row that stood before, and those inserted.
    stood: BTreeMap<i64, i64>,
    inserted: BTreeSet<i64>,
}

impl State {
    fn values(&self) -> BTreeSet<i64> {
        self.stood.values().chain(&self.inserted).copied().collect()
    }

    /// Returns the state once a request that runs at `at` was admitted and left nothing else.
    fn fixed(&self, at: At) -> State {
        State {
            at: Some(at),
            ..self.clone()
        }
    }

    /// Returns why the check refuses `items`, one line for each declaration and then each other
    /// item it refuses.
    fn refused(&self, items: &[Item]) -> Option<Error> {
        let mut known: BTreeSet<usize> = self.temps.keys().copied().collect();
        let mut why = Vec::new();
        for i in items {
            if let Item::Declare(t) = *i
                && !known.insert(t)
            {
                why.push(format!("temp relation `{}` is declared twice", TEMPS[t].0));
            }
        }
        for i in items {
            match *i {
                Item::Fill(t, _) if !known.contains(&t) => {
                    why.push(format!("no `{}` in scope", TEMPS[t].0));
                }
                Item::Read(t) | Item::Clear(t) if !known.contains(&t) => why.push(format!(
                    "`{}` is a parameter of this text, but the call supplies no value for it",
                    TEMPS[t].0
                )),
                _ => {}
            }
        }
        (!why.is_empty()).then(|| {
            rejected(RejectReason::Invalid {
                detail: why.join("\n"),
            })
        })
    }

    /// Returns the answer to `r` sent alone, with the state it leaves.
    fn after(&self, r: &Request) -> (Result<Vec<String>, Error>, State) {
        let (at, items) = match r {
            Request::Text(items) => (At::Text, items.as_slice()),
            Request::Registered => (At::Registered, [Item::ReadAll].as_slice()),
        };
        if let Some(e) = self.refused(items) {
            return (Err(e), self.clone());
        }
        if self.at.is_some_and(|fixed| fixed != at) {
            return (Err(rejected(RejectReason::MixedVersions)), self.clone());
        }
        let mut next = self.fixed(at);
        let mut rows = Vec::new();
        for i in items {
            match *i {
                Item::Declare(t) => drop(next.temps.insert(t, BTreeSet::new())),
                Item::Fill(t, n) => assert!(next.temps.get_mut(&t).expect("checked").insert(n)),
                Item::Read(t) => rows.extend(next.temps[&t].iter().map(|n| held(t, *n))),
                Item::Clear(t) => next.temps.get_mut(&t).expect("checked").clear(),
                Item::Insert(n) => drop(next.inserted.insert(n)),
                Item::Bump(row, n) => drop(next.stood.insert(row, n)),
                Item::ReadAll => {
                    rows.extend(
                        next.values()
                            .iter()
                            .map(|n| format!("{:?}", Value::Int(*n))),
                    );
                }
                Item::Fail => {
                    let key = RejectReason::KeyViolation {
                        relation: "app::a".to_owned(),
                        key: format!("a.key({STOOD})"),
                    };
                    return (Err(rejected(key)), self.fixed(at));
                }
            }
        }
        rows.sort();
        (Ok(rows), next)
    }
}

fn rejected(reason: RejectReason) -> Error {
    Error::Rejected { reason }
}

/// How a request was answered.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Answer {
    /// It ended with these rows, some of them never delivered when `cut`.
    Ended {
        rows: Vec<String>,
        cut: bool,
    },
    Failed(Error),
    /// Its task was dropped.
    Unseen,
}

/// Returns each state `from` may be in once `r`, stopped by `stop`, was answered `got`; `ended`
/// once its session was terminated before its answer was taken.
fn left(from: &State, r: &Request, (stop, ended): (Stop, bool), got: &Answer) -> Vec<State> {
    let (want, next) = from.after(r);
    let at = match r {
        Request::Text(_) => At::Text,
        Request::Registered => At::Registered,
    };
    let runs = !matches!(want, Err(ref e) if next == *from && !matches!(
        e,
        Error::Rejected { reason: RejectReason::KeyViolation { .. } }
    ));
    let either = || {
        if runs {
            vec![from.clone(), from.fixed(at)]
        } else {
            vec![from.clone()]
        }
    };
    let failed = |reason: &RejectReason| match (reason, stop) {
        (RejectReason::Cancelled, Stop::Cancel(_)) => vec![from.clone()],
        (RejectReason::Terminated, _) if ended => either(),
        (RejectReason::DeadlineExceeded, Stop::Deadline(_)) => either(),
        (RejectReason::StatementLimit { limit }, Stop::Limit(after))
            if *limit == (Limit::Time { after }) && runs =>
        {
            vec![from.fixed(at)]
        }
        _ => Vec::new(),
    };
    match (got, want) {
        (Answer::Unseen, _) => [vec![from.clone(), next], either()].concat(),
        (Answer::Ended { rows, cut: false }, Ok(want)) if *rows == want => vec![next],
        (Answer::Ended { rows, cut: true }, Ok(want))
            if (ended || stop != Stop::Never) && rows.iter().all(|r| want.contains(r)) =>
        {
            vec![next]
        }
        (Answer::Failed(e), Err(want)) if *e == want => vec![next],
        (Answer::Failed(Error::Rejected { reason }), _) => failed(reason),
        _ => Vec::new(),
    }
}

/// How often the search met each case.
#[derive(Clone, Copy, Debug, Default)]
struct Met {
    /// Texts that read a temp relation a request sent in the same batch declared.
    relied: usize,
    /// Texts refused for a temp relation a stopped or failed request of the batch declared.
    orphaned: usize,
    redeclared: usize,
    mixed: usize,
    failed: usize,
    cancelled: usize,
    unseen: usize,
    terminated: usize,
    deadline: usize,
    limited: usize,
    committed: usize,
}

struct Unpark {
    rt: SimRuntime,
    thread: adtb::runtime::ThreadId,
}

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.rt.unpark(self.thread);
    }
}

/// Returns the answer of `task`, its rows sorted.
fn answer(rt: &SimRuntime, task: &Task<SimRuntime>) -> Answer {
    let waker = Waker::from(Arc::new(Unpark {
        rt: rt.clone(),
        thread: rt.current(),
    }));
    task.supply(usize::MAX);
    let mut rows = Vec::new();
    loop {
        match task.observe(&waker) {
            Observation::Pending => rt.park(),
            Observation::Layout(_) => {}
            Observation::Batch(b) => {
                let batch = b.rows().expect("a task of values");
                rows.extend(batch.iter().map(|v| format!("{v:?}")));
            }
            Observation::End => task.drained(),
            Observation::Done(Completion::Failed(e)) => return Answer::Failed(e),
            Observation::Done(Completion::Provisional { incomplete, .. }) => {
                rows.sort();
                return Answer::Ended {
                    rows,
                    cut: incomplete,
                };
            }
            Observation::Done(_) => {
                return Answer::Ended { rows, cut: false };
            }
        }
    }
}

/// A connection of the owner: its session, bound to the registration.
struct Conn {
    session: u64,
    binding: RoleBinding<SimRuntime>,
}

/// Returns the transaction the Begin `task` opens.
fn begun(rt: &SimRuntime, task: &Task<SimRuntime>) -> TxnId {
    loop {
        if let Some(id) = answered_begin(task) {
            return id;
        }
        rt.yield_now();
    }
}

struct Case<'d> {
    rt: SimRuntime,
    db: &'d Database<SimRuntime>,
    rng: Rng,
    /// The number the next row holds.
    next: i64,
    met: Met,
    what: String,
}

impl Case<'_> {
    fn turns(&self, n: u64) {
        (0..n).for_each(|_| self.rt.yield_now());
    }

    fn bound(&self) -> Conn {
        let authority = self.db.role_authority();
        let session = authority.session("owner").expect("a session");
        let binding = authority.bind(&session, "calls", &Pins::default());
        Conn {
            session: session.id(),
            binding: binding.expect("it binds"),
        }
    }

    fn begin(&self, by: &Conn) -> TxnId {
        let task = by.binding.begin(&TxnOptions::default());
        begun(&self.rt, &task.expect("a Begin is admitted"))
    }

    fn drawn(&mut self) -> i64 {
        self.next += 1;
        self.next
    }

    /// Draw a text that mostly names what `known` says the transaction declared, waiting on `row`
    /// when it `waits`.
    fn text(&mut self, known: &mut BTreeSet<usize>, waits: Option<i64>) -> Vec<Item> {
        let mut items = Vec::new();
        let t = self.rng.below(TEMPS.len() as u64) as usize;
        if !known.contains(&t) || self.rng.below(8) == 0 {
            items.push(Item::Declare(t));
            known.insert(t);
        }
        for _ in 0..=self.rng.below(3) {
            let t = match self.rng.below(10) {
                0 => self.rng.below(TEMPS.len() as u64) as usize,
                _ => *self.rng.pick(&known.iter().copied().collect::<Vec<_>>()),
            };
            items.push(match self.rng.below(12) {
                0..=3 => Item::Fill(t, self.drawn()),
                4..=7 => Item::Read(t),
                8 => Item::Clear(t),
                9 | 10 => Item::Insert(self.drawn()),
                _ => Item::ReadAll,
            });
        }
        if let Some(row) = waits {
            items.push(Item::Bump(row, self.drawn()));
            if self.rng.below(2) == 0 {
                items.push(Item::ReadAll);
            }
        }
        if self.rng.below(8) == 0 {
            items.push(Item::Fail);
        }
        items
    }

    fn stop(&mut self, waits: bool) -> Stop {
        let turns = self.rng.below(TURNS);
        let short = Duration::from_micros(1 + self.rng.below(3000));
        match self.rng.below(16) {
            0..=2 => Stop::Cancel(turns),
            3 => Stop::Drop(turns),
            4 => Stop::Terminate(turns),
            5 | 6 => Stop::Deadline(short),
            7..=12 if waits => Stop::Limit(short),
            _ => Stop::Never,
        }
    }

    fn send(
        &self,
        (by, id): (&Conn, TxnId),
        r: &Request,
        stop: Stop,
    ) -> Result<Task<SimRuntime>, Error> {
        let (deadline, limit) = match stop {
            Stop::Deadline(d) => (Some(self.rt.wall() + d), None),
            Stop::Limit(l) => (None, Some(l)),
            _ => (None, None),
        };
        let opts = TaskOptions {
            call: CallOptions {
                deadline,
                limit,
                ..CallOptions::default()
            },
            ..TaskOptions::default()
        };
        match r {
            Request::Text(items) => {
                let lines: Vec<String> = items.iter().map(|i| i.text()).collect();
                by.binding.submit_text_in(id, &lines.join("\n"), &[], opts)
            }
            Request::Registered => by.binding.submit_in(id, 1, Vec::new(), opts),
        }
    }

    /// Stop `task`, a request of `by`, as `stop` says, a drop left to the caller, once the engine
    /// has had its turns. Returns whether it terminated the session, unless it had `ended` before.
    fn stopped(&self, by: &Conn, stop: Stop, task: Option<&Task<SimRuntime>>, ended: bool) -> bool {
        match stop {
            Stop::Cancel(turns) => {
                self.turns(turns);
                task.into_iter().for_each(Task::cancel);
            }
            Stop::Drop(turns) => self.turns(turns),
            Stop::Terminate(turns) if !ended => {
                self.turns(turns);
                let key = by.session;
                let text = format!("terminate session sys::sessions.key({key})");
                results(self.db, &text);
                return true;
            }
            Stop::Never | Stop::Terminate(_) | Stop::Deadline(_) | Stop::Limit(_) => {}
        }
        false
    }

    /// Send a batch of requests of transaction `id` through `by` at once, stop some, and take
    /// the states `states` the transaction may be in past each answer. Returns whether its
    /// session was terminated.
    fn batch(&mut self, (by, id): (&Conn, TxnId), states: &mut Vec<State>, row: i64) -> bool {
        let mut holder = (self.rng.below(2) == 0).then(|| {
            let other = self.bound();
            let txn = self.begin(&other);
            let write = Request::Text(vec![Item::Bump(row, 0)]);
            let task = self
                .send((&other, txn), &write, Stop::Never)
                .expect("it is sent");
            let rows = Vec::new();
            assert_eq!(Answer::Ended { rows, cut: false }, answer(&self.rt, &task));
            (other, txn)
        });
        let mut known: BTreeSet<usize> = states
            .iter()
            .flat_map(|s| s.temps.keys().copied())
            .collect();
        let waits_at = self.rng.below(BATCH);
        let mut sent = Vec::new();
        for n in 0..=self.rng.below(BATCH) {
            let waits = n == waits_at;
            let r = match self.rng.below(12) {
                0 if !waits => Request::Registered,
                _ => Request::Text(self.text(&mut known, waits.then_some(row))),
            };
            let stop = self.stop(waits && holder.is_some());
            let task = self.send((by, id), &r, stop);
            if self.rng.below(3) == 0 {
                let turns = self.rng.below(60);
                self.turns(turns);
            }
            sent.push((r, stop, task));
        }
        let mut ended = false;
        let mut lost = BTreeSet::new();
        let mut declared = BTreeSet::new();
        for (n, (r, stop, task)) in sent.into_iter().enumerate() {
            let waits = matches!(&r, Request::Text(items) if items.iter().any(|i| matches!(i, Item::Bump(..))));
            ended |= self.stopped(by, stop, task.as_ref().ok(), ended);
            let bounded = matches!(stop, Stop::Deadline(_) | Stop::Limit(_));
            if waits
                && !bounded
                && let Some((other, txn)) = holder.take()
            {
                let task = other.binding.rollback(txn).expect("a Rollback is admitted");
                answer(&self.rt, &task);
            }
            let got = match task {
                Err(e) => Answer::Failed(e),
                Ok(task) if matches!(stop, Stop::Drop(_)) => {
                    drop(task);
                    Answer::Unseen
                }
                Ok(task) => answer(&self.rt, &task),
            };
            let mut next: Vec<State> = (states.iter())
                .flat_map(|s| left(s, &r, (stop, ended), &got))
                .collect();
            next.sort();
            next.dedup();
            assert!(
                !next.is_empty(),
                "{}, request {n}, {r:?} with {stop:?} answered {got:?}, which no state it may have \
                 met gives: {states:#?}",
                self.what
            );
            self.meet(&r, &got, (&mut declared, &mut lost));
            *states = next;
        }
        if let Some((other, txn)) = holder {
            answer(
                &self.rt,
                &other.binding.rollback(txn).expect("a Rollback is admitted"),
            );
        }
        ended
    }

    /// Count what `r` answered `got` met, `declared` the temp relations the batch declared and
    /// `lost` those of its declarations that left none.
    fn meet(
        &mut self,
        r: &Request,
        got: &Answer,
        (declared, lost): (&mut BTreeSet<usize>, &mut BTreeSet<usize>),
    ) {
        let items = match r {
            Request::Text(items) => items.as_slice(),
            Request::Registered => &[],
        };
        let declares: BTreeSet<usize> = (items.iter())
            .filter_map(|i| match i {
                Item::Declare(t) => Some(*t),
                _ => None,
            })
            .collect();
        let named = |of: &BTreeSet<usize>| {
            (items.iter()).any(|i| match i {
                Item::Fill(t, _) | Item::Read(t) | Item::Clear(t) => {
                    of.contains(t) && !declares.contains(t)
                }
                _ => false,
            })
        };
        let m = &mut self.met;
        match got {
            Answer::Ended { .. } => {
                m.relied += usize::from(named(declared));
                lost.retain(|t| !declares.contains(t));
                declared.extend(declares);
                return;
            }
            Answer::Unseen => m.unseen += 1,
            Answer::Failed(Error::Rejected { reason }) => match reason {
                RejectReason::Invalid { detail } => {
                    m.redeclared += usize::from(detail.contains("declared twice"));
                    m.orphaned += usize::from(named(lost));
                }
                RejectReason::MixedVersions => m.mixed += 1,
                RejectReason::KeyViolation { .. } => m.failed += 1,
                RejectReason::Cancelled => m.cancelled += 1,
                RejectReason::Terminated => m.terminated += 1,
                RejectReason::DeadlineExceeded => m.deadline += 1,
                RejectReason::StatementLimit { .. } => m.limited += 1,
                _ => {}
            },
            Answer::Failed(_) => {}
        }
        lost.extend(declares.difference(declared));
    }

    fn transaction(&mut self) {
        let before: BTreeMap<i64, i64> = (1..=STOOD).map(|k| (k, -k)).collect();
        let mut states = vec![State {
            stood: before,
            ..State::default()
        }];
        let mut by = self.bound();
        let id = self.begin(&by);
        for row in 1..STOOD {
            if self.batch((&by, id), &mut states, row) {
                by = self.bound();
                self.settle((&by, id), &mut states);
            }
        }
        let read = Request::Text(vec![Item::ReadAll]);
        let task = self
            .send((&by, id), &read, Stop::Never)
            .expect("it is sent");
        let got = answer(&self.rt, &task);
        states = (states.iter())
            .flat_map(|s| left(s, &read, (Stop::Never, false), &got))
            .collect();
        assert!(
            !states.is_empty(),
            "{}: the last read answers {got:?}",
            self.what
        );
        let task = by
            .binding
            .commit(id, None, None)
            .expect("a Commit is admitted");
        let rows = Vec::new();
        assert_eq!(
            Answer::Ended { rows, cut: false },
            answer(&self.rt, &task),
            "{}",
            self.what
        );
        let mut kept: Vec<i64> = (query(self.db, "from x in a select x.v").iter())
            .map(|v| v.parse().expect("an integer"))
            .collect();
        kept.sort_unstable();
        assert!(
            states.iter().any(|s| s.values().iter().eq(&kept)),
            "{}: {kept:?} committed, not what a state holds: {states:#?}",
            self.what
        );
        self.met.committed += 1;
        results(
            self.db,
            &format!("delete x in a where x.id > a.key({STOOD})"),
        );
        for k in 1..=STOOD {
            results(
                self.db,
                &format!("update x in a where x.id == a.key({k}) set {{ x with v: -{k} }}"),
            );
        }
    }

    /// Read through `by` once the requests of the terminated session have let go of `id`.
    fn settle(&mut self, (by, id): (&Conn, TxnId), states: &mut Vec<State>) {
        let read = Request::Text(vec![Item::ReadAll]);
        let busy = rejected(RejectReason::TransactionBusy);
        for _ in 0..10_000 {
            let got = match self.send((by, id), &read, Stop::Never) {
                Err(e) if e == busy => {
                    self.rt.yield_now();
                    continue;
                }
                Err(e) => Answer::Failed(e),
                Ok(task) => answer(&self.rt, &task),
            };
            *states = (states.iter())
                .flat_map(|s| left(s, &read, (Stop::Never, false), &got))
                .collect();
            assert!(
                !states.is_empty(),
                "{}: after a terminate, {got:?}",
                self.what
            );
            return;
        }
        panic!("{}: a terminated session holds its transaction", self.what);
    }
}

#[test]
fn requests_sent_at_once_are_answered_as_those_sent_one_after_another() {
    let mut met = Met::default();
    let seeds = sweep(SEEDS);
    for seed in seeds.clone() {
        let mut sim = Sim::new(
            seed,
            Config {
                switch_rate: 0.2,
                ..Config::default()
            },
        );
        met = run(&mut sim, |rt| {
            let opts = OpenOptions {
                registrations: vec![Registration::new("calls", CALLS)],
                ..options(2)
            };
            let db = open(&rt, FILE, &Log::new([APP]), &opts).expect("the database opens");
            results(&db, "set setting TransactionLimit = { limit: None }");
            for k in 1..=STOOD {
                results(&db, &format!("insert a {{ id: a.key({k}), v: -{k} }}"));
            }
            let mut case = Case {
                rt,
                db: &db,
                rng: Rng::new(seed),
                next: 0,
                met,
                what: String::new(),
            };
            for txn in 0..TXNS {
                case.what = format!("seed {seed}, transaction {txn}");
                case.transaction();
            }
            let met = case.met;
            db.close().expect("the database closes");
            met
        });
    }
    let runs = (seeds.end - seeds.start) as usize;
    for (what, count, floor) in [
        ("texts relying on one sent before", met.relied, 4),
        ("texts orphaned by one that left nothing", met.orphaned, 2),
        ("temp relations declared again", met.redeclared, 1),
        ("requests at another version", met.mixed, 2),
        ("failed requests", met.failed, 2),
        ("cancelled requests", met.cancelled, 3),
        ("dropped requests", met.unseen, 3),
        ("requests of a terminated session", met.terminated, 3),
        ("requests past a deadline", met.deadline, 1),
        ("requests past a limit", met.limited, 1),
    ] {
        assert_reached(what, count, floor * runs);
    }
    assert_eq!(runs * TXNS as usize, met.committed, "{met:?}");
}

/// The query memory of a call in the search below.
const GRANT: u64 = 16384;

/// Contract: a call refused for want of memory leaves nothing on its transaction, whether its
/// statements, its results or its audit row passed the grant. The sizes run from an answer that
/// fits with its row past one that fills the grant alone.
#[test]
fn a_call_whose_answer_passes_its_grant_leaves_nothing_on_its_transaction() {
    let (fit, refused) = once(5300, |rt| {
        let (rt, mut fit, mut refused) = (&rt, 0, 0);
        let opts = OpenOptions {
            query_memory: (QueryMemory::default())
                .with_budget(Some(GRANT))
                .with_per_query(Some(GRANT)),
            ..options(1)
        };
        let db = open(rt, FILE, &Log::new([APP]), &opts).expect("the database opens");
        let owner = db.role_authority().session("owner").expect("a session");
        let want = rejected(RejectReason::StatementLimit {
            limit: Limit::Memory {
                bytes: GRANT as i64,
            },
        });
        for size in (13_000..GRANT as usize).step_by(100) {
            let begin = owner.begin(&TxnOptions::default()).expect("it is admitted");
            let id = begun(rt, &begin);
            let send = |text: &str| {
                let task = owner.submit_text_in(id, text, &[], TaskOptions::default());
                answer(rt, &task.expect("it is sent"))
            };
            let wide = format!("insert a {{ v: 1 }}\n(\"{}\")", "x".repeat(size));
            let left = match send(&wide) {
                Answer::Ended { rows, cut: false } => {
                    assert_eq!(1, rows.len(), "{size}");
                    fit += 1;
                    1
                }
                got => {
                    assert_eq!(Answer::Failed(want.clone()), got, "{size}");
                    refused += 1;
                    0
                }
            };
            let rows = vec![format!("{:?}", Value::Int(left))];
            let read = Answer::Ended { rows, cut: false };
            assert_eq!(read, send("count(x for x in a)"), "{size}");
            answer(rt, &owner.rollback(id).expect("it is admitted"));
        }
        db.close().expect("the database closes");
        (fit, refused)
    });
    assert_reached("answers that fit", fit, 5);
    assert_reached("answers that did not", refused, 5);
}

/// Contract: the admission queue's byte bound holds for texts waiting for their turn on a
/// transaction, each counted until it is checked. The bound is 2 MiB, of which one session alone
/// may hold half, and each text's parameter 256 KiB, so the fourth, which holds more than its
/// parameter, is refused.
#[test]
fn texts_waiting_for_their_turn_count_against_the_admission_bound() {
    let _largest = LARGEST_CALL.hold(LARGEST);
    once(5301, |rt| {
        let rt = &rt;
        let db = open(rt, FILE, &Log::new([APP]), &options(1)).expect("the database opens");
        let owner = db.role_authority().session("owner").expect("a session");
        let id = begun(
            rt,
            &owner.begin(&TxnOptions::default()).expect("it is admitted"),
        );
        let text = Value::Text("x".repeat(256 << 10).into());
        let params = [("p", Ty::Base(Base::Text), text)];
        let send = || owner.submit_text_in(id, "p != \"\"", &params, TaskOptions::default());
        let first = (owner.submit_text_in(id, "1", &[], TaskOptions::default()))
            .expect("the first text is sent");
        let waiting: Vec<_> = (0..3).map(|n| send().map_err(|e| (n, e))).collect();
        rt.yield_now();
        sleep(rt, Duration::from_millis(5));
        assert_eq!(Some(overloaded()), send().err());
        let one = |v| Answer::Ended {
            rows: vec![format!("{v:?}")],
            cut: false,
        };
        assert_eq!(one(Value::Int(1)), answer(rt, &first));
        for task in waiting {
            let task = task.expect("three texts fit the share");
            assert_eq!(one(Value::bool(true)), answer(rt, &task));
        }
        let last = send().expect("the texts checked count no more");
        assert_eq!(one(Value::bool(true)), answer(rt, &last));
        db.close().expect("the database closes");
    });
}

/// The largest call the databases of the tests that fill the queue admit, half its byte bound.
const LARGEST: usize = 1 << 20;

/// How the transaction that the held texts wait for ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Commit,
    Numbered,
    Rollback,
}

fn overloaded() -> Error {
    Error::Retry {
        reason: RetryReason::Overloaded {
            retry_after: Duration::ZERO,
        },
    }
}

/// Send texts of transaction `id` through `by`, no other session's call in the admission queue,
/// until it refuses the smallest: at half its 1024 calls, or before at the bytes of the
/// largest call when `by_bytes`. Returns them.
fn filled(by: &RoleSession<SimRuntime>, id: TxnId, by_bytes: bool) -> Vec<Task<SimRuntime>> {
    let send = |bytes: usize| match bytes {
        0 => by.submit_text_in(id, "True", &[], TaskOptions::default()),
        _ => {
            let text = Value::Text("x".repeat(bytes).into());
            let params = [("p", Ty::Base(Base::Text), text)];
            by.submit_text_in(id, "p == p", &params, TaskOptions::default())
        }
    };
    let mut texts = Vec::new();
    let sizes = (0..=17).rev().map(|bit| 1 << bit).filter(|_| by_bytes);
    for bytes in sizes.chain([0]) {
        let full = loop {
            match send(bytes) {
                Ok(task) => texts.push(task),
                Err(e) => break e,
            }
        };
        assert_eq!(
            overloaded(),
            full,
            "{bytes} bytes past {} texts",
            texts.len()
        );
    }
    assert_eq!(by_bytes, texts.len() < 512, "{} texts", texts.len());
    texts
}

/// Send a Commit and a Rollback of transaction `id` through `by`, whose texts hold it and fill the
/// queue, then more of each. Returns the first two.
fn ended_once(by: &RoleSession<SimRuntime>, id: TxnId) -> [Task<SimRuntime>; 2] {
    let first = [by.commit(id, None, None), by.rollback(id)]
        .map(|task| task.expect("a transaction's first Commit and Rollback pass the bounds"));
    for _ in 0..3 {
        for further in [by.commit(id, None, None), by.rollback(id)] {
            assert_eq!(Some(overloaded()), further.err());
        }
    }
    first
}

/// Fill a session's share of the queue with texts of a transaction that waits for a writer's, by
/// bytes when `by_bytes`, end the writer's by `end` and check each answer.
fn ending(rt: &SimRuntime, end: End, by_bytes: bool) {
    let db = open(rt, FILE, &Log::new([APP]), &options(1)).expect("the database opens");
    results(&db, "set setting TransactionLimit = { limit: None }");
    results(&db, "insert a { id: a.key(1), v: 0 }");
    let [writer, waiter] = [(); 2].map(|()| {
        let session = db.role_authority().session("owner");
        session.expect("a session")
    });
    let [held, waits] = [&writer, &waiter].map(|s| {
        let begin = s.begin(&TxnOptions::default());
        begun(rt, &begin.expect("it is admitted"))
    });
    let bump = |s: &RoleSession<SimRuntime>, id| {
        let text = Item::Bump(1, 7).text();
        (s.submit_text_in(id, &text, &[], TaskOptions::default())).expect("it is sent")
    };
    let done = Answer::Ended {
        rows: Vec::new(),
        cut: false,
    };
    assert_eq!(done, answer(rt, &bump(&writer, held)));
    let blocked = bump(&waiter, waits);
    sleep(rt, Duration::from_millis(5));
    let texts = filled(&waiter, waits, by_bytes);

    let busy = rejected(RejectReason::TransactionBusy);
    let others = [writer.commit(waits, None, None), writer.rollback(waits)];
    assert_eq!([Some(busy.clone()), Some(busy)], others.map(Result::err));
    let own = ended_once(&waiter, waits);

    let number = RequestId::new([7; 16], 1).expect("a client id is not all zeros");
    let ended = match end {
        End::Commit => writer.commit(held, None, None),
        End::Numbered => writer.commit(held, None, Some(number)),
        End::Rollback => writer.rollback(held),
    };
    let ended = ended.expect("the end the queue waits for passes its bounds");
    assert_eq!(done, answer(rt, &ended));

    let unknown = Answer::Failed(rejected(RejectReason::UnknownTransaction));
    let (first, text, last) = if end == End::Rollback {
        let read = Answer::Ended {
            rows: vec![format!("{:?}", Value::bool(true))],
            cut: false,
        };
        (done.clone(), read, [done, unknown])
    } else {
        let conflict = Error::Retry {
            reason: RetryReason::Serialization {
                txn: waits,
                on: ConflictOn::Relation("app::a.Item".to_owned()),
            },
        };
        (Answer::Failed(conflict), unknown.clone(), [unknown, done])
    };
    assert_eq!(first, answer(rt, &blocked));
    for task in &texts {
        assert_eq!(text, answer(rt, task));
    }
    assert_eq!(last, own.map(|task| answer(rt, &task)));
    db.close().expect("the database closes");
}

/// Contract: a transaction's Commit and Rollback are admitted while texts that wait for it fill
/// their session's share of the admission queue, by count or by bytes, as are those a transaction's
/// own texts are held before; one of each for each transaction, a further one refused as any call
/// is, and one of a transaction another connection uses refused as busy.
#[test]
fn a_commit_and_a_rollback_pass_the_queue_that_waits_for_them_once_each() {
    for (n, (end, by_bytes, always)) in [
        (End::Commit, false, true),
        (End::Numbered, true, true),
        (End::Rollback, true, true),
        (End::Commit, true, false),
        (End::Numbered, false, false),
        (End::Rollback, false, false),
    ]
    .into_iter()
    .enumerate()
    {
        if always || every_case() {
            let _largest = LARGEST_CALL.hold(LARGEST);
            eprintln!("{end:?}, the queue full by bytes: {by_bytes}");
            once(5310 + n as u64, |rt| ending(&rt, end, by_bytes));
        }
    }
}

/// Contract: while the texts of one session wait behind its busy transaction until its share of
/// the admission queue refuses it, by count or by bytes, another session's calls are admitted and
/// answered. By count, a queue of 1024 calls that holds 512 of the first session takes 256 of the
/// second's.
#[test]
fn one_sessions_texts_behind_its_transaction_leave_room_for_anothers() {
    let _largest = LARGEST_CALL.hold(LARGEST);
    for by_bytes in [false, true] {
        once(5330 + u64::from(by_bytes), |rt| {
            let rt = &rt;
            let db = open(rt, FILE, &Log::new([APP]), &options(1)).expect("the database opens");
            let [filler, other] = [(); 2].map(|()| {
                let session = db.role_authority().session("owner");
                session.expect("a session")
            });
            let [filled_txn, txn] = [&filler, &other].map(|s| {
                let begin = s.begin(&TxnOptions::default());
                begun(rt, &begin.expect("it is admitted"))
            });
            let text = |s: &RoleSession<SimRuntime>, id| {
                s.submit_text_in(id, "True", &[], TaskOptions::default())
            };
            // Each holds its transaction until it is drained.
            let [busy, first] = [(&filler, filled_txn), (&other, txn)]
                .map(|(s, id)| text(s, id).expect("a transaction's first text is sent"));
            sleep(rt, Duration::from_millis(5));
            let texts = filled(&filler, filled_txn, by_bytes);

            let count = if by_bytes { 20 } else { 256 };
            let waiting: Vec<_> = (0..count)
                .map(|n| text(&other, txn).unwrap_or_else(|e| panic!("text {n}: {e:?}")))
                .collect();
            if !by_bytes {
                assert_eq!(Some(overloaded()), text(&other, txn).err());
            }
            let yes = Answer::Ended {
                rows: vec![format!("{:?}", Value::bool(true))],
                cut: false,
            };
            for task in std::iter::once(&first).chain(&waiting) {
                assert_eq!(yes, answer(rt, task));
            }
            assert_eq!(Some(overloaded()), text(&filler, filled_txn).err());
            assert_eq!(yes, answer(rt, &busy));
            drop(texts);
            db.close().expect("the database closes");
        });
    }
}

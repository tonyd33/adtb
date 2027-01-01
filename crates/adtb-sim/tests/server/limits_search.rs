//! The search of the statement, retry, transaction and idle limits under generated workloads:
//! each episode runs an interactive transaction whose calls come after generated pauses, while a
//! role call may wait on the row it writes, and the limits change between episodes and within
//! them, while the transaction is open and the role call runs. A call past a limit is refused
//! with the limit's refusal and nothing its transaction wrote survives; a call within every limit
//! succeeds. A limit is the one in force when its call or transaction began. Some limits and
//! deadlines lie as far as their values reach, and stop nothing.

use std::collections::BTreeMap;
use std::task::Waker;
use std::time::{Duration, SystemTime};

use adtb::runtime::{Clock, Instant};
use adtb::{
    AdHocTransaction, CallOptions, Completion, Database, Error, Limit, Log, Observation,
    RejectReason, RetryReason, RoleSession, Task, TaskOptions, TxnCallOptions, TxnOptions,
};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::api::{query, results};
use adtb_simkit::open::{FILE, opened, options};
use adtb_testkit::Rng;
use adtb_testkit::common::sleep;
use adtb_testkit::process::run;
use adtb_testkit::profile::{assert_reached, sweep};

const APP: &str = r"module app
add module app
add type Row = { id: Key rows, v: I64 }
add relation rows : Row key id generate sequence
add type Mark = { id: Key marks, n: I64 }
add relation marks : Mark key id generate sequence
";

/// The seeds of the search.
const SEEDS: std::ops::Range<u64> = 700..704;

/// How far past the epoch the farthest deadline a client states lies.
const FAR_DEADLINE: Duration = Duration::from_micros(i64::MAX.unsigned_abs());

/// The episodes of a case.
const EPISODES: usize = 24;

/// The rows a transaction and a waiting call write.
const ROWS: i64 = 2;

/// The least time between a call or a pause's end and an instant a limit passes, so the order
/// of the two is never in doubt.
const MARGIN: Duration = Duration::from_millis(100);

/// The pauses before a call of a transaction.
const PAUSES: [u64; 5] = [200, 600, 1100, 1700, 2600];

/// The longest limit a setting takes, in seconds.
const FARTHEST: u64 = 36_525 * 24 * 3600;

/// A limit the search sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Statement,
    Retry,
    Transaction,
    Idle,
}

const KINDS: [Kind; 4] = [Kind::Statement, Kind::Retry, Kind::Transaction, Kind::Idle];

impl Kind {
    fn setting(self) -> &'static str {
        match self {
            Kind::Statement => "StatementLimit",
            Kind::Retry => "RetryLimit",
            Kind::Transaction => "TransactionLimit",
            Kind::Idle => "IdleLimit",
        }
    }

    /// Returns the values the search sets: reruns for [`Kind::Retry`], else seconds, `None` for
    /// no limit.
    fn values(self) -> &'static [Option<u64>] {
        match self {
            Kind::Statement => &[None, Some(1), Some(2), Some(4), Some(FARTHEST)],
            Kind::Retry => &[Some(0), Some(1)],
            Kind::Transaction => &[None, Some(2), Some(4), Some(7), Some(FARTHEST)],
            Kind::Idle => &[None, Some(1), Some(2), Some(3), Some(FARTHEST)],
        }
    }
}

/// Whether a call was refused by a limit or ran within one in force, or had an outcome the
/// limit set after its call or transaction began would have reversed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Outcome {
    Refused,
    Within,
    Reversed,
}

/// The file settings in force, by kind, as [`Kind::values`] states them.
type Limits = BTreeMap<Kind, Option<u64>>;

fn secs(value: Option<u64>) -> Option<Duration> {
    value.map(Duration::from_secs)
}

/// What the rows hold: each row's value and the marks committed.
#[derive(Default)]
struct Model {
    values: BTreeMap<i64, i64>,
    marks: Vec<i64>,
    next_mark: i64,
}

/// The role call waiting on the transaction's row.
struct Waiter {
    task: Task<SimRuntime>,
    started: Instant,
    limit: Option<Duration>,
    /// Whether its call stated the limit, overriding the file's.
    own: bool,
    /// The file's reruns as the call was made.
    reruns: u64,
}

/// Returns whether `at` is within [`MARGIN`] of an instant of `edges`.
fn near(edges: &[Instant], at: Instant) -> bool {
    (edges.iter()).any(|e| at.saturating_since(*e) < MARGIN && e.saturating_since(at) < MARGIN)
}

/// Returns the instants a limit passes: the transaction's end `ends`, its idle end `idles` and
/// the statement limit of a waiting call.
fn edges(ends: Option<Instant>, idles: Option<Instant>, waiter: &Option<Waiter>) -> Vec<Instant> {
    let waits = waiter.iter().filter_map(|w| w.limit.map(|l| w.started + l));
    ends.into_iter().chain(idles).chain(waits).collect()
}

/// Returns the call's outcome once it has one, without waiting.
fn settled(task: &Task<SimRuntime>) -> Option<Result<(), Error>> {
    loop {
        match task.observe(Waker::noop()) {
            Observation::Pending => return None,
            Observation::Layout(_) | Observation::Batch(_) => {}
            Observation::End => task.drained(),
            Observation::Done(Completion::Failed(e)) => return Some(Err(e)),
            Observation::Done(_) => return Some(Ok(())),
        }
    }
}

fn pause(rt: &SimRuntime, d: Duration) {
    sleep(rt, d);
}

fn expired(limit: Duration, idle: bool) -> Error {
    Error::Rejected {
        reason: RejectReason::TransactionExpired { limit, idle },
    }
}

/// One case's state.
struct Case<'d> {
    rt: SimRuntime,
    db: &'d Database<SimRuntime>,
    session: RoleSession<SimRuntime>,
    limits: Limits,
    model: Model,
    reached: BTreeMap<(Kind, Outcome), usize>,
    seed: u64,
    episode: usize,
    /// The calls and transactions whose own limit or deadline was as far as its value reaches.
    far: usize,
}

impl Case<'_> {
    fn what(&self) -> String {
        format!("seed {}, episode {}", self.seed, self.episode)
    }

    fn reach(&mut self, kind: Kind, outcome: Outcome) {
        *self.reached.entry((kind, outcome)).or_default() += 1;
    }

    /// Set the limit of `kind` to one drawn from its values.
    fn set(&mut self, kind: Kind, rng: &mut Rng) {
        let value = *rng.pick(kind.values());
        let text = match (kind, value) {
            (Kind::Retry, Some(n)) => format!("set setting RetryLimit = {{ retries: {n} }}"),
            (_, None) => format!("set setting {} = {{ limit: None }}", kind.setting()),
            (_, Some(s)) => format!(
                "set setting {} = {{ limit: Some {{ value: {s}s }} }}",
                kind.setting()
            ),
        };
        results(self.db, &text);
        self.limits.insert(kind, value);
    }

    fn limit(&self, kind: Kind) -> Option<Duration> {
        secs(self.limits[&kind])
    }

    /// Count a call of a transaction begun at `began` whose last call ended at `rested`, made
    /// now, that the file's transaction or idle limit now would refuse and the one it began under,
    /// `txn` or `idle`, does not, or the reverse.
    fn reversed(
        &mut self,
        began: Instant,
        rested: Instant,
        txn: Option<Duration>,
        idle: Option<Duration>,
    ) {
        let now = self.rt.now();
        let past = |from: Instant, l: Option<Duration>| l.is_some_and(|l| from + l <= now);
        for (kind, from, frozen) in [(Kind::Transaction, began, txn), (Kind::Idle, rested, idle)] {
            if past(from, frozen) != past(from, self.limit(kind)) {
                self.reach(kind, Outcome::Reversed);
            }
        }
    }

    /// Returns a pause drawn from [`PAUSES`], lengthened until it ends at least [`MARGIN`] from
    /// each instant of `edges`.
    fn pause_for(&self, rng: &mut Rng, edges: &[Instant]) -> Duration {
        let now = self.rt.now();
        let mut d = Duration::from_millis(*rng.pick(&PAUSES));
        while near(edges, now + d) {
            d += MARGIN;
        }
        d
    }

    /// Change a limit or not while a transaction is open, and the statement limit more often
    /// while a role call is `waiting`.
    fn change(&mut self, rng: &mut Rng, waiting: bool) {
        if rng.below(2) == 0 {
            self.set(*rng.pick(&KINDS), rng);
        }
        if waiting && rng.below(2) == 0 {
            self.set(Kind::Statement, rng);
        }
    }

    /// Run one episode: an interactive transaction writing a row, a role call that may wait on
    /// it, calls after pauses, then a commit or a rollback.
    fn episode(&mut self, rng: &mut Rng) {
        let what = self.what();
        let row = 1 + rng.below(ROWS as u64) as i64;
        let (txn_limit, idle_limit) = (self.limit(Kind::Transaction), self.limit(Kind::Idle));
        let began = self.rt.now();
        let far = rng.below(4) == 0;
        self.far += usize::from(far);
        let opts = TxnOptions {
            limit: far.then_some(Duration::MAX),
            deadline: far.then(|| SystemTime::UNIX_EPOCH + FAR_DEADLINE),
            ..TxnOptions::default()
        };
        let mut tx = (self.db.begin(&opts))
            .unwrap_or_else(|e| panic!("{what}: the transaction begins: {e:?}"));
        let bump =
            format!("update r in rows where key r == rows.key({row}) set {{ r with v: r.v + 1 }}");
        call(&mut tx, &bump).unwrap_or_else(|e| panic!("{what}: the first write: {e:?}"));
        let mut rested = self.rt.now();
        let ends = txn_limit.map(|l| began + l);
        let mut written = Vec::new();
        let waiter = (rng.below(3) != 0).then(|| self.wait_on(row, rng));
        let mut ended: Option<Error> = None;
        for _ in 0..=rng.below(4) {
            self.change(rng, waiter.is_some());
            let d = self.pause_for(rng, &edges(ends, idle_limit.map(|l| rested + l), &waiter));
            pause(&self.rt, d);
            let due = self.due(began, rested, txn_limit, idle_limit);
            self.model.next_mark += 1;
            let n = self.model.next_mark;
            let got = call(
                &mut tx,
                &format!("insert marks {{ id: marks.key({n}), n: {n} }}"),
            );
            if ended.is_none() {
                self.reversed(began, rested, txn_limit, idle_limit);
            }
            match (&ended, due) {
                (Some(e), _) => assert_eq!(Err(e.clone()), got, "{what}: a call after the end"),
                (None, Some((e, kind))) => {
                    assert_eq!(
                        Err(e.clone()),
                        got,
                        "{what}: a call past the {kind:?} limit"
                    );
                    self.reach(kind, Outcome::Refused);
                    ended = Some(e);
                }
                (None, None) => {
                    got.unwrap_or_else(|e| panic!("{what}: a call within its limits: {e:?}"));
                    written.push(n);
                    rested = self.rt.now();
                    if txn_limit.is_some() {
                        self.reach(Kind::Transaction, Outcome::Within);
                    }
                    if idle_limit.is_some() {
                        self.reach(Kind::Idle, Outcome::Within);
                    }
                }
            }
        }
        let d = self.pause_for(rng, &edges(ends, idle_limit.map(|l| rested + l), &waiter));
        pause(&self.rt, d);
        let commit = rng.below(2) == 0;
        let due = self.due(began, rested, txn_limit, idle_limit);
        let expiry = ended
            .clone()
            .or_else(|| due.as_ref().map(|(e, _)| e.clone()));
        let released = match &expiry {
            Some(_) => self.expired_at(began, rested, txn_limit, idle_limit),
            None => self.rt.now(),
        };
        let committed = match (commit, &expiry) {
            (true, Some(e)) => {
                assert_eq!(
                    Err(e.clone()),
                    tx.commit(None).map(drop),
                    "{what}: a late commit"
                );
                if let (None, Some((_, kind))) = (&ended, &due) {
                    self.reach(*kind, Outcome::Refused);
                }
                false
            }
            (true, None) => {
                tx.commit(None)
                    .unwrap_or_else(|e| panic!("{what}: a commit within its limits: {e:?}"));
                true
            }
            (false, _) => {
                tx.rollback()
                    .unwrap_or_else(|e| panic!("{what}: the rollback: {e:?}"));
                false
            }
        };
        if committed {
            *self.model.values.entry(row).or_default() += 1;
            self.model.marks.extend(written);
        }
        if let Some(w) = waiter {
            self.waited(w, row, released, committed);
        }
        self.check();
    }

    /// Run a transaction writing a row that a role call waits on, change the file's reruns or
    /// not while the call waits, and commit it at once, so the call reruns as often as the file
    /// allowed when it was made.
    fn retry_probe(&mut self, rng: &mut Rng) {
        let what = self.what();
        let row = 1 + rng.below(ROWS as u64) as i64;
        let mut tx = (self.db.begin(&TxnOptions::default()))
            .unwrap_or_else(|e| panic!("{what}: the probe begins: {e:?}"));
        let bump =
            format!("update r in rows where key r == rows.key({row}) set {{ r with v: r.v + 1 }}");
        call(&mut tx, &bump).unwrap_or_else(|e| panic!("{what}: the probe's write: {e:?}"));
        let w = self.wait_on(row, rng);
        if rng.below(2) == 0 {
            self.set(Kind::Retry, rng);
        }
        tx.commit(None)
            .unwrap_or_else(|e| panic!("{what}: the probe commits: {e:?}"));
        *self.model.values.entry(row).or_default() += 1;
        let released = self.rt.now();
        self.waited(w, row, released, true);
        self.check();
    }

    /// Submit a role call writing `row`, which an open transaction writes, with a statement limit
    /// of its own or the file's.
    fn wait_on(&mut self, row: i64, rng: &mut Rng) -> Waiter {
        let own = rng.below(3) == 0;
        let limit = if own {
            Some(match rng.below(4) {
                0 => {
                    self.far += 1;
                    Duration::MAX
                }
                n => Duration::from_secs(n),
            })
        } else {
            self.limit(Kind::Statement)
        };
        let opts = TaskOptions {
            call: CallOptions {
                limit: limit.filter(|_| own),
                ..CallOptions::default()
            },
            ..TaskOptions::default()
        };
        let started = self.rt.now();
        let text =
            format!("update r in rows where key r == rows.key({row}) set {{ r with v: r.v + 1 }}");
        let task = (self.session.submit_text(&text, &[], opts))
            .unwrap_or_else(|e| panic!("{}: the waiting call is admitted: {e:?}", self.what()));
        task.supply(usize::MAX);
        pause(&self.rt, Duration::from_millis(5));
        assert_eq!(None, settled(&task), "{}: the call waits", self.what());
        Waiter {
            task,
            started,
            limit,
            own,
            reruns: self.limits[&Kind::Retry].expect("a retry limit"),
        }
    }

    /// Assert the outcome of `w`, which waited on the transaction that wrote `row` until
    /// `released`, when it committed or not as `committed` says.
    fn waited(&mut self, w: Waiter, row: i64, released: Instant, committed: bool) {
        let what = format!("{}: the waiting call", self.what());
        let refused = |l: Option<Duration>| l.is_some_and(|l| w.started + l < released);
        if !w.own && refused(w.limit) != refused(self.limit(Kind::Statement)) {
            self.reach(Kind::Statement, Outcome::Reversed);
        }
        let file_reruns = self.limits[&Kind::Retry].expect("a retry limit");
        if committed && !refused(w.limit) && (w.reruns == 0) != (file_reruns == 0) {
            self.reach(Kind::Retry, Outcome::Reversed);
        }
        let mut got = None;
        for _ in 0..1000 {
            got = settled(&w.task);
            if got.is_some() {
                break;
            }
            pause(&self.rt, Duration::from_millis(1));
        }
        let got = got.unwrap_or_else(|| panic!("{what} has not ended"));
        let refusal = w.limit.map(|l| {
            let limit = Limit::Time { after: l };
            let e = Error::Rejected {
                reason: RejectReason::StatementLimit { limit },
            };
            (Err(e), w.started + l)
        });
        match refusal {
            Some((e, _))
                if near(&[released], w.started + w.limit.expect("a limit")) && e == got => {}
            Some((e, at)) if at < released && !near(&[released], at) => {
                assert_eq!(
                    e, got,
                    "{what}: past its limit {:?}, own {}",
                    w.limit, w.own
                );
                self.reach(Kind::Statement, Outcome::Refused);
            }
            _ if committed && w.reruns == 0 => {
                match got {
                    Err(Error::Retry {
                        reason: RetryReason::Serialization { .. },
                    }) => {}
                    other => panic!("{what}: after the commit it waited on, no reruns: {other:?}"),
                }
                self.reach(Kind::Retry, Outcome::Refused);
            }
            _ if committed => {
                got.unwrap_or_else(|e| {
                    panic!("{what}: rerun after the commit it waited on: {e:?}")
                });
                *self.model.values.entry(row).or_default() += 1;
                self.reach(Kind::Retry, Outcome::Within);
            }
            _ => {
                got.unwrap_or_else(|e| panic!("{what}: released within its limit: {e:?}"));
                *self.model.values.entry(row).or_default() += 1;
                if w.limit.is_some() {
                    self.reach(Kind::Statement, Outcome::Within);
                }
            }
        }
    }

    /// Returns the refusal of a call now of a transaction begun at `began` whose last call ended
    /// at `rested`, and the limit it names, when it is past one.
    fn due(
        &self,
        began: Instant,
        rested: Instant,
        txn: Option<Duration>,
        idle: Option<Duration>,
    ) -> Option<(Error, Kind)> {
        let now = self.rt.now();
        let open = txn.map(|l| (began + l, l, Kind::Transaction));
        let resting = idle.map(|l| (rested + l, l, Kind::Idle));
        [open, resting]
            .into_iter()
            .flatten()
            .filter(|(at, ..)| *at <= now)
            .min_by_key(|(at, ..)| *at)
            .map(|(_, l, kind)| (expired(l, kind == Kind::Idle), kind))
    }

    /// Returns when the transaction passed its first limit.
    fn expired_at(
        &self,
        began: Instant,
        rested: Instant,
        txn: Option<Duration>,
        idle: Option<Duration>,
    ) -> Instant {
        let open = txn.map(|l| began + l);
        let resting = idle.map(|l| rested + l);
        (open.into_iter().chain(resting))
            .min()
            .expect("a limit it passed")
    }

    /// Assert the rows hold what the committed writes left.
    fn check(&self) {
        let values: Vec<String> = (1..=ROWS)
            .map(|r| {
                format!(
                    "{{ id: rows.key({r}), v: {} }}",
                    self.model.values.get(&r).copied().unwrap_or(0)
                )
            })
            .collect();
        assert_eq!(
            values,
            query(self.db, "from r in rows select { id: r.id, v: r.v }"),
            "{}: the rows",
            self.what()
        );
        let mut marks = self.model.marks.clone();
        marks.sort_unstable();
        let mut got: Vec<i64> = (query(self.db, "from m in marks select m.n").iter())
            .map(|n| n.parse().expect("a mark"))
            .collect();
        got.sort_unstable();
        assert_eq!(marks, got, "{}: the marks", self.what());
    }
}

/// Run `text` in `tx`, dropping its rows.
fn call(tx: &mut AdHocTransaction<'_, SimRuntime>, text: &str) -> Result<(), Error> {
    tx.query_text(text, &[], &TxnCallOptions::default())
        .map(drop)
}

/// Run the case of `seed`. Returns how often it reached each limit and outcome, and how many
/// limits and deadlines of a call lay at the far end.
fn case(seed: u64) -> (BTreeMap<(Kind, Outcome), usize>, usize) {
    let mut sim = Sim::new(seed, Config::default());
    run(&mut sim, |rt| {
        let db = opened(&rt, FILE, &Log::new([APP]), &options(4));
        let rows: Vec<String> = (1..=ROWS)
            .map(|r| format!("insert rows {{ id: rows.key({r}), v: 0 }}"))
            .collect();
        results(&db, &rows.join("\n"));
        let session = db.role_authority().session("owner").expect("a session");
        let mut c = Case {
            rt,
            db: &db,
            session,
            limits: Limits::new(),
            model: Model::default(),
            reached: BTreeMap::new(),
            seed,
            episode: 0,
            far: 0,
        };
        let mut rng = Rng::new(seed);
        for kind in KINDS {
            c.set(kind, &mut rng);
        }
        for episode in 0..EPISODES {
            c.episode = episode;
            for kind in KINDS {
                if rng.below(3) == 0 {
                    c.set(kind, &mut rng);
                }
            }
            c.episode(&mut rng);
            c.retry_probe(&mut rng);
        }
        let reached = (std::mem::take(&mut c.reached), c.far);
        drop(c);
        db.close().expect("the database closes");
        reached
    })
}

/// Generated episodes under limits set from the start and changed between and within them: each
/// call of an interactive transaction past the transaction or idle limit in force when it began,
/// and every call and the commit after it, is refused with `TransactionExpired` naming the limit,
/// and nothing the transaction wrote survives; a role call waiting past its statement limit, its
/// own or the file's when it was made, is refused with `StatementLimit` naming it and changes
/// nothing, and one the end of the transaction it waits on releases within the limit commits,
/// after a commit only when the file allowed a rerun when it was made. Each limit is reached
/// past, within, and where the file's value at the outcome would have reversed it.
#[test]
fn each_call_past_a_limit_is_refused_and_leaves_nothing_and_each_within_succeeds() {
    let mut all: BTreeMap<(Kind, Outcome), usize> = BTreeMap::new();
    let seeds = sweep(SEEDS);
    let cases = (seeds.end - seeds.start) as usize;
    let mut far = 0;
    for seed in seeds {
        let (reached, ends) = case(seed);
        far += ends;
        for (k, n) in reached {
            *all.entry(k).or_default() += n;
        }
    }
    assert_reached("a limit or deadline at the far end", far, cases);
    for kind in KINDS {
        for outcome in [Outcome::Refused, Outcome::Within, Outcome::Reversed] {
            let n = all.get(&(kind, outcome)).copied().unwrap_or(0);
            assert_reached(&format!("{kind:?} {outcome:?}"), n, cases);
        }
    }
}

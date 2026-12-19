//! The search of the activity relations under generated interleavings: interactive transactions
//! of the program's session write rows, role sessions' calls write rows and wait on those
//! transactions, and each transaction's commit fails its waiter with a serialization failure
//! while its rollback lets the waiter commit. After each step `sys::sessions`, `sys::calls`,
//! `sys::wait_samples`, `sys::wait_totals`, `sys::horizons` and `sys::conflicts` hold exactly
//! what the test's model of the workload says.

use std::collections::{BTreeMap, VecDeque};
use std::task::Waker;
use std::time::Duration;

use adtb::runtime::{Clock, Instant, Runtime};
use adtb::{
    AdHocTransaction, Completion, ConflictOn, Database, Error, Log, Observation, RetryReason,
    RoleSession, Task, TaskOptions, TxnId, TxnOptions,
};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::api::{in_txn_results, query, results};
use adtb_simkit::open::{FILE, opened, options};
use adtb_testkit::Rng;
use adtb_testkit::common::sleep;
use adtb_testkit::process::run;
use adtb_testkit::profile::{assert_reached, sweep};

const APP: &str = r"module app
add module app
add type Item = { id: Key a, v: I64 }
add relation a : Item key id generate sequence
add type Thing = { id: Key b, v: I64 }
add relation b : Thing key id generate sequence
";

/// The seeds of the search.
const SEEDS: std::ops::Range<u64> = 900..904;

/// The steps of a case; each ends one sampling interval after the last.
const STEPS: u64 = 60;

/// The rows of each relation.
const KEYS: i64 = 3;

/// The interactive transactions open at most.
const OPEN: usize = 3;

/// The role sessions calling.
const SESSIONS: usize = 2;

/// The longest a step's work may take: it runs between two samples, which come a second apart.
const STEP_WORK: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rel {
    A,
    B,
}

const RELS: [Rel; 2] = [Rel::A, Rel::B];

impl Rel {
    fn name(self) -> &'static str {
        match self {
            Rel::A => "a",
            Rel::B => "b",
        }
    }

    /// Returns the constructor relation's name in a serialization failure.
    fn on(self) -> String {
        match self {
            Rel::A => "app::a.Item".to_owned(),
            Rel::B => "app::b.Thing".to_owned(),
        }
    }

    /// Returns what a call waiting on a writer of the relation waits for, as `sys::WaitReason`.
    fn writer(self) -> String {
        format!(
            r#"Internal {{ what: "a concurrent writer of {}" }}"#,
            self.on()
        )
    }
}

type Row = (Rel, i64);

/// Returns the text that adds one to the value of `row`.
fn bump((rel, key): Row) -> String {
    let n = rel.name();
    format!("update x in {n} where key x == {n}.key({key}) set {{ x with v: x.v + 1 }}")
}

/// An interactive transaction of the program's session, holding its write of `row`.
struct Open<'d> {
    tx: AdHocTransaction<'d, SimRuntime>,
    id: TxnId,
    row: Row,
    /// When it began and took its snapshot, in the model's order of beginnings.
    began: u64,
    /// When the oldest transaction running as it began began, itself included: no version a
    /// transaction beginning before that deleted is kept for its snapshot.
    oldest_running: u64,
}

/// A role session's call waiting on the transaction that writes its row.
struct Waiter {
    task: Task<SimRuntime>,
    call: i64,
    session: usize,
    row: Row,
    began: u64,
}

/// What the workload did, as the activity relations must show it.
struct Model {
    /// The order in which transactions began.
    clock: u64,
    /// The latest beginning of a transaction whose commit deleted a version of each relation,
    /// by name: `a`, `b` and `catalog::settings`, which `set setting` writes.
    written: BTreeMap<&'static str, u64>,
    /// The samples of each call that waited: its session, its relation and how many.
    samples: BTreeMap<i64, (usize, Rel, u64)>,
    /// The serialization failures logged, oldest first: the aborted, the other and the relation.
    conflicts: VecDeque<(TxnId, TxnId, Rel)>,
    /// The rows of the conflict log.
    keep: usize,
}

impl Model {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// Record a commit deleting a version of `rel` by the transaction that began at `began`.
    fn wrote(&mut self, rel: &'static str, began: u64) {
        let w = self.written.entry(rel).or_default();
        *w = (*w).max(began);
    }

    /// Log a serialization failure. Returns how many the log dropped for it.
    fn conflict(&mut self, entry: (TxnId, TxnId, Rel)) -> usize {
        self.conflicts.push_back(entry);
        let before = self.conflicts.len();
        while self.conflicts.len() > self.keep {
            self.conflicts.pop_front();
        }
        before - self.conflicts.len()
    }
}

/// What a case reached, for the floors.
#[derive(Default)]
struct Reached {
    samples: BTreeMap<Rel, usize>,
    horizons: BTreeMap<&'static str, usize>,
    conflicts: BTreeMap<Rel, usize>,
    /// Waiters a rollback let commit.
    released: usize,
    /// Conflicts the log dropped as it held its setting's rows.
    dropped: usize,
    /// The steps that ended with two transactions open, one behind the other.
    stacked: usize,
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

/// Returns the call's outcome, waiting a millisecond at a time up to 100.
fn outcome(rt: &SimRuntime, task: &Task<SimRuntime>, what: &str) -> Result<(), Error> {
    for _ in 0..100 {
        if let Some(done) = settled(task) {
            return done;
        }
        sleep(rt, &mut rt.io(), Duration::from_millis(1));
    }
    panic!("{what} has not ended");
}

fn submit(s: &RoleSession<SimRuntime>, row: Row) -> Task<SimRuntime> {
    let task = (s.submit_text(&bump(row), &[], TaskOptions::default()))
        .unwrap_or_else(|e| panic!("the call of {row:?} is admitted: {e:?}"));
    task.supply(usize::MAX);
    task
}

/// Assert that `got` is the serialization failure of the transaction `txn` names on `rel`.
/// Returns that transaction.
fn serialization(got: Result<(), Error>, rel: Rel, what: &str) -> TxnId {
    match got {
        Err(Error::Retry {
            reason: RetryReason::Serialization { txn, on },
        }) => {
            assert_eq!(ConflictOn::Relation(rel.on()), on, "{what}");
            txn
        }
        other => panic!("{what}: {other:?}"),
    }
}

/// One case: the state the steps share.
struct Case<'d> {
    rt: SimRuntime,
    db: &'d Database<SimRuntime>,
    sessions: Vec<(RoleSession<SimRuntime>, i64)>,
    open: Vec<Open<'d>>,
    waiters: Vec<Waiter>,
    model: Model,
    reached: Reached,
    seed: u64,
    step: u64,
}

impl<'d> Case<'d> {
    fn what(&self) -> String {
        format!("seed {}, step {}", self.seed, self.step)
    }

    fn owned(&self, row: Row) -> bool {
        self.open.iter().any(|o| o.row == row)
    }

    fn free_rows(&self) -> Vec<Row> {
        (RELS.iter())
            .flat_map(|r| (1..=KEYS).map(move |k| (*r, k)))
            .filter(|row| !self.owned(*row))
            .collect()
    }

    fn idle_sessions(&self) -> Vec<usize> {
        (0..self.sessions.len())
            .filter(|s| self.waiters.iter().all(|w| w.session != *s))
            .collect()
    }

    /// Begin a transaction writing a free row.
    fn begin(&mut self, rng: &mut Rng) {
        let rows = self.free_rows();
        let row = *rng.pick(&rows);
        let mut tx = (self.db.begin(&TxnOptions::default()))
            .unwrap_or_else(|e| panic!("{}: a transaction begins: {e:?}", self.what()));
        let began = self.model.tick();
        let oldest_running = (self.open.iter().map(|o| o.began))
            .chain(self.waiters.iter().map(|w| w.began))
            .chain([began])
            .min()
            .expect("itself");
        in_txn_results(&mut tx, &bump(row));
        let id = tx.id();
        self.open.push(Open {
            tx,
            id,
            row,
            began,
            oldest_running,
        });
    }

    /// Submit a call of an idle session writing `row`: it waits when an open transaction writes
    /// the row, and commits at once otherwise.
    fn call(&mut self, session: usize, row: Row) {
        let task = submit(&self.sessions[session].0, row);
        let began = self.model.tick();
        let call = task.call().expect("a role call has a key");
        if self.owned(row) {
            sleep(&self.rt, &mut self.rt.io(), Duration::from_millis(5));
            assert_eq!(
                None,
                settled(&task).map(drop),
                "{}: {row:?} waits",
                self.what()
            );
            self.model.samples.insert(call, (session, row.0, 0));
            self.waiters.push(Waiter {
                task,
                call,
                session,
                row,
                began,
            });
        } else {
            let what = format!("{}: the call of {row:?}", self.what());
            outcome(&self.rt, &task, &what).unwrap_or_else(|e| panic!("{what}: {e:?}"));
            self.model.wrote(row.0.name(), began);
        }
    }

    /// End open transaction `i`: a commit fails the call waiting on its row, a rollback lets it
    /// commit.
    fn end(&mut self, i: usize, commit: bool) {
        let o = self.open.remove(i);
        let what = format!("{}: the end of {:?}", self.what(), o.id);
        if commit {
            o.tx.commit(None)
                .unwrap_or_else(|e| panic!("{what}: {e:?}"));
            self.model.wrote(o.row.0.name(), o.began);
        } else {
            o.tx.rollback().unwrap_or_else(|e| panic!("{what}: {e:?}"));
        }
        let Some(w) = (self.waiters.iter()).position(|w| w.row == o.row) else {
            return;
        };
        let w = self.waiters.remove(w);
        let got = outcome(&self.rt, &w.task, &what);
        if commit {
            let aborted = serialization(got, o.row.0, &what);
            self.reached.dropped += self.model.conflict((aborted, o.id, o.row.0));
            *self.reached.conflicts.entry(o.row.0).or_default() += 1;
        } else {
            got.unwrap_or_else(|e| panic!("{what}: the waiter commits: {e:?}"));
            self.model.wrote(o.row.0.name(), w.began);
            self.reached.released += 1;
        }
    }

    /// Set the conflict log's rows to `rows`, a write of `catalog::settings` unless they are
    /// its rows already.
    fn keep(&mut self, rows: usize) {
        results(
            self.db,
            &format!("set setting ConflictLog = {{ rows: {rows} }}"),
        );
        let began = self.model.tick();
        if rows != self.model.keep {
            self.model.wrote("settings", began);
        }
        self.model.keep = rows;
        let before = self.model.conflicts.len();
        while self.model.conflicts.len() > rows {
            self.model.conflicts.pop_front();
        }
        self.reached.dropped += before - self.model.conflicts.len();
    }

    /// Run one generated step's work.
    fn work(&mut self, rng: &mut Rng) {
        let idle = self.idle_sessions();
        let waitable: Vec<Row> = (self.open.iter())
            .map(|o| o.row)
            .filter(|row| self.waiters.iter().all(|w| w.row != *row))
            .collect();
        let awaited: Vec<usize> = (0..self.open.len())
            .filter(|i| self.waiters.iter().any(|w| w.row == self.open[*i].row))
            .collect();
        match rng.below(12) {
            0 | 1 if self.open.len() < OPEN => self.begin(rng),
            2..=5 if !idle.is_empty() && !waitable.is_empty() => {
                let (s, row) = (*rng.pick(&idle), *rng.pick(&waitable));
                self.call(s, row);
            }
            6 if !idle.is_empty() => {
                let s = *rng.pick(&idle);
                let row = *rng.pick(&self.free_rows());
                self.call(s, row);
            }
            7 | 8 if !awaited.is_empty() => {
                let i = *rng.pick(&awaited);
                self.end(i, rng.below(3) > 0);
            }
            9 | 10 if !self.open.is_empty() => {
                let i = rng.below(self.open.len() as u64) as usize;
                self.end(i, rng.below(2) == 0);
            }
            11 => self.keep(*rng.pick(&[1, 2, 100])),
            _ => {}
        }
    }

    /// Wait out the step into the next sampling interval, crediting a sample to each waiter.
    fn pass(&mut self, until: Instant) {
        let now = self.rt.now();
        sleep(&self.rt, &mut self.rt.io(), until.saturating_since(now));
        for w in &self.waiters {
            let entry = self
                .model
                .samples
                .get_mut(&w.call)
                .expect("a waiter's samples");
            entry.2 += 1;
            *self.reached.samples.entry(w.row.0).or_default() += 1;
        }
    }

    fn session_key(&self, s: usize) -> i64 {
        self.sessions[s].1
    }

    /// Assert each activity relation holds what the model says.
    fn check(&mut self) {
        let what = self.what();
        self.check_sessions_and_calls(&what);
        self.check_waits(&what);
        self.check_horizons_and_conflicts(&what);
    }

    /// Assert `sys::sessions` and `sys::calls` hold each session's state and each waiting call.
    fn check_sessions_and_calls(&self, what: &str) {
        let oldest = self.open.iter().min_by_key(|o| o.began);
        let program = match oldest {
            Some(o) => format!("InTransaction {{ txn: {} }}", txn(o.id)),
            None => "Idle".to_owned(),
        };
        let mut sessions = vec![
            "{ id: sessions.key(1), state: Idle }".to_owned(),
            format!("{{ id: sessions.key(2), state: {program} }}"),
        ];
        sessions.extend((0..self.sessions.len()).map(|s| {
            let busy = self.waiters.iter().any(|w| w.session == s);
            let state = if busy { "Busy" } else { "Idle" };
            format!(
                "{{ id: sessions.key({}), state: {state} }}",
                self.session_key(s)
            )
        }));
        sessions.sort();
        assert_eq!(
            sessions,
            sorted(query(
                self.db,
                "from s in sys::sessions select { id: s.id, state: s.state }"
            )),
            "{what}: sys::sessions"
        );

        let calls = sorted((self.waiters.iter()).map(|w| {
            format!(
                "{{ id: calls.key({}), session: sessions.key({}), state: Waiting {{ on: {} }} }}",
                w.call,
                self.session_key(w.session),
                w.row.0.writer()
            )
        }));
        assert_eq!(
            calls,
            sorted(query(
                self.db,
                "from c in sys::calls select { id: c.id, session: c.session, state: c.state }"
            )),
            "{what}: sys::calls"
        );
    }

    /// Assert `sys::wait_samples` holds each interval's sample of each waiting call and
    /// `sys::wait_totals` their totals.
    fn check_waits(&self, what: &str) {
        let sampled: Vec<_> = (self.model.samples.iter())
            .filter(|(_, s)| s.2 > 0)
            .collect();
        let counts = sorted(
            (sampled.iter())
                .map(|(call, (_, _, n))| format!("{{ call: calls.key({call}), n: {n} }}")),
        );
        assert_eq!(
            counts,
            sorted(query(
                self.db,
                "from w in sys::wait_samples group w by w.call into g select { call: g.key, n: count(x for x in g) }"
            )),
            "{what}: samples per call"
        );
        let facts = sorted((sampled.iter()).map(|(call, (s, rel, _))| {
            format!(
                "{{ call: calls.key({call}), on: {}, query: None, session: sessions.key({}) }}",
                rel.writer(),
                self.session_key(*s)
            )
        }));
        assert_eq!(
            facts,
            sorted(query(
                self.db,
                "from w in sys::wait_samples select { call: w.call, on: w.on, query: w.query, session: w.session }"
            )),
            "{what}: what each sample names"
        );

        let mut by_reason: BTreeMap<Rel, u64> = BTreeMap::new();
        for (_, (_, rel, n)) in &sampled {
            *by_reason.entry(*rel).or_default() += n;
        }
        let totals = sorted(by_reason.iter().map(|(rel, n)| {
            let (lo, hi) = (n * 1000 - 5, n * 1000 + 5);
            format!(
                "{{ count: {n}, query: None, reason: {} }} within {}ms..{}ms",
                rel.writer(),
                lo,
                hi
            )
        }));
        let got_totals: Vec<String> = sorted(by_reason.keys().flat_map(|rel| {
            let n = by_reason[rel];
            let (lo, hi) = (n * 1000 - 5, n * 1000 + 5);
            query(
                self.db,
                &format!(
                    "from w in sys::wait_totals where w.fingerprint == None and w.reason == {} \
                     and w.time >= {lo}ms and w.time <= {hi}ms \
                     select {{ count: w.count, query: w.query, reason: w.reason }}",
                    rel.writer()
                ),
            )
            .into_iter()
            .map(move |row| format!("{row} within {lo}ms..{hi}ms"))
        }));
        assert_eq!(totals, got_totals, "{what}: totals over every call");
        assert_eq!(
            vec![by_reason.len().to_string()],
            query(
                self.db,
                "count(1 for w in sys::wait_totals where w.fingerprint == None)"
            ),
            "{what}: one total over every call per reason"
        );
        assert_eq!(
            vec!["0".to_owned()],
            query(
                self.db,
                "count(1 for t in sys::wait_totals where t.fingerprint != None \
                 and t.count != count(1 for w in sys::wait_samples \
                 where Some { value: w.fingerprint } == t.fingerprint and w.on == t.reason))"
            ),
            "{what}: each fingerprint's total counts its samples"
        );
    }

    /// Assert `sys::horizons` names the oldest open transaction for each relation it holds back
    /// and `sys::conflicts` the newest serialization failures.
    fn check_horizons_and_conflicts(&mut self, what: &str) {
        let oldest = self.open.iter().min_by_key(|o| o.began);
        let held: Vec<&str> = (self.model.written.iter())
            .filter(|(_, w)| oldest.is_some_and(|o| **w >= o.oldest_running))
            .map(|(rel, _)| *rel)
            .collect();
        let horizons = sorted(oldest.into_iter().flat_map(|o| {
            held.iter().map(|rel| {
                format!(
                    "{{ query: None, rel: \"{rel}\", session: sessions.key(2), txn: {} }}",
                    txn(o.id)
                )
            })
        }));
        for rel in &held {
            *self.reached.horizons.entry(rel).or_default() += 1;
        }
        if self.open.len() >= 2 {
            self.reached.stacked += 1;
        }
        assert_eq!(
            horizons,
            sorted(query(
                self.db,
                "from h in sys::horizons, r in catalog::relations where r.id == h.relation \
                 select { query: h.query, rel: r.name, session: h.session, txn: h.txn }"
            )),
            "{what}: sys::horizons"
        );

        let conflicts = sorted((self.model.conflicts.iter()).map(|(aborted, other, rel)| {
            format!(
                "{{ aborted: {}, aborted_query: None, other: Some {{ value: {} }}, other_query: None, rel: \"{}\" }}",
                txn(*aborted),
                txn(*other),
                rel.name()
            )
        }));
        assert_eq!(
            conflicts,
            sorted(query(
                self.db,
                "from c in sys::conflicts, r in catalog::relations where r.id == c.relation \
                 select { aborted: c.aborted, aborted_query: c.aborted_query, other: c.other, \
                 other_query: c.other_query, rel: r.name }"
            )),
            "{what}: sys::conflicts"
        );
    }
}

fn sorted(rows: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut rows: Vec<String> = rows.into_iter().collect();
    rows.sort();
    rows
}

/// Run the case of `seed`. Returns what it reached.
fn case(seed: u64) -> Reached {
    let mut sim = Sim::new(seed, Config::default());
    run(&mut sim, |rt| {
        let before = rt.now();
        let db = opened(&rt, FILE, &Log::new([APP]), &options(4));
        let opened_by = rt.now().saturating_since(before);
        let rows: Vec<String> = (RELS.iter())
            .flat_map(|r| {
                (1..=KEYS)
                    .map(move |k| format!("insert {0} {{ id: {0}.key({k}), v: 0 }}", r.name()))
            })
            .collect();
        results(&db, &rows.join("\n"));
        results(
            &db,
            "set setting RetryLimit = { retries: 0 }\n\
             set setting TransactionLimit = { limit: None }\n\
             set setting ConflictLog = { rows: 100 }",
        );
        let sessions = (0..SESSIONS)
            .map(|_| {
                let s = db.role_authority().session("owner").expect("a session");
                let key = (query(&db, "from s in sys::sessions select s.id").iter())
                    .filter_map(|k| {
                        k.strip_prefix("sessions.key(")?
                            .strip_suffix(')')?
                            .parse()
                            .ok()
                    })
                    .max()
                    .expect("the new session's key");
                (s, key)
            })
            .collect::<Vec<_>>();
        let started = sessions[0]
            .0
            .submit_text("count(1 for x in a)", &[], TaskOptions::default());
        let started = started.expect("the first call, which starts the sampler, is admitted");
        started.supply(usize::MAX);
        outcome(&rt, &started, "the first call").expect("the first call ends");
        assert!(
            rt.now().saturating_since(before) < Duration::from_millis(500) - STEP_WORK,
            "seed {seed}: the setup ends well inside the first sampling interval, \
             the open taking {opened_by:?}"
        );
        let first = before + Duration::from_millis(1500);
        let mut c = Case {
            rt: rt.clone(),
            db: &db,
            sessions,
            open: Vec::new(),
            waiters: Vec::new(),
            model: Model {
                clock: 0,
                written: BTreeMap::new(),
                samples: BTreeMap::new(),
                conflicts: VecDeque::new(),
                keep: 100,
            },
            reached: Reached::default(),
            seed,
            step: 0,
        };
        let mut rng = Rng::new(seed);
        sleep(&rt, &mut rt.io(), first.saturating_since(rt.now()));
        for step in 0..STEPS {
            c.step = step;
            let start = first + Duration::from_secs(step);
            c.work(&mut rng);
            assert!(
                rt.now().saturating_since(start) < STEP_WORK,
                "{}: the step's work ends inside its sampling interval",
                c.what()
            );
            c.pass(start + Duration::from_secs(1));
            c.check();
        }
        while let Some(o) = c.open.pop() {
            o.tx.rollback().expect("the transaction rolls back");
        }
        for w in &c.waiters {
            outcome(&rt, &w.task, "a released waiter").expect("it commits");
        }
        let reached = std::mem::take(&mut c.reached);
        drop(c);
        db.close().expect("the database closes");
        reached
    })
}

/// Generated steps of interactive transactions, role calls that wait on them, commits that fail
/// their waiters, rollbacks that release them and changes of the conflict log's rows. After each
/// step every activity relation holds exactly what the model says: each session's state, each
/// waiting call, one sample per waiter per interval naming its call, session and relation, the
/// totals of each reason, a horizon naming the oldest open transaction for each relation a commit
/// deleted a version of by a transaction no older than the oldest running as it began, and the
/// newest serialization failures, naming both sides.
#[test]
fn the_activity_relations_hold_what_generated_calls_waits_and_conflicts_did() {
    let mut all = Reached::default();
    let seeds = sweep(SEEDS);
    let cases = (seeds.end - seeds.start) as usize;
    for seed in seeds {
        let r = case(seed);
        for rel in RELS {
            *all.samples.entry(rel).or_default() += r.samples.get(&rel).copied().unwrap_or(0);
            *all.conflicts.entry(rel).or_default() += r.conflicts.get(&rel).copied().unwrap_or(0);
        }
        for (rel, n) in r.horizons {
            *all.horizons.entry(rel).or_default() += n;
        }
        all.released += r.released;
        all.dropped += r.dropped;
        all.stacked += r.stacked;
    }
    let floor = |per_case: usize| per_case * cases;
    for rel in RELS {
        let n = rel.name();
        let got = |m: &BTreeMap<Rel, usize>| m.get(&rel).copied().unwrap_or(0);
        assert_reached(
            &format!("samples of waits on {n}"),
            got(&all.samples),
            floor(3),
        );
        assert_reached(&format!("conflicts on {n}"), got(&all.conflicts), floor(1));
        let held = all.horizons.get(n).copied().unwrap_or(0);
        assert_reached(&format!("horizons of {n}"), held, floor(3));
    }
    let settings = all.horizons.get("settings").copied().unwrap_or(0);
    assert_reached("horizons of catalog::settings", settings, floor(1));
    assert_reached("waiters a rollback released", all.released, floor(1));
    assert_reached("conflicts the log dropped", all.dropped, floor(1));
    assert_reached("checks with two transactions open", all.stacked, floor(3));
}

/// Returns `id` as a value of `TxnId` prints.
fn txn(id: TxnId) -> String {
    format!("TxnId({})", id.get())
}

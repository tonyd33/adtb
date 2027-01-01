//! Contract: while `apply migrations` or a compaction waits for a moment with no transaction open,
//! a call that would begin one waits, in process and through a session alike, the transactions open
//! run on to their ends, and no waiting call outlasts what stops it. A fatal failure of the log
//! met on the program's thread ends every call that waits, whatever for, before the database
//! closes.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Waker;
use std::time::Duration;

use adtb::runtime::{Clock, FatalIo, Instant, IoError, OpKind, ThreadId, Threads};
use adtb::{
    AdHocTransaction, CallOptions, CancelToken, Completion, Database, Error, FatalReason, Log,
    Observation, OpenOptions, QueryMemory, RejectReason, RetryReason, RoleSession, Task,
    TaskOptions, TxnCallOptions, TxnId, TxnOptions,
};
use adtb_sim::{Action, Config, Match, Plan, Sim, SimRuntime};
use adtb_simkit::api::query;
use adtb_simkit::open::{FILE, opened, options};
use adtb_testkit::Rng;
use adtb_testkit::common::sleep;
use adtb_testkit::process::{once, run};
use adtb_testkit::profile::{assert_reached, draw_until, sweep, sweep_until};
use adtb_testkit::scratch::Scratch;

use crate::pipeline_search::meets_the_stop;

pub(super) const APP: &str = "module app
add module app
add type Item = { id: Key a, v: I64 }
add relation a : Item key id generate sequence
";
const MORE: &str = "module app
add type More = { id: Key b }
add relation b : More key id generate sequence
";
pub(super) const COMPACT: &str = "compact into \"other.adt\"";

/// How long one transaction may stay open while a switch waits.
pub(super) const STAYS: Duration = Duration::from_secs(8);

pub(super) fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

pub(super) fn rejected(reason: RejectReason) -> Error {
    Error::Rejected { reason }
}

pub(super) fn shut_down() -> Error {
    Error::Retry {
        reason: RetryReason::Shutdown,
    }
}

pub(super) fn call(db: &Database<SimRuntime>, text: &str) -> Result<(), Error> {
    db.query_text(text, &[], &CallOptions::default()).map(drop)
}

/// Let the transactions of `db` stay open without a limit.
pub(super) fn unlimited(db: &Database<SimRuntime>) {
    for limit in ["TransactionLimit", "IdleLimit"] {
        let text = format!("set setting {limit} = {{ limit: None }}");
        call(db, &text).expect("a setting");
    }
}

pub(super) fn within(t: &mut AdHocTransaction<'_, SimRuntime>, text: &str) -> Result<(), Error> {
    (t.query_text(text, &[], &TxnCallOptions::default())).map(drop)
}

pub(super) fn owner(db: &Database<SimRuntime>) -> RoleSession<SimRuntime> {
    (db.role_authority().session("owner")).expect("a session")
}

/// Returns the answer of `task`, once it has one.
pub(super) fn settled(task: &Task<SimRuntime>) -> Option<Result<(), Error>> {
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

pub(super) fn answer(rt: &SimRuntime, task: Result<Task<SimRuntime>, Error>) -> Result<(), Error> {
    let task = task?;
    task.supply(usize::MAX);
    loop {
        if let Some(done) = settled(&task) {
            return done;
        }
        sleep(rt, ms(1));
    }
}

/// Returns the transaction a Begin of `by` opens.
pub(super) fn begun(rt: &SimRuntime, by: &RoleSession<SimRuntime>) -> Result<TxnId, Error> {
    let task = by.begin(&TxnOptions::default())?;
    loop {
        match task.observe(Waker::noop()) {
            Observation::Pending => sleep(rt, ms(1)),
            Observation::End => task.drained(),
            Observation::Done(Completion::Begun { txn }) => return Ok(txn),
            Observation::Done(Completion::Failed(e)) => return Err(e),
            other => panic!("a Begin answers {other:?}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Switch {
    Migration,
    Compaction,
}

/// The migration files of a test, written on the host.
pub(super) struct Files(Scratch);

impl Files {
    pub(super) fn new(name: &str) -> Files {
        let dir = Scratch::new("switch-waits", name);
        std::fs::write(dir.join("0002-more.adt"), MORE).expect("the file is written");
        Files(dir)
    }

    pub(super) fn apply(&self) -> String {
        let dir = self.0.path().display();
        format!("apply migrations \"{dir}/0002-more.adt\"")
    }

    /// Copy the files written so far to the device of `rt`.
    pub(super) fn sent(&self, rt: &SimRuntime) {
        rt.take_in(&self.0, &|_| true);
    }

    /// Returns the text that applies a migration numbered `n`.
    pub(super) fn nth(&self, n: usize) -> String {
        let text = format!(
            "module app\nadd type T{n} = {{ id: Key t{n} }}\n\
             add relation t{n} : T{n} key id generate sequence\n"
        );
        self.with(n, &text)
    }

    /// Returns the text that applies the migration `text`, numbered `n`.
    pub(super) fn with(&self, n: usize, text: &str) -> String {
        let file = self.0.join(format!("{n:04}-more.adt"));
        std::fs::write(&file, text).expect("the file is written");
        format!("apply migrations \"{}\"", file.display())
    }
}

/// Run the switch, the compaction's job to its end.
fn switched(
    rt: &SimRuntime,
    db: &Database<SimRuntime>,
    how: Switch,
    apply: &str,
) -> Result<(), Error> {
    if how == Switch::Migration {
        return call(db, apply);
    }
    call(db, COMPACT)?;
    while !query(db, "from j in sys::jobs select j.id").is_empty() {
        sleep(rt, ms(5));
    }
    let found = query(db, "from f in sys::verify_findings select f");
    assert_eq!(Vec::<String>::new(), found);
    Ok(())
}

/// What the callers beside a switch share.
struct Beside {
    db: Database<SimRuntime>,
    rt: SimRuntime,
    /// Set while the switch runs, and once the callers are to end.
    switching: AtomicBool,
    over: AtomicBool,
    next: AtomicUsize,
    /// The rows acknowledged.
    kept: AtomicUsize,
    /// The calls in process and through a session that began as the switch ran and ended after.
    held: [AtomicUsize; 2],
    /// The transactions open as the switch began that ran statements while it waited.
    ran_on: [AtomicUsize; 2],
}

impl Beside {
    fn insert(&self) -> String {
        let v = self.next.fetch_add(1, Ordering::SeqCst);
        format!("insert a {{ v: {v} }}")
    }

    /// Run `call`, counting it as held when the switch ended meanwhile.
    fn counted<T>(&self, served: bool, call: impl FnOnce() -> T) -> T {
        let during = self.switching.load(Ordering::SeqCst);
        let done = call();
        if during && !self.switching.load(Ordering::SeqCst) {
            self.held[usize::from(served)].fetch_add(1, Ordering::SeqCst);
        }
        done
    }

    fn keep(&self, rows: usize) {
        self.kept.fetch_add(rows, Ordering::SeqCst);
    }

    /// Run transactions of two inserts in process, each open for `open`, one after another.
    fn in_process(&self, open: Duration) {
        while !self.over.load(Ordering::SeqCst) {
            let t = self.counted(false, || self.db.begin(&TxnOptions::default()));
            let mut t = t.expect("a transaction");
            let before = self.switching.load(Ordering::SeqCst);
            within(&mut t, &self.insert()).expect("a write");
            sleep(&self.rt, open);
            within(&mut t, &self.insert()).expect("a write of an open transaction");
            if !before && self.switching.load(Ordering::SeqCst) {
                self.ran_on[0].fetch_add(1, Ordering::SeqCst);
            }
            t.commit(None).expect("an open transaction commits");
            self.keep(2);
        }
    }

    /// Run such transactions through a session. A Begin the switch stopped is sent again.
    fn through_a_session(&self, open: Duration) {
        let by = owner(&self.db);
        while !self.over.load(Ordering::SeqCst) {
            let txn = match self.counted(true, || begun(&self.rt, &by)) {
                Ok(txn) => txn,
                Err(e) => {
                    assert_eq!(shut_down(), e);
                    continue;
                }
            };
            let before = self.switching.load(Ordering::SeqCst);
            let send = || {
                let task = by.submit_text_in(txn, &self.insert(), &[], TaskOptions::default());
                answer(&self.rt, task).expect("a write of an open transaction");
            };
            send();
            sleep(&self.rt, open);
            send();
            if !before && self.switching.load(Ordering::SeqCst) {
                self.ran_on[1].fetch_add(1, Ordering::SeqCst);
            }
            answer(&self.rt, by.commit(txn, None, None)).expect("an open transaction commits");
            self.keep(2);
        }
    }

    fn alone(&self) {
        while !self.over.load(Ordering::SeqCst) {
            let text = self.insert();
            self.counted(false, || call(&self.db, &text))
                .expect("a call");
            self.keep(1);
            sleep(&self.rt, ms(20));
        }
    }

    fn alone_through_a_session(&self) {
        let by = owner(&self.db);
        while !self.over.load(Ordering::SeqCst) {
            let text = self.insert();
            let sent = || {
                let task = by.submit_text(&text, &[], TaskOptions::default());
                answer(&self.rt, task)
            };
            match self.counted(true, sent) {
                Ok(()) => self.keep(1),
                Err(e) => assert_eq!(shut_down(), e),
            }
            sleep(&self.rt, ms(20));
        }
    }
}

/// Run a switch beside callers whose transactions overlap, so that some is open at every moment
/// of the time a switch looks for unless calls wait. Returns the calls held and the transactions
/// that ran on, each in process and through a session.
fn beside_overlapping(seed: u64, how: Switch) -> [[usize; 2]; 2] {
    let files = Files::new(&format!("overlap-{how:?}-{seed}"));
    let apply = files.apply();
    let config = Config {
        switch_rate: 0.05,
        ..Config::default()
    };
    run(&mut Sim::new(seed, config), |rt| {
        files.sent(&rt);
        let mut rng = Rng::new(seed);
        let db = opened(&rt, FILE, &Log::new([APP]), &options(3));
        let shared = Arc::new(Beside {
            db: db.clone(),
            rt: rt.clone(),
            switching: AtomicBool::new(false),
            over: AtomicBool::new(false),
            next: AtomicUsize::new(0),
            kept: AtomicUsize::new(0),
            held: Default::default(),
            ran_on: Default::default(),
        });
        let mut threads: Vec<ThreadId> = Vec::new();
        for n in 0..5 {
            let (own, open) = (shared.clone(), ms(200 + rng.below(100)));
            threads.push(rt.spawn("transactions", move || match n % 2 {
                0 => own.in_process(open),
                _ => own.through_a_session(open),
            }));
            sleep(&rt, ms(60));
        }
        let own = shared.clone();
        threads.push(rt.spawn("calls", move || own.alone()));
        let own = shared.clone();
        threads.push(rt.spawn("served calls", move || own.alone_through_a_session()));
        sleep(&rt, ms(rng.below(300)));
        let began = rt.now();
        shared.switching.store(true, Ordering::SeqCst);
        assert_eq!(
            Ok(()),
            switched(&rt, &db, how, &apply),
            "seed {seed}, {how:?}"
        );
        shared.switching.store(false, Ordering::SeqCst);
        let took = rt.now().saturating_since(began);
        assert!(took < ms(2000), "seed {seed}, {how:?} took {took:?}");
        sleep(&rt, ms(100));
        shared.over.store(true, Ordering::SeqCst);
        threads.into_iter().for_each(|t| rt.join(t));
        let kept = shared.kept.load(Ordering::SeqCst);
        assert_eq!(
            vec![kept.to_string()],
            query(&db, "count(x for x in a)"),
            "seed {seed}, {how:?}"
        );
        db.close().expect("the database closes");
        [&shared.held, &shared.ran_on].map(|c| [0, 1].map(|n| c[n].load(Ordering::SeqCst)))
    })
}

/// Contract: a switch is not refused for transactions of which none stays open, each call held for
/// it ends once it is over, and each open transaction commits what it wrote.
fn overlapping(seeds: std::ops::Range<u64>, how: Switch) {
    const FLOORS: [usize; 2] = [2, 1];
    let mut reached = [[0; 2]; 2];
    let more = seeds.end..seeds.end + 8;
    draw_until(sweep(seeds), more, &mut |seed| {
        let got = beside_overlapping(seed, how);
        for (all, got) in (reached.iter_mut().flatten()).zip(got.iter().flatten()) {
            *all += got;
        }
        reached
            .iter()
            .any(|[a, b]| *a < FLOORS[0] || *b < FLOORS[1])
    });
    let names = ["calls held", "transactions that ran on"];
    for (name, [in_process, served]) in names.into_iter().zip(reached) {
        assert_reached(&format!("{name} in process"), in_process, FLOORS[0]);
        assert_reached(&format!("{name} through a session"), served, FLOORS[1]);
    }
}

#[test]
fn a_migration_finds_its_moment_beside_overlapping_transactions() {
    overlapping(6100..6102, Switch::Migration);
}

#[test]
fn a_compaction_finds_its_moment_beside_overlapping_transactions() {
    overlapping(6110..6111, Switch::Compaction);
}

/// Contract: a call held for one switch goes on once that is over, though another is asked for at
/// once.
#[test]
fn a_call_waits_for_no_switch_asked_for_after_it() {
    let files = Files::new("again");
    once(6120, move |rt| {
        let db = opened(&rt, FILE, &Log::new([APP]), &options(2));
        let [over, applied, held, kept]: [Arc<AtomicUsize>; 4] = Default::default();
        let switches = {
            let (db, rt2) = (db.clone(), rt.clone());
            let (over, applied) = (over.clone(), applied.clone());
            rt.spawn("switches", move || {
                for n in 2.. {
                    if over.load(Ordering::SeqCst) > 0 {
                        return;
                    }
                    let apply = files.nth(n);
                    files.sent(&rt2);
                    call(&db, &apply).expect("it applies");
                    applied.fetch_add(1, Ordering::SeqCst);
                    rt2.yield_now();
                }
            })
        };
        let callers: Vec<ThreadId> = (0..4)
            .map(|n| {
                let (db, rt2) = (db.clone(), rt.clone());
                let (applied, held, kept) = (applied.clone(), held.clone(), kept.clone());
                rt.spawn("caller", move || {
                    let by = owner(&db);
                    for _ in 0..4 {
                        let before = applied.load(Ordering::SeqCst);
                        let done = match n % 2 {
                            0 => call(&db, "insert a { v: 1 }"),
                            _ => {
                                let text = "insert a { v: 1 }";
                                by.submit_text(text, &[], TaskOptions::default())
                                    .and_then(|task| answer(&rt2, Ok(task)))
                            }
                        };
                        let met = applied.load(Ordering::SeqCst) - before;
                        assert!(met <= 3, "a call saw {met} switches end");
                        match done {
                            Ok(()) => drop(kept.fetch_add(1, Ordering::SeqCst)),
                            // The next switch met it before it began.
                            Err(e) => assert_eq!((1, shut_down()), (n % 2, e)),
                        }
                        held.fetch_add(usize::from(met > 0), Ordering::SeqCst);
                    }
                })
            })
            .collect();
        callers.into_iter().for_each(|t| rt.join(t));
        over.store(1, Ordering::SeqCst);
        rt.join(switches);
        assert_reached("calls held", held.load(Ordering::SeqCst), 4);
        let kept = kept.load(Ordering::SeqCst);
        assert!(kept >= 8, "every call in process ends: {kept}");
        assert_eq!(vec![kept.to_string()], query(&db, "count(x for x in a)"));
        db.close().expect("the database closes");
    });
}

/// How a call held for a switch is stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stopping {
    Deadline,
    Cancel,
    /// Nothing stops it: it goes on once the switch is over.
    Nothing,
}

/// The calls held for a switch: in process a text, a Begin and the submit of a text.
const HELD: [&str; 3] = ["text", "begin", "submit"];

/// What a call answered and when, once it has.
pub(super) type Answered = Arc<Mutex<Option<(Result<(), Error>, Instant)>>>;

/// Make the call `what` on a thread of its own, stopped `after` it began. Returns the thread and
/// the call's answer.
fn hold(
    rt: &SimRuntime,
    (db, by): (&Database<SimRuntime>, &RoleSession<SimRuntime>),
    what: &'static str,
    stop: Stopping,
    after: Duration,
) -> (ThreadId, Answered) {
    let out = Answered::default();
    let (rt2, db, by, got) = (rt.clone(), db.clone(), by.clone(), out.clone());
    let token = CancelToken::new();
    let opts = CallOptions {
        cancel: (stop == Stopping::Cancel).then(|| token.clone()),
        deadline: (stop == Stopping::Deadline).then(|| rt.wall() + after),
        ..CallOptions::default()
    };
    let thread = rt.spawn("held", move || {
        let done = match what {
            "text" => (db.query_text("count(x for x in a)", &[], &opts)).map(drop),
            "begin" => {
                let opts = TxnOptions {
                    deadline: opts.deadline,
                    ..TxnOptions::default()
                };
                db.begin(&opts).map(drop)
            }
            _ => {
                let opts = TaskOptions {
                    call: opts,
                    ..TaskOptions::default()
                };
                answer(&rt2, by.submit_text("count(x for x in a)", &[], opts))
            }
        };
        *got.lock().unwrap() = Some((done, rt2.now()));
    });
    if stop == Stopping::Cancel {
        let rt2 = rt.clone();
        rt.spawn("canceller", move || {
            sleep(&rt2, after);
            token.cancel();
        });
    }
    (thread, out)
}

/// Contract: a call held for a switch ends at its deadline and at its cancel, while the switch
/// waits for a transaction and while it writes, and one nothing stops goes on once the switch is
/// refused or over.
#[test]
fn a_call_held_for_a_switch_ends_when_it_is_stopped() {
    let files = Files::new("stopped");
    let apply = files.apply();
    let after = ms(50);
    for waits in [true, false] {
        let apply = apply.clone();
        let files = &files;
        once(6130 + u64::from(waits), move |rt| {
            files.sent(&rt);
            let db = opened(&rt, FILE, &Log::new([APP]), &options(2));
            unlimited(&db);
            let by = owner(&db);
            let mut stays = waits.then(|| db.begin(&TxnOptions::default()).expect("a transaction"));
            if !waits {
                rt.arm(Match::kind(OpKind::Sync));
                rt.plan(Plan::new().at(0, Action::Slow(ms(400))));
            }
            let began = rt.now();
            let refused = Answered::default();
            let switch = {
                let (rt2, db, got, apply) =
                    (rt.clone(), db.clone(), refused.clone(), apply.clone());
                rt.spawn("switch", move || {
                    let done = call(&db, &apply);
                    *got.lock().unwrap() = Some((done, rt2.now()));
                })
            };
            sleep(&rt, ms(50));
            let mut held = Vec::new();
            for what in HELD {
                for stop in [Stopping::Deadline, Stopping::Cancel, Stopping::Nothing] {
                    if (what, stop) != ("begin", Stopping::Cancel) {
                        let at = rt.now();
                        held.push((what, stop, at, hold(&rt, (&db, &by), what, stop, after)));
                    }
                }
            }
            sleep(&rt, ms(150));
            for (what, stop, at, (_, got)) in &held {
                let got = got.lock().unwrap().clone();
                let case = format!("{what} stopped by {stop:?}, waits {waits}");
                let want = match stop {
                    Stopping::Deadline => rejected(RejectReason::DeadlineExceeded),
                    Stopping::Cancel => rejected(RejectReason::Cancelled),
                    Stopping::Nothing => {
                        assert_eq!(None, got, "{case}");
                        continue;
                    }
                };
                let (got, ended) = got.unwrap_or_else(|| panic!("{case}: it is held on"));
                assert_eq!(Err(want), got, "{case}");
                let took = ended.saturating_since(*at);
                assert!((after..after + ms(20)).contains(&took), "{case}: {took:?}");
            }
            assert_eq!(None, *refused.lock().unwrap(), "the switch still waits");
            if let Some(t) = &mut stays {
                within(t, "insert a { v: 1 }").expect("an open transaction runs on");
            }
            rt.join(switch);
            let (got, ended) = refused.lock().unwrap().take().expect("it returned");
            match &stays {
                Some(t) => {
                    let id = t.id().get();
                    let detail = format!(
                        "transactions {id} stayed open; `apply migrations` applied nothing"
                    );
                    assert_eq!(Err(rejected(RejectReason::Invalid { detail })), got);
                    let took = ended.saturating_since(began);
                    assert!((STAYS..STAYS + ms(100)).contains(&took), "{took:?}");
                }
                None => assert_eq!(Ok(()), got),
            }
            for (what, stop, _, (thread, got)) in held {
                rt.join(thread);
                if stop == Stopping::Nothing {
                    let (got, at) = got.lock().unwrap().take().expect("it returned");
                    assert_eq!(Ok(()), got, "{what}, waits {waits}");
                    let took = at.saturating_since(ended);
                    assert!(took < ms(50), "{what}, waits {waits}: {took:?}");
                }
            }
            if let Some(t) = stays {
                t.commit(None).expect("it commits");
            }
            db.clone().close().expect("the database closes");
        });
    }
}

/// Contract: a call admitted before a switch waits, which has yet to begin its transaction, waits
/// for the switch with no memory grant and no worker: it ends at its deadline and at its cancel,
/// and goes on once the switch is refused.
#[test]
fn a_call_admitted_before_a_switch_waits_for_it_and_holds_nothing() {
    let files = Files::new("admitted");
    let apply = files.apply();
    once(6135, move |rt| {
        files.sent(&rt);
        let db = opened(&rt, FILE, &Log::new([APP]), &sized(true));
        prepare(&db, false);
        let by = owner(&db);
        let mut stays = db.begin(&TxnOptions::default()).expect("a transaction");
        let send = |deadline: Option<Duration>| {
            let opts = TaskOptions {
                call: CallOptions {
                    deadline: deadline.map(|d| rt.wall() + d),
                    ..CallOptions::default()
                },
                ..TaskOptions::default()
            };
            (by.submit_text("count(x for x in a)", &[], opts)).expect("it is admitted")
        };
        let whole = by.submit_text("from x in a select x.v", &[], TaskOptions::default());
        let whole = whole.expect("it is admitted");
        sleep(&rt, ms(5));
        let [goes_on, late, cancelled] = [None, Some(ms(200)), None].map(send);
        goes_on.supply(usize::MAX);
        sleep(&rt, ms(5));
        let id = stays.id().get();
        let switch = {
            let db = db.clone();
            rt.spawn("switch", move || {
                let detail =
                    format!("transactions {id} stayed open; `apply migrations` applied nothing");
                let want = rejected(RejectReason::Invalid { detail });
                assert_eq!(Err(want), call(&db, &apply));
            })
        };
        sleep(&rt, ms(20));
        drop(whole);
        sleep(&rt, ms(20));
        let text = "from c in sys::calls select c.state";
        let shown = stays.query_text(text, &[], &TxnCallOptions::default());
        let shown = shown.expect("the memory is free").pop().expect("a result");
        let shown: Vec<String> = shown.map(|v| format!("{:?}", v.expect("a row"))).collect();
        // The first constructor of a state is `Queued`.
        let queued = shown.iter().filter(|s| s.starts_with("Ctor(0, [")).count();
        assert_eq!((3, 3), (queued, shown.len()), "{shown:?}");
        cancelled.cancel();
        assert_eq!(None, settled(&late));
        sleep(&rt, ms(10));
        let want = rejected(RejectReason::Cancelled);
        assert_eq!(Some(Err(want)), settled(&cancelled));
        sleep(&rt, ms(150));
        let want = rejected(RejectReason::DeadlineExceeded);
        assert_eq!(Some(Err(want)), settled(&late));
        assert_eq!(None, settled(&goes_on));
        rt.join(switch);
        let by = rt.now() + ms(20);
        assert_eq!(Ok(()), answer(&rt, Ok(goes_on)));
        assert!(rt.now() < by, "it goes on at once");
        stays.commit(None).expect("it commits");
        db.close().expect("the database closes");
    });
}

/// What a call waits for as the log fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Wait {
    /// A row another transaction wrote.
    Writer,
    SafeSnapshot,
    /// The vacuum lock.
    Lock,
    /// The vacuum it asked for.
    Vacuum,
    /// Its memory grant.
    Admission,
    Capacity,
    Drain,
    /// The request of its transaction sent before.
    Claim,
    /// A migration waiting for its moment.
    Switch,
}

const SERVED: [Wait; 8] = [
    Wait::Writer,
    Wait::SafeSnapshot,
    Wait::Lock,
    Wait::Vacuum,
    Wait::Admission,
    Wait::Capacity,
    Wait::Drain,
    Wait::Claim,
];

/// The waits of a call in process, the switch's own wait for its moment among them.
const IN_PROCESS: [Wait; 6] = [
    Wait::Writer,
    Wait::SafeSnapshot,
    Wait::Lock,
    Wait::Vacuum,
    Wait::Admission,
    Wait::Switch,
];

/// The text a call that waits for `wait` runs.
pub(super) fn waiting_text(wait: Wait) -> &'static str {
    match wait {
        Wait::Writer => "update x in a where x.id == a.key(1) set { x with v: 0 }",
        Wait::SafeSnapshot => "transact read_only deferrable\n  return count(x for x in a)",
        Wait::Lock => "set setting RetryLimit = { retries: 3 }",
        Wait::Vacuum => "vacuum a",
        Wait::Drain => "count(x for x in a)",
        _ => "from x in a select x.v",
    }
}

/// What `sys::calls` shows a call waiting for `wait` waits for, in the printed form of its value: the
/// fifth constructor of its reason is `SafeSnapshot`, and the first of its state `Queued`. `None` where the test shows the
/// wait otherwise.
fn shown(wait: Wait) -> Option<&'static str> {
    Some(match wait {
        Wait::Writer => "a concurrent writer of app::a.Item",
        Wait::SafeSnapshot => "Ctor(2, [Ctor(4, [])])",
        Wait::Lock => "the vacuum lock",
        Wait::Vacuum => "the vacuum it asked for",
        Wait::Capacity => "capacity for its next batch",
        Wait::Drain => "the acknowledgement of its output's drain",
        Wait::Claim => "Ctor(0, [Instant(",
        Wait::Admission | Wait::Switch => return None,
    })
}

/// A thread of the program's in a call, with how the call ended.
struct Thread {
    wait: Wait,
    id: ThreadId,
    ended: Arc<Mutex<Option<Option<IoError>>>>,
}

fn program_call(rt: &SimRuntime, db: &Database<SimRuntime>, wait: Wait, text: String) -> Thread {
    let ended: Arc<Mutex<Option<Option<IoError>>>> = Arc::default();
    let (db, out) = (db.clone(), ended.clone());
    let id = rt.spawn("the program", move || {
        let ran = catch_unwind(AssertUnwindSafe(|| call(&db, &text)));
        let failed = ran.err().map(|raised| {
            let failure = raised.downcast_ref::<FatalIo>();
            failure.expect("a fatal I/O failure").cause()
        });
        *out.lock().unwrap() = Some(failed);
    });
    Thread { wait, id, ended }
}

/// The query memory of a call.
const GRANT: u64 = 1 << 20;

/// The calls of a case beside the transaction whose commit meets the failure.
struct Waiting {
    seed: u64,
    tasks: Vec<(Wait, Task<SimRuntime>)>,
    threads: Vec<Thread>,
    /// The calls some of `tasks` wait for.
    held: Vec<Task<SimRuntime>>,
}

/// Returns the options of a case, one call at a time holding the query memory when `alone`.
pub(super) fn sized(alone: bool) -> OpenOptions {
    memory(if alone { 1 } else { 32 })
}

/// Returns options with the query memory of `calls` calls.
pub(super) fn memory(calls: u64) -> OpenOptions {
    OpenOptions {
        query_memory: (QueryMemory::default())
            .with_budget(Some(calls * GRANT))
            .with_per_query(Some(GRANT)),
        ..options(3)
    }
}

/// Write the rows and settings of a case to `db`, whose vacuums never end when `stalls`.
pub(super) fn prepare(db: &Database<SimRuntime>, stalls: bool) {
    for k in 1..=3 {
        call(db, &format!("insert a {{ id: a.key({k}), v: 1 }}")).expect("a row");
    }
    unlimited(db);
    if stalls {
        call(db, "delete x in a where x.id == a.key(3)").expect("a dead row");
        let budget = "set setting VacuumBudget = { io: 0.0, cpu: 1.0 }";
        call(db, budget).expect("a setting");
    }
}

impl Waiting {
    /// Make a call in each of the waits `served` of a session and `own` of the program's, beside a
    /// transaction that wrote row 1 and stays open.
    fn start(
        rt: &SimRuntime,
        db: &Database<SimRuntime>,
        seed: u64,
        (served, own): (&[Wait], &[Wait]),
        apply: String,
    ) -> Waiting {
        let mut w = Waiting {
            seed,
            tasks: Vec::new(),
            threads: Vec::new(),
            held: Vec::new(),
        };
        let any = |of: Wait| served.contains(&of) || own.contains(&of);
        let by = owner(db);
        let send = |text: &str| {
            (by.submit_text(text, &[], TaskOptions::default())).expect("it is admitted")
        };
        if any(Wait::Lock) {
            let vacuum = waiting_text(Wait::Vacuum).to_owned();
            w.threads.push(program_call(rt, db, Wait::Vacuum, vacuum));
            sleep(rt, ms(5));
        }
        if any(Wait::Admission) {
            w.held.push(send(waiting_text(Wait::Capacity)));
            sleep(rt, ms(5));
        }
        for &wait in served {
            let task = match wait {
                Wait::Claim => {
                    let txn = begun(rt, &by).expect("a transaction");
                    let sent = [(); 2].map(|()| {
                        let text = waiting_text(Wait::Capacity);
                        let task = by.submit_text_in(txn, text, &[], TaskOptions::default());
                        task.expect("it is admitted")
                    });
                    let [first, second] = sent;
                    w.held.push(first);
                    second
                }
                _ => send(waiting_text(wait)),
            };
            if wait == Wait::Drain {
                task.supply(usize::MAX);
            }
            w.tasks.push((wait, task));
        }
        for &wait in own.iter().filter(|w| **w != Wait::Switch) {
            let text = waiting_text(wait).to_owned();
            w.threads.push(program_call(rt, db, wait, text));
        }
        if own.contains(&Wait::Switch) {
            sleep(rt, ms(5));
            w.threads.push(program_call(rt, db, Wait::Switch, apply));
            sleep(rt, ms(20));
            let text = waiting_text(Wait::Capacity).to_owned();
            w.threads.push(program_call(rt, db, Wait::Switch, text));
        }
        w
    }

    /// Require each call to wait as it is to, as `sys::calls` shows those of a session within
    /// `reader` where it `shows` any. Returns the waits.
    fn met(&self, reader: &mut AdHocTransaction<'_, SimRuntime>, shows: bool) -> Vec<(bool, Wait)> {
        let seed = self.seed;
        let mut states = Vec::new();
        if shows {
            let text = "from c in sys::calls select { c: c.id, s: c.state }";
            let rows = reader.query_text(text, &[], &TxnCallOptions::default());
            let rows = rows.expect("sys::calls").pop().expect("a result");
            states.extend(rows.map(|row| format!("{:?}", row.expect("a row"))));
        }
        let mut met = Vec::new();
        for (wait, task) in &self.tasks {
            let ended = matches!(task.observe(Waker::noop()), Observation::Done(_));
            assert!(
                !ended,
                "seed {seed}: the call waiting for {wait:?} has ended"
            );
            if let Some(what) = shown(*wait) {
                let of = states.iter().filter(|s| s.contains(what)).count();
                assert!(of > 0, "seed {seed}: {wait:?} is not of {states:?}");
            }
            met.push((true, *wait));
        }
        for t in &self.threads {
            assert_eq!(None, *t.ended.lock().unwrap(), "seed {seed}: {:?}", t.wait);
            met.push((false, t.wait));
        }
        met
    }

    /// Require each call to have ended with the storage failure.
    fn failed(self, rt: &SimRuntime) {
        let seed = self.seed;
        for (wait, task) in &self.tasks {
            let got = loop {
                match task.observe(Waker::noop()) {
                    Observation::Done(Completion::Failed(e)) => break e,
                    Observation::Layout(_) | Observation::Batch(_) => {}
                    other => panic!("seed {seed}: a call waiting for {wait:?} is {other:?}"),
                }
            };
            let Error::Fatal {
                reason: FatalReason::Storage { .. },
            } = got
            else {
                panic!("seed {seed}: a call waiting for {wait:?} answers {got:?}");
            };
        }
        for Thread { wait, id, ended } in self.threads {
            let ended = ended.lock().unwrap().take();
            let want = Some(Some(IoError::Failed));
            assert_eq!(want, ended, "seed {seed}: a thread waiting for {wait:?}");
            rt.join(id);
        }
    }
}

/// Fail the log of a database on the program's thread beside a call in each of the waits `served`
/// of a session and `own` of the program's, and require each to end with the storage failure while
/// the database stands open. Returns the waits met, none where the failure came as the calls were
/// on their way to them.
fn fail_beside(seed: u64, served: &[Wait], own: &[Wait]) -> Vec<(bool, Wait)> {
    let files = Files::new(&format!("log-{seed}"));
    let apply = files.apply();
    let config = Config {
        switch_rate: 0.1,
        ..Config::default()
    };
    let any = |of: Wait| served.contains(&of) || own.contains(&of);
    run(&mut Sim::new(seed, config), |rt| {
        let mut rng = Rng::new(seed);
        files.sent(&rt);
        let alone = any(Wait::Admission);
        let db = opened(&rt, FILE, &Log::new([APP]), &sized(alone));
        prepare(&db, any(Wait::Lock) || any(Wait::Vacuum));
        let mut writer = db.begin(&TxnOptions::default()).expect("a transaction");
        let wrote = "update x in a where x.id == a.key(1) set { x with v: 7 }";
        within(&mut writer, wrote).expect("a write");
        // A read that waits for a safe snapshot waits for this one too, which does not end.
        let mut stays = db.begin(&TxnOptions::default()).expect("a transaction");
        within(&mut stays, "insert a { v: 0 }").expect("a write");
        let waiting = Waiting::start(&rt, &db, seed, (served, own), apply);
        let met = if rng.below(3) == 0 {
            (0..rng.below(300)).for_each(|_| rt.yield_now());
            Vec::new()
        } else {
            sleep(&rt, ms(20));
            waiting.met(&mut writer, !alone)
        };
        rt.plan(Plan::new().rule(
            Match::kinds([OpKind::Write, OpKind::Sync]).containing("-log/"),
            Action::Fail(IoError::Failed),
        ));
        meets_the_stop(|| drop(writer.commit(None)));
        sleep(&rt, ms(100));
        waiting.failed(&rt);
        meets_the_stop(|| drop(stays));
        meets_the_stop(|| drop(db.close()));
        met
    })
}

/// The search over drawn sets of the waits, each alone in its set where it takes the query memory.
#[test]
fn a_log_failure_on_the_programs_thread_ends_every_call_that_waits() {
    let mut met: BTreeMap<(bool, Wait), usize> = BTreeMap::new();
    let every = (SERVED.iter().map(|w| (true, *w))).chain(IN_PROCESS.iter().map(|w| (false, *w)));
    let every: Vec<(bool, Wait)> = every.collect();
    sweep_until(6140..6156, &mut |seed| {
        let mut rng = Rng::new(seed);
        let (served, own) = if seed % 4 == 3 {
            (vec![Wait::Admission], vec![Wait::Admission])
        } else {
            let mut drawn = |of: &[Wait]| -> Vec<Wait> {
                (of.iter().copied())
                    .filter(|w| *w != Wait::Admission && rng.below(4) != 0)
                    .collect()
            };
            (drawn(&SERVED), drawn(&IN_PROCESS))
        };
        for m in fail_beside(seed, &served, &own) {
            *met.entry(m).or_default() += 1;
        }
        every.iter().any(|w| met.get(w).copied().unwrap_or(0) < 2)
    });
    for w in every {
        let how = if w.0 { "of a session" } else { "in process" };
        let what = format!("calls {how} waiting for {:?}", w.1);
        assert_reached(&what, met.get(&w).copied().unwrap_or(0), 2);
    }
}

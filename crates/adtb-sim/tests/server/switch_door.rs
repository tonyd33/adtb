//! Contract: a call a host function of one database makes on another is at the other's door what it
//! is outside every call: it waits, ends as whatever stops it says, and keeps no switch from its
//! moment. Two databases whose functions call each other end while both switch. What waits at a door
//! has a place of its own there.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb::batch::{self, Batch, BatchBuilder, Type};
use adtb::key::{Scalar, Value as Stored};
use adtb::runtime::{Clock, OpKind, ThreadId, Threads};
use adtb::{
    AdHocTransaction, CallOptions, CancelToken, Database, Determinism, Error, HostFns, Log,
    MetricsCallback, OpenOptions, RejectReason, TaskOptions, TxnCallOptions, TxnOptions, Value,
};
use adtb_sim::{Action, Config, Match, Plan, Sim, SimRuntime};
use adtb_simkit::api::query;
use adtb_simkit::open::{FILE, opened, options};
use adtb_testkit::common::sleep;
use adtb_testkit::process::{once, run};
use adtb_testkit::profile::assert_reached;

use crate::switch_holders::{SOON, answered, beside, refusal};
use crate::switch_waits::{
    APP, COMPACT, Files, STAYS, answer, call, ms, owner, rejected, unlimited, within,
};

pub(super) const HOSTED: &str = "module app
add module app
add type Item = { id: Key a, v: I64 }
add relation a : Item key id generate sequence
add type Note = { id: Key notes, body: Text }
add relation notes : Note key id generate sequence
define fn slow (t: Text) -> Text = host \"slow\" version \"1.0\" deterministic
";
const SLOW: &str = "slow(\"y\")";
const KEYED: &str = "module app\nadd unique (slow(body)) in notes\n";
const CONSTRAINT: &str = "module app\nadd constraint made =\n  from n in notes\n  \
                          where slow(n.body) == n.body\n  select n\n";
const INSERT: &str = "insert a { v: 1 }";

/// Returns the options of a database whose host function `slow` runs `body` for each batch.
pub(super) fn hosting(body: impl Fn() + Send + Sync + 'static) -> OpenOptions {
    let mut fns = HostFns::new();
    let slow = move |b: &Batch| -> Result<Batch, adtb::HostError> {
        body();
        let mut out = BatchBuilder::new(batch::Schema::new(vec![Type::Scalar(Scalar::Text)]));
        for _ in 0..b.len() {
            out.push_row(&[Stored::Text("x".into())])
                .expect("a row fits");
        }
        Ok(out.finish())
    };
    fns.register("slow", "1.0", Determinism::Deterministic, slow);
    OpenOptions {
        host_fns: fns,
        ..options(3)
    }
}

type Body = Arc<dyn Fn(usize, &Database<SimRuntime>) + Send + Sync>;
/// A body and the databases it runs on.
type Running = (Body, [Database<SimRuntime>; 2]);

/// Two databases, the host function of each running one body with its number and the other.
struct Pair {
    dbs: [Database<SimRuntime>; 2],
    shared: Arc<Mutex<Option<Running>>>,
    /// Set for the next metrics callback of the second to insert a row into the first, whose
    /// answer it adds.
    armed: Arc<AtomicBool>,
    inserted: Made,
}

impl Pair {
    fn new(rt: &SimRuntime) -> Pair {
        let shared: Arc<Mutex<Option<Running>>> = Arc::default();
        let (armed, inserted) = (Arc::new(AtomicBool::new(false)), Made::default());
        let (first, go, made, on) = (shared.clone(), armed.clone(), inserted.clone(), rt.clone());
        let callback = MetricsCallback::new(ms(10), move |_| {
            if go.swap(false, Ordering::SeqCst) {
                let running = first.lock().unwrap().clone();
                let (_, [first, _]) = running.expect("a body");
                // After the call beside it began to wait, which so is refused first.
                sleep(&on, ms(100));
                timed(&on, &made, 0, || call(&first, INSERT));
            }
        });
        let mut callback = Some(callback);
        let dbs = [0, 1].map(|n| {
            let shared = shared.clone();
            let slow = move || {
                let shared = shared.lock().unwrap().clone();
                let (body, dbs) = shared.expect("a body");
                body(n, &dbs[1 - n]);
            };
            let options = OpenOptions {
                on_metrics: callback.take_if(|_| n == 1),
                ..hosting(slow)
            };
            let log = Log::new([HOSTED]);
            let db = opened(rt, ["a.adt", "b.adt"][n], &log, &options);
            unlimited(&db);
            db
        });
        Pair {
            dbs,
            shared,
            armed,
            inserted,
        }
    }

    /// Have both functions run `body` from now on.
    fn runs(&self, body: impl Fn(usize, &Database<SimRuntime>) + Send + Sync + 'static) {
        *self.shared.lock().unwrap() = Some((Arc::new(body), self.dbs.clone()));
    }

    fn close(self) {
        self.shared.lock().unwrap().take();
        for db in self.dbs {
            db.close().expect("the database closes");
        }
    }
}

/// The call each function makes, and how it ended and how long it took.
type Made = Arc<Mutex<Vec<(usize, Result<(), Error>, Duration)>>>;

/// Make `call` for function `n`, adding it to `made`.
fn timed(rt: &SimRuntime, made: &Made, n: usize, call: impl FnOnce() -> Result<(), Error>) {
    let at = rt.now();
    let got = call();
    let took = rt.now().saturating_since(at);
    made.lock().unwrap().push((n, got, took));
}

/// Call the first database's function from two threads and through two sessions, the body of each
/// call holding a transaction of the second open, so that one is open at every moment unless they
/// wait, and require `apply` on the second to end.
fn overlapping(rt: &SimRuntime, pair: &Pair, apply: String) {
    let (on, held) = (rt.clone(), Arc::new(AtomicUsize::new(0)));
    let waited = held.clone();
    pair.runs(move |_, other| {
        let at = on.now();
        let t = other.begin(&TxnOptions::default()).expect("a transaction");
        let waits = on.now().saturating_since(at) >= ms(5);
        waited.fetch_add(usize::from(waits), Ordering::SeqCst);
        sleep(&on, ms(100));
        t.commit(None).expect("it commits");
    });
    let (over, latest) = (Arc::new(AtomicBool::new(false)), rt.now() + ms(5000));
    let callers: Vec<ThreadId> = (0..4)
        .map(|n| {
            sleep(rt, ms(25));
            let (rt2, a, over) = (rt.clone(), pair.dbs[0].clone(), over.clone());
            rt.spawn("caller", move || {
                let by = owner(&a);
                while !over.load(Ordering::SeqCst) && rt2.now() < latest {
                    let got = match n % 2 {
                        0 => call(&a, SLOW),
                        _ => answer(&rt2, by.submit_text(SLOW, &[], TaskOptions::default())),
                    };
                    assert_eq!(Ok(()), got);
                }
            })
        })
        .collect();
    sleep(rt, ms(100));
    let b = pair.dbs[1].clone();
    let (switch, applied) = beside(rt, move || call(&b, &apply));
    assert_eq!(Ok(()), answered(rt, &applied, ms(2000), "the migration"));
    over.store(true, Ordering::SeqCst);
    callers.into_iter().for_each(|t| rt.join(t));
    rt.join(switch);
    let held = held.load(Ordering::SeqCst);
    assert_reached("calls held at the other's door", held, 2);
}

/// How soon after it began a call of [`stopped_both_ways`] is stopped.
const STOPPED: Duration = Duration::from_millis(50);

/// Run `text` on `db` with a deadline, then with a token cancelled, adding both to `made`.
fn stopped_both_ways(rt: &SimRuntime, db: &Database<SimRuntime>, text: &str, made: &Made) {
    for cancels in [false, true] {
        let token = CancelToken::new();
        let opts = CallOptions {
            deadline: (!cancels).then(|| rt.wall() + STOPPED),
            cancel: cancels.then(|| token.clone()),
            ..CallOptions::default()
        };
        let on = rt.clone();
        let cancel = rt.spawn("canceller", move || {
            sleep(&on, STOPPED);
            token.cancel();
        });
        timed(rt, made, usize::from(cancels), || {
            db.query_text(text, &[], &opts).map(drop)
        });
        rt.join(cancel);
    }
}

/// Require the calls of [`stopped_both_ways`] to have ended as they were stopped.
fn ended_when_stopped(made: &Made, what: &str) {
    let ends = [RejectReason::DeadlineExceeded, RejectReason::Cancelled];
    let made = std::mem::take(&mut *made.lock().unwrap());
    assert_eq!(2, made.len(), "{what}");
    for ((_, got, took), want) in made.into_iter().zip(ends) {
        assert_eq!(Err(rejected(want.clone())), got, "{what}");
        let soon = (STOPPED..STOPPED + ms(20)).contains(&took);
        assert!(soon, "{what}, {want:?}: {took:?}");
    }
}

/// While a migration of the second database waits, and while it writes, call it from the first
/// one's function with a deadline and with a token cancelled.
fn stopped(rt: &SimRuntime, pair: &Pair, apply: &str) {
    let (on, made) = (rt.clone(), Made::default());
    let calls = made.clone();
    pair.runs(move |_, other| {
        stopped_both_ways(&on, other, "count(x for x in a)", &calls);
    });
    let [a, b] = &pair.dbs;
    for waits in [true, false] {
        let stays = waits.then(|| b.begin(&TxnOptions::default()).expect("a transaction"));
        if !waits {
            rt.arm(Match::kind(OpKind::Sync));
            rt.plan(Plan::new().at(0, Action::Slow(ms(400))));
        }
        let gives_up = CancelToken::new();
        let opts = CallOptions {
            cancel: Some(gives_up.clone()),
            ..CallOptions::default()
        };
        let (own, apply) = (b.clone(), apply.to_owned());
        let (switch, applied) = beside(rt, move || own.query_text(&apply, &[], &opts).map(drop));
        sleep(rt, ms(50));
        assert_eq!(Ok(()), call(a, SLOW));
        assert!(applied.lock().unwrap().is_none(), "waits {waits}: it runs");
        ended_when_stopped(&made, &format!("waits {waits}"));
        gives_up.cancel();
        let got = answered(rt, &applied, ms(1000), "the migration");
        if let Some(t) = stays {
            assert_eq!(Err(rejected(RejectReason::Cancelled)), got);
            t.commit(None).expect("it commits");
        } else {
            assert_eq!(Ok(()), got);
        }
        rt.join(switch);
    }
}

#[test]
fn a_call_a_function_makes_on_another_database_waits_and_ends_at_its_door() {
    let files = Files::new("across");
    let [first, second] = [2, 3].map(|n| files.nth(n));
    once(6300, move |rt| {
        files.sent(&rt);
        let pair = Pair::new(&rt);
        overlapping(&rt, &pair, first);
        stopped(&rt, &pair, &second);
        pair.close();
    });
}

/// A call of each database's function calls the other, whose migration waits for the call it runs:
/// the migration asked for first is refused for that call, and then all the others end.
fn beside_calls(rt: &SimRuntime, pair: &Pair, applies: [String; 2]) {
    let (on, made, go) = (
        rt.clone(),
        Made::default(),
        Arc::new(AtomicBool::new(false)),
    );
    let (calls, until) = (made.clone(), go.clone());
    pair.runs(move |n, other| {
        while !until.load(Ordering::SeqCst) {
            sleep(&on, ms(5));
        }
        timed(&on, &calls, n, || call(other, INSERT));
    });
    let slow = pair
        .dbs
        .clone()
        .map(|db| beside(rt, move || call(&db, SLOW)));
    sleep(rt, ms(50));
    let stopped = Made::default();
    stopped_both_ways(rt, &pair.dbs[0], &applies[0], &stopped);
    ended_when_stopped(&stopped, "a migration beside a running call");
    let mut switches = Vec::new();
    for (db, apply) in pair.dbs.clone().into_iter().zip(applies) {
        switches.push(beside(rt, move || call(&db, &apply)));
        sleep(rt, ms(1000));
    }
    go.store(true, Ordering::SeqCst);
    let got = refusal(answered(rt, &switches[0].1, STAYS, "the first migration"));
    let named = got.starts_with("transactions ")
        && got.contains(" stayed open and the call")
        && got.ends_with(" ran on; `apply migrations` applied nothing");
    assert!(named, "{got}");
    assert_eq!(Ok(()), answered(rt, &switches[1].1, SOON, "the second"));
    for (_, ended) in &slow {
        assert_eq!(Ok(()), answered(rt, ended, SOON, "the call"));
    }
    for (thread, _) in slow.into_iter().chain(switches) {
        rt.join(thread);
    }
    let made = std::mem::take(&mut *made.lock().unwrap());
    let ended: Vec<_> = made.into_iter().map(|(n, got, _)| (n, got)).collect();
    assert_eq!(vec![(1, Ok(())), (0, Ok(()))], ended);
}

/// The migration of each database runs its function, which calls the other: neither has a call to
/// name, so the call that has waited for 8 seconds is refused, and then all the others end.
fn beside_each_other(rt: &SimRuntime, pair: &Pair, applies: [String; 2]) {
    let (on, made, within) = (rt.clone(), Made::default(), AtomicUsize::new(0));
    let first = [(); 2].map(|()| AtomicBool::new(true));
    let calls = made.clone();
    pair.runs(move |n, other| {
        if !first[n].swap(false, Ordering::SeqCst) {
            return;
        }
        within.fetch_add(1, Ordering::SeqCst);
        while within.load(Ordering::SeqCst) < 2 {
            sleep(&on, ms(5));
        }
        sleep(&on, ms(1000 * n as u64));
        timed(&on, &calls, n, || call(other, INSERT));
    });
    let dbs = pair.dbs.clone().into_iter().zip(applies);
    let switches: Vec<_> = dbs
        .map(|(db, apply)| beside(rt, move || call(&db, &apply)))
        .collect();
    for (_, applied) in &switches {
        let bound = STAYS + ms(1000);
        assert_eq!(Ok(()), answered(rt, applied, bound, "a migration"));
    }
    switches.into_iter().for_each(|(t, _)| rt.join(t));
    let made = std::mem::take(&mut *made.lock().unwrap());
    let [(0, refused, took), (1, Ok(()), _)] = made.as_slice() else {
        panic!("{made:?}");
    };
    let detail = "this call runs within the apply migrations under way, which holds another \
                  database alone, and has waited 8 seconds in the database it calls for a \
                  switch to end";
    assert_eq!(detail, refusal(refused.clone()));
    assert!((STAYS..STAYS + ms(100)).contains(took), "{took:?}");
}

/// The migration `outer` of the first database runs its function, which asks for the migration
/// `inner` of the second as a metrics callback and a call of that wait for the first: the inner one
/// is refused once the transaction of that call has stayed open for 8 seconds, and then all the
/// others end.
fn beside_a_callback(rt: &SimRuntime, pair: &Pair, outer: String, inner: String) {
    let (on, made, once) = (rt.clone(), Made::default(), AtomicBool::new(true));
    let (armed, asked) = (pair.armed.clone(), made.clone());
    let (runs, beside_it) = (Arc::new(AtomicBool::new(false)), Made::default());
    let seen = beside_it.clone();
    pair.runs(move |n, other| {
        if n == 1 {
            while !runs.load(Ordering::SeqCst) {
                sleep(&on, ms(5));
            }
            timed(&on, &seen, n, || call(other, "count(x for x in a)"));
        } else if once.swap(false, Ordering::SeqCst) {
            armed.store(true, Ordering::SeqCst);
            runs.store(true, Ordering::SeqCst);
            sleep(&on, ms(50));
            timed(&on, &asked, n, || call(other, &inner));
        }
    });
    let own = pair.dbs[1].clone();
    let (thread, ended) = beside(rt, move || call(&own, SLOW));
    sleep(rt, ms(50));
    let own = pair.dbs[0].clone();
    let (switch, applied) = beside(rt, move || call(&own, &outer));
    let got = answered(rt, &applied, STAYS + ms(1000), "the outer migration");
    assert_eq!(Ok(()), got);
    rt.join(switch);
    let made = std::mem::take(&mut *made.lock().unwrap());
    let [(0, refused, took)] = made.as_slice() else {
        panic!("{made:?}");
    };
    let got = refusal(refused.clone());
    let named = got.starts_with("transactions ")
        && got.ends_with(
            " stayed open; `apply migrations` applied nothing, within the apply migrations under \
             way, which holds another database alone",
        );
    assert!(named, "{got}");
    assert!((STAYS..STAYS + ms(100)).contains(took), "{took:?}");
    sleep(rt, SOON);
    let inserted = std::mem::take(&mut *pair.inserted.lock().unwrap());
    assert!(
        matches!(inserted.as_slice(), [(0, Ok(()), _)]),
        "{inserted:?}"
    );
    assert_eq!(Ok(()), answered(rt, &ended, SOON, "the call of the second"));
    rt.join(thread);
    let beside_it = std::mem::take(&mut *beside_it.lock().unwrap());
    assert!(
        matches!(beside_it.as_slice(), [(1, Ok(()), _)]),
        "{beside_it:?}"
    );
}

/// A compaction of the first database runs its function as it switches, which calls the second,
/// whose migration `apply` runs until that call has ended: the call is refused after 8 seconds, and
/// both switches end.
fn beside_a_compaction(rt: &SimRuntime, pair: &Pair, apply: String) {
    let (on, made, armed) = (
        rt.clone(),
        Made::default(),
        Arc::new(AtomicBool::new(false)),
    );
    let (calls, go, migrates) = (
        made.clone(),
        armed.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    let entered = migrates.clone();
    pair.runs(move |n, second| {
        if n == 1 {
            entered.store(true, Ordering::SeqCst);
            while calls.lock().unwrap().is_empty() {
                sleep(&on, ms(5));
            }
        } else if go.swap(false, Ordering::SeqCst) {
            timed(&on, &calls, n, || call(second, INSERT));
        }
    });
    let [first, second] = &pair.dbs;
    call(first, COMPACT).expect("the job starts");
    let latest = rt.now() + ms(5000);
    let phase = |t: &mut AdHocTransaction<'_, SimRuntime>, of: &str| {
        let text = format!("count(j for j in sys::jobs where j.phase == \"{of}\")");
        loop {
            let got = t.query_text(&text, &[], &TxnCallOptions::default());
            let got = got
                .expect("the jobs")
                .pop()
                .and_then(|mut rows| rows.next());
            if got.expect("a count").expect("a count") == Value::Int(1) {
                return;
            }
            assert!(rt.now() < latest, "the job is at `{of}`");
            sleep(rt, ms(1));
        }
    };
    let mut t = first.begin(&TxnOptions::default()).expect("a transaction");
    phase(&mut t, "waiting for calls");
    // The row is left for the last copy, which runs the function for its key.
    within(&mut t, "update n in notes set { n with body: \"w\" }").expect("a write");
    let own = second.clone();
    let (switch, applied) = beside(rt, move || call(&own, &apply));
    while !migrates.load(Ordering::SeqCst) {
        assert!(rt.now() < latest, "the migration runs its function");
        sleep(rt, ms(5));
    }
    armed.store(true, Ordering::SeqCst);
    t.commit(None).expect("it commits");
    let got = answered(rt, &applied, STAYS + ms(1000), "the migration");
    assert_eq!(Ok(()), got);
    rt.join(switch);
    let made = std::mem::take(&mut *made.lock().unwrap());
    let [(0, refused, took)] = made.as_slice() else {
        panic!("{made:?}");
    };
    let got = refusal(refused.clone());
    let named = got.starts_with("this call runs within the compact")
        && got.ends_with(
            " under way, which holds another database alone, and has waited 8 seconds in the database \
             it calls for a switch to end",
        );
    assert!(named, "{got}");
    assert!((STAYS..STAYS + ms(100)).contains(took), "{took:?}");
    while !query(first, "from j in sys::jobs select j.id").is_empty() {
        sleep(rt, ms(5));
    }
    let found = query(first, "from f in sys::verify_findings select f");
    assert_eq!(Vec::<String>::new(), found, "it switched");
    assert_eq!(vec!["\"w\""], query(first, "from n in notes select n.body"));
}

#[test]
fn two_migrations_end_beside_functions_that_call_each_others_database() {
    let files = [Files::new("mutual-a"), Files::new("mutual-b")];
    let beside = files.each_ref().map(Files::apply);
    // The first database applied nothing before.
    let each_other = [2, 3].map(|n| files[n - 2].with(n, KEYED));
    let [outer, inner] = [0, 1].map(|n| files[n].with(n + 3, CONSTRAINT));
    once(6302, move |rt| {
        files.iter().for_each(|f| f.sent(&rt));
        let pair = Pair::new(&rt);
        for db in &pair.dbs {
            call(db, "insert notes { body: \"y\" }").expect("a note");
        }
        beside_calls(&rt, &pair, beside);
        beside_each_other(&rt, &pair, each_other);
        beside_a_callback(&rt, &pair, outer, inner.clone());
        beside_a_compaction(&rt, &pair, inner);
        let rows = [0, 1].map(|n| query(&pair.dbs[n], "count(x for x in a)"));
        assert_eq!([vec!["3"], vec!["1"]], rows);
        pair.close();
    });
}

/// `apply migrations` ends at its deadline while a compaction switches the database.
fn ends_at_its_deadline(rt: &SimRuntime, db: &Database<SimRuntime>, apply: &str) {
    let by = owner(db);
    rt.plan(Plan::new().rule(Match::kind(OpKind::Rename), Action::Slow(ms(400))));
    call(db, COMPACT).expect("the job starts");
    let refused = || by.step(None, || ()).expect("the session is open").is_err();
    let latest = rt.now() + ms(5000);
    let until = |switches: bool| {
        while refused() != switches {
            assert!(rt.now() < latest, "the compaction switches: {switches}");
            sleep(rt, ms(5));
        }
    };
    until(true);
    // It holds the database alone, as nothing else runs, until its renames end.
    sleep(rt, ms(20));
    let (after, at) = (ms(50), rt.now());
    let opts = CallOptions {
        deadline: Some(rt.wall() + after),
        ..CallOptions::default()
    };
    let got = db.query_text(apply, &[], &opts).map(drop);
    let took = rt.now().saturating_since(at);
    assert_eq!(Err(rejected(RejectReason::DeadlineExceeded)), got);
    assert!((after..after + ms(20)).contains(&took), "{took:?}");
    assert!(refused(), "the compaction still switches");
    until(false);
    rt.plan(Plan::new());
}

/// A step of each clone of a session that waits goes in before a migration asked for after it
/// came, as one of a session of its own does, however many step at once.
fn clones_wait_for_themselves(rt: &SimRuntime, db: &Database<SimRuntime>, files: &Files) {
    let by = owner(db);
    let [asked, ended, waited, past]: [Arc<AtomicUsize>; 4] = Default::default();
    let over = Arc::new(AtomicBool::new(false));
    let clones: Vec<ThreadId> = (0..8)
        .map(|_| {
            let (rt2, by, over) = (rt.clone(), by.clone(), over.clone());
            let (asked, ended) = (asked.clone(), ended.clone());
            let (waited, past) = (waited.clone(), past.clone());
            rt.spawn("a clone", move || {
                let mut came = None;
                while !over.load(Ordering::SeqCst) {
                    let step = by.step(None, || ended.load(Ordering::SeqCst));
                    match step.expect("the session is open") {
                        Ok(ended) => {
                            if let Some(came) = came.take() {
                                waited.fetch_add(1, Ordering::SeqCst);
                                past.fetch_max(ended.saturating_sub(came), Ordering::SeqCst);
                            }
                            sleep(&rt2, ms(1));
                        }
                        Err(after) => {
                            came.get_or_insert(asked.load(Ordering::SeqCst));
                            sleep(&rt2, after);
                        }
                    }
                }
            })
        })
        .collect();
    for n in 1..=4 {
        let apply = files.nth(n + 1);
        files.sent(rt);
        asked.store(n, Ordering::SeqCst);
        call(db, &apply).expect("it applies");
        ended.store(n, Ordering::SeqCst);
    }
    over.store(true, Ordering::SeqCst);
    clones.into_iter().for_each(|t| rt.join(t));
    let past = past.load(Ordering::SeqCst);
    assert_eq!(
        0, past,
        "migrations asked for after a step that waited through them"
    );
    assert_reached("steps that waited", waited.load(Ordering::SeqCst), 12);
}

#[test]
fn what_waits_for_a_switch_ends_at_its_deadline_and_keeps_its_own_place() {
    let files = Files::new("places");
    let config = Config {
        switch_rate: 0.1,
        ..Config::default()
    };
    run(&mut Sim::new(6306, config), |rt| {
        let db = opened(&rt, FILE, &Log::new([APP]), &options(2));
        files.sent(&rt);
        ends_at_its_deadline(&rt, &db, &files.apply());
        clones_wait_for_themselves(&rt, &db, &files);
        db.close().expect("the database closes");
    });
}

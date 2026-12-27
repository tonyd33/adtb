//! Contract: `apply migrations` and a compaction hold back nothing that what they wait for can
//! need, and end within 8 seconds beside what does not end, naming it. A call held at the door
//! ends as whatever ends it says, and nothing left there keeps a switch from its moment.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb::batch::{self, Batch, BatchBuilder, Type};
use adtb::key::{Scalar, Value as Stored};
use adtb::runtime::{Clock, ThreadId, Threads};
use adtb::testing::{Reindex, Step};
use adtb::{
    CallOptions, CancelToken, Database, Determinism, Error, HostFns, Log, MetricsCallback,
    OpenOptions, RejectReason, TaskOptions, TxnOptions,
};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::api::query;
use adtb_simkit::open::{FILE, opened, options};
use adtb_testkit::Rng;
use adtb_testkit::common::sleep;
use adtb_testkit::process::{once, run};
use adtb_testkit::profile::{assert_reached, sweep};

use crate::switch_waits::{
    APP, Answered, COMPACT, Files, STAYS, Wait, answer, call, memory, ms, owner, prepare, rejected,
    settled, shut_down, sized, unlimited, waiting_text, within,
};

/// How soon after what they wait for ends a switch and the calls beside it end.
const SOON: Duration = Duration::from_millis(500);

/// A served write whose rows its client has yet to take keeps its memory once it has committed.
const RETURNS: &str = "transact\n  insert a { v: 5 }\n  return from x in a select x.v";

/// What a running call waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Holder {
    /// The query memory of a committed call whose client has yet to take its rows.
    Output,
    /// The vacuum lock of a vacuum in process.
    Vacuum,
    /// The vacuum lock of a vacuum a session asked for.
    Asked,
    /// The lock of the deployed bundles' writers.
    Bundles,
    /// A transaction that writes, which a safe snapshot waits for.
    Writer,
    /// The row a transaction wrote.
    Row,
}

const HOLDERS: [Holder; 6] = [
    Holder::Output,
    Holder::Vacuum,
    Holder::Asked,
    Holder::Bundles,
    Holder::Writer,
    Holder::Row,
];

impl Holder {
    /// Returns the text of a call in process, or `served`, that waits for it.
    fn waiter(self, served: bool) -> &'static str {
        match self {
            Holder::Output => "count(x for x in a)",
            Holder::Vacuum | Holder::Asked => waiting_text(Wait::Lock),
            Holder::Bundles if served => "create role served",
            Holder::Bundles => "create role made",
            Holder::Writer => waiting_text(Wait::SafeSnapshot),
            Holder::Row => waiting_text(Wait::Writer),
        }
    }

    /// Returns how the refusal names what stayed, a call where no transaction is open.
    fn named(self) -> &'static str {
        match self {
            Holder::Output | Holder::Bundles => "the call begun at 2026-",
            _ => "transactions ",
        }
    }

    /// Hold it on a thread of its own until `go` is set.
    fn hold(self, rt: &SimRuntime, db: &Database<SimRuntime>, go: &Arc<AtomicBool>) -> ThreadId {
        let (rt2, db, go) = (rt.clone(), db.clone(), go.clone());
        if self == Holder::Bundles {
            let (rt, go, at) = (rt.clone(), go.clone(), AtomicBool::new(false));
            db.testing().on_step(move |s| {
                if s == Step::Logged && !at.swap(true, Ordering::SeqCst) {
                    wait(&rt, &go);
                }
            });
        }
        rt.spawn("the holder", move || {
            let by = owner(&db);
            let cancelled = Err(rejected(RejectReason::Cancelled));
            match self {
                Holder::Output => {
                    let task = by.submit_text(RETURNS, &[], TaskOptions::default());
                    wait(&rt2, &go);
                    assert_eq!(Ok(()), answer(&rt2, task));
                }
                Holder::Vacuum => {
                    let token = CancelToken::new();
                    let opts = CallOptions {
                        cancel: Some(token.clone()),
                        ..CallOptions::default()
                    };
                    let on = rt2.clone();
                    let stop = rt2.spawn("the cancel", move || {
                        wait(&on, &go);
                        token.cancel();
                    });
                    let got = db.query_text("vacuum a", &[], &opts).map(drop);
                    assert_eq!(cancelled, got);
                    rt2.join(stop);
                }
                Holder::Asked => {
                    let task = by.submit_text("vacuum a", &[], TaskOptions::default());
                    let task = task.expect("it is admitted");
                    wait(&rt2, &go);
                    task.cancel();
                    assert_eq!(cancelled, answer(&rt2, Ok(task)));
                }
                Holder::Bundles => {
                    (db.role_authority().drop_role("gone")).expect("the role drops");
                }
                Holder::Writer | Holder::Row => {
                    let mut t = db.begin(&TxnOptions::default()).expect("a transaction");
                    within(&mut t, waiting_text(Wait::Writer)).expect("a write");
                    wait(&rt2, &go);
                    t.commit(None).expect("it commits");
                }
            }
        })
    }
}

fn wait(rt: &SimRuntime, go: &AtomicBool) {
    while !go.load(Ordering::SeqCst) {
        sleep(rt, ms(5));
    }
}

/// Run `f` on a thread of its own. Returns the thread, what `f` returned and when.
fn beside(
    rt: &SimRuntime,
    f: impl FnOnce() -> Result<(), Error> + Send + 'static,
) -> (ThreadId, Answered) {
    let out = Answered::default();
    let (rt2, got) = (rt.clone(), out.clone());
    let thread = rt.spawn("beside", move || {
        let done = f();
        *got.lock().unwrap() = Some((done, rt2.now()));
    });
    (thread, out)
}

/// Wait at most `d` for `of` to answer.
#[track_caller]
fn answered(rt: &SimRuntime, of: &Answered, d: Duration, what: &str) -> Result<(), Error> {
    let by = rt.now() + d;
    loop {
        let ended = of.lock().unwrap().clone();
        if let Some((got, _)) = ended {
            return got;
        }
        assert!(rt.now() < by, "{what} has not ended within {d:?}");
        sleep(rt, ms(5));
    }
}

fn refusal(got: Result<(), Error>) -> String {
    match got {
        Err(Error::Rejected {
            reason: RejectReason::Invalid { detail },
        }) => detail,
        other => panic!("{other:?} is no refusal of a switch"),
    }
}

/// Ask for a migration beside a call in process, and one of a session when drawn, that waits for
/// `holder`, freed before the migration's bound when `frees`, else once it has ended. Returns
/// whether a call of a session was drawn.
fn queued_behind(seed: u64, holder: Holder, frees: bool) -> bool {
    let files = Files::new(&format!("behind-{seed}"));
    let apply = files.apply();
    let config = Config {
        switch_rate: 0.05,
        ..Config::default()
    };
    run(&mut Sim::new(seed, config), |rt| {
        let mut rng = Rng::new(seed);
        let what = format!("seed {seed}, {holder:?}, freed {frees}");
        let db = opened(
            &rt,
            FILE,
            &Log::new([APP]),
            &sized(holder == Holder::Output),
        );
        prepare(&db, matches!(holder, Holder::Vacuum | Holder::Asked));
        db.role_authority().create_role("gone").expect("a role");
        let by = owner(&db);
        let go = Arc::new(AtomicBool::new(false));
        let holds = holder.hold(&rt, &db, &go);
        sleep(&rt, ms(20));
        let (own, text) = (db.clone(), holder.waiter(false));
        let (thread, queued) = beside(&rt, move || call(&own, text));
        let served = (rng.below(2) == 0).then(|| {
            let (rt2, text) = (rt.clone(), holder.waiter(true));
            beside(&rt, move || {
                answer(&rt2, by.submit_text(text, &[], TaskOptions::default()))
            })
        });
        sleep(&rt, ms(20));
        assert!(queued.lock().unwrap().is_none(), "{what}: the call waits");
        let own = db.clone();
        let (switch, applied) = beside(&rt, move || call(&own, &apply));
        if frees {
            sleep(&rt, ms(50 + rng.below(4000)));
            assert!(applied.lock().unwrap().is_none(), "{what}: it waits");
            go.store(true, Ordering::SeqCst);
            assert_eq!(Ok(()), answered(&rt, &applied, SOON, &what), "{what}");
        } else {
            let got = refusal(answered(&rt, &applied, STAYS + ms(100), &what));
            let named = got.starts_with(holder.named())
                && got.contains("the call")
                && got.contains(" begun at 2026-")
                && got.ends_with(" ran on; `apply migrations` applied nothing");
            assert!(named, "{what}: {got}");
            go.store(true, Ordering::SeqCst);
        }
        assert_eq!(Ok(()), answered(&rt, &queued, SOON, &what), "{what}");
        let both = served.is_some();
        if let Some((thread, served)) = served {
            let got = answered(&rt, &served, SOON, &what);
            assert!(
                got == Ok(()) || frees && got == Err(shut_down()),
                "{what}: {got:?}"
            );
            rt.join(thread);
        }
        [holds, thread, switch].into_iter().for_each(|t| rt.join(t));
        db.close().expect("the database closes");
        both
    })
}

#[test]
fn a_migration_ends_beside_a_call_queued_behind_each_thing_a_waiting_call_can_hold() {
    let mut met: BTreeMap<(Holder, bool), usize> = BTreeMap::new();
    let mut served = 0;
    for seed in sweep(6200..6212) {
        let n = seed as usize;
        let (holder, frees) = (HOLDERS[n % 6], (n / 6).is_multiple_of(2));
        served += usize::from(queued_behind(seed, holder, frees));
        *met.entry((holder, frees)).or_default() += 1;
    }
    for case in HOLDERS.iter().flat_map(|h| [(*h, true), (*h, false)]) {
        let n = met.get(&case).copied().unwrap_or(0);
        assert_reached(&format!("{case:?}"), n, 1);
    }
    assert_reached("a call of a session beside it", served, 3);
}

/// Contract: a compaction too is refused for a call that runs on and holds no transaction.
#[test]
fn a_compaction_is_refused_for_a_call_that_runs_on() {
    once(6230, |rt| {
        let (over, on) = (Arc::new(AtomicBool::new(false)), rt.clone());
        let until = over.clone();
        let callback = MetricsCallback::new(ms(1), move |_| wait(&on, &until));
        let options = OpenOptions {
            on_metrics: Some(callback),
            ..sized(true)
        };
        let db = opened(&rt, FILE, &Log::new([APP]), &options);
        prepare(&db, false);
        call(&db, COMPACT).expect("the job starts");
        let go = Arc::new(AtomicBool::new(false));
        let holds = Holder::Output.hold(&rt, &db, &go);
        sleep(&rt, ms(20));
        let own = db.clone();
        let (thread, queued) = beside(&rt, move || call(&own, "count(x for x in a)"));
        sleep(&rt, ms(500));
        over.store(true, Ordering::SeqCst);
        sleep(&rt, STAYS + ms(100));
        go.store(true, Ordering::SeqCst);
        assert_eq!(Ok(()), answered(&rt, &queued, SOON, "the call"));
        [holds, thread].into_iter().for_each(|t| rt.join(t));
        assert_eq!(
            Vec::<String>::new(),
            query(&db, "from j in sys::jobs select j.id")
        );
        let found = query(&db, "from f in sys::verify_findings select f").concat();
        let named = "no moment came with no call running: the call begun at 2026-";
        assert!(
            found.contains(named) && found.contains(" ran on; the database stays the old file"),
            "{found}"
        );
        db.close().expect("the database closes");
    });
}

/// Contract: a step refused and never tried again keeps no switch from its moment for long, nor
/// any later one.
#[test]
fn a_step_never_tried_again_holds_up_no_switch() {
    let files = Files::new("abandoned");
    let [apply, more] = [2, 3].map(|n| files.nth(n));
    once(6231, move |rt| {
        let db = opened(&rt, FILE, &Log::new([APP]), &options(2));
        unlimited(&db);
        let by = owner(&db);
        let stays = db.begin(&TxnOptions::default()).expect("a transaction");
        let own = db.clone();
        let (first, applied) = beside(&rt, move || call(&own, &apply));
        sleep(&rt, ms(50));
        let again = Ok::<Result<(), Duration>, Error>(Err(ms(5)));
        assert_eq!(again, by.step(None, || panic!("the door is shut")));
        stays.commit(None).expect("it commits");
        assert_eq!(Ok(()), answered(&rt, &applied, SOON, "the first"));
        rt.join(first);
        // The session's next request takes a place of its own.
        sleep(&rt, ms(1100));

        let stays = db.begin(&TxnOptions::default()).expect("a transaction");
        let own = (db.clone(), more.clone());
        let (second, applied) = beside(&rt, move || call(&own.0, &own.1));
        sleep(&rt, ms(50));
        assert_eq!(again, by.step(None, || ()));
        let own = db.clone();
        let (third, again) = beside(&rt, move || call(&own, &more));
        assert_eq!(
            Err(rejected(RejectReason::MigrationInProgress)),
            answered(&rt, &again, SOON, "another beside it")
        );
        stays.commit(None).expect("it commits");
        assert_eq!(Ok(()), answered(&rt, &applied, SOON, "the second"));
        let own = db.clone();
        let (fourth, later) = beside(&rt, move || call(&own, COMPACT));
        assert_eq!(Ok(()), answered(&rt, &later, SOON, "a compaction"));
        let by = rt.now() + ms(2000);
        while !query(&db, "from j in sys::jobs select j.id").is_empty() {
            assert!(rt.now() < by, "the place lapses");
            sleep(&rt, ms(5));
        }
        let found = query(&db, "from f in sys::verify_findings select f");
        assert_eq!(Vec::<String>::new(), found);
        [second, third, fourth].into_iter().for_each(|t| rt.join(t));
        db.close().expect("the database closes");
    });
}

/// What ends a call of a session held at the door.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ends {
    Terminate,
    Close,
    Drop,
}

/// Contract: a call at the door ends as its session is terminated, as the database closes and as
/// its client leaves, while the switch waits on.
#[test]
fn a_call_at_the_door_ends_with_its_session_its_database_and_its_client() {
    for (n, ends) in [Ends::Terminate, Ends::Close, Ends::Drop]
        .into_iter()
        .enumerate()
    {
        let files = Files::new(&format!("ends-{n}"));
        let apply = files.apply();
        once(6240 + n as u64, move |rt| {
            // The memory of three calls: a vacuum's, the terminate's and that of `whole`.
            let options = match ends {
                Ends::Terminate => memory(3),
                Ends::Close | Ends::Drop => memory(1),
            };
            let db = opened(&rt, FILE, &Log::new([APP]), &options);
            prepare(&db, ends == Ends::Terminate);
            let [by, other] = [(); 2].map(|()| owner(&db));
            let mut stays = db.begin(&TxnOptions::default()).expect("a transaction");
            let go = Arc::new(AtomicBool::new(false));
            let vacuum = (ends == Ends::Terminate).then(|| {
                let holds = Holder::Vacuum.hold(&rt, &db, &go);
                sleep(&rt, ms(5));
                // It runs before the door shuts, and waits for the vacuum lock first.
                let text = format!(
                    "{}\nterminate session sys::sessions.key({})",
                    waiting_text(Wait::Lock),
                    other.id()
                );
                let own = db.clone();
                (holds, beside(&rt, move || call(&own, &text)))
            });
            sleep(&rt, ms(5));
            let rows = "from x in a select x.v";
            let whole = by.submit_text(rows, &[], TaskOptions::default());
            let whole = whole.expect("it is admitted");
            sleep(&rt, ms(5));
            let held = other.submit_text(rows, &[], TaskOptions::default());
            let held = held.expect("it is admitted");
            sleep(&rt, ms(5));
            let own = db.clone();
            let (switch, applied) = beside(&rt, move || call(&own, &apply));
            sleep(&rt, ms(20));
            drop(whole);
            sleep(&rt, ms(20));
            // It gave its memory up at the door: another call runs in it.
            within(&mut stays, "count(x for x in a)").expect("the memory is free");
            assert_eq!(None, settled(&held), "{ends:?}: it is at the door");
            match ends {
                Ends::Terminate => {
                    let (holds, (thread, done)) = vacuum.expect("it was sent");
                    go.store(true, Ordering::SeqCst);
                    assert_eq!(Ok(()), answered(&rt, &done, SOON, "the terminate"));
                    [holds, thread].into_iter().for_each(|t| rt.join(t));
                    let want = rejected(RejectReason::Terminated);
                    assert_eq!(Some(Err(want)), settled(&held));
                }
                Ends::Close => {
                    db.clone().close().expect("the database closes");
                    assert_eq!(Some(Err(shut_down())), settled(&held));
                    let got = answered(&rt, &applied, SOON, "the switch");
                    let ended = [RejectReason::Closed, RejectReason::Cancelled];
                    assert!(ended.map(|r| Err(rejected(r))).contains(&got), "{got:?}");
                }
                Ends::Drop => {
                    drop(held);
                    sleep(&rt, ms(20));
                    let text = "from c in sys::calls select c.id";
                    let left = stays.query_text(text, &[], &adtb::TxnCallOptions::default());
                    let left = left.expect("the memory is free").pop().expect("a result");
                    assert_eq!(0, left.count(), "no call is left");
                }
            }
            if ends != Ends::Close {
                assert!(applied.lock().unwrap().is_none(), "the switch waits on");
                stays.commit(None).expect("it commits");
                assert_eq!(Ok(()), answered(&rt, &applied, SOON, "the switch"));
                db.close().expect("the database closes");
            }
            rt.join(switch);
        });
    }
}

const HOSTED: &str = "module app
add module app
add type Item = { id: Key a, v: I64 }
add relation a : Item key id generate sequence
define fn slow (t: Text) -> Text = host \"slow\" version \"1.0\" deterministic
";

/// Contract: a call a host function's body makes while a migration waits runs on, in process and
/// in a session, and the migration waits for the statement that runs the body.
#[test]
fn a_host_function_calls_in_while_the_door_is_shut() {
    for served in [false, true] {
        let files = Files::new(&format!("host-{served}"));
        let apply = files.apply();
        once(6250 + u64::from(served), move |rt| {
            let own: Arc<Mutex<Option<Database<SimRuntime>>>> = Arc::default();
            let called = Arc::new(Mutex::new(Vec::new()));
            let (on, handle, calls) = (rt.clone(), own.clone(), called.clone());
            let body = move |b: &Batch| -> Result<Batch, adtb::HostError> {
                let db = handle.lock().unwrap().clone().expect("the database");
                sleep(&on, ms(300));
                let at = on.now();
                let got = call(&db, "insert a { v: 1 }");
                let took = on.now().saturating_since(at);
                calls.lock().unwrap().push((got, took < SOON));
                let mut out =
                    BatchBuilder::new(batch::Schema::new(vec![Type::Scalar(Scalar::Text)]));
                for _ in 0..b.len() {
                    out.push_row(&[Stored::Text("x".into())])
                        .expect("a row fits");
                }
                Ok(out.finish())
            };
            let mut fns = HostFns::new();
            fns.register("slow", "1.0", Determinism::Deterministic, body);
            let options = OpenOptions {
                host_fns: fns,
                ..options(3)
            };
            let db = opened(&rt, FILE, &Log::new([HOSTED]), &options);
            *own.lock().unwrap() = Some(db.clone());
            let (rt2, on) = (rt.clone(), db.clone());
            let (thread, slow) = beside(&rt, move || {
                let text = "slow(\"y\")";
                if !served {
                    return call(&on, text);
                }
                let by = owner(&on);
                answer(&rt2, by.submit_text(text, &[], TaskOptions::default()))
            });
            sleep(&rt, ms(50));
            let on = db.clone();
            let (switch, applied) = beside(&rt, move || call(&on, &apply));
            sleep(&rt, ms(100));
            assert!(applied.lock().unwrap().is_none(), "it waits");
            assert_eq!(Ok(()), answered(&rt, &slow, ms(1000), "the statement"));
            assert_eq!(Ok(()), answered(&rt, &applied, SOON, "the migration"));
            assert_eq!(vec![(Ok(()), true)], *called.lock().unwrap());
            [thread, switch].into_iter().for_each(|t| rt.join(t));
            own.lock().unwrap().take();
            assert_eq!(vec!["1"], query(&db, "count(x for x in a)"));
            db.close().expect("the database closes");
        });
    }
}

/// Contract: a migration beside a reindex job that does not end is refused within its bound, and
/// the job goes on: here one that builds an index from its snapshot.
#[test]
fn a_migration_beside_a_reindex_is_refused_within_its_bound() {
    let files = Files::new("reindex");
    let apply = files.apply();
    once(6260, move |rt| {
        let db = opened(&rt, FILE, &Log::new([APP]), &options(3));
        prepare(&db, false);
        let go = Arc::new(AtomicBool::new(false));
        let (on, until) = (rt.clone(), go.clone());
        db.testing().on_step(move |s| {
            if s == Step::Reindex(Reindex::Build) {
                wait(&on, &until);
            }
        });
        call(&db, "reindex a").expect("the job starts");
        sleep(&rt, ms(50));
        let own = db.clone();
        let (switch, applied) = beside(&rt, move || call(&own, &apply));
        let got = refusal(answered(&rt, &applied, STAYS + ms(100), "the migration"));
        let want = "a compaction or reindex job runs; `apply migrations` applied nothing";
        assert_eq!(want, got);
        go.store(true, Ordering::SeqCst);
        let by = rt.now() + SOON;
        while !query(&db, "from j in sys::jobs select j.id").is_empty() {
            assert!(rt.now() < by, "the job ends");
            sleep(&rt, ms(5));
        }
        rt.join(switch);
        db.close().expect("the database closes");
    });
}

/// Contract: a migration does not wait for the statistics a background vacuum gathers at a
/// snapshot, and one given up for migrations that then apply nothing still comes, however often
/// another is asked for.
#[test]
fn statistics_give_way_to_a_migration_and_come_under_repeated_ones() {
    let files = Files::new("statistics");
    let apply = files.apply();
    once(6272, move |rt| {
        // A pool too small for the relations has the vacuum read them, which its budget paces.
        let options = OpenOptions {
            pool_bytes: Some(1),
            ..options(3)
        };
        let db = opened(&rt, FILE, &Log::new([APP]), &options);
        let slow = "set setting VacuumBudget = { io: 0.0002, cpu: 1.0 }";
        call(&db, slow).expect("a setting");
        let gathering = || {
            // A vacuum gathers last, once its scans, indexes and pages are done.
            let done = "from v in sys::vacuums, r in catalog::relations \
                        where key r == v.relation and v.phase == \"done\" select r.name";
            let by = rt.now() + ms(60_000);
            loop {
                if let Some(of) = query(&db, done).pop() {
                    return of;
                }
                assert!(rt.now() < by, "a vacuum gathers");
                sleep(&rt, ms(100));
            }
        };
        let of = gathering();
        let gathered = || {
            let text = format!(
                "from f in sys::field_values, r in catalog::relations \
                 where key r == f.relation and r.name == {of} select f.value"
            );
            !query(&db, &text).is_empty()
        };
        assert!(!gathered(), "none came before");
        let mut given_up = 0;
        let by = rt.now() + ms(20_000);
        while !gathered() {
            assert!(
                rt.now() < by,
                "{given_up} migrations keep the statistics away"
            );
            let opts = CallOptions {
                deadline: Some(rt.wall() + ms(3)),
                ..CallOptions::default()
            };
            let got = db.query_text(&apply, &[], &opts).map(drop);
            assert_eq!(Err(rejected(RejectReason::DeadlineExceeded)), got);
            given_up += 1;
            sleep(&rt, ms(20));
        }
        assert_reached("a migration beside a gather", given_up, 2);

        gathering();
        let own = db.clone();
        let (switch, applied) = beside(&rt, move || call(&own, &apply));
        assert_eq!(Ok(()), answered(&rt, &applied, SOON, "the migration"));
        rt.join(switch);
        db.close().expect("the database closes");
    });
}

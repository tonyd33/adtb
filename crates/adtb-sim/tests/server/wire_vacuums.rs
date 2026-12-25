//! The calls that wait for a vacuum of a server and for its replan: each is answered however the
//! thread that runs the vacuums ends, and a replan ends beside calls that hold the query memory.

use super::super::stop::is_storage;
use super::*;

/// The thread on which a fatal I/O failure stops the database.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Fails {
    /// The one that runs the vacuums, while the others asked for wait behind it.
    Vacuum,
    /// A worker, at a commit beside a vacuum that sleeps between its steps.
    Commit,
}

/// The name of the thread that runs the vacuums.
const SERVED_VACUUM: &str = "served vacuum";

/// Returns `db` opened again with `query_memory` and no background vacuum.
fn alone(
    rt: &SimRuntime,
    db: Database<SimRuntime>,
    query_memory: adtb::QueryMemory,
) -> Database<SimRuntime> {
    db.close().expect("it closes");
    let options = OpenOptions {
        query_memory,
        testing: adtb::testing::Knobs::without_background_vacuum(),
        ..open::options(WORKERS)
    };
    open::opened(rt, "wire.adt", &Log::new(LOG.iter().copied()), &options)
}

/// Returns `db` as [`stalled`] leaves it, but for [`Fails::Vacuum`] with the default budget and a
/// vacuum's first step held until `go`, which then writes every changed page.
fn stopping(
    rt: &SimRuntime,
    db: Database<SimRuntime>,
    fails: Fails,
    go: &Arc<AtomicBool>,
) -> Database<SimRuntime> {
    let db = stalled(rt, alone(rt, db, adtb::QueryMemory::default()));
    if fails == Fails::Vacuum {
        write(&db, "set setting VacuumBudget = { io: 0.2, cpu: 0.2 }");
        let (rt, go) = (rt.clone(), go.clone());
        let flushed = Mutex::new(Some(db.clone()));
        db.testing().on_step(move |s| {
            if matches!(s, Step::Vacuum(_)) {
                while !go.load(Ordering::Acquire) {
                    nap(&rt, Duration::from_millis(1));
                }
                let taken = flushed.lock().expect("unpoisoned").take();
                if let Some(db) = taken {
                    db.testing().flush();
                }
            }
        });
    }
    db
}

/// Hold a vacuum beside a call of each of [`BEHIND`], stop the database by a fatal I/O failure on
/// the thread `fails` names, and require each call answered `Fatal { Storage }`.
fn stopped(seed: u64, fails: Fails, reached: &Arc<Mutex<BTreeMap<(Fails, &'static str), usize>>>) {
    let (db, go) = (Arc::new(Mutex::new(None)), Arc::new(AtomicBool::new(false)));
    let (kept, held, reached) = (db.clone(), go.clone(), reached.clone());
    let prepare = move |rt: &SimRuntime, db: Database<SimRuntime>| {
        let db = stopping(rt, db, fails, &held);
        *kept.lock().expect("unpoisoned") = Some(db.clone());
        db
    };
    served_to(seed, 0, Ending::Stopped, prepare, move |rt, addr| {
        let db = db.lock().expect("unpoisoned").take().expect("prepared");
        let case = format!("seed {seed}, {fails:?}");
        let mut add = ready(rt, addr, bound()).0;
        let mut first = ready(rt, addr, None).0;
        let n = BEHIND.len();
        let mut calls: Vec<(Client, &'static str)> = (0..n)
            .map(|i| (ready(rt, addr, None).0, BEHIND[(seed as usize + i) % n]))
            .collect();
        sent(&mut first, BEHIND[0], None);
        nap(rt, Duration::from_millis(20));
        for (c, text) in &mut calls {
            sent(c, text, None);
        }
        nap(rt, Duration::from_millis(50));
        settled(rt, &db, &case);
        assert_eq!(
            n + 1,
            shown(&db, "from c in sys::calls select c.id"),
            "{case}: every call waits"
        );
        drop(db);
        let writes = Match::kinds([OpKind::Write, OpKind::Sync]);
        let fail = Action::Fail(IoError::Failed);
        match fails {
            Fails::Vacuum => {
                rt.plan(Plan::new().rule(writes.on_thread(SERVED_VACUUM), fail));
                go.store(true, Ordering::Release);
            }
            Fails::Commit => {
                rt.plan(Plan::new().rule(writes, fail));
                let body = call(3, &text_arg("x"), CREDIT, CallOptions::default());
                add.message(1, Kind::Call, &body);
                let last = last_within(&mut add, WAIT, &case);
                assert!(is_storage(&last), "{case}: the commit answers {last:?}");
            }
        }
        for (mut c, text) in calls.into_iter().chain([(first, BEHIND[0])]) {
            let last = last_within(&mut c, WAIT, &format!("{case}, {text:?}"));
            assert!(is_storage(&last), "{case}, {text:?}: {last:?}");
            *(reached.lock().expect("unpoisoned"))
                .entry((fails, text))
                .or_default() += 1;
            c.close();
        }
        add.close();
        Vec::new()
    });
}

#[test]
fn a_fatal_failure_on_any_thread_answers_every_call_that_waits_for_a_vacuum() {
    let reached = Arc::new(Mutex::new(BTreeMap::new()));
    for seed in profile::sweep(180..182) {
        for fails in [Fails::Vacuum, Fails::Commit] {
            stopped(seed, fails, &reached);
        }
    }
    let reached = reached.lock().expect("unpoisoned");
    for fails in [Fails::Vacuum, Fails::Commit] {
        for text in BEHIND {
            let n = reached.get(&(fails, text)).copied().unwrap_or(0);
            profile::assert_reached(&format!("{text:?} beside {fails:?}"), n, 2);
        }
    }
}

/// Commands that take a grant of the query memory and then the lock of the writers of the
/// deployed bundles.
const HOLDERS: [&str; 2] = [
    "set setting RetryLimit = { retries: 3 }",
    "set setting TransactionLimit = { limit: None }",
];

/// Run a served vacuum, whose statistics replan the bundle, beside in process calls of each of
/// [`HOLDERS`] at a budget of one call's memory, each begun while the vacuum runs, and require
/// each ended. Returns how many plans the replan superseded.
fn replanned(seed: u64) -> usize {
    let (db, go) = (Arc::new(Mutex::new(None)), Arc::new(AtomicBool::new(false)));
    let superseded = Arc::new(Mutex::new(0));
    let (kept, held, out) = (db.clone(), go.clone(), superseded.clone());
    let prepare = move |rt: &SimRuntime, db: Database<SimRuntime>| {
        let memory = Some(4 << 20);
        let memory = (adtb::QueryMemory::default().with_budget(memory)).with_per_query(memory);
        let db = alone(rt, unlimited(rt, db), memory);
        let (rt, go) = (rt.clone(), held);
        db.testing().on_step(move |s| {
            if matches!(s, Step::Vacuum(_)) {
                while !go.load(Ordering::Acquire) {
                    nap(&rt, Duration::from_millis(1));
                }
            }
        });
        *kept.lock().expect("unpoisoned") = Some(db.clone());
        db
    };
    served_to(seed, 20, Ending::Shutdown, prepare, move |rt, addr| {
        let db = db.lock().expect("unpoisoned").take().expect("prepared");
        let mut c = ready(rt, addr, None).0;
        sent(&mut c, BEHIND[0], None);
        nap(rt, Duration::from_millis(20));
        let ended: Vec<_> = (HOLDERS.iter())
            .map(|text| {
                let (db, done) = (db.clone(), Arc::new(AtomicBool::new(false)));
                let set = done.clone();
                let t = rt.spawn("holder", move || {
                    write(&db, text);
                    set.store(true, Ordering::Release);
                });
                (t, done)
            })
            .collect();
        nap(rt, Duration::from_millis(20));
        go.store(true, Ordering::Release);
        end_of(&last_within(&mut c, WAIT, &format!("seed {seed}")));
        let by = rt.now() + WAIT;
        for (t, done) in ended {
            while !done.load(Ordering::Acquire) {
                assert!(rt.now() < by, "seed {seed}: a command waits on");
                nap(rt, Duration::from_millis(1));
            }
            rt.join(t);
        }
        let old = "from p in catalog::plans where p.state != Current select p.id";
        *out.lock().expect("unpoisoned") = shown(&db, old);
        c.close();
        Vec::new()
    });
    let superseded = superseded.lock().expect("unpoisoned");
    *superseded
}

/// A replan and the calls that hold the whole query memory and wait to write the deployed bundles
/// all end.
#[test]
fn a_replan_ends_beside_calls_that_hold_the_query_memory() {
    let seeds = profile::sweep(200..204);
    let cases = (seeds.end - seeds.start) as usize;
    let replans = seeds.filter(|seed| replanned(*seed) > 0).count();
    profile::assert_reached("a replan that superseded a plan", replans, cases);
}

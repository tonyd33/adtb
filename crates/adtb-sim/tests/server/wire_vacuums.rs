//! The calls that wait for a vacuum of a server: each is answered however the thread that runs
//! the vacuums ends.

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
                if let Some(db) = flushed.lock().expect("unpoisoned").take() {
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

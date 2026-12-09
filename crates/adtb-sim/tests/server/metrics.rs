//! The metrics callback in process: what it reports, and that a callback still running holds no
//! commit back.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb::runtime::{Clock, Done, Io, Op, Runtime, Threads};
use adtb::{CtorMetrics, Database, Log, Metrics, MetricsCallback, OpenOptions};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::api::results;
use adtb_simkit::open::options;
use adtb_testkit::process::run;

const SHOP: &str = r"module shop
add module shop
add type Payment { id: Key payments }
  = Card { last4: Text }
  | Invoice { due: Text }
add relation payments : Payment key id generate sequence
";

/// Advance the simulated clock by `d`.
fn sleep(rt: &SimRuntime, d: Duration) {
    let mut io = rt.io();
    let ticket = io.submit(Op::Timer { at: rt.now() + d });
    loop {
        if let Some(c) = io.poll() {
            assert_eq!(ticket, c.ticket);
            assert_eq!(Ok(Done::Fired), c.result);
            return;
        }
        rt.park();
    }
}

/// The live rows of each constructor of `shop::payments`, by name.
type Live = Vec<(String, u64)>;

/// Returns the live rows `m` counts of each constructor of `shop::payments`, cards first.
fn payments(m: &Metrics) -> Live {
    let mut of: Live = (m.ctors().iter())
        .filter(|c| c.relation() == "shop::payments")
        .map(|c: &CtorMetrics| (c.ctor().to_owned(), c.live_rows()))
        .collect();
    of.sort();
    of
}

fn insert(db: &Database<SimRuntime>, text: &str) {
    results(db, text);
}

/// The callback reports the live rows each commit leaves, every interval, and a commit made
/// while a call of it has not returned completes before that call returns.
#[test]
fn the_callback_reports_each_interval_and_holds_no_commit_back() {
    let mut sim = Sim::new(733, Config::default());
    run(&mut sim, |rt| {
        let seen: Arc<Mutex<Vec<Live>>> = Arc::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let hold = Arc::new(AtomicBool::new(false));
        let inside = Arc::new(AtomicBool::new(false));
        let f = {
            let (rt, seen, calls) = (rt.clone(), seen.clone(), calls.clone());
            let (hold, inside) = (hold.clone(), inside.clone());
            move |m: &Metrics| {
                seen.lock().expect("unpoisoned").push(payments(m));
                calls.fetch_add(1, Ordering::AcqRel);
                inside.store(true, Ordering::Release);
                while hold.load(Ordering::Acquire) {
                    sleep(&rt, Duration::from_millis(10));
                }
                inside.store(false, Ordering::Release);
            }
        };
        let opts = OpenOptions {
            on_metrics: Some(MetricsCallback::new(Duration::from_secs(1), f)),
            ..options(2)
        };
        let db = Database::open_in(rt.clone(), "metrics.adt", &Log::new([SHOP]), &opts)
            .expect("the database opens");
        insert(&db, "insert payments.Card { last4: \"1234\" }");
        insert(&db, "insert payments.Invoice { due: \"May\" }");
        insert(&db, "insert payments.Invoice { due: \"June\" }");
        sleep(&rt, Duration::from_millis(1500));
        let two = vec![("Card".to_owned(), 1), ("Invoice".to_owned(), 2)];
        assert_eq!(Some(&two), seen.lock().expect("unpoisoned").last());
        assert_eq!(two, payments(&db.metrics()));

        hold.store(true, Ordering::Release);
        let before = calls.load(Ordering::Acquire);
        while calls.load(Ordering::Acquire) == before {
            sleep(&rt, Duration::from_millis(100));
        }
        assert!(inside.load(Ordering::Acquire), "the callback is running");
        insert(&db, "insert payments.Card { last4: \"5678\" }");
        assert!(
            inside.load(Ordering::Acquire),
            "the commit completed while the callback ran"
        );
        hold.store(false, Ordering::Release);
        sleep(&rt, Duration::from_millis(1500));
        let three = vec![("Card".to_owned(), 2), ("Invoice".to_owned(), 2)];
        assert_eq!(Some(&three), seen.lock().expect("unpoisoned").last());
        db.close().expect("the database closes");
        let after = calls.load(Ordering::Acquire);
        sleep(&rt, Duration::from_secs(3));
        assert_eq!(after, calls.load(Ordering::Acquire), "no call after close");
    });
}

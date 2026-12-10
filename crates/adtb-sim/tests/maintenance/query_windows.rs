//! Windows of query statistics across a crash: every window that closed before the crash is read
//! again after it, and only the window open at the crash is lost.

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::Duration;

use adtb::Database;
use adtb::Log;
use adtb::runtime::{Clock, Instant};
use adtb_sim::{Config, Outcome, Sim, SimRuntime};
use adtb_simkit::{api, open};
use adtb_testkit::{crash, process, seeds};

const LOG: &str = "module app\nadd module app\n";

const NAME: &str = "windows.adt";

/// The StatsWindow length of a new file.
const WINDOW: Duration = Duration::from_secs(60);

/// The most a window's write may take past its end before a crash, and the window still count
/// as closed before it.
const WRITE: Duration = Duration::from_secs(1);

/// Returns the start of each window of `sys::query_windows`, printed.
fn starts(db: &Database<SimRuntime>) -> BTreeSet<String> {
    api::query(db, "from w in sys::query_windows select w.start")
        .into_iter()
        .collect()
}

/// Returns the windows that ended by `at`, of a run whose first window opened between `from`
/// and `to`.
fn ended(at: Instant, (from, to): (Instant, Instant), slack: Duration) -> (u32, u32) {
    let whole = |since: Instant, by: Duration| {
        let ran = at.saturating_since(since).saturating_sub(by);
        u32::try_from(ran.as_micros() / WINDOW.as_micros()).expect("a run of few windows")
    };
    (whole(to, slack), whole(from, Duration::ZERO))
}

/// A process calls the database every 7s and reads `sys::query_windows`, until a crash at a
/// drawn time: for even seeds within 3ms after the 2nd to 4th window ends, as its write runs or
/// before the next read, for odd ones 1.5min to 5.5min in. After it, every window it read is read again, and the windows
/// read number at least those that ended a second before the crash and at most those that ended
/// by it: each window but the one open at the crash, and one whose write the crash met, is kept.
#[test]
fn a_crash_loses_at_most_the_window_open_at_it() {
    crash::silence_fatal_panics();
    let mut kept = 0;
    let mut read_before = 0;
    let mut unread = 0;
    let swept = seeds::sweep(0..8);
    let ran = usize::try_from(swept.end - swept.start).unwrap();
    for seed in swept {
        let mut sim = Sim::new(seed, Config::default());
        let seen = Mutex::new(BTreeSet::new());
        let times = Mutex::new(None);
        let draw = (seed + 1)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(29);
        let after = if seed % 2 == 0 {
            WINDOW * u32::try_from(2 + draw % 3).unwrap() + Duration::from_micros(draw % 3_000)
        } else {
            Duration::from_millis(90_000 + draw % 240_000)
        };
        let outcome = crash::run_process(
            &mut sim,
            Box::new(|rt| {
                let from = rt.now();
                let db = open::opened(&rt, NAME, &Log::new([LOG]), &open::options(2));
                let to = rt.now();
                rt.crash_after(after);
                *times.lock().unwrap() = Some((from, to, to + after));
                let mut io = adtb::runtime::Runtime::io(&rt);
                loop {
                    api::query(&db, "1");
                    seen.lock().unwrap().extend(starts(&db));
                    adtb_testkit::common::sleep(&rt, &mut io, Duration::from_secs(7));
                }
            }),
        );
        assert_eq!(Outcome::Crashed, outcome, "seed {seed}");
        let (from, to, at) = times.lock().unwrap().expect("the process opened");
        let after = process::run(&mut sim, |rt| {
            starts(&open::opened(
                &rt,
                NAME,
                &Log::new([LOG]),
                &open::options(2),
            ))
        });
        let seen = seen.into_inner().unwrap();
        assert!(
            seen.is_subset(&after),
            "seed {seed}: {seen:?} not in {after:?}"
        );
        let (least, most) = ended(at, (from, to), WRITE);
        let n = u32::try_from(after.len()).unwrap();
        assert!(
            least <= n && n <= most,
            "seed {seed}: {n} windows, not {least} to {most}"
        );
        kept += after.len();
        read_before += seen.len();
        unread += after.len() - seen.len();
    }
    seeds::assert_reached("a window kept across a crash", kept, ran);
    seeds::assert_reached("a window read before a crash", read_before, ran);
    seeds::assert_reached("a window closed and unread before a crash", unread, 1);
}

/// An offline compaction carries into the new file every window the database file holds.
#[test]
fn an_offline_compaction_carries_the_windows() {
    process::once(3, |rt| {
        let options = open::options(2);
        let db = open::opened(&rt, NAME, &Log::new([LOG]), &options);
        api::query(&db, "1");
        let mut io = adtb::runtime::Runtime::io(&rt);
        adtb_testkit::common::sleep(&rt, &mut io, WINDOW + WRITE);
        let before = starts(&db);
        db.close().unwrap();
        adtb::compact_in(rt.clone(), NAME, "c.adt", &options).unwrap();
        let db = open::opened(&rt, "c.adt", &Log::new([LOG]), &options);
        let after = starts(&db);
        assert_eq!(1, before.len(), "the first window closed");
        assert!(before.is_subset(&after), "{before:?} not in {after:?}");
    });
}

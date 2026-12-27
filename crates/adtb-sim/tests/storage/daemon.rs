//! The stops of a daemon: each returns only once the daemon's thread has ended, whichever stop
//! came first, but one the thread itself makes, which returns at once.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use adtb_sim::SimRuntime;
use adtb_store::daemon::{Daemon, Role};
use adtb_sys::os::{Backend, OsRuntime};
use adtb_sys::runtime::{Io, Op, Runtime};
use adtb_testkit::process::switching;
use adtb_testkit::profile::assert_reached;
use adtb_testkit::scratch::Scratch;

fn sleep<R: Runtime>(rt: &R, d: Duration) {
    let mut io = rt.io();
    io.submit(Op::Timer { at: rt.now() + d });
    while io.poll().is_none() {
        rt.park();
    }
}

/// What the daemon's thread holds until it ends.
struct Held(Arc<AtomicBool>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Stop a daemon from a thread for each of `after`, that long after its start in milliseconds,
/// and first from its own thread when `own`. Returns how many of those threads began to stop it
/// before its thread ended.
fn stop_from_each<R: Runtime>(rt: &R, own: bool, after: [u64; 3]) -> usize {
    let (ended, early) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let daemon = Daemon::new(rt.clone(), Role::Metrics);
    let (held, me, clock) = (Held(ended.clone()), daemon.clone(), rt.clone());
    daemon.start(move |run| {
        let _held = held;
        if own {
            me.stop();
        } else {
            run.rest();
        }
        sleep(&clock, Duration::from_millis(5));
    });
    let threads = after.map(|after| {
        let (clock, daemon) = (rt.clone(), daemon.clone());
        let (ended, early) = (ended.clone(), early.clone());
        rt.spawn("stop", move || {
            sleep(&clock, Duration::from_millis(after));
            early.fetch_add(usize::from(!ended.load(Ordering::SeqCst)), Ordering::SeqCst);
            daemon.stop();
            assert!(
                ended.load(Ordering::SeqCst),
                "own {own}, {after} of {after:?}"
            );
        })
    });
    threads.into_iter().for_each(|t| rt.join(t));
    assert!(!daemon.start(|_| panic!("a stopped daemon runs")));
    early.load(Ordering::SeqCst)
}

#[test]
fn each_stop_of_a_daemon_returns_once_its_thread_has_ended() {
    let together = AtomicUsize::new(0);
    for own in [false, true] {
        let after = [0, 0, 3];
        switching("stops", 0..10, &|rt: &SimRuntime| {
            let early = stop_from_each(rt, own, after);
            together.fetch_add(usize::from(early > 1), Ordering::SeqCst);
        });
        let dir = Scratch::new("daemon-stops", if own { "own" } else { "other" });
        let rt = OsRuntime::new(dir.path().to_path_buf(), Backend::Pool { threads: 1 });
        stop_from_each(&rt, own, after);
    }
    let together = together.load(Ordering::SeqCst);
    assert_reached("two stops of a thread that runs", together, 2);
}

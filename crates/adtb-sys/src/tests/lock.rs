use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use loom::sync::Arc;
use loom::sync::atomic::{AtomicU64, Ordering};
use loom::thread;

use super::Changes;
use crate::runtime::{LockWait, ThreadId, Threads};

/// A thread interface whose waits block, counting the waits that began.
struct Blocks(&'static AtomicUsize);

impl Threads for Blocks {
    fn spawn<F: FnOnce() + Send + 'static>(&self, _: &str, _: F) -> ThreadId {
        unreachable!()
    }
    fn current(&self) -> ThreadId {
        unreachable!()
    }
    fn park(&self) {
        unreachable!()
    }
    fn unpark(&self, _: ThreadId) {
        unreachable!()
    }
    fn yield_now(&self) {
        unreachable!()
    }
    fn lock_wait(&self) -> LockWait {
        self.0.fetch_add(1, Relaxed);
        LockWait::Block
    }
    fn join(&self, _: ThreadId) {
        unreachable!()
    }
}

/// Wait until the count of `state` is at least `wanted`. Returns the count.
fn reaches(wanted: u64, state: &(AtomicU64, Changes), waited: &'static AtomicUsize) -> u64 {
    (state.1).wait(&Blocks(waited), || {
        Some(state.0.load(Ordering::Acquire)).filter(|&n| n >= wanted)
    })
}

/// Explore `body`, given the count its waits add to, with at most `preemptions` of them where
/// given, and fail unless some execution waited. The model fails one that leaves a thread asleep.
fn model_waiting(
    waited: &'static AtomicUsize,
    preemptions: Option<usize>,
    body: fn(&'static AtomicUsize),
) {
    let mut model = loom::model::Builder::new();
    model.preemption_bound = preemptions;
    model.check(move || body(waited));
    assert!(waited.load(Relaxed) > 0, "no execution waited");
}

/// Start a thread that raises the count of `state` `times` times, announcing each.
fn raising(state: &Arc<(AtomicU64, Changes)>, times: usize) -> thread::JoinHandle<()> {
    let state = state.clone();
    thread::spawn(move || {
        for _ in 0..times {
            state.0.fetch_add(1, Ordering::Release);
            state.1.announce();
        }
    })
}

#[test]
fn a_wait_ends_after_the_last_of_two_changes() {
    static WAITED: AtomicUsize = AtomicUsize::new(0);
    model_waiting(&WAITED, None, |waited| {
        let state = Arc::new((AtomicU64::new(0), Changes::default()));
        let raises = raising(&state, 2);
        assert_eq!(2, reaches(2, &state, waited));
        raises.join().unwrap();
    });
}

#[test]
fn an_announcement_wakes_every_waiting_thread() {
    static WAITED: AtomicUsize = AtomicUsize::new(0);
    model_waiting(&WAITED, Some(2), |waited| {
        let state = Arc::new((AtomicU64::new(0), Changes::default()));
        let raises = raising(&state, 1);
        let other = state.clone();
        let waits = thread::spawn(move || reaches(1, &other, waited));
        assert_eq!(1, reaches(1, &state, waited));
        assert_eq!(1, waits.join().unwrap());
        raises.join().unwrap();
    });
}

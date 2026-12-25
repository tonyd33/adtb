//! Test the waits for a lock on the host's threads.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::thread;
use std::time::Duration;

use super::{Backend, OsRuntime, clock};
use crate::lock::{Lock, ParkLock, ReadGuard, RwLock};
use crate::runtime::{LockWait, ThreadId, Threads};

fn runtime() -> OsRuntime {
    OsRuntime::new(std::env::temp_dir(), Backend::Pool { threads: 1 })
}

/// The threads of the host runtime, telling when one finds a lock held, as it asks how to wait or
/// parks, and counting its yields.
struct Told {
    rt: OsRuntime,
    held: Sender<()>,
    yields: AtomicUsize,
}

impl Threads for Told {
    fn spawn<F: FnOnce() + Send + 'static>(&self, name: &str, body: F) -> ThreadId {
        self.rt.spawn(name, body)
    }
    fn current(&self) -> ThreadId {
        self.rt.current()
    }
    fn park(&self) {
        self.held.send(()).expect("the holder listens");
        self.rt.park();
    }
    fn unpark(&self, thread: ThreadId) {
        self.rt.unpark(thread);
    }
    fn yield_now(&self) {
        self.yields.fetch_add(1, Ordering::Relaxed);
        self.rt.yield_now();
    }
    fn lock_wait(&self) -> LockWait {
        self.held.send(()).expect("the holder listens");
        self.rt.lock_wait()
    }
    fn join(&self, thread: ThreadId) {
        self.rt.join(thread);
    }
}

/// Run `wait` on a thread that finds `guard`'s lock held, and `release` the guard `held` later.
/// Returns the processor time the waiting thread used and its yields.
fn waited<G>(
    (guard, release): (G, impl FnOnce(G)),
    held: Duration,
    wait: impl FnOnce(&Told) + Send,
) -> (Duration, usize) {
    let (tx, rx) = channel();
    let released = AtomicBool::new(false);
    thread::scope(|s| {
        let waiting = s.spawn(|| {
            let threads = Told {
                rt: runtime(),
                held: tx,
                yields: AtomicUsize::new(0),
            };
            let before = clock(libc::CLOCK_THREAD_CPUTIME_ID);
            wait(&threads);
            let used = clock(libc::CLOCK_THREAD_CPUTIME_ID) - before;
            assert!(released.load(Ordering::Acquire), "the wait ended early");
            (used, threads.yields.into_inner())
        });
        rx.recv().expect("the waiting thread finds the lock held");
        thread::sleep(held);
        released.store(true, Ordering::Release);
        release(guard);
        waiting.join().unwrap()
    })
}

#[test]
#[cfg_attr(miri, ignore = "Miri has no processor clock of a thread")]
fn a_thread_that_waits_for_a_held_lock_uses_no_processor() {
    const HELD: Duration = Duration::from_millis(100);
    let rt = runtime();
    let lock = Lock::new(());
    let rw = RwLock::new(());
    let parks = ParkLock::new(());
    let waits = [
        (
            "lock",
            waited((lock.lock(&rt), drop), HELD, |t| drop(lock.lock(t))),
        ),
        (
            "read",
            waited((rw.write(&rt), drop), HELD, |t| drop(rw.read(t))),
        ),
        (
            "write",
            waited((rw.read(&rt), drop), HELD, |t| drop(rw.write(t))),
        ),
        (
            "park",
            waited((parks.lock(&rt), drop), HELD, |t| drop(parks.lock(t))),
        ),
    ];
    for (what, (used, yields)) in waits {
        assert!(used < HELD / 10, "{what}: {used:?} of {HELD:?}");
        assert_eq!(0, yields, "{what}");
    }
}

/// Panic on a thread's stack that holds `guard`, poisoning its lock.
fn poison<G>(guard: G) {
    let panicked = catch_unwind(AssertUnwindSafe(|| {
        let _guard = guard;
        panic!("poison the lock");
    }));
    let payload = panicked.expect_err("the holder panics");
    assert_eq!(Some(&"poison the lock"), payload.downcast_ref::<&str>());
}

#[test]
#[cfg_attr(miri, ignore = "Miri has no processor clock of a thread")]
fn a_lock_whose_holder_panics_goes_to_the_thread_that_waits() {
    let rt = runtime();
    let lock = Lock::new(7);
    let rw = RwLock::new(8);
    waited((lock.lock(&rt), poison), Duration::ZERO, |t| {
        assert_eq!(7, *lock.lock(t));
    });
    waited((rw.write(&rt), poison), Duration::ZERO, |t| {
        assert_eq!(8, *rw.read(t));
    });
    waited((rw.write(&rt), poison), Duration::ZERO, |t| {
        assert_eq!(8, *rw.write(t));
    });
    let parks = ParkLock::new(9);
    waited((parks.lock(&rt), poison), Duration::ZERO, |t| {
        assert_eq!(9, *parks.lock(t));
    });
}

#[test]
#[cfg_attr(miri, ignore = "Miri has no processor clock of a thread")]
fn a_thread_reads_a_lock_it_holds_shared_while_a_writer_waits() {
    let rt = runtime();
    let rw = RwLock::new(9);
    let again = |first: ReadGuard<'_, i32>| {
        let second = rw.read(&rt);
        assert_eq!((9, 9), (*first, *second));
    };
    // A reader queued behind the writer needs the writer asleep.
    let asleep = Duration::from_millis(20);
    waited((rw.read(&rt), again), asleep, |t| *rw.write(t) = 10);
    assert_eq!(10, *rw.read(&rt));
}

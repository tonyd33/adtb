use std::collections::BTreeMap;
use std::sync::Mutex as HostMutex;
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

/// The model's threads by id, which one thread at a time reaches between its switches.
type Table = std::sync::Arc<HostMutex<BTreeMap<ThreadId, thread::Thread>>>;

/// The thread interface of model thread `me`, whose parks and unparks are the model's, counting
/// the parks.
struct Parks {
    me: ThreadId,
    table: Table,
    parked: &'static AtomicUsize,
}

impl Parks {
    /// Returns the interface of the calling thread, `n` its id in `table`.
    fn new(n: u64, table: &Table, parked: &'static AtomicUsize) -> Parks {
        let me = ThreadId::from_raw(n);
        table.lock().unwrap().insert(me, thread::current());
        Parks {
            me,
            table: table.clone(),
            parked,
        }
    }
}

impl Threads for Parks {
    fn spawn<F: FnOnce() + Send + 'static>(&self, _: &str, _: F) -> ThreadId {
        unreachable!()
    }
    fn current(&self) -> ThreadId {
        self.me
    }
    fn park(&self) {
        self.parked.fetch_add(1, Relaxed);
        thread::park();
    }
    fn unpark(&self, thread: ThreadId) {
        let thread = self.table.lock().unwrap()[&thread].clone();
        thread.unpark();
    }
    fn yield_now(&self) {
        unreachable!()
    }
    fn lock_wait(&self) -> LockWait {
        unreachable!()
    }
    fn join(&self, _: ThreadId) {
        unreachable!()
    }
}

/// Park until the count of `state` is at least `wanted`. Returns the count.
fn parks_to(wanted: u64, state: &(AtomicU64, Changes), threads: &Parks) -> u64 {
    (state.1).park(threads, || {
        Some(state.0.load(Ordering::Acquire)).filter(|&n| n >= wanted)
    })
}

/// Start thread `n`, which raises the count of `state` `times` times, announcing each.
fn raising_parked(
    (n, times): (u64, usize),
    state: &Arc<(AtomicU64, Changes)>,
    (table, parked): (&Table, &'static AtomicUsize),
) -> thread::JoinHandle<()> {
    let (state, table) = (state.clone(), table.clone());
    thread::spawn(move || {
        let threads = Parks::new(n, &table, parked);
        for _ in 0..times {
            state.0.fetch_add(1, Ordering::Release);
            state.1.announce(&threads);
        }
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
fn raising(
    state: &Arc<(AtomicU64, Changes)>,
    times: usize,
    waited: &'static AtomicUsize,
) -> thread::JoinHandle<()> {
    let state = state.clone();
    thread::spawn(move || {
        for _ in 0..times {
            state.0.fetch_add(1, Ordering::Release);
            state.1.announce(&Blocks(waited));
        }
    })
}

#[test]
fn a_wait_ends_after_the_last_of_two_changes() {
    static WAITED: AtomicUsize = AtomicUsize::new(0);
    model_waiting(&WAITED, None, |waited| {
        let state = Arc::new((AtomicU64::new(0), Changes::default()));
        let raises = raising(&state, 2, waited);
        assert_eq!(2, reaches(2, &state, waited));
        raises.join().unwrap();
    });
}

#[test]
fn an_announcement_wakes_every_waiting_thread() {
    static WAITED: AtomicUsize = AtomicUsize::new(0);
    model_waiting(&WAITED, Some(2), |waited| {
        let state = Arc::new((AtomicU64::new(0), Changes::default()));
        let raises = raising(&state, 1, waited);
        let other = state.clone();
        let waits = thread::spawn(move || reaches(1, &other, waited));
        assert_eq!(1, reaches(1, &state, waited));
        assert_eq!(1, waits.join().unwrap());
        raises.join().unwrap();
    });
}

#[test]
fn a_parked_wait_ends_after_the_last_of_two_changes() {
    static PARKED: AtomicUsize = AtomicUsize::new(0);
    model_waiting(&PARKED, None, |parked| {
        let state = Arc::new((AtomicU64::new(0), Changes::default()));
        let table = Table::default();
        let threads = Parks::new(0, &table, parked);
        let raises = raising_parked((1, 2), &state, (&table, parked));
        assert_eq!(2, parks_to(2, &state, &threads));
        raises.join().unwrap();
    });
}

#[test]
fn an_announcement_unparks_every_parked_thread() {
    static PARKED: AtomicUsize = AtomicUsize::new(0);
    model_waiting(&PARKED, Some(2), |parked| {
        let state = Arc::new((AtomicU64::new(0), Changes::default()));
        let table = Table::default();
        let threads = Parks::new(0, &table, parked);
        let raises = raising_parked((1, 1), &state, (&table, parked));
        let other = state.clone();
        let waits = thread::spawn(move || parks_to(1, &other, &Parks::new(2, &table, parked)));
        assert_eq!(1, parks_to(1, &state, &threads));
        assert_eq!(1, waits.join().unwrap());
        raises.join().unwrap();
    });
}

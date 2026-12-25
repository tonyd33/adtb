#![expect(
    clippy::disallowed_methods,
    reason = "permanent: tests the latch primitive itself"
)]
use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{
    AtomicBool,
    Ordering::{Relaxed, Release},
};

use loom::sync::Arc;
use loom::thread;

use super::{Exclusive, MAX_SHARED, PageMemory, PageState, STORED_FLIP, Shared, WAITERS, word};
use crate::runtime::{LockWait, ThreadId, Threads};

std::thread_local! {
    /// The threads of the execution that waited, each at its id. The model runs them all on one
    /// host thread.
    static WAITED: RefCell<Vec<thread::Thread>> = const { RefCell::new(Vec::new()) };
    /// Whether a thread parked since [`model_parking`] last cleared it.
    static PARKED: Cell<bool> = const { Cell::new(false) };
}

/// A thread interface whose parks and unparks are the model's.
struct Model;

impl Threads for Model {
    fn spawn<F: FnOnce() + Send + 'static>(&self, _: &str, _: F) -> ThreadId {
        unreachable!()
    }
    fn current(&self) -> ThreadId {
        let me = thread::current();
        let n = WAITED.with_borrow_mut(|waited| {
            let known = waited.iter().position(|t| t.id() == me.id());
            known.unwrap_or_else(|| {
                waited.push(me);
                waited.len() - 1
            })
        });
        ThreadId::from_raw(n as u64)
    }
    fn park(&self) {
        PARKED.set(true);
        thread::park();
    }
    fn unpark(&self, thread: ThreadId) {
        let thread = WAITED.with_borrow(|waited| waited[thread.get() as usize].clone());
        thread.unpark();
    }
    fn yield_now(&self) {
        thread::yield_now();
    }
    fn lock_wait(&self) -> LockWait {
        LockWait::Yield
    }
    fn join(&self, _: ThreadId) {
        unreachable!()
    }
}

const PID: u64 = 0;

/// Returns one resident page whose first two words hold `fill`, at version 1.
fn filled(fill: u8) -> Arc<PageMemory> {
    WAITED.with_borrow_mut(Vec::clear);
    let m = PageMemory::reserve(4096, 1, Model);
    m.lock_exclusive(PID, &Model).write(0, &[fill; 16]);
    Arc::new(m)
}

/// Returns word `w` of the page as a plain read through its bytes sees it.
fn plain(m: &PageMemory, w: usize) -> u64 {
    m.data.plain_read(PID as usize * (m.page_size / 8) + w)
}

/// Returns the first two words of the page as plain reads see them, as bytes.
fn plain_bytes(m: &PageMemory) -> [u8; 16] {
    let mut out = [0; 16];
    out[..8].copy_from_slice(&plain(m, 0).to_le_bytes());
    out[8..].copy_from_slice(&plain(m, 1).to_le_bytes());
    out
}

/// Returns the fill a validated copy at `version` must hold, given the fills of versions 1
/// and 2.
fn fill_at(version: u64, fills: [u8; 2]) -> u8 {
    match version {
        1 => fills[0],
        2 => fills[1],
        v => panic!("version {v} with one writer"),
    }
}

/// Explore `body` under the model, and fail unless some execution set the flag for `what`.
fn model_reaching(what: &str, body: impl Fn(&std::sync::Arc<AtomicBool>) + Send + Sync + 'static) {
    let reach = std::sync::Arc::new(AtomicBool::new(false));
    let reached = std::sync::Arc::clone(&reach);
    loom::model(move || body(&reached));
    assert!(reach.load(Relaxed), "no execution reached {what}");
}

#[test]
fn a_shared_latch_sees_no_writer_or_all_of_one() {
    model_reaching("a shared latch", |reach| {
        let m = filled(0);
        let w = Arc::clone(&m);
        let writer = thread::spawn(move || {
            let mut g = w.lock_exclusive(PID, &Model);
            g.write(0, &[1; 16]);
            g.write(0, &[2; 16]);
        });
        if let Some(s) = m.lock_shared(PID, &Model) {
            reach.store(true, Relaxed);
            let (state, version) = m.state(PID);
            assert_eq!(PageState::Shared(1), state);
            assert_eq!(
                [fill_at(version, [0, 2]); 16],
                plain_bytes(&m),
                "a shared latch at version {version} saw another version's bytes"
            );
            drop(s);
        }
        writer.join().unwrap();
        assert_eq!((PageState::Unlocked, 2), m.state(PID));
    });
}

/// Latch the page exclusive, check it holds the last writer's fill, and fill it with `fill`.
fn overwrite(m: &PageMemory, fill: u8, other: u8) {
    let mut g = m.lock_exclusive(PID, &Model);
    let version = g.version;
    assert_eq!(
        [fill_at(version, [0, other]); 16],
        plain_bytes(m),
        "an exclusive latch at version {version} missed the last writer's stores"
    );
    g.write(0, &[fill; 16]);
}

#[test]
fn two_exclusive_latches_take_turns() {
    loom::model(|| {
        let m = filled(0);
        let w = Arc::clone(&m);
        let writer = thread::spawn(move || overwrite(&w, 1, 2));
        overwrite(&m, 2, 1);
        writer.join().unwrap();
        assert_eq!((PageState::Unlocked, 3), m.state(PID));
        let last = plain_bytes(&m);
        assert!(
            last == [1; 16] || last == [2; 16],
            "two writers left {last:?}"
        );
    });
}

#[test]
fn an_optimistic_read_sees_a_version_change_or_its_versions_page() {
    model_reaching("a validated read", |reach| {
        let m = filled(0);
        let w = Arc::clone(&m);
        let writer = thread::spawn(move || {
            w.lock_exclusive(PID, &Model).write(0, &[1; 16]);
        });
        if let Some(r) = m.optimistic(PID) {
            let mut out = [9; 16];
            r.read(0, &mut out);
            if r.validate() {
                reach.store(true, Relaxed);
                assert_eq!(
                    [fill_at(r.version, [0, 1]); 16],
                    out,
                    "a validated read at version {} saw another version's bytes",
                    r.version
                );
            }
        }
        writer.join().unwrap();
    });
}

#[test]
fn an_optimistic_copy_sees_a_version_change_or_its_versions_page() {
    model_reaching("a validated copy", |reach| {
        let m = filled(7);
        let w = Arc::clone(&m);
        let writer = thread::spawn(move || {
            w.lock_exclusive(PID, &Model).write(0, &[1; 16]);
        });
        if let Some(r) = m.optimistic(PID) {
            let out: [u8; 16] = r.copied(0, 16, |copy| copy.try_into().unwrap());
            if r.validate() {
                reach.store(true, Relaxed);
                assert_eq!(
                    [fill_at(r.version, [7, 1]); 16],
                    out,
                    "a validated copy at version {} saw another version's bytes",
                    r.version
                );
            }
        }
        writer.join().unwrap();
    });
}

#[test]
fn a_second_optimistic_copy_sees_nothing_of_the_first() {
    model_reaching("a validated copy", |reach| {
        let m = filled(0);
        let w = Arc::clone(&m);
        let writer = thread::spawn(move || {
            w.lock_exclusive(PID, &Model).write(0, &[1; 16]);
        });
        for _ in 0..2 {
            let Some(r) = m.optimistic(PID) else {
                continue;
            };
            let out: [u8; 16] = r.copied(0, 16, |copy| copy.try_into().unwrap());
            if r.validate() {
                reach.store(true, Relaxed);
                assert_eq!(
                    [fill_at(r.version, [0, 1]); 16],
                    out,
                    "a validated copy at version {} saw another version's bytes",
                    r.version
                );
            }
        }
        writer.join().unwrap();
    });
}

#[test]
fn an_upgrade_finds_the_bytes_its_read_saw() {
    model_reaching("an upgrade", |reach| {
        let m = filled(0);
        let w = Arc::clone(&m);
        let writer = thread::spawn(move || {
            w.lock_exclusive(PID, &Model).write(0, &[1; 16]);
        });
        if let Some(r) = m.optimistic(PID) {
            let mut out = [9; 16];
            r.read(0, &mut out);
            let version = r.version;
            if let Some(mut g) = r.upgrade() {
                reach.store(true, Relaxed);
                assert_eq!(version, g.version);
                assert_eq!(
                    out,
                    plain_bytes(&m),
                    "an upgrade at version {version} found bytes its read did not see"
                );
                g.write(0, &[2; 16]);
            }
        }
        writer.join().unwrap();
    });
}

#[test]
fn an_upgrade_excludes_a_shared_latch() {
    let upgraded = std::sync::Arc::new(AtomicBool::new(false));
    let upgrade = std::sync::Arc::clone(&upgraded);
    model_reaching("a shared latch", move |shared| {
        let m = filled(0);
        let rd = Arc::clone(&m);
        let shared = std::sync::Arc::clone(shared);
        let reader = thread::spawn(move || {
            if let Some(s) = rd.lock_shared(PID, &Model) {
                shared.store(true, Relaxed);
                let version = rd.state(PID).1;
                assert_eq!(
                    [fill_at(version, [0, 2]); 16],
                    plain_bytes(&rd),
                    "a shared latch at version {version} saw another version's bytes"
                );
                drop(s);
            }
        });
        let r = m.optimistic(PID).expect("no writer latches the page");
        if let Some(mut g) = r.upgrade() {
            upgrade.store(true, Relaxed);
            g.write(0, &[2; 16]);
        }
        reader.join().unwrap();
    });
    assert!(upgraded.load(Relaxed), "no execution reached an upgrade");
}

#[test]
fn the_clock_never_refuses_an_upgrade() {
    loom::model(|| {
        let m = filled(0);
        let c = Arc::clone(&m);
        let clock = thread::spawn(move || {
            c.mark(PID);
        });
        let r = m.optimistic(PID).expect("no writer latches the page");
        assert!(r.upgrade().is_some(), "the clock's mark refused an upgrade");
        clock.join().unwrap();
    });
}

#[test]
fn share_hands_readers_the_page_it_wrote() {
    model_reaching("a validated read", |reach| {
        let m = filled(0);
        let rd = Arc::clone(&m);
        let reach = std::sync::Arc::clone(reach);
        let reader = thread::spawn(move || {
            if let Some(r) = rd.optimistic(PID) {
                let mut out = [9; 16];
                r.read(0, &mut out);
                if r.validate() {
                    reach.store(true, Relaxed);
                    assert_eq!(
                        [fill_at(r.version, [0, 1]); 16],
                        out,
                        "a validated read at version {} saw another version's bytes",
                        r.version
                    );
                }
            }
        });
        let mut g = m.lock_exclusive(PID, &Model);
        g.write(0, &[1; 16]);
        let s = g.share();
        assert_eq!([1; 16], plain_bytes(&m));
        drop(s);
        reader.join().unwrap();
        assert_eq!((PageState::Unlocked, 2), m.state(PID));
    });
}

#[test]
fn the_clock_never_evicts_a_latched_page() {
    model_reaching("a shared latch beside the clock", |reach| {
        let m = filled(7);
        assert!(!m.mark(PID));
        let c = Arc::clone(&m);
        let clock = thread::spawn(move || sweep(&c));
        if let Some(s) = m.lock_shared(PID, &Model) {
            reach.store(true, Relaxed);
            assert_eq!(
                [7; 16],
                plain_bytes(&m),
                "the clock evicted a page under a shared latch"
            );
            drop(s);
        }
        clock.join().unwrap();
        let (state, version) = m.state(PID);
        assert!(
            matches!(
                (state, version),
                (PageState::Unlocked | PageState::Marked, 1) | (PageState::Evicted, 2)
            ),
            "the clock and a shared latch left {state:?} at version {version}"
        );
    });
}

/// Evict the page if the clock passed over it once already and no one latches it.
fn sweep(m: &PageMemory) {
    if m.mark(PID)
        && let Some(g) = m.try_lock_exclusive(PID)
    {
        g.evict();
    }
}

#[test]
fn a_page_filled_after_eviction_keeps_its_fill() {
    model_reaching("a fill after eviction", |reach| {
        let m = filled(7);
        assert!(!m.mark(PID));
        let c = Arc::clone(&m);
        let clock = thread::spawn(move || sweep(&c));
        let mut g = m.lock_exclusive(PID, &Model);
        let refilled = !g.resident();
        if refilled {
            reach.store(true, Relaxed);
            g.write(0, &[8; 16]);
        }
        drop(g);
        clock.join().unwrap();
        let (state, version) = m.state(PID);
        let bytes = plain_bytes(&m);
        if refilled {
            assert!(
                bytes == [8; 16] && state != PageState::Evicted,
                "a fill after eviction was lost: {bytes:?} in {state:?} at version {version}"
            );
        } else {
            assert!(
                bytes == [7; 16] || state == PageState::Evicted,
                "the first fill was lost: {bytes:?} in {state:?} at version {version}"
            );
        }
    });
}

#[test]
fn an_optimistic_read_clearing_the_mark_races_the_clock() {
    model_reaching("a validated read beside the clock", |reach| {
        let m = filled(7);
        assert!(!m.mark(PID));
        let c = Arc::clone(&m);
        let clock = thread::spawn(move || sweep(&c));
        if let Some(r) = m.optimistic(PID) {
            let mut out = [9; 16];
            r.read(0, &mut out);
            if r.validate() {
                reach.store(true, Relaxed);
                assert_eq!(1, r.version);
                assert_eq!(
                    [7; 16], out,
                    "a validated read saw the clock evict the page"
                );
            }
        }
        clock.join().unwrap();
        let (state, version) = m.state(PID);
        assert!(
            matches!(
                (state, version),
                (PageState::Unlocked | PageState::Marked, 1) | (PageState::Evicted, 2)
            ),
            "the clock and an optimistic read left {state:?} at version {version}"
        );
    });
}

#[test]
fn the_clock_never_marks_over_an_exclusive_latch() {
    loom::model(|| {
        let m = filled(0);
        let c = Arc::clone(&m);
        let clock = thread::spawn(move || {
            c.mark(PID);
        });
        m.lock_exclusive(PID, &Model).write(0, &[3; 16]);
        clock.join().unwrap();
        let (state, version) = m.state(PID);
        assert!(
            matches!(state, PageState::Unlocked | PageState::Marked) && version == 2,
            "the clock and an exclusive latch left {state:?} at version {version}"
        );
        assert_eq!([3; 16], plain_bytes(&m));
    });
}

/// Explore `body` with at most two preemptions, and fail unless some execution parked a thread.
/// The model fails one that leaves a thread parked.
fn model_parking(body: impl Fn() + Send + Sync + 'static) {
    PARKED.set(false);
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(2);
    model.check(body);
    assert!(PARKED.get(), "no execution parked a thread");
}

/// Start a thread that runs `wait` on the page.
fn waiting(
    m: &Arc<PageMemory>,
    wait: impl FnOnce(&PageMemory) + Send + 'static,
) -> thread::JoinHandle<()> {
    let m = Arc::clone(m);
    thread::spawn(move || wait(&m))
}

/// Latch the page exclusive and add one to its first byte.
fn add_one(m: &PageMemory) {
    let mut g = m.lock_exclusive(PID, &Model);
    let n = plain(m, 0) as u8;
    g.write(0, &[n + 1]);
}

/// Each way an exclusive holder lets go of a page, the page resident before.
const EXCLUSIVE_ENDS: [fn(Exclusive<'_>); 4] = [
    |g| drop(g),
    |g| drop(g.share()),
    |g| g.evict(),
    |g| {
        let unwound = catch_unwind(AssertUnwindSafe(move || {
            let _held = g;
            resume_unwind(Box::new("the holder gave up"));
        }));
        let payload = unwound.expect_err("the holder unwinds");
        assert_eq!(Some(&"the holder gave up"), payload.downcast_ref::<&str>());
    },
];

#[test]
fn each_end_of_an_exclusive_latch_wakes_two_writers() {
    for end in EXCLUSIVE_ENDS {
        model_parking(move || {
            let m = filled(0);
            let held = m.lock_exclusive(PID, &Model);
            let writers = [waiting(&m, add_one), waiting(&m, add_one)];
            end(held);
            for w in writers {
                w.join().unwrap();
            }
            assert_eq!(2, plain(&m, 0));
        });
    }
}

#[test]
fn each_end_of_an_exclusive_latch_wakes_a_shared_waiter_and_an_optimistic_one() {
    for end in EXCLUSIVE_ENDS {
        model_parking(move || {
            let m = filled(0);
            let held = m.lock_exclusive(PID, &Model);
            let waiters = [
                waiting(&m, |m| drop(m.lock_shared(PID, &Model))),
                waiting(&m, |m| {
                    m.wait_while_exclusive(PID, &Model);
                }),
            ];
            end(held);
            for w in waiters {
                w.join().unwrap();
            }
        });
    }
}

/// Returns a filled page with `n` shared latches on it.
fn shared_by(n: u64) -> Arc<PageMemory> {
    let m = filled(0);
    let state = word(n, 1) ^ STORED_FLIP;
    m.slot(PID).store(state, Release);
    m
}

/// Let go of one shared latch of [`shared_by`].
fn end_shared(m: &PageMemory) {
    drop(Shared { mem: m, pid: PID });
}

#[test]
fn a_fall_of_a_full_count_wakes_a_shared_waiter() {
    model_parking(|| {
        let m = shared_by(MAX_SHARED);
        let reader = waiting(&m, |m| {
            let s = m.lock_shared(PID, &Model).expect("the page is resident");
            std::mem::forget(s);
        });
        end_shared(&m);
        reader.join().unwrap();
        assert_eq!((PageState::Shared(MAX_SHARED as u8), 1), m.state(PID));
    });
}

#[test]
fn the_last_shared_latch_wakes_a_writer_that_waited_through_other_releases() {
    model_parking(|| {
        let m = shared_by(2);
        let writer = waiting(&m, add_one);
        let reader = waiting(&m, end_shared);
        end_shared(&m);
        reader.join().unwrap();
        writer.join().unwrap();
        assert_eq!((PageState::Unlocked, 2), m.state(PID));
    });
}

#[test]
fn a_fall_of_a_full_count_leaves_a_writer_to_the_last_release() {
    model_parking(|| {
        let m = shared_by(MAX_SHARED);
        let writer = waiting(&m, add_one);
        let reader = waiting(&m, |m| drop(m.lock_shared(PID, &Model)));
        end_shared(&m);
        reader.join().unwrap();
        loop {
            let from = m.load(PID, Relaxed);
            let to = word(1, 1) | (from & WAITERS);
            if m.swap_state(PID, from, to) {
                break;
            }
        }
        end_shared(&m);
        writer.join().unwrap();
        assert_eq!((PageState::Unlocked, 2), m.state(PID));
    });
}

#[test]
fn a_waiter_for_another_page_of_its_list_costs_no_wake() {
    model_parking(|| {
        WAITED.with_borrow_mut(Vec::clear);
        let m = Arc::new(PageMemory::reserve(4096, 2, Model));
        let held = [0, 1].map(|pid| m.lock_exclusive(pid, &Model));
        let waits = [0, 1].map(|pid| waiting(&m, move |m| drop(m.lock_exclusive(pid, &Model))));
        for g in held {
            drop(g);
        }
        for w in waits {
            w.join().unwrap();
        }
    });
}

#[test]
fn a_waiters_bit_fails_no_optimistic_read() {
    model_parking(|| {
        let m = shared_by(1);
        let r = m.optimistic(PID).expect("a shared page is readable");
        let writer = waiting(&m, add_one);
        assert!(r.validate(), "a writer that waits failed a read");
        end_shared(&m);
        writer.join().unwrap();
        assert!(!r.validate());
    });
}

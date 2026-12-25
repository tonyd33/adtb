//! Wait for locks through a runtime's scheduler.

use std::ops::{Deref, DerefMut};
use std::sync::{
    Mutex as HostMutex, MutexGuard as HostGuard, PoisonError, RwLockReadGuard, RwLockWriteGuard,
    TryLockError, TryLockResult,
};

use crate::runtime::{LockWait, ThreadId, Threads};
use crate::sync::{AtomicUsize, Condvar, Mutex, MutexGuard, Ordering, fence};
use crate::worker;

pub use rank::{HeldRank, Rank, held_beside};

/// Ranks kept per thread, in debug builds and when `latch-checks` is on.
#[cfg(any(debug_assertions, feature = "latch-checks"))]
mod rank {
    use std::cell::RefCell;
    use std::marker::PhantomData;

    std::thread_local! {
        /// The ranks of the locks the calling thread holds.
        static HELD: RefCell<Vec<Rank>> = const { RefCell::new(Vec::new()) };
    }

    /// A lock's place in the order locks are taken in: a thread waits for a lock only while
    /// every lock it holds has a lower rank.
    #[derive(Clone, Copy, Debug)]
    pub struct Rank {
        level: u8,
        name: &'static str,
    }

    impl Rank {
        /// Returns the rank `level` of the lock `name` names in a panic.
        pub const fn new(level: u8, name: &'static str) -> Rank {
            Rank { level, name }
        }

        /// Returns whether the calling thread holds a lock of this rank.
        pub fn held_here(self) -> bool {
            HELD.try_with(|h| h.borrow().iter().any(|r| r.level == self.level))
                .unwrap_or(false)
        }

        /// Panic unless this rank is above every rank the calling thread holds.
        pub fn check(self) {
            let top = HELD
                .try_with(|h| h.borrow().iter().copied().max_by_key(|r| r.level))
                .ok()
                .flatten();
            if let Some(top) = top {
                assert!(
                    self.level > top.level,
                    "{} taken while holding {} breaks the lock order",
                    self.name,
                    top.name
                );
            }
        }

        /// Count a lock of this rank held by the calling thread until the returned mark drops.
        pub fn hold(self) -> HeldRank {
            HELD.try_with(|h| h.borrow_mut().push(self)).unwrap_or(());
            HeldRank {
                level: self.level,
                _thread: PhantomData,
            }
        }
    }

    /// Returns the name of a lock the calling thread holds whose rank is none of `allowed`.
    pub fn held_beside(allowed: &[Rank]) -> Option<&'static str> {
        HELD.try_with(|h| {
            (h.borrow().iter())
                .find(|r| allowed.iter().all(|a| a.level != r.level))
                .map(|r| r.name)
        })
        .ok()
        .flatten()
    }

    /// A lock of one rank the calling thread holds. Not `Send`: it is released on the thread
    /// that took it.
    #[derive(Debug)]
    pub struct HeldRank {
        level: u8,
        _thread: PhantomData<*const ()>,
    }

    impl Drop for HeldRank {
        fn drop(&mut self) {
            let level = self.level;
            HELD.try_with(|h| {
                let mut h = h.borrow_mut();
                if let Some(i) = h.iter().rposition(|r| r.level == level) {
                    h.remove(i);
                }
            })
            .unwrap_or(());
        }
    }
}

/// Ranks that hold nothing and check nothing, in release builds without `latch-checks`.
#[cfg(not(any(debug_assertions, feature = "latch-checks")))]
mod rank {
    use std::marker::PhantomData;

    /// A lock's place in the order locks are taken in, unchecked.
    #[derive(Clone, Copy, Debug)]
    pub struct Rank;

    impl Rank {
        pub const fn new(_level: u8, _name: &'static str) -> Rank {
            Rank
        }

        /// Returns `false`: no rank is kept.
        pub fn held_here(self) -> bool {
            false
        }

        pub fn check(self) {}

        pub fn hold(self) -> HeldRank {
            HeldRank(PhantomData)
        }
    }

    /// Returns `None`: no rank is kept.
    pub fn held_beside(_allowed: &[Rank]) -> Option<&'static str> {
        None
    }

    /// A lock of one rank the calling thread holds, unrecorded.
    #[derive(Debug)]
    pub struct HeldRank(PhantomData<*const ()>);
}

/// A [`Lock`] of one rank, its waits checked against the order of ranks in debug builds and
/// under `latch-checks`.
#[derive(Debug)]
pub struct Ranked<T> {
    lock: Lock<T>,
    rank: Rank,
}

/// A held lock's guard and what drops once it has released the lock.
#[derive(Debug)]
pub struct Guard<G, A> {
    guard: G,
    /// Declared after the guard, so dropped after it.
    _after: A,
}

impl<G: Deref, A> Deref for Guard<G, A> {
    type Target = G::Target;

    fn deref(&self) -> &G::Target {
        &self.guard
    }
}

impl<G: DerefMut, A> DerefMut for Guard<G, A> {
    fn deref_mut(&mut self) -> &mut G::Target {
        &mut self.guard
    }
}

/// The guard of a [`Ranked`] lock.
pub type RankedGuard<'a, T> = Guard<HostGuard<'a, T>, HeldRank>;

impl<T> Ranked<T> {
    pub const fn new(rank: Rank, value: T) -> Ranked<T> {
        Ranked {
            lock: Lock::new(value),
            rank,
        }
    }

    /// Returns the guard if no other thread holds the lock, without waiting or checking the
    /// order.
    pub fn try_lock(&self) -> Option<RankedGuard<'_, T>> {
        let guard = self.lock.try_lock()?;
        Some(Guard {
            guard,
            _after: self.rank.hold(),
        })
    }

    /// Wait for the lock as [`Lock::lock`] does. Panic first, in debug builds and under
    /// `latch-checks`, if the calling thread holds a lock not ranked below it.
    pub fn lock(&self, threads: &impl Threads) -> RankedGuard<'_, T> {
        self.rank.check();
        let guard = self.lock.lock(threads);
        Guard {
            guard,
            _after: self.rank.hold(),
        }
    }
}

/// The threads that wait for a condition other threads change and announce.
#[derive(Debug)]
pub struct Changes {
    waiting: AtomicUsize,
    /// The number of announcements made while a thread waited.
    announced: Mutex<u64>,
    wake: Condvar,
    /// The threads that wait in [`Changes::park`].
    parked: Mutex<Vec<ThreadId>>,
}

impl Default for Changes {
    fn default() -> Changes {
        Changes {
            waiting: AtomicUsize::new(0),
            announced: Mutex::new(0),
            wake: Condvar::new(),
            parked: Mutex::new(Vec::new()),
        }
    }
}

/// The calling thread's place among the parked threads of a [`Changes`], given up at the drop.
struct Parked<'a> {
    changes: &'a Changes,
    thread: ThreadId,
}

impl<'a> Parked<'a> {
    fn new(changes: &'a Changes, thread: ThreadId) -> Parked<'a> {
        changes.parked().push(thread);
        changes.join();
        Parked { changes, thread }
    }
}

impl Drop for Parked<'_> {
    fn drop(&mut self) {
        self.changes.waiting.fetch_sub(1, Ordering::Relaxed);
        let mut parked = self.changes.parked();
        if let Some(i) = parked.iter().position(|&t| t == self.thread) {
            parked.remove(i);
        }
    }
}

impl Changes {
    /// Return what `look` returns once it returns something, looking again after each
    /// announcement, or after each yield where [`Threads::lock_wait`] says so.
    ///
    /// Preconditions: a thread that makes `look` succeed calls [`Changes::announce`] afterwards.
    pub fn wait<T>(&self, threads: &impl Threads, mut look: impl FnMut() -> Option<T>) -> T {
        if let Some(found) = look() {
            return found;
        }
        match threads.lock_wait() {
            LockWait::Yield => loop {
                threads.yield_waiting();
                if let Some(found) = look() {
                    return found;
                }
            },
            LockWait::Block => self.sleep(look),
        }
    }

    /// Return what `look` returns once it returns something, the calling thread parked through
    /// `threads` between looks. A scheduler's worker hands on the completions on its queue before
    /// each park, and one that arrives while it is parked unparks it.
    ///
    /// Preconditions: a thread that makes `look` succeed calls [`Changes::announce`] afterwards.
    pub fn park<T>(&self, threads: &impl Threads, mut look: impl FnMut() -> Option<T>) -> T {
        if let Some(found) = look() {
            return found;
        }
        let _place = Parked::new(self, threads.current());
        loop {
            if let Some(found) = look() {
                return found;
            }
            worker::hand_on();
            threads.park();
        }
    }

    /// Count the calling thread as waiting.
    fn join(&self) {
        self.waiting.fetch_add(1, Ordering::Relaxed);
        // Pairs with the fence of an announcement: it counts this thread, or this thread's look
        // sees the change it announces.
        fence(Ordering::SeqCst);
    }

    fn sleep<T>(&self, mut look: impl FnMut() -> Option<T>) -> T {
        self.join();
        loop {
            let seen = *self.announced();
            if let Some(found) = look() {
                self.waiting.fetch_sub(1, Ordering::Relaxed);
                return found;
            }
            let mut announced = self.announced();
            while *announced == seen {
                announced = (self.wake.wait(announced)).unwrap_or_else(PoisonError::into_inner);
            }
        }
    }

    /// Have each waiting thread look again.
    ///
    /// Preconditions: the change is made already.
    pub fn announce(&self, threads: &impl Threads) {
        if self.wake_blocked() {
            // A simulated unpark may switch threads, so none runs under the host lock.
            let parked = self.parked().clone();
            for thread in parked {
                threads.unpark(thread);
            }
        }
    }

    /// Have each thread in [`Changes::wait`], and none in [`Changes::park`], look again. Returns
    /// whether any thread waits in either.
    ///
    /// Preconditions: the change is made already.
    fn wake_blocked(&self) -> bool {
        fence(Ordering::SeqCst);
        let waited = self.waiting.load(Ordering::Relaxed) > 0;
        if waited {
            *self.announced() += 1;
            self.wake.notify_all();
        }
        waited
    }

    fn parked(&self) -> MutexGuard<'_, Vec<ThreadId>> {
        self.parked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn announced(&self) -> MutexGuard<'_, u64> {
        self.announced
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Returns the guard a try took, a poisoned lock's included.
fn taken<G>(tried: TryLockResult<G>) -> Option<G> {
    match tried {
        Ok(g) => Some(g),
        Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// A mutex whose waiters wait as [`Threads::lock_wait`] says, so a scheduler that switches
/// threads only at its own calls can run the holder.
///
/// A holder may block in the runtime, as on I/O, but must not park waiting for a thread that
/// needs the lock.
#[derive(Debug, Default)]
pub struct Lock<T>(HostMutex<T>);

impl<T> Lock<T> {
    pub const fn new(value: T) -> Lock<T> {
        Lock(HostMutex::new(value))
    }

    /// Returns the guard if no other thread holds the lock, without waiting.
    pub fn try_lock(&self) -> Option<HostGuard<'_, T>> {
        taken(self.0.try_lock())
    }

    pub fn lock(&self, threads: &impl Threads) -> HostGuard<'_, T> {
        loop {
            if let Some(g) = self.try_lock() {
                return g;
            }
            match threads.lock_wait() {
                LockWait::Block => return self.0.lock().unwrap_or_else(PoisonError::into_inner),
                LockWait::Yield => threads.yield_waiting(),
            }
        }
    }
}

/// A mutex whose waiters wait as [`Changes::park`] does, for one held across I/O.
///
/// The holder rules of [`Lock`] hold.
#[derive(Debug, Default)]
pub struct ParkLock<T> {
    lock: Lock<T>,
    released: Changes,
}

/// Has each thread parked for a lock look again when it drops.
#[derive(Debug)]
pub struct Unpark<'a, R: Threads> {
    released: &'a Changes,
    threads: &'a R,
}

impl<R: Threads> Drop for Unpark<'_, R> {
    fn drop(&mut self) {
        self.released.announce(self.threads);
    }
}

/// The guard of a [`ParkLock`]. Its drop calls into the runtime.
pub type ParkGuard<'a, T, R> = Guard<HostGuard<'a, T>, Unpark<'a, R>>;

impl<T> ParkLock<T> {
    pub fn new(value: T) -> ParkLock<T> {
        ParkLock {
            lock: Lock::new(value),
            released: Changes::default(),
        }
    }

    pub fn lock<'a, R: Threads>(&'a self, threads: &'a R) -> ParkGuard<'a, T, R> {
        self.released.park(threads, || self.try_lock(threads))
    }

    /// Wait for the lock as [`ParkLock::lock`] does, or until `done` holds. Returns `None` once
    /// it holds.
    ///
    /// Preconditions: a thread that makes `done` hold holds the lock meanwhile.
    pub fn lock_unless<'a, R: Threads>(
        &'a self,
        threads: &'a R,
        done: impl Fn() -> bool,
    ) -> Option<ParkGuard<'a, T, R>> {
        self.released.park(threads, || {
            if done() {
                return Some(None);
            }
            self.try_lock(threads).map(Some)
        })
    }

    fn try_lock<'a, R: Threads>(&'a self, threads: &'a R) -> Option<ParkGuard<'a, T, R>> {
        Some(Guard {
            guard: self.lock.try_lock()?,
            _after: Unpark {
                released: &self.released,
                threads,
            },
        })
    }
}

/// A readers-writer lock whose waiters wait as [`Lock`]'s do.
///
/// A reader waits only while a writer holds the lock, never for a writer that waits, so a thread
/// may read a lock it already holds shared.
#[derive(Debug, Default)]
pub struct RwLock<T> {
    lock: std::sync::RwLock<T>,
    released: Changes,
}

/// Announces the release of a lock when it drops.
#[derive(Debug)]
pub struct Release<'a>(&'a Changes);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0.wake_blocked();
    }
}

/// The guard of an [`RwLock`] held shared.
pub type ReadGuard<'a, T> = Guard<RwLockReadGuard<'a, T>, Release<'a>>;

/// The guard of an [`RwLock`] held alone.
pub type WriteGuard<'a, T> = Guard<RwLockWriteGuard<'a, T>, Release<'a>>;

impl<T> RwLock<T> {
    pub fn new(value: T) -> RwLock<T> {
        RwLock {
            lock: std::sync::RwLock::new(value),
            released: Changes::default(),
        }
    }

    /// Returns the guard if no reader or writer holds the lock, without waiting.
    pub fn try_write(&self) -> Option<WriteGuard<'_, T>> {
        Some(Guard {
            guard: taken(self.lock.try_write())?,
            _after: Release(&self.released),
        })
    }

    /// Returns the guard if no writer holds the lock, without waiting.
    pub fn try_read(&self) -> Option<ReadGuard<'_, T>> {
        Some(Guard {
            guard: taken(self.lock.try_read())?,
            _after: Release(&self.released),
        })
    }

    /// Wait while a writer holds the lock, then share it with other readers.
    pub fn read(&self, threads: &impl Threads) -> ReadGuard<'_, T> {
        self.released.wait(threads, || self.try_read())
    }

    /// Wait until no reader or writer holds the lock, then hold it alone.
    pub fn write(&self, threads: &impl Threads) -> WriteGuard<'_, T> {
        self.released.wait(threads, || self.try_write())
    }
}

#[cfg(all(test, adtb_loom))]
#[path = "tests/lock.rs"]
mod loom_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const LOW: Rank = Rank::new(1, "the low lock");
    const HIGH: Rank = Rank::new(2, "the high lock");

    fn panic_of(f: impl FnOnce()) -> Option<String> {
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        ran.err().and_then(|p| p.downcast_ref::<String>().cloned())
    }

    #[test]
    fn a_wait_below_a_held_rank_panics_naming_both_locks() {
        let _high = HIGH.hold();
        assert_eq!(
            Some("the low lock taken while holding the high lock breaks the lock order".into()),
            panic_of(|| LOW.check())
        );
    }

    #[test]
    fn a_second_lock_of_a_held_rank_panics() {
        let _low = LOW.hold();
        assert_eq!(
            Some("the low lock taken while holding the low lock breaks the lock order".into()),
            panic_of(|| LOW.check())
        );
    }

    #[test]
    fn ranks_released_out_of_order_free_their_own_place() {
        let low = LOW.hold();
        HIGH.check();
        let high = HIGH.hold();
        drop(low);
        assert!(!LOW.held_here());
        assert!(HIGH.held_here());
        drop(high);
        LOW.check();
        assert!(!HIGH.held_here());
    }

    #[test]
    fn a_try_lock_below_a_held_rank_takes_it_unchecked_and_counts_it() {
        let high = Ranked::new(HIGH, ());
        let low = Ranked::new(LOW, ());
        let _high = high.try_lock().expect("no one holds it");
        let held = low.try_lock().expect("no one holds it");
        assert!(LOW.held_here());
        drop(held);
        assert!(!LOW.held_here());
    }

    #[test]
    fn try_read_shares_with_readers_misses_a_writer_and_survives_poison() {
        let lock = RwLock::new(7);
        {
            let first = lock.try_read().expect("no writer holds it");
            let second = lock.try_read().expect("readers share it");
            assert_eq!(14, *first + *second);
        }
        {
            let writer = lock.lock.write().expect("no one poisoned it");
            assert!(lock.try_read().is_none());
            drop(writer);
        }
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _writer = lock.lock.write().expect("no one poisoned it");
            panic!("poison the lock");
        }));
        let payload = panicked.expect_err("the writer panics");
        assert_eq!(Some(&"poison the lock"), payload.downcast_ref::<&str>());
        assert_eq!(7, *lock.try_read().expect("poison leaves it readable"));
    }
}

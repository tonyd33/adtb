//! The ranks of the engine's ordered locks, lowest first. A thread waits for one of these locks
//! only while every one it holds is ranked below it.

use adtb_sys::lock::Rank;

macro_rules! ranks {
    ($($(#[$doc:meta])* $name:ident, $variant:ident = $level:literal, $text:literal;)*) => {
        $($(#[$doc])* pub const $name: Rank = Rank::new($level, $text);)*

        /// Each ranked lock of the engine, one variant a rank.
        #[cfg(any(test, feature = "testing"))]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum RankedLock {
            $($variant,)*
        }

        #[cfg(any(test, feature = "testing"))]
        impl RankedLock {
            /// Every ranked lock, lowest rank first.
            pub const ALL: &[RankedLock] = &[$(RankedLock::$variant,)*];

            pub fn rank(self) -> Rank {
                match self {
                    $(RankedLock::$variant => $name,)*
                }
            }

            /// Returns the name a broken lock order's panic gives the lock.
            pub fn name(self) -> &'static str {
                match self {
                    $(RankedLock::$variant => $text,)*
                }
            }
        }
    };
}

ranks! {
    VACUUM, Vacuum = 1, "the vacuum lock";
    BUNDLE_WRITER, BundleWriter = 2, "the bundle writer lock";
    /// The hold on what registered calls run, held across a commit of their plans.
    CALLS_HELD, CallsHeld = 3, "the hold on what registered calls run";
    /// The latch of one index's inserts; a thread holds at most one.
    INDEX_LATCH, IndexLatch = 4, "an index latch";
    SERIALIZER, Serializer = 5, "the serializer lock";
    READERS, Readers = 6, "the readers lock";
    WAITS, Waits = 7, "the waits lock";
    DEAD, Dead = 8, "the dead counts lock";
    SEQUENCES, Sequences = 9, "the sequences lock";
    TASK_QUEUE, TaskQueue = 10, "the task queue lock";
    CALLS, Calls = 11, "the calls lock";
    /// The lock of the transactions' running ids, snapshots and holds.
    STATE, State = 12, "the transaction state lock";
    /// The lock of a scheduler's connections, taken under the task queue and calls locks.
    CONN_TABLE, ConnTable = 13, "the connection table lock";
    /// The lock of one worker's socket op queue and the connection that submitted each op.
    WORKER_QUEUE, WorkerQueue = 14, "a worker's queue lock";
    /// Taken wherever a worker hands on completions, so under any other lock.
    IDLE, Idle = 15, "the idle workers lock";
}

/// Panic, in debug builds and under `latch-checks`, if the calling thread holds a page latch or
/// an index latch as it does `what`.
pub fn unlatched(what: std::fmt::Arguments<'_>) {
    let latched = adtb_sys::pages::latched_by_this_thread();
    assert!(
        latched == 0,
        "{what} while this thread latches {latched} pages"
    );
    assert!(!INDEX_LATCH.held_here(), "{what} under an index latch");
}

/// Returns the message of the panic `f` ends in.
#[cfg(any(test, feature = "testing"))]
pub fn order_broken(f: impl FnOnce()) -> String {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(()) => panic!("the wait returned"),
        Err(payload) => crate::panic_text(&*payload).expect("the panic has a message"),
    }
}

/// Returns the panic of a wait for `taken` while holding `holding`.
#[cfg(any(test, feature = "testing"))]
pub fn broken(taken: &str, holding: &str) -> String {
    format!("{taken} taken while holding {holding} breaks the lock order")
}

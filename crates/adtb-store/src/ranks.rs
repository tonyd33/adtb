//! The order the engine's locks are taken in, first to last. A thread waits for one of these
//! locks only while every one it holds is listed before it. A lock built without a rank is a leaf.
//!
//! The order is that of one engine's code. While the thread runs the embedder's code, what it
//! holds is set aside, and a call that code makes orders its locks anew.

use adtb_sys::lock::{Place, Rank};

macro_rules! ranks {
    ($($place:ident {$($(#[$doc:meta])* $name:ident, $variant:ident, $text:literal;)*})*) => {
        $($($(#[$doc])* pub const $name: Rank =
            Rank::new(Place::$place, RankedLock::$variant as u16, $text);)*)*

        /// Each ranked lock of the engine, one variant a rank.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum RankedLock {
            $($($variant,)*)*
        }

        #[cfg(any(test, feature = "testing"))]
        impl RankedLock {
            /// Every ranked lock, lowest rank first.
            pub const ALL: &[RankedLock] = &[$($(RankedLock::$variant,)*)*];

            pub fn rank(self) -> Rank {
                match self {
                    $($(RankedLock::$variant => $name,)*)*
                }
            }

            pub fn place(self) -> Place {
                match self {
                    $($(RankedLock::$variant => Place::$place,)*)*
                }
            }

            /// Returns the name a broken lock order's panic gives the lock.
            pub fn name(self) -> &'static str {
                match self {
                    $($(RankedLock::$variant => $text,)*)*
                }
            }
        }
    };
}

ranks! {
    AboveLatches {
        /// Held across a whole close of an engine.
        CLOSING, Closing, "the close lock";
        /// Held shared by each call and exclusively as a close or a compaction's switch shuts
        /// the engine.
        OPEN, Open, "the open gate";
        /// The close lock of an engine opened under another's open gate: a compaction's, restore's
        /// or proof's copy, or the file opened again to replace the other.
        COPY_CLOSING, CopyClosing, "the new file's close lock";
        /// The open gate of such an engine.
        COPY_OPEN, CopyOpen, "the new file's open gate";
        /// How one handle of a session comes to the engine, held as a step of it tries to enter.
        ENTRANCE, Entrance, "a session's entrance lock";
        /// Held across a seal of the ledger, a commit.
        SEALING, Sealing, "the ledger's seal lock";
        /// Whether the ledger's findings stand, held as they are written.
        SEAL_FAILED, SealFailed, "the ledger's failure lock";
        VACUUM, Vacuum, "the vacuum lock";
        BUNDLE_WRITER, BundleWriter, "the bundle writer lock";
        /// The hold on what registered calls run, held across a commit of their plans.
        CALLS_HELD, CallsHeld, "the hold on what registered calls run";
        /// The latch of one index's inserts; a thread holds at most one.
        INDEX_LATCH, IndexLatch, "an index latch";
        /// Held across a commit of the windows closed.
        WINDOWS, Windows, "the query windows lock";
        /// Taken around each change of the rows of marks, before the findings.
        MARKING, Marking, "the marking lock";
        /// Held across a commit of the kept rows of the findings.
        FINDINGS, Findings, "the findings lock";
        /// Held shared across a commit and exclusively as a gather takes its snapshot.
        STATS_GATE, StatsGate, "the statistics gate";
        /// The rows an online compaction keeps, held as it reads the running transactions.
        COMPACTING, Compacting, "the compaction's changes lock";
        /// The table of one build of a query, held as the first to need it reads its input.
        BUILD, Build, "a build's lock";
        /// What a run of a query has emitted, held as more is merged in and spills.
        EMITTED, Emitted, "a run's emitted rows lock";
        /// What a run of a query puts off, held as more is added and spills.
        DEFERRED, Deferred, "a run's deferred rows lock";
        SERIALIZER, Serializer, "the serializer lock";
        READERS, Readers, "the readers lock";
        /// Who holds the vacuum lock, held as the holder's gate starts among the waits.
        VACUUM_HOLDER, VacuumHolder, "the vacuum holder lock";
        WAITS, Waits, "the waits lock";
        /// The settings of the background workers, held as the workers start.
        MAINTENANCE, Maintenance, "the maintenance control lock";
        DEAD, Dead, "the dead counts lock";
        SEQUENCES, Sequences, "the sequences lock";
        TASK_QUEUE, TaskQueue, "the task queue lock";
        CALLS, Calls, "the calls lock";
        /// The lock of the transactions' running ids, snapshots and holds, held as the commit
        /// log reserves and truncates its pages.
        STATE, State, "the transaction state lock";
        /// Held as a marker of the past is kept, a change of its tree.
        MARKED, Marked, "the marker lock";
        /// The calls of each query, held as their durations are read.
        TALLIES, Tallies, "the query tallies lock";
        /// The slot of the scheduler, the closer of query windows or the sampler of waits, held as
        /// it starts. A thread holds at most one.
        SLOT, Slot, "a slot of started threads";
        /// When the reaper looks next, held as it is woken.
        REAPER, Reaper, "the reaper's control lock";
        /// Held across a pass of the archive over the log.
        ARCHIVE_PASS, ArchivePass, "the archive pass lock";
    }
    AmongLatches {
        /// Read under a heap page's latch, and held as a commit log page is latched.
        COMMIT_LOG, CommitLog, "the commit log lock";
        /// Held as the commit log writes the aborts it names.
        UNRESOLVED, Unresolved, "the unresolved aborts lock";
        /// Held across a recycle of the log and its checkpoint. No thread waits for it under a page
        /// latch, but one may under the commit log lock, as it reads the log for unresolved ids.
        RECYCLING, Recycling, "the recycle lock";
        /// Taken under a data page's latch, and held as a bitmap page is latched.
        ALLOCATION, Allocation, "the allocation lock";
    }
    BelowLatches {
        /// Held across a force of the data file, before and after which the dirty page table is
        /// read.
        FORCING, Forcing, "the force lock";
        /// The log's segments, held by the group commit leader as it writes a batch and
        /// the header copy that says one in a new segment is forced.
        SEGMENTS, Segments, "the segments lock";
        /// Held across the write of a header copy.
        HEADER, Header, "the header lock";
        LOG, Log, "the log lock";
        /// The dirty page table and the evidence, taken under the log lock only by an append.
        META, Meta, "the meta lock";
    }
    AboveLeaves {
        /// The lock of a scheduler's connections, taken under the task queue and calls locks.
        CONN_TABLE, ConnTable, "the connection table lock";
        /// The lock of one worker's socket op queue and the connection that submitted each op.
        WORKER_QUEUE, WorkerQueue, "a worker's queue lock";
        /// Taken wherever a worker hands on completions.
        IDLE, Idle, "the idle workers lock";
    }
}

/// The locks a thread may hold as it runs a host function's body. What waits for one of them
/// refuses a call the body makes on that thread.
pub const UNDER_A_BODY: &[Rank] = &[OPEN, COPY_OPEN, VACUUM];

/// Panic, in debug builds, if the calling thread holds a page latch or an index latch as it does
/// `what`.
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

/// Returns the panic of a wait for the lock `taken` names while holding what `holding` names.
#[cfg(any(test, feature = "testing"))]
pub fn broken(taken: &str, holding: &str) -> String {
    format!("{taken} taken while holding {holding} breaks the lock order")
}

#[cfg(test)]
mod tests {
    use adtb_sim::{Config, Outcome, Sim};
    use adtb_sys::lock::{Place, Rank};
    use adtb_sys::pages::PageMemory;
    use adtb_testkit::profile::assert_reached;

    use super::{RankedLock, broken, order_broken};

    /// Returns the panic of `f`, `None` when it returns.
    fn refusal<T>(f: impl FnOnce() -> T) -> Option<String> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            Ok(_) => None,
            Err(payload) => Some(crate::panic_text(&*payload).expect("the panic has a message")),
        }
    }

    /// Each ranked lock panics when waited for under one at or after it in the table, and
    /// under no other; a leaf stands after those below latches and before those above leaves.
    #[test]
    fn every_ranked_lock_is_waited_for_only_under_those_before_it() {
        let mut refused = 0;
        for (j, held) in RankedLock::ALL.iter().enumerate() {
            let _held = held.rank().hold();
            for (i, wanted) in RankedLock::ALL.iter().enumerate() {
                let want = (i <= j).then(|| broken(wanted.name(), held.name()));
                refused += usize::from(want.is_some());
                assert_eq!(want, refusal(|| wanted.rank().check()));
            }
            assert_eq!(
                held.place() == Place::AboveLeaves,
                refusal(|| Rank::leaf().check()).is_some(),
                "a leaf under {held:?}"
            );
        }
        assert_reached("a refused pair", refused, 1);
    }

    /// Under a page latch each lock before the latches panics when waited for and no other
    /// does; a page latch panics when waited for under each lock after them and under a leaf.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "until page memory has another way to hold a latch without a pager"
    )]
    fn every_ranked_lock_nests_with_page_latches_as_its_place_says() {
        let outcome = Sim::new(1, Config::default()).run(|rt| {
            let pages = PageMemory::reserve(4096, 2, rt.clone());
            let latch = pages.lock_exclusive(0, &rt);
            for wanted in RankedLock::ALL {
                let want = (wanted.place() == Place::AboveLatches)
                    .then(|| broken(wanted.name(), "a page latch"));
                assert_eq!(want, refusal(|| wanted.rank().check()));
            }
            Rank::leaf().check();
            drop(latch);
            for held in RankedLock::ALL {
                let _held = held.rank().hold();
                let among = matches!(held.place(), Place::AboveLatches | Place::AmongLatches);
                let want = (!among).then(|| broken("a page latch", held.name()));
                assert_eq!(want, refusal(|| drop(pages.lock_exclusive(1, &rt))));
            }
            let leaf = Rank::leaf();
            let _held = leaf.hold();
            assert_eq!(
                broken("a page latch", &leaf.to_string()),
                order_broken(|| drop(pages.lock_exclusive(1, &rt)))
            );
        });
        assert_eq!(Outcome::Finished, outcome);
    }
}

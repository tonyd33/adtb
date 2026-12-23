//! What a thread that runs the scheduler's work may wait for.
//!
//! A worker waits for the device and for durability, and hands on the completions on its queue
//! meanwhile. Work that must wait for a transaction, a lock holder or time suspends instead: a
//! wait that parks its thread takes an [`OwnThread`], which no worker can take but by naming a
//! [`HeldWait`].

use std::cell::{Cell, RefCell};
use std::marker::PhantomData;

thread_local! {
    static WORKER: Cell<bool> = const { Cell::new(false) };
    /// The calling worker's hand-on of the completions on its queue.
    static HAND_ON: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
}

/// Make the calling thread a worker for the rest of its life, whose [`hand_on`] runs `on`.
///
/// Preconditions: `on` runs no work of the scheduler, neither blocks nor yields when the queue
/// holds no completion, and waits only for locks a thread may take under every other lock.
pub fn begin(on: Box<dyn Fn()>) {
    WORKER.with(|w| w.set(true));
    HAND_ON.with(|h| *h.borrow_mut() = Some(on));
}

/// Hand each completion on the calling worker's queue to the connection that submitted it, and
/// wake an idle worker to run each connection that became ready. Runs no connection and no call
/// on the calling stack. Does nothing off a worker.
pub fn hand_on() {
    HAND_ON
        .try_with(|h| {
            if let Some(f) = &*h.borrow() {
                f();
            }
        })
        .unwrap_or(());
}

/// Set whether the calling thread counts as a worker. Returns whether it did.
pub(crate) fn mark(worker: bool) -> bool {
    WORKER.with(|w| w.replace(worker))
}

/// The waits that may still hold a worker, each until its work suspends instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldWait {
    /// A command or item after the first command of a text, for whatever it waits for.
    LaterCommand,
    /// The sleep between the steps of a paced vacuum.
    VacuumPace,
    /// The memory grant of a statement a command runs beside the call's own grant.
    InnerGrant,
    /// The memory grant of an audit row or another row the engine writes for no call's grant.
    AuditGrant,
    /// A compaction or `apply migrations` switching the engine.
    SwitchGate,
    /// The end of another write of the deployed bundles.
    BundleWriter,
    /// The vacuum lock of a `verify` of a database quarantined whole.
    DamagedVerify,
    /// Any wait on a database an open, a restore or a proof holds alone: no other call can hold
    /// what it waits for.
    PrivateDatabase,
}

/// Leave to park the calling thread until another thread or the clock lets it go on.
#[derive(Clone, Copy, Debug)]
pub struct OwnThread(PhantomData<*const ()>);

impl OwnThread {
    /// Returns the leave of a thread that runs its own work: the program's, a job's or a daemon's.
    ///
    /// Panic on a scheduler's worker, but for the program's code it runs.
    #[track_caller]
    pub fn current() -> OwnThread {
        assert!(
            !WORKER.with(Cell::get),
            "work on a scheduler's worker suspends at a wait and never parks the worker"
        );
        OwnThread(PhantomData)
    }

    /// Returns the leave of `wait`, which may hold a worker.
    pub fn held_by(_wait: HeldWait) -> OwnThread {
        OwnThread(PhantomData)
    }
}

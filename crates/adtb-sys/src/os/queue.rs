use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, Thread};

use crate::runtime::{AlignedBuf, Completion, Done, IoError, Ticket};

/// The completions of one I/O queue, waiting to be polled.
#[derive(Debug, Default)]
pub(crate) struct Ring(Mutex<VecDeque<Completion>>);

impl Ring {
    pub(crate) fn pop(&self) -> Option<Completion> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }
}

/// The name of one I/O queue, unique within the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct QueueId(u64);

impl QueueId {
    pub(crate) fn fresh() -> QueueId {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        QueueId(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// The name of one submitted op within the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub(crate) queue: QueueId,
    pub(crate) ticket: Ticket,
}

/// Where one submitted op completes: its queue, its ticket and the thread to unpark.
#[derive(Debug)]
pub(crate) struct Waiter {
    ring: Arc<Ring>,
    queue: QueueId,
    ticket: Ticket,
    thread: Thread,
}

impl Waiter {
    /// Returns where an op submitted on the calling thread under `ticket` completes, waking that
    /// thread.
    pub(crate) fn new(ring: Arc<Ring>, queue: QueueId, ticket: Ticket) -> Waiter {
        Waiter {
            ring,
            queue,
            ticket,
            thread: thread::current(),
        }
    }

    /// Returns the key of the op `ticket` of this waiter's queue.
    pub(crate) fn sibling(&self, ticket: Ticket) -> Key {
        Key {
            queue: self.queue,
            ticket,
        }
    }

    pub(crate) fn key(&self) -> Key {
        Key {
            queue: self.queue,
            ticket: self.ticket,
        }
    }

    pub(crate) fn complete(self, buf: Option<AlignedBuf>, result: Result<Done, IoError>) {
        let completion = Completion {
            ticket: self.ticket,
            buf,
            result,
        };
        self.ring
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(completion);
        self.thread.unpark();
    }
}

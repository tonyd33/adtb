//! Connections the scheduler's workers run in steps over socket ops, each worker submitting on a
//! queue of its own.

use std::collections::{BTreeMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::Weak;

use adtb_sys::fatal::contain;
use adtb_sys::lock::Ranked;
use adtb_sys::pages;

use super::sched::Inner;
use crate::ranks;
use crate::runtime::{Completion, FatalIo, Instant, Io, Op, Runtime, ThreadId, Ticket};

/// Work the scheduler runs in steps on its workers, ahead of calls and outside admission: one
/// step per wake, however many wakes came before it ran.
pub trait Connection<R: Runtime>: Send + 'static {
    /// Take the completions `cx` holds and submit through it the ops the connection waits on.
    /// Returns whether the connection has ended.
    ///
    /// Postconditions: it waits on no op on the worker. On `true`, no op it submitted is in
    /// flight and none has completed unseen.
    fn step(&mut self, cx: &mut Cx<'_, R>) -> bool;

    /// End a connection whose step raised the fatal I/O failure `failure`: its later steps enter
    /// the engine no more and end it, closing its socket once no op it submitted is in flight.
    ///
    /// Preconditions: the step that raised `failure` had taken every completion it was handed.
    fn fatal(&mut self, failure: FatalIo);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ConnId(u64);

/// An op a connection submitted, unique among its ops in flight. A ticket alone names an op only
/// on the worker queue it went on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Submitted {
    worker: usize,
    ticket: Ticket,
}

/// One step of a connection on the worker that runs it.
pub struct Cx<'a, R: Runtime> {
    rt: &'a R,
    worker: usize,
    links: &'a Links<R>,
    id: ConnId,
    done: Vec<(Submitted, Completion)>,
    closing: bool,
}

impl<R: Runtime> Cx<'_, R> {
    pub fn now(&self) -> Instant {
        self.rt.now()
    }

    /// Returns whether the scheduler is shutting down. A connection that sees it ends as at its
    /// server's shutdown.
    pub fn closing(&self) -> bool {
        self.closing
    }

    /// Returns the completions of the connection's ops that arrived since its last step, taking
    /// them.
    pub fn completions(&mut self) -> Vec<(Submitted, Completion)> {
        std::mem::take(&mut self.done)
    }

    /// Submit `op` on the queue of the worker running the step. Its completion wakes the
    /// connection and reaches it in a later step, which may run on another worker.
    pub fn submit(&mut self, op: Op) -> Submitted {
        self.links.submits(self.rt, self.id);
        let mut q = self.links.queues[self.worker].lock(self.rt);
        let ticket = q.io.submit(op);
        q.routes.insert(ticket, self.id);
        drop(q);
        Submitted {
            worker: self.worker,
            ticket,
        }
    }
}

impl<R: Runtime> std::fmt::Debug for Cx<'_, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cx")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// A worker's queue and the connection that submitted each op in flight on it.
pub(super) struct Queue<R: Runtime> {
    io: R::Io,
    routes: BTreeMap<Ticket, ConnId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Idle,
    Ready,
    Running { woken: bool },
}

struct Slot<R: Runtime> {
    state: State,
    /// `None` while it runs.
    conn: Option<Box<dyn Connection<R>>>,
    inbox: Vec<(Submitted, Completion)>,
    /// The ops it submitted whose completions have not reached its inbox.
    in_flight: usize,
}

struct Table<R: Runtime> {
    slots: BTreeMap<ConnId, Slot<R>>,
    ready: VecDeque<ConnId>,
    next: ConnId,
    closed: bool,
    /// The thread waiting for every connection to end.
    waiter: Option<ThreadId>,
}

/// The connections of a scheduler and its workers' queues.
pub(super) struct Links<R: Runtime> {
    queues: Vec<Ranked<Queue<R>>>,
    table: Ranked<Table<R>>,
}

/// A connection to run, taken from the table.
pub(super) struct Taken<R: Runtime> {
    id: ConnId,
    conn: Box<dyn Connection<R>>,
    done: Vec<(Submitted, Completion)>,
    closing: bool,
}

impl<R: Runtime> Links<R> {
    pub(super) fn new(rt: &R, workers: usize) -> Links<R> {
        Links {
            queues: (0..workers)
                .map(|_| {
                    let queue = Queue {
                        io: rt.io(),
                        routes: BTreeMap::new(),
                    };
                    Ranked::new(ranks::WORKER_QUEUE, queue)
                })
                .collect(),
            table: Ranked::new(
                ranks::CONN_TABLE,
                Table {
                    slots: BTreeMap::new(),
                    ready: VecDeque::new(),
                    next: ConnId::default(),
                    closed: false,
                    waiter: None,
                },
            ),
        }
    }

    /// Add `conn`, ready to take its first step. Returns it back once the scheduler has shut down.
    pub(super) fn attach(
        &self,
        rt: &R,
        conn: Box<dyn Connection<R>>,
    ) -> Result<ConnId, Box<dyn Connection<R>>> {
        let mut t = self.table.lock(rt);
        if t.closed {
            return Err(conn);
        }
        let id = t.next;
        t.next = ConnId(id.0 + 1);
        t.slots.insert(
            id,
            Slot {
                state: State::Ready,
                conn: Some(conn),
                inbox: Vec::new(),
                in_flight: 0,
            },
        );
        t.ready.push_back(id);
        Ok(id)
    }

    /// Refuse every later connection and wake each attached one.
    pub(super) fn close(&self, rt: &R) {
        let mut t = self.table.lock(rt);
        t.closed = true;
        let ids: Vec<ConnId> = t.slots.keys().copied().collect();
        for id in ids {
            t.wake(id);
        }
    }

    /// Make connection `id` ready unless it is ready already. Returns whether it became ready.
    pub(super) fn wake(&self, rt: &R, id: ConnId) -> bool {
        self.table.lock(rt).wake(id)
    }

    /// Returns whether worker `i`'s queue holds a completion, without waiting for its lock or
    /// yielding.
    pub(super) fn pending(&self, i: usize) -> bool {
        self.queues[i].try_lock().is_some_and(|q| q.io.ready())
    }

    /// Hand each completion on worker `i`'s queue to the connection that submitted it, waking
    /// it. Returns whether one became ready.
    ///
    /// Panic on a completion no connection submitted.
    pub(super) fn reap(&self, rt: &R, i: usize) -> bool {
        let mut done = Vec::new();
        {
            let mut q = self.queues[i].lock(rt);
            while let Some(c) = q.io.poll() {
                let id = q.routes.remove(&c.ticket).unwrap_or_else(|| {
                    panic!(
                        "worker {i} polled {:?}, which no connection submitted",
                        c.ticket
                    )
                });
                let op = Submitted {
                    worker: i,
                    ticket: c.ticket,
                };
                done.push((id, op, c));
            }
        }
        if done.is_empty() {
            return false;
        }
        let mut t = self.table.lock(rt);
        let mut ready = false;
        for (id, op, c) in done {
            let slot = t
                .slots
                .get_mut(&id)
                .expect("a connection with an op in flight has a slot");
            slot.in_flight -= 1;
            slot.inbox.push((op, c));
            ready |= t.wake(id);
        }
        ready
    }

    /// Count an op connection `id`, whose step runs, is about to submit, before its completion can
    /// arrive.
    fn submits(&self, rt: &R, id: ConnId) {
        let mut t = self.table.lock(rt);
        let slot = t.slots.get_mut(&id);
        slot.expect("a running connection has a slot").in_flight += 1;
    }

    /// Returns whether a connection is ready.
    pub(super) fn has_ready(&self, rt: &R) -> bool {
        !self.table.lock(rt).ready.is_empty()
    }

    /// Returns the first ready connection, marked running.
    pub(super) fn take(&self, rt: &R) -> Option<Taken<R>> {
        let mut t = self.table.lock(rt);
        let id = t.ready.pop_front()?;
        let slot = t.slots.get_mut(&id).expect("a ready connection has a slot");
        slot.state = State::Running { woken: false };
        let taken = Taken {
            id,
            conn: slot
                .conn
                .take()
                .expect("a ready connection is held by its slot"),
            done: std::mem::take(&mut slot.inbox),
            closing: t.closed,
        };
        Some(taken)
    }

    /// Wait until no connection is attached.
    ///
    /// Preconditions: the table is closed, and the calling thread is no worker.
    pub(super) fn wait_ended(&self, rt: &R) {
        loop {
            {
                let mut t = self.table.lock(rt);
                if t.slots.is_empty() {
                    t.waiter = None;
                    return;
                }
                t.waiter = Some(rt.current());
            }
            rt.park();
        }
    }

    /// Returns whether a connection is attached. None is once every op on the workers' queues
    /// has completed and been handed on, since a connection ends only with none in flight.
    pub(super) fn attached(&self, rt: &R) -> bool {
        !self.table.lock(rt).slots.is_empty()
    }

    /// Run one step of `taken` on worker `i`, then leave it idle, queue it again or drop it. A
    /// step that raises a fatal I/O failure hands it to the connection, which runs again.
    ///
    /// Returns whether it ended the last connection of a closed table.
    ///
    /// Panic when it ends with an op in flight, and, in debug builds and under `latch-checks`,
    /// when it returns holding a page latch.
    pub(super) fn step(&self, rt: &R, i: usize, taken: Taken<R>) -> bool {
        let Taken {
            id,
            mut conn,
            done,
            closing,
        } = taken;
        let mut cx = Cx {
            rt,
            worker: i,
            links: self,
            id,
            done,
            closing,
        };
        let ran = contain(AssertUnwindSafe(|| conn.step(&mut cx)));
        assert!(
            pages::latched_by_this_thread() == 0,
            "a connection's step returned holding a page latch"
        );
        let (ended, failed) = match ran {
            Ok(ended) => (ended, false),
            Err(failure) => {
                conn.fatal(failure);
                (false, true)
            }
        };
        let unseen = cx.done.len();
        let mut t = self.table.lock(rt);
        let slot = t
            .slots
            .get_mut(&id)
            .expect("a running connection has a slot");
        let State::Running { woken } = slot.state else {
            unreachable!("only the worker running a connection changes it from running");
        };
        if ended {
            assert!(
                slot.in_flight == 0 && slot.inbox.is_empty() && unseen == 0,
                "a connection ended with an op in flight or a completion unseen"
            );
            t.slots.remove(&id);
            if !(t.closed && t.slots.is_empty()) {
                return false;
            }
            let waiter = t.waiter.take();
            drop(t);
            if let Some(w) = waiter {
                rt.unpark(w);
            }
            return true;
        }
        if unseen > 0 {
            let mut back = cx.done;
            back.append(&mut slot.inbox);
            slot.inbox = back;
        }
        slot.conn = Some(conn);
        if woken || failed || unseen > 0 {
            slot.state = State::Ready;
            t.ready.push_back(id);
        } else {
            slot.state = State::Idle;
        }
        false
    }
}

impl<R: Runtime> Table<R> {
    fn wake(&mut self, id: ConnId) -> bool {
        let Some(slot) = self.slots.get_mut(&id) else {
            return false;
        };
        match &mut slot.state {
            State::Idle => {
                slot.state = State::Ready;
                self.ready.push_back(id);
                true
            }
            State::Running { woken } => {
                *woken = true;
                false
            }
            State::Ready => false,
        }
    }
}

/// The wake of an attached connection.
pub struct Linked<R: Runtime> {
    pub(super) rt: R,
    pub(super) links: Weak<Links<R>>,
    pub(super) inner: Weak<Inner>,
    pub(super) id: ConnId,
}

impl<R: Runtime> Clone for Linked<R> {
    fn clone(&self) -> Self {
        Linked {
            rt: self.rt.clone(),
            links: self.links.clone(),
            inner: self.inner.clone(),
            id: self.id,
        }
    }
}

impl<R: Runtime> std::fmt::Debug for Linked<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Linked")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl<R: Runtime> Linked<R> {
    /// Run a step of the connection soon, one for every wake before it runs. Does nothing once it
    /// has ended.
    pub fn wake(&self) {
        let (Some(links), Some(inner)) = (self.links.upgrade(), self.inner.upgrade()) else {
            return;
        };
        if links.wake(&self.rt, self.id) {
            inner.unpark_idle(&self.rt);
        }
    }
}

//! A connection's socket on the scheduler's workers: its buffers, its one `Recv` and one `Send`,
//! its deadlines and its end.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use adtb::daemon::Poke;
use adtb::runtime::{
    AlignedBuf, Completion, Done, Instant, IoError, Op, Runtime, Shut, SocketId, ThreadId, Ticket,
};
use adtb::{Connection, Cx, Linked, Scheduler};
use adtb_sys::lock::Lock;

/// What a connection's bytes mean.
pub trait Service: Send + 'static {
    /// Consume what it can from the front of `inbound`, appending its replies to `out` only while
    /// `out` stays within `bound` bytes. Returns whether the peer has completed its first frame.
    fn serve(&mut self, inbound: &mut Vec<u8>, out: &mut Vec<u8>, bound: usize) -> bool;
}

/// The bounds of a connection's buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    /// The received bytes not yet consumed, past which it submits no `Recv`.
    pub read: usize,
    /// The replies not yet sent, which the service fills only within and past which it submits
    /// no `Recv`.
    pub out: usize,
}

/// The most bytes one `Recv` or `Send` moves.
const CHUNK: usize = 16 << 10;

/// What the server and its reaper see of a connection.
pub(crate) struct Watch {
    pub(crate) handshake_by: Instant,
    pub(crate) greeted: AtomicBool,
    /// Set once the server shuts down: the connection ends, sending its replies until then.
    pub(crate) drain_by: Lock<Option<Instant>>,
}

struct Entry<R: Runtime> {
    watch: Arc<Watch>,
    /// `None` until the scheduler has taken the connection.
    linked: Option<Linked<R>>,
    /// The deadline the reaper last woke it for.
    woken_for: Option<Instant>,
}

#[derive(Default)]
struct Registry<R: Runtime> {
    open: BTreeMap<u64, Entry<R>>,
    next: u64,
    /// The thread waiting for every connection to close.
    waiter: Option<ThreadId>,
}

/// The connections of a server and what they run on.
pub(crate) struct Hub<R: Runtime> {
    rt: R,
    sched: Arc<Scheduler<R>>,
    make: Box<dyn Fn() -> Box<dyn Service> + Send + Sync>,
    registry: Lock<Registry<R>>,
    pub(crate) reaper: Lock<Option<Poke>>,
    held: AtomicUsize,
}

impl<R: Runtime> Hub<R> {
    pub(crate) fn new(
        rt: R,
        sched: Arc<Scheduler<R>>,
        make: Box<dyn Fn() -> Box<dyn Service> + Send + Sync>,
    ) -> Hub<R> {
        Hub {
            rt,
            sched,
            make,
            registry: Lock::new(Registry {
                open: BTreeMap::new(),
                next: 0,
                waiter: None,
            }),
            reaper: Lock::new(None),
            held: AtomicUsize::new(0),
        }
    }

    pub(crate) fn sched(&self) -> &Scheduler<R> {
        &self.sched
    }

    /// Make the accepted `socket` a connection on the scheduler's workers, which closes it.
    /// Returns false, leaving `socket` to the caller, once the scheduler has shut down.
    pub(crate) fn attach(
        self: &Arc<Self>,
        socket: SocketId,
        handshake_by: Instant,
        bounds: Bounds,
    ) -> bool {
        let watch = Arc::new(Watch {
            handshake_by,
            greeted: AtomicBool::new(false),
            drain_by: Lock::new(None),
        });
        let id = {
            let mut r = self.registry.lock(&self.rt);
            let id = r.next;
            r.next += 1;
            let entry = Entry {
                watch: watch.clone(),
                linked: None,
                woken_for: None,
            };
            r.open.insert(id, entry);
            id
        };
        let link = Link {
            id,
            hub: self.clone(),
            socket,
            service: (self.make)(),
            bounds,
            watch,
            inbound: Vec::new(),
            out: Vec::new(),
            recv: None,
            send: None,
            ctl: None,
            peer_ended: false,
            failed: None,
            phase: Phase::Open,
        };
        match self.sched.attach(Box::new(link)) {
            Ok(linked) => {
                if let Some(e) = self.registry.lock(&self.rt).open.get_mut(&id) {
                    e.linked = Some(linked);
                }
                self.poke_reaper();
                true
            }
            Err(_) => {
                self.registry.lock(&self.rt).open.remove(&id);
                false
            }
        }
    }

    pub(crate) fn poke_reaper(&self) {
        let poke = self.reaper.lock(&self.rt).clone();
        if let Some(p) = poke {
            p.poke(&self.rt);
        }
    }

    /// Set every connection's drain deadline to `by` and wake it.
    pub(crate) fn drain(&self, by: Instant) {
        let linked: Vec<Linked<R>> = {
            let r = self.registry.lock(&self.rt);
            (r.open.values())
                .inspect(|e| *e.watch.drain_by.lock(&self.rt) = Some(by))
                .filter_map(|e| e.linked.clone())
                .collect()
        };
        for l in linked {
            l.wake();
        }
        self.poke_reaper();
    }

    /// Wait until every connection has closed.
    pub(crate) fn wait_closed(&self) {
        loop {
            {
                let mut r = self.registry.lock(&self.rt);
                if r.open.is_empty() {
                    r.waiter = None;
                    return;
                }
                r.waiter = Some(self.rt.current());
            }
            self.rt.park();
        }
    }

    /// Wake each connection whose deadline has passed at `now` and that was not woken for it.
    /// Returns the earliest deadline still to come.
    pub(crate) fn reap(&self, now: Instant) -> Option<Instant> {
        let mut due = Vec::new();
        let mut next: Option<Instant> = None;
        {
            let mut r = self.registry.lock(&self.rt);
            for e in r.open.values_mut() {
                let handshake =
                    (!e.watch.greeted.load(Ordering::Acquire)).then_some(e.watch.handshake_by);
                let drain = *e.watch.drain_by.lock(&self.rt);
                let Some(at) = handshake.into_iter().chain(drain).min() else {
                    continue;
                };
                if at > now {
                    next = Some(next.map_or(at, |n| n.min(at)));
                } else if e.woken_for != Some(at)
                    && let Some(l) = &e.linked
                {
                    e.woken_for = Some(at);
                    due.push(l.clone());
                }
            }
        }
        for l in due {
            l.wake();
        }
        next
    }

    /// Returns the most bytes one connection has held in its buffers.
    pub(crate) fn held(&self) -> usize {
        self.held.load(Ordering::Acquire)
    }

    fn closed(&self, id: u64) {
        let waiter = {
            let mut r = self.registry.lock(&self.rt);
            r.open.remove(&id);
            r.open.is_empty().then_some(r.waiter).flatten()
        };
        if let Some(w) = waiter {
            self.rt.unpark(w);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Open,
    /// Sending the replies left, reading nothing.
    Draining,
    /// Its sending side shut, or being shut.
    ShutSend,
    ShutBoth,
    /// Both sides shut, waiting for its ops in flight.
    Settling,
    Closing,
    Closed,
}

struct Link<R: Runtime> {
    id: u64,
    hub: Arc<Hub<R>>,
    socket: SocketId,
    service: Box<dyn Service>,
    bounds: Bounds,
    watch: Arc<Watch>,
    inbound: Vec<u8>,
    out: Vec<u8>,
    recv: Option<Ticket>,
    send: Option<Ticket>,
    /// The `Shutdown` or `CloseSocket` in flight.
    ctl: Option<Ticket>,
    peer_ended: bool,
    /// The error of the first `Recv` or `Send` that failed.
    failed: Option<IoError>,
    phase: Phase,
}

impl<R: Runtime> Link<R> {
    fn take(&mut self, c: Completion) {
        if self.recv == Some(c.ticket) {
            self.recv = None;
            match c.result {
                Ok(Done::Received(0)) => self.peer_ended = true,
                Ok(Done::Received(n)) => {
                    let buf = c.buf.expect("a Recv returns its buffer");
                    self.inbound.extend_from_slice(&buf[..n]);
                }
                Err(e) => self.failed = self.failed.or(Some(e)),
                Ok(other) => panic!("a Recv completed as {other:?}"),
            }
        } else if self.send == Some(c.ticket) {
            self.send = None;
            match c.result {
                Ok(Done::Sent(n)) => drop(self.out.drain(..n)),
                Err(e) => self.failed = self.failed.or(Some(e)),
                Ok(other) => panic!("a Send completed as {other:?}"),
            }
        } else if self.ctl == Some(c.ticket) {
            self.ctl = None;
            self.phase = match self.phase {
                Phase::ShutSend => Phase::ShutBoth,
                Phase::ShutBoth => Phase::Settling,
                Phase::Closing => Phase::Closed,
                p => unreachable!("a link in {p:?} has no Shutdown or CloseSocket in flight"),
            };
        } else {
            panic!("a link was handed {:?}, which it did not submit", c.ticket);
        }
    }

    /// Serve what has arrived, then end the connection if it must.
    fn serve(&mut self, now: Instant) {
        if self.watch.drain_by.lock(&self.hub.rt).is_some() || self.failed.is_some() {
            self.phase = Phase::Draining;
            return;
        }
        let greeted = self
            .service
            .serve(&mut self.inbound, &mut self.out, self.bounds.out);
        if greeted {
            self.watch.greeted.store(true, Ordering::Release);
        } else if now >= self.watch.handshake_by {
            self.out.clear();
            self.phase = Phase::Draining;
            return;
        }
        if self.peer_ended && self.out.is_empty() {
            self.phase = Phase::Draining;
        }
    }

    /// Submit the ops its phase needs.
    fn submit(&mut self, cx: &mut Cx<'_, R>) {
        let now = cx.now();
        if self.phase == Phase::Open
            && self.recv.is_none()
            && !self.peer_ended
            && self.inbound.len() < self.bounds.read
            && self.out.len() < self.bounds.out
        {
            let len = CHUNK.min(self.bounds.read - self.inbound.len());
            let buf = AlignedBuf::zeroed(len);
            self.recv = Some(cx.submit(Op::Recv {
                socket: self.socket,
                buf,
            }));
        }
        let sending = matches!(self.phase, Phase::Open | Phase::Draining);
        if sending && self.failed.is_none() && self.send.is_none() && !self.out.is_empty() {
            let len = CHUNK.min(self.out.len());
            let buf = AlignedBuf::from_slice(&self.out[..len]);
            self.send = Some(cx.submit(Op::Send {
                socket: self.socket,
                buf,
                bytes: 0..len,
            }));
        }
        if self.ctl.is_some() {
            return;
        }
        let shut = |how| Op::Shutdown {
            socket: self.socket,
            how,
        };
        match self.phase {
            Phase::Draining => {
                let passed = self
                    .watch
                    .drain_by
                    .lock(&self.hub.rt)
                    .is_some_and(|d| now >= d);
                if self.failed.is_some() || passed {
                    self.ctl = Some(cx.submit(shut(Shut::Both)));
                    self.phase = Phase::ShutBoth;
                } else if self.out.is_empty() && self.send.is_none() {
                    self.ctl = Some(cx.submit(shut(Shut::Send)));
                    self.phase = Phase::ShutSend;
                }
            }
            Phase::ShutBoth => {
                self.ctl = Some(cx.submit(shut(Shut::Both)));
            }
            Phase::Settling if self.send.is_none() && self.recv.is_none() => {
                let socket = self.socket;
                self.ctl = Some(cx.submit(Op::CloseSocket { socket }));
                self.phase = Phase::Closing;
            }
            _ => {}
        }
    }
}

impl<R: Runtime> Connection<R> for Link<R> {
    fn step(&mut self, cx: &mut Cx<'_, R>) -> bool {
        for c in cx.completions() {
            self.take(c);
        }
        if self.phase == Phase::Open {
            self.serve(cx.now());
        }
        self.submit(cx);
        let held = self.inbound.len() + self.out.len();
        self.hub.held.fetch_max(held, Ordering::AcqRel);
        if self.phase == Phase::Closed {
            self.hub.closed(self.id);
            return true;
        }
        false
    }
}

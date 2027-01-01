//! A connection's socket on the scheduler's workers: its buffers, its one `Recv` and one `Send`,
//! its deadlines and its end.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Wake, Waker};
use std::time::Duration;

use adtb::daemon::Poke;
use adtb::runtime::{
    AlignedBuf, Completion, Done, FatalIo, Instant, IoError, Op, Peer, Runtime, Shut, SocketId,
    ThreadId,
};
use adtb::{Connection, Cx, Linked, Scheduler, Submitted};
use adtb_sys::lock::Lock;

use crate::seats::{Seat, Seats};
use crate::tls::{Secured, Session, Tls};

/// What a connection's bytes mean.
pub trait Service: Send + 'static {
    /// Consume what it can from the front of `turn.inbound`, appending its replies to `turn.out`
    /// only while `turn.out` stays within `turn.bound` bytes.
    fn serve(&mut self, turn: &mut Turn<'_>) -> Served;

    /// Take the fatal I/O failure `failure` that a call of `serve` raised.
    ///
    /// Postconditions: no later call of `serve` enters the engine; each answers what it took
    /// and what arrives without it and, once it has, returns done.
    fn fatal(&mut self, failure: &FatalIo);
}

/// Who is at the other end of a connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    /// The name of the listener that accepted it.
    pub listener: Arc<str>,
    pub peer: Peer,
    /// The name of the peer's OS user, once looked up; `None` until then and for a TCP peer.
    pub user: Option<Result<String, IoError>>,
    /// What its TLS handshake established, once complete; `None` until then and without TLS.
    pub tls: Option<Secured>,
}

/// One turn of a service over its connection's buffers.
#[derive(Debug)]
pub struct Turn<'a> {
    pub inbound: &'a mut Vec<u8>,
    pub out: &'a mut Vec<u8>,
    pub bound: usize,
    pub now: Instant,
    /// Wakes the connection for another turn.
    pub waker: &'a Waker,
    pub origin: &'a Origin,
    /// Its place among the connections its listener serves, which it takes once it is let in.
    pub seat: &'a Seat,
    /// The bytes of `out` sent so far, counted from the connection's first.
    pub sent: u64,
    /// Set once the server shuts down.
    pub draining: bool,
}

/// What a turn left the connection to do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Served {
    /// The handshake has ended in Ready or a refusal.
    pub settled: bool,
    /// The service is done: the connection sends what `out` holds and closes.
    pub done: bool,
    /// When the service next needs a turn that nothing else wakes it for.
    pub wake_at: Option<Instant>,
    /// The bytes of all it holds beside `inbound` and `out`.
    pub held: usize,
}

/// The bounds of a connection's buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    /// The received bytes not yet consumed, past which it submits no `Recv`.
    pub read: usize,
    /// The replies not yet sent, in `out`, which the service fills only within and past which it
    /// submits no `Recv`, and apart from it in the service, which past it takes nothing of
    /// `inbound`.
    pub out: usize,
}

/// The open-time settings of a listener.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The name its peer mappings are kept under.
    pub name: Arc<str>,
    /// How long a connection has to reach the end of its handshake, as its service settles it,
    /// before it is closed without a reply.
    pub handshake: Duration,
    /// How long a connection whose sending side is shut reads and drops what its peer still
    /// sends, waiting for the peer to end, before it closes.
    pub linger: Duration,
    pub bounds: Bounds,
    /// The most connections it serves at once; by default, `None`, the lower of 10,000 and half
    /// the descriptors the process may open. Of those not yet let in it keeps a quarter as many,
    /// closing the oldest for a later one.
    pub max_connections: Option<usize>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            name: Arc::from("local"),
            handshake: Duration::from_secs(10),
            linger: Duration::from_secs(2),
            bounds: Bounds {
                read: 256 << 10,
                out: 256 << 10,
            },
            max_connections: None,
        }
    }
}

/// The most bytes one `Recv` or `Send` moves.
const CHUNK: usize = 16 << 10;

/// How long a connection a dropped server or a closing scheduler ends sends its replies.
pub(crate) const DRAIN: Duration = Duration::from_secs(5);

/// What the server and its reaper see of a connection.
pub(crate) struct Watch {
    pub(crate) handshake_by: Instant,
    pub(crate) settled: AtomicBool,
    seat: Seat,
    /// Set once the server shuts down, or to let in another connection where this one took no
    /// seat: the connection ends, sending its replies until then.
    pub(crate) drain_by: Due,
    /// When its service next needs a turn.
    pub(crate) wake_at: Due,
}

/// An instant one thread sets and another reads, or none.
#[derive(Debug)]
pub(crate) struct Due(AtomicU64);

/// What a [`Due`] of no instant holds.
const NEVER: u64 = u64::MAX;

impl Due {
    fn unset() -> Due {
        Due(AtomicU64::new(NEVER))
    }

    fn of(nanos: u64) -> Option<Instant> {
        (nanos != NEVER).then(|| Instant::from_nanos(nanos))
    }

    pub(crate) fn get(&self) -> Option<Instant> {
        Due::of(self.0.load(Ordering::SeqCst))
    }

    /// Set the instant to `at`. Returns the one before.
    pub(crate) fn set(&self, at: Option<Instant>) -> Option<Instant> {
        let nanos = at.map_or(NEVER, Instant::as_nanos);
        Due::of(self.0.swap(nanos, Ordering::SeqCst))
    }

    /// Set the instant to `at` unless one is set. Returns whether none was.
    fn set_first(&self, at: Instant) -> bool {
        let (seq, at) = (Ordering::SeqCst, at.as_nanos());
        self.0.compare_exchange(NEVER, at, seq, seq).is_ok()
    }
}

/// The wake of a connection, before and after the scheduler has taken it.
struct Wakes<R: Runtime> {
    rt: R,
    /// The connection's wake once attached, and whether a wake came before.
    linked: Lock<(Option<Linked<R>>, bool)>,
}

impl<R: Runtime> Wakes<R> {
    fn set(&self, linked: Linked<R>) {
        let missed = {
            let mut l = self.linked.lock(&self.rt);
            l.0 = Some(linked.clone());
            l.1
        };
        if missed {
            linked.wake();
        }
    }
}

impl<R: Runtime> Wake for Wakes<R> {
    fn wake(self: Arc<Self>) {
        let linked = {
            let mut l = self.linked.lock(&self.rt);
            l.1 = l.0.is_none();
            l.0.clone()
        };
        if let Some(l) = linked {
            l.wake();
        }
    }
}

struct Entry<R: Runtime> {
    watch: Arc<Watch>,
    /// `None` until the scheduler has taken the connection.
    linked: Option<Linked<R>>,
    /// The deadline the reaper last woke it for, at or past which it then stepped.
    woken_for: Option<Instant>,
}

#[derive(Default)]
struct Registry<R: Runtime> {
    open: BTreeMap<u64, Entry<R>>,
    next: u64,
    /// The thread waiting for every connection to close.
    waiter: Option<ThreadId>,
}

impl<R: Runtime> Registry<R> {
    /// Drain by `now` the oldest connection of `seats` that took none, when a quarter as many as
    /// are served at most have none. Returns its wake.
    fn evict(&self, seats: &Arc<Seats>, now: Instant) -> Option<Linked<R>> {
        let waits = |e: &&Entry<R>| {
            let seat = &e.watch.seat;
            Arc::ptr_eq(&seat.of, seats) && seat.taken.get().is_none()
        };
        let mut waiting = self.open.values().filter(waits);
        if waiting.clone().count() < seats.most() / 4 {
            return None;
        }
        let oldest = waiting.find(|e| e.watch.drain_by.set_first(now))?;
        oldest.linked.clone()
    }
}

/// The connections of a server and what they run on.
pub(crate) struct Hub<R: Runtime> {
    rt: R,
    /// The scheduler it last attached to, which may have handed over to a successor since.
    sched: Lock<Arc<Scheduler<R>>>,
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
            sched: Lock::new(sched),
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

    /// Returns the scheduler its connections now attach to.
    pub(crate) fn sched(&self) -> Arc<Scheduler<R>> {
        let mut s = self.sched.lock(&self.rt);
        *s = s.current();
        s.clone()
    }

    /// Make the accepted `socket` a connection on the scheduler's workers, which closes it,
    /// beginning with `tls` when given.
    /// Returns false, leaving `socket` to the caller, once the scheduler and each successor it
    /// handed over to have shut down.
    pub(crate) fn attach(
        self: &Arc<Self>,
        socket: SocketId,
        origin: Origin,
        accepted: Instant,
        settings: &Settings,
        seats: &Arc<Seats>,
        tls: Option<&Tls>,
    ) -> bool {
        let handshake_by = accepted + settings.handshake;
        let watch = Arc::new(Watch {
            handshake_by,
            settled: AtomicBool::new(false),
            seat: Seat {
                of: seats.clone(),
                taken: OnceLock::new(),
            },
            drain_by: Due::unset(),
            wake_at: Due::unset(),
        });
        let wakes = Arc::new(Wakes {
            rt: self.rt.clone(),
            linked: Lock::new((None, false)),
        });
        let (id, oldest) = {
            let mut r = self.registry.lock(&self.rt);
            let id = r.next;
            r.next += 1;
            let oldest = r.evict(seats, accepted);
            let entry = Entry {
                watch: watch.clone(),
                linked: None,
                woken_for: None,
            };
            r.open.insert(id, entry);
            (id, oldest)
        };
        if let Some(linked) = oldest {
            linked.wake();
        }
        let session = match tls.map(Session::new).transpose() {
            Ok(session) => session.map(Box::new),
            Err(_) => {
                self.registry.lock(&self.rt).open.remove(&id);
                return false;
            }
        };
        let link = Link {
            id,
            tls: session,
            hub: self.clone(),
            socket,
            service: (self.make)(),
            bounds: settings.bounds,
            watch,
            origin,
            waker: Waker::from(wakes.clone()),
            inbound: Vec::new(),
            out: Vec::new(),
            sent: 0,
            recv: None,
            send: None,
            lookup: None,
            ctl: None,
            peer_ended: false,
            failed: None,
            linger: settings.linger,
            linger_by: None,
            phase: Phase::Open,
        };
        let mut conn: Box<dyn Connection<R>> = Box::new(link);
        let mut sched = self.sched();
        let attached = loop {
            match sched.attach(conn) {
                Err(back) => {
                    let next = self.sched();
                    if Arc::ptr_eq(&next, &sched) {
                        break Err(back);
                    }
                    (conn, sched) = (back, next);
                }
                attached => break attached,
            }
        };
        match attached {
            Ok(linked) => {
                wakes.set(linked.clone());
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
                .inspect(|e| {
                    e.watch.drain_by.set(Some(by));
                })
                .filter_map(|e| e.linked.clone())
                .collect()
        };
        for l in linked {
            l.wake();
        }
        self.poke_reaper();
    }

    /// Set `watch`'s drain deadline to `by` unless one is set.
    fn drain_one(&self, watch: &Watch, by: Instant) {
        if watch.drain_by.set_first(by) {
            self.poke_reaper();
        }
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
                    (!e.watch.settled.load(Ordering::Acquire)).then_some(e.watch.handshake_by);
                let drain = e.watch.drain_by.get();
                let wake = e.watch.wake_at.get();
                // A wake for a deadline came at or past it, so the connection's step saw every
                // deadline at or before it as passed; each deadline set later lies past the time
                // it was set, or, for a drain, wakes the connection itself.
                let unseen = |at: &Instant| e.woken_for.is_none_or(|w| *at > w);
                let deadlines = handshake.into_iter().chain(drain).chain(wake);
                let Some(at) = deadlines.filter(unseen).min() else {
                    continue;
                };
                if at > now {
                    next = Some(next.map_or(at, |n| n.min(at)));
                } else if let Some(l) = &e.linked {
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

    /// Returns the most bytes one connection has held.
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
    /// Its sending side being shut.
    ShutSend,
    /// Its sending side shut, reading and dropping what the peer still sends until the peer
    /// ends, a `Recv` fails or the linger limit passes, so closing resets no reply unread.
    Lingering,
    ShutBoth,
    /// Both sides shut, waiting for its ops in flight.
    Settling,
    Closing,
    Closed,
}

struct Link<R: Runtime> {
    id: u64,
    /// The TLS session its bytes pass through, none on a listener without TLS.
    tls: Option<Box<Session>>,
    hub: Arc<Hub<R>>,
    socket: SocketId,
    service: Box<dyn Service>,
    bounds: Bounds,
    watch: Arc<Watch>,
    origin: Origin,
    waker: Waker,
    inbound: Vec<u8>,
    out: Vec<u8>,
    /// The bytes sent, counted from the first.
    sent: u64,
    recv: Option<Submitted>,
    send: Option<Submitted>,
    /// The `UserName` of a Unix peer's user, in flight.
    lookup: Option<Submitted>,
    /// The `Shutdown` or `CloseSocket` in flight.
    ctl: Option<Submitted>,
    peer_ended: bool,
    /// The error of the first `Recv` or `Send` that failed.
    failed: Option<IoError>,
    linger: Duration,
    /// When it stops lingering, set as it starts.
    linger_by: Option<Instant>,
    phase: Phase,
}

impl<R: Runtime> Link<R> {
    fn take(&mut self, op: Submitted, c: Completion) {
        if self.recv == Some(op) {
            self.recv = None;
            match c.result {
                Ok(Done::Received(0)) => self.peer_ended = true,
                Ok(Done::Received(_)) if self.phase == Phase::Lingering => {}
                Ok(Done::Received(n)) => {
                    let buf = c.buf.expect("a Recv returns its buffer");
                    self.received(&buf[..n]);
                }
                Err(e) => self.failed = self.failed.or(Some(e)),
                Ok(other) => panic!("a Recv completed as {other:?}"),
            }
        } else if self.send == Some(op) {
            self.send = None;
            match c.result {
                Ok(Done::Sent(n)) => match &mut self.tls {
                    Some(s) => self.sent += s.sent(n),
                    None => {
                        self.out.drain(..n);
                        self.sent += n as u64;
                    }
                },
                Err(e) => self.failed = self.failed.or(Some(e)),
                Ok(other) => panic!("a Send completed as {other:?}"),
            }
        } else if self.lookup == Some(op) {
            self.lookup = None;
            self.origin.user = Some(match c.result {
                Ok(Done::UserName(name)) => Ok(name),
                Err(e) => Err(e),
                Ok(other) => panic!("a UserName completed as {other:?}"),
            });
        } else if self.ctl == Some(op) {
            self.ctl = None;
            self.phase = match self.phase {
                Phase::ShutSend => Phase::Lingering,
                Phase::ShutBoth => Phase::Settling,
                Phase::Closing => Phase::Closed,
                p => unreachable!("a link in {p:?} has no Shutdown or CloseSocket in flight"),
            };
        } else {
            panic!("a link was handed {op:?}, which it did not submit");
        }
    }

    /// Take the received bytes `bytes`, through its TLS session when it has one.
    fn received(&mut self, bytes: &[u8]) {
        let Some(s) = &mut self.tls else {
            self.inbound.extend_from_slice(bytes);
            return;
        };
        match s.received(bytes, &mut self.inbound) {
            Ok(closed) => self.peer_ended |= closed,
            Err(_) => {
                self.out.clear();
                self.phase = Phase::Draining;
            }
        }
        if self.origin.tls.is_none() {
            self.origin.tls = s.secured(self.hub.rt.wall());
        }
    }

    /// Serve what has arrived, then end the connection if it must.
    fn serve(&mut self, now: Instant) {
        if self.failed.is_some() {
            self.phase = Phase::Draining;
            return;
        }
        let drain_by = self.watch.drain_by.get();
        if drain_by.is_some_and(|d| now >= d) {
            self.phase = Phase::Draining;
            return;
        }
        let draining = drain_by.is_some();
        let mut turn = Turn {
            inbound: &mut self.inbound,
            out: &mut self.out,
            bound: self.bounds.out,
            now,
            waker: &self.waker,
            origin: &self.origin,
            seat: &self.watch.seat,
            sent: self.sent,
            draining,
        };
        let served = self.service.serve(&mut turn);
        let held = self.inbound.len() + self.out.len() + served.held;
        self.hub.held.fetch_max(held, Ordering::AcqRel);
        let was = self.watch.wake_at.set(served.wake_at);
        let earlier = served.wake_at.is_some_and(|w| was.is_none_or(|a| w < a));
        if earlier {
            self.hub.poke_reaper();
        }
        if served.settled {
            self.watch.settled.store(true, Ordering::Release);
        } else if now >= self.watch.handshake_by {
            self.out.clear();
            self.phase = Phase::Draining;
            return;
        }
        if served.done || (self.peer_ended && self.out.is_empty()) {
            self.phase = Phase::Draining;
        }
    }

    /// Submit a `Send` of what it has to send, closing its TLS session once it drains.
    fn send(&mut self, cx: &mut Cx<'_, R>) {
        if let (Phase::Draining, true, Some(s)) = (self.phase, self.out.is_empty(), &mut self.tls) {
            s.close();
        }
        let sending = matches!(self.phase, Phase::Open | Phase::Draining);
        if !sending || self.failed.is_some() || self.send.is_some() {
            return;
        }
        let bytes = match &mut self.tls {
            Some(s) => s.seal(&mut self.out, CHUNK),
            None => &self.out[..],
        };
        let len = CHUNK.min(bytes.len());
        if len > 0 {
            let buf = AlignedBuf::from_slice(&bytes[..len]);
            self.send = Some(cx.submit(Op::Send {
                socket: self.socket,
                buf,
                bytes: 0..len,
            }));
        }
    }

    /// Submit the ops its phase needs.
    fn submit(&mut self, cx: &mut Cx<'_, R>) {
        let now = cx.now();
        if let (Phase::Open, None, None, Peer::Unix(creds)) =
            (self.phase, self.lookup, &self.origin.user, self.origin.peer)
        {
            self.lookup = Some(cx.submit(Op::UserName { uid: creds.uid }));
        }
        let lingering = self.phase == Phase::Lingering && self.failed.is_none();
        let reading = self.phase == Phase::Open
            && self.inbound.len() < self.bounds.read
            && self.out.len() < self.bounds.out;
        if (reading || lingering) && self.recv.is_none() && !self.peer_ended {
            let len = if lingering {
                CHUNK
            } else {
                CHUNK.min(self.bounds.read - self.inbound.len())
            };
            let buf = AlignedBuf::zeroed(len);
            self.recv = Some(cx.submit(Op::Recv {
                socket: self.socket,
                buf,
            }));
        }
        self.send(cx);
        let unsent = !self.out.is_empty() || self.tls.as_ref().is_some_and(|s| s.unsent());
        if self.ctl.is_some() {
            return;
        }
        let shut = |how| Op::Shutdown {
            socket: self.socket,
            how,
        };
        let passed = self.watch.drain_by.get().is_some_and(|d| now >= d);
        match self.phase {
            Phase::Draining => {
                if self.failed.is_some() || passed {
                    self.ctl = Some(cx.submit(shut(Shut::Both)));
                    self.phase = Phase::ShutBoth;
                } else if !unsent && self.send.is_none() {
                    self.ctl = Some(cx.submit(shut(Shut::Send)));
                    self.phase = Phase::ShutSend;
                }
            }
            Phase::Lingering => {
                let by = *self.linger_by.get_or_insert(now + self.linger);
                if self.peer_ended || self.failed.is_some() || now >= by || passed {
                    self.ctl = Some(cx.submit(shut(Shut::Both)));
                    self.phase = Phase::ShutBoth;
                } else {
                    let was = self.watch.wake_at.set(Some(by));
                    if was != Some(by) {
                        self.hub.poke_reaper();
                    }
                }
            }
            Phase::ShutBoth => {
                self.ctl = Some(cx.submit(shut(Shut::Both)));
            }
            Phase::Settling
                if self.send.is_none() && self.recv.is_none() && self.lookup.is_none() =>
            {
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
        for (op, c) in cx.completions() {
            self.take(op, c);
        }
        if cx.closing() {
            self.hub.drain_one(&self.watch, cx.now() + DRAIN);
        }
        if self.phase == Phase::Open {
            self.serve(cx.now());
        }
        self.submit(cx);
        if self.phase == Phase::Closed {
            self.hub.closed(self.id);
            return true;
        }
        false
    }

    fn fatal(&mut self, failure: FatalIo) {
        self.service.fatal(&failure);
    }
}

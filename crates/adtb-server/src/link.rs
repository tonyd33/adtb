//! A connection's socket on the scheduler's workers: its buffers, its one `Recv` and one `Send`,
//! its deadlines and its end.

use std::cell::Cell;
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
use due::Due;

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
    /// Since when the peer has taken nothing of what it is sent, `None` while nothing waits for it.
    pub stuck: Option<Instant>,
    /// Until when no wait for the peer ends anything: now, or, where the server stood still past the
    /// deadline the turn before left, a moment in which what the peer did meanwhile arrives.
    pub spare: Instant,
    /// Set once the server shuts down or the service said that it drains.
    pub draining: bool,
    /// Set once the peer sends nothing more.
    pub ended: bool,
    /// Set once the turn decoded a message past what asks for no room, which leaves the others to
    /// later turns.
    pub decoded: Cell<bool>,
}

/// What a turn left the connection to do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Served {
    /// The handshake has ended in Ready or a refusal.
    pub settled: bool,
    /// The service is done: the connection sends what `out` holds and closes.
    pub done: bool,
    /// The connection closes at once, sending nothing more.
    pub cut: bool,
    /// The service ends of itself: the connection closes within its linger limit from the first turn
    /// that says so, whatever its peer takes.
    pub drains: bool,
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
    /// How long a connection whose service has ended has to send its last replies, and then, its
    /// sending side shut, reads and drops what its peer still sends, before it closes.
    pub linger: Duration,
    pub bounds: Bounds,
    /// The most connections it serves at once; by default, `None`, the lower of 10,000 and half
    /// the descriptors the process may open, shared with every listener of its server that states
    /// none. Of those not yet let in it keeps a quarter as many,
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

/// How long past its deadline a turn comes of a server that stood still, which then waits as long
/// for what the peer did meanwhile.
const LATE: Duration = Duration::from_millis(100);

/// How long a connection a dropped server or a closing scheduler ends sends its replies.
pub(crate) const DRAIN: Duration = Duration::from_secs(5);

/// What the server and its reaper see of a connection.
pub(crate) struct Watch {
    pub(crate) handshake_by: Instant,
    pub(crate) settled: AtomicBool,
    seat: Seat,
    /// Set once the server shuts down, once the service ends, or to let in another connection where
    /// this one took no seat: the connection ends, sending its replies until then.
    drain_by: Due,
    /// When its service next needs a turn.
    wake_at: Due,
}

mod due {
    use super::*;

    /// An instant one thread sets and another reads, or none, which the reaper is told as it is
    /// set.
    #[derive(Debug)]
    pub(super) struct Due(AtomicU64);

    impl Due {
        pub(super) fn unset() -> Due {
            Due(AtomicU64::new(u64::MAX))
        }

        pub(super) fn get(&self) -> Option<Instant> {
            let nanos = self.0.load(Ordering::SeqCst);
            (nanos != u64::MAX).then(|| Instant::from_nanos(nanos))
        }

        /// Set the instant to `at`.
        pub(super) fn set<R: Runtime>(&self, hub: &Hub<R>, at: Option<Instant>) {
            let nanos = at.map_or(u64::MAX, Instant::as_nanos);
            self.0.store(nanos, Ordering::SeqCst);
            hub.look_by(nanos);
        }

        /// Set the instant to `at` unless an earlier one is set.
        pub(super) fn no_later<R: Runtime>(&self, hub: &Hub<R>, at: Instant) {
            self.0.fetch_min(at.as_nanos(), Ordering::SeqCst);
            hub.look_by(at.as_nanos());
        }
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
    fn evict(&self, hub: &Hub<R>, seats: &Arc<Seats>, now: Instant) -> Option<Linked<R>> {
        let waits = |e: &&Entry<R>| {
            let seat = &e.watch.seat;
            Arc::ptr_eq(&seat.of, seats) && seat.taken.get().is_none()
        };
        let mut waiting = self.open.values().filter(waits);
        if waiting.clone().count() < seats.most() / 4 {
            return None;
        }
        let oldest = waiting.find(|e| e.watch.drain_by.get().is_none())?;
        oldest.watch.drain_by.no_later(hub, now);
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
    pub(crate) reaper: OnceLock<Poke>,
    /// The nanoseconds of when the reaper next looks at the deadlines unless poked, `u64::MAX` for
    /// never and while it reads them.
    looks_at: AtomicU64,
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
            reaper: OnceLock::new(),
            looks_at: AtomicU64::new(u64::MAX),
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
            let oldest = r.evict(self, seats, accepted);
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
            sent_at: accepted,
            lookup: None,
            ctl: None,
            peer_ended: false,
            failed: None,
            linger: settings.linger,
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
                self.look_by(0);
                true
            }
            Err(_) => {
                self.registry.lock(&self.rt).open.remove(&id);
                false
            }
        }
    }

    /// Poke the reaper unless it looks by `at` nanoseconds, a deadline set where it reads it.
    fn look_by(&self, at: u64) {
        if at < self.looks_at.load(Ordering::SeqCst)
            && let Some(p) = self.reaper.get()
        {
            p.poke(&self.rt);
        }
    }

    /// Have every connection end by `by` and wake it.
    pub(crate) fn drain(&self, by: Instant) {
        let linked: Vec<Linked<R>> = {
            let r = self.registry.lock(&self.rt);
            (r.open.values())
                .inspect(|e| e.watch.drain_by.no_later(self, by))
                .filter_map(|e| e.linked.clone())
                .collect()
        };
        for l in linked {
            l.wake();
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
        self.looks_at.store(u64::MAX, Ordering::SeqCst);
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
        let at = next.map_or(u64::MAX, Instant::as_nanos);
        self.looks_at.store(at, Ordering::SeqCst);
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
    /// Sending the replies left until its drain deadline, reading nothing.
    Draining,
    /// Its sending side being shut.
    ShutSend,
    /// Its sending side shut, reading and dropping what the peer still sends until the peer
    /// ends, a `Recv` fails or the drain deadline passes, so closing resets no reply unread.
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
    /// When `send` was submitted.
    sent_at: Instant,
    /// The `UserName` of a Unix peer's user, in flight.
    lookup: Option<Submitted>,
    /// The `Shutdown` or `CloseSocket` in flight.
    ctl: Option<Submitted>,
    peer_ended: bool,
    /// The error of the first `Recv` or `Send` that failed.
    failed: Option<IoError>,
    linger: Duration,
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
                return self.end(self.hub.rt.now() + self.linger);
            }
        }
        if self.origin.tls.is_none() {
            self.origin.tls = s.secured(self.hub.rt.wall());
        }
    }

    /// Serve nothing more, sending the replies left until `by` or the deadline set before.
    fn end(&mut self, by: Instant) {
        self.phase = Phase::Draining;
        self.watch.drain_by.no_later(&self.hub, by);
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
        let told = self.watch.wake_at.get().unwrap_or(now);
        let mut turn = Turn {
            inbound: &mut self.inbound,
            out: &mut self.out,
            bound: self.bounds.out,
            now,
            waker: &self.waker,
            origin: &self.origin,
            seat: &self.watch.seat,
            sent: self.sent,
            stuck: self.send.map(|_| self.sent_at),
            spare: if now > told + LATE { now + LATE } else { now },
            draining,
            ended: self.peer_ended,
            decoded: Cell::default(),
        };
        let served = self.service.serve(&mut turn);
        let held = self.inbound.len() + self.out.len() + served.held;
        self.hub.held.fetch_max(held, Ordering::AcqRel);
        self.watch.wake_at.set(&self.hub, served.wake_at);
        if served.settled {
            self.watch.settled.store(true, Ordering::Release);
        } else if now >= self.watch.handshake_by {
            self.out.clear();
            self.end(now + self.linger);
            return;
        }
        if served.drains {
            self.watch.drain_by.no_later(&self.hub, now + self.linger);
        }
        if served.cut {
            self.end(now);
        } else if served.done || (self.peer_ended && self.out.is_empty()) {
            self.end(now + self.linger);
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
            self.sent_at = cx.now();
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
        let socket = self.socket;
        let shut = |how| Op::Shutdown { socket, how };
        let over = self.failed.is_some() || self.watch.drain_by.get().is_some_and(|d| now >= d);
        let busy = self.send.is_some() || self.recv.is_some() || self.lookup.is_some();
        let (phase, op) = match self.phase {
            Phase::Draining if !over && !unsent && self.send.is_none() => {
                (Phase::ShutSend, shut(Shut::Send))
            }
            Phase::Draining if over => (Phase::ShutBoth, shut(Shut::Both)),
            Phase::Lingering if over || self.peer_ended => (Phase::ShutBoth, shut(Shut::Both)),
            Phase::Settling if !busy => (Phase::Closing, Op::CloseSocket { socket }),
            _ => return,
        };
        self.ctl = Some(cx.submit(op));
        self.phase = phase;
    }
}

impl<R: Runtime> Connection<R> for Link<R> {
    fn step(&mut self, cx: &mut Cx<'_, R>) -> bool {
        for (op, c) in cx.completions() {
            self.take(op, c);
        }
        if cx.closing() {
            (self.watch.drain_by).no_later(&self.hub, cx.now() + DRAIN);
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

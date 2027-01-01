//! Connections on the scheduler's workers: no worker waits on a socket, every connection's bytes
//! come back in order or fail with `Reset` under the network's faults, the handshake limit
//! closes exactly the connections that sent no whole first frame, and shutdown leaves no socket
//! open and no op in flight.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Waker;
use std::time::Duration;

use adtb::runtime::{
    Addr, AlignedBuf, Clock, Completion, Done, FatalIo, Instant, Io, IoError, Op, OpKind, Runtime,
    Shut, SocketId, ThreadId, Threads, Ticket,
};
use adtb_exec::exec::{
    Caller, Connection, Cx, Entry, Priority, Resumable, Scheduler, Step, Stopped,
};
use adtb_server::{Bounds, Endpoint, Served, Server, Service, Settings, Turn};
use adtb_sim::{Action, Config, Match, NetFaults, Node, Sim, SimRuntime};
use adtb_store::storage::{Options, Pager};
use adtb_sys::os::{Backend, OsRuntime};
use adtb_testkit::{Unwound, backends, profile, scratch::Scratch};

/// Echoes each frame of a 4-byte little-endian length and that many bytes.
#[derive(Default)]
struct Echo {
    settled: bool,
}

impl Service for Echo {
    fn serve(&mut self, turn: &mut Turn<'_>) -> Served {
        let (inbound, out, bound) = (&mut *turn.inbound, &mut *turn.out, turn.bound);
        let mut at = 0;
        while let Some(head) = inbound.get(at..at + 4) {
            let len = 4 + u32::from_le_bytes(head.try_into().unwrap()) as usize;
            if inbound.len() < at + len || out.len() + len > bound {
                break;
            }
            out.extend_from_slice(&inbound[at..at + len]);
            at += len;
            self.settled = true;
        }
        inbound.drain(..at);
        Served {
            settled: self.settled,
            done: turn.draining,
            ..Served::default()
        }
    }

    fn fatal(&mut self, failure: &FatalIo) {
        unreachable!("an echo enters no engine, so none of its turns raises {failure}");
    }
}

fn frame(len: usize, tag: u64) -> Vec<u8> {
    let mut f = u32::try_from(len).unwrap().to_le_bytes().to_vec();
    f.extend((0..len as u64).map(|i| (i.wrapping_mul(31) ^ tag) as u8));
    f
}

/// A generator of the test's own draws.
struct Draw(u64);

impl Draw {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % n
    }
}

const LIMIT: Duration = Duration::from_millis(20);
const BOUNDS: Bounds = Bounds {
    read: 4 << 10,
    out: 4 << 10,
};
const STALL: Duration = Duration::from_millis(2);

/// One client's queue: waits on its ops, keeping every completion it has not asked for yet.
struct Q<R: Runtime> {
    rt: R,
    io: R::Io,
    done: Vec<Completion>,
}

impl<R: Runtime> Q<R> {
    fn new(rt: &R) -> Q<R> {
        Q {
            rt: rt.clone(),
            io: rt.io(),
            done: Vec::new(),
        }
    }

    /// Returns a completion of one of `tickets`, waiting for one.
    fn next(&mut self, tickets: &[Ticket]) -> Completion {
        loop {
            while let Some(c) = self.io.poll() {
                self.done.push(c);
            }
            if let Some(i) = self.done.iter().position(|c| tickets.contains(&c.ticket)) {
                return self.done.remove(i);
            }
            self.rt.park();
        }
    }

    fn run(&mut self, op: Op) -> Result<Done, IoError> {
        let t = self.io.submit(op);
        self.next(&[t]).result
    }

    fn connect(&mut self, addr: &Addr) -> SocketId {
        let Ok(Done::Connected { socket }) = self.run(Op::Connect { addr: addr.clone() }) else {
            panic!("the client connects");
        };
        socket
    }

    fn close(&mut self, socket: SocketId) {
        assert_eq!(Ok(Done::Closed), self.run(Op::CloseSocket { socket }));
    }
}

/// How a client's stream ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Ended {
    got: Vec<u8>,
    /// `Ok` at the end of the stream, else the error of a `Recv`.
    end: Option<Result<(), IoError>>,
    at: Option<Instant>,
    send_failed: Option<IoError>,
}

/// How a client sends and receives.
#[derive(Clone, Copy, Debug)]
struct Plan {
    /// Whether it shuts its sending side once it has sent everything.
    shut: bool,
    /// How long it sends nothing once the reply to the first frame has come back, and that
    /// frame's length.
    pause: Option<(Duration, usize)>,
    /// The most it waits before each `Recv`.
    slow: Duration,
}

const PLAIN: Plan = Plan {
    shut: false,
    pause: None,
    slow: Duration::ZERO,
};

/// Send `sent` while receiving into the result, both in flight at once, then shut the sending
/// side as `plan` says and receive until the stream ends.
fn exchange<R: Runtime>(
    q: &mut Q<R>,
    socket: SocketId,
    sent: &[u8],
    plan: Plan,
    draw: &mut Draw,
) -> Ended {
    let mut c = Client {
        socket,
        sent,
        plan,
        at: 0,
        send: None,
        recv: None,
        shut: None,
        nap: None,
        napped: false,
        held: None,
        paused: false,
        e: Ended::default(),
    };
    loop {
        c.submit(q, draw);
        let waits: Vec<Ticket> = [c.send, c.recv, c.shut, c.nap, c.held]
            .into_iter()
            .flatten()
            .collect();
        if waits.is_empty() {
            return c.e;
        }
        let done = q.next(&waits);
        c.take(q, done);
    }
}

/// One client's stream and the ops it has in flight.
struct Client<'a> {
    socket: SocketId,
    sent: &'a [u8],
    plan: Plan,
    /// The bytes of `sent` sent, one past them once the sending side is shut.
    at: usize,
    send: Option<Ticket>,
    recv: Option<Ticket>,
    shut: Option<Ticket>,
    /// The wait before the next `Recv`.
    nap: Option<Ticket>,
    napped: bool,
    /// The pause in sending.
    held: Option<Ticket>,
    paused: bool,
    e: Ended,
}

impl Client<'_> {
    fn submit<R: Runtime>(&mut self, q: &mut Q<R>, draw: &mut Draw) {
        let socket = self.socket;
        let idle = self.send.is_none() && self.held.is_none() && self.shut.is_none();
        if idle && self.e.send_failed.is_none() {
            let at = self.at;
            if at < self.sent.len() {
                let end = self.sent.len().min(at + (2 << 10));
                let buf = AlignedBuf::from_slice(&self.sent[at..end]);
                let bytes = 0..end - at;
                self.send = Some(q.io.submit(Op::Send { socket, buf, bytes }));
            } else if at == self.sent.len() && self.plan.shut {
                let how = Shut::Send;
                self.shut = Some(q.io.submit(Op::Shutdown { socket, how }));
                self.at += 1;
            }
        }
        if self.recv.is_none() && self.nap.is_none() && self.e.end.is_none() {
            let wait = Duration::from_nanos(draw.below(self.plan.slow.as_nanos() as u64 + 1));
            if wait.is_zero() || std::mem::take(&mut self.napped) {
                let buf = AlignedBuf::zeroed(2 << 10);
                self.recv = Some(q.io.submit(Op::Recv { socket, buf }));
            } else {
                let at = q.rt.now() + wait;
                self.nap = Some(q.io.submit(Op::Timer { at }));
            }
        }
    }

    fn take<R: Runtime>(&mut self, q: &mut Q<R>, c: Completion) {
        let e = &mut self.e;
        if Some(c.ticket) == self.send {
            self.send = None;
            match c.result {
                Ok(Done::Sent(n)) => self.at += n,
                Err(err) => e.send_failed = Some(err),
                other => panic!("a Send gave {other:?}"),
            }
        } else if Some(c.ticket) == self.recv {
            self.recv = None;
            match c.result {
                Ok(Done::Received(0)) => e.end = Some(Ok(())),
                Ok(Done::Received(n)) => e.got.extend_from_slice(&c.buf.unwrap()[..n]),
                Err(err) => e.end = Some(Err(err)),
                other => panic!("a Recv gave {other:?}"),
            }
            if e.end.is_some() {
                e.at = Some(q.rt.now());
            }
            if let Some((p, first)) = self.plan.pause
                && !self.paused
                && e.got.len() >= first
            {
                self.paused = true;
                self.held = Some(q.io.submit(Op::Timer { at: q.rt.now() + p }));
            }
        } else if Some(c.ticket) == self.shut {
            self.shut = None;
            assert!(
                matches!(c.result, Ok(Done::Shut) | Err(IoError::Reset)),
                "a Shutdown gave {:?}",
                c.result
            );
        } else if Some(c.ticket) == self.nap {
            self.nap = None;
            self.napped = true;
        } else {
            self.held = None;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// Frames echoed, with a pause past the handshake limit after the first.
    Echo { pause: bool },
    /// No whole first frame: nothing or part of one.
    Silent { part: usize },
    /// One frame, then it waits until the server shuts down.
    Linger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    Delay,
    Short,
    Reset,
    Drop,
    /// A partition between the clients and the server from a drawn time before the handshake
    /// limit, held for a drawn time, past the stall limit for some draws.
    Partition,
}

impl Fault {
    fn faults(self) -> NetFaults {
        let base = NetFaults {
            delay: (Duration::from_micros(1), Duration::from_micros(500)),
            stall_limit: STALL,
            ..NetFaults::default()
        };
        match self {
            Fault::Delay | Fault::Partition => base,
            Fault::Short => NetFaults { short: 0.5, ..base },
            Fault::Reset => NetFaults {
                reset: 0.02,
                ..base
            },
            Fault::Drop => NetFaults { drop: 0.02, ..base },
        }
    }

    fn fails(self) -> bool {
        matches!(self, Fault::Reset | Fault::Drop | Fault::Partition)
    }
}

/// What a run of [`serve`] reached.
#[derive(Debug, Default)]
struct Reached {
    whole: [usize; 3],
    failed: [usize; 3],
    paused_past_limit: usize,
    calls_beside_waiting: usize,
    stalled: usize,
    backpressure: usize,
}

fn kind_index(k: Kind) -> usize {
    match k {
        Kind::Echo { .. } => 0,
        Kind::Silent { .. } => 1,
        Kind::Linger => 2,
    }
}

/// A call that records when it ran and wakes `main`.
struct Note {
    ran: Arc<Mutex<Option<Instant>>>,
    rt: SimRuntime,
    main: ThreadId,
}

impl Resumable for Note {
    fn run(&mut self, _: &Waker) -> Step {
        *self.ran.lock().unwrap() = Some(self.rt.now());
        self.rt.unpark(self.main);
        Step::Done
    }

    fn stop(self: Box<Self>, why: Stopped) {
        panic!("the call stopped with {why:?}");
    }

    fn fatal(self: Box<Self>, failure: FatalIo) {
        panic!("the call failed with {failure}");
    }
}

/// Wait until `count` reaches `n`.
fn await_count(rt: &SimRuntime, count: &AtomicUsize, n: usize) {
    while count.load(Ordering::Acquire) < n {
        rt.park();
    }
}

fn sleep(q: &mut Q<SimRuntime>, d: Duration) {
    let at = q.rt.now() + d;
    assert_eq!(Ok(Done::Fired), q.run(Op::Timer { at }));
}

/// One client's kind, when it started, what it sent and expects back, and how its stream ended.
#[derive(Debug)]
struct Seen {
    kind: Kind,
    from: Instant,
    sent: Vec<u8>,
    e: Ended,
}

/// Run a client of `kind` against `addr`, calling `ready` once it has connected.
fn client(
    rt: &SimRuntime,
    kind: Kind,
    i: usize,
    draw: &mut Draw,
    addr: &Addr,
    ready: &dyn Fn(),
) -> Seen {
    rt.set_node(Node(1));
    let mut q = Q::new(rt);
    let from = rt.now();
    let socket = q.connect(addr);
    ready();
    let (sent, e) = match kind {
        Kind::Echo { pause } => {
            let frames: Vec<Vec<u8>> = (0..4 + draw.below(8))
                .map(|f| frame(1 + draw.below(2000) as usize, f))
                .collect();
            let plan = Plan {
                shut: true,
                pause: pause.then_some((LIMIT * 3 / 2, frames[0].len())),
                slow: Duration::from_micros(draw.below(300)),
            };
            let sent = frames.concat();
            let e = exchange(&mut q, socket, &sent, plan, draw);
            (sent, e)
        }
        Kind::Silent { part } => {
            let at = from + LIMIT * 4;
            let guard = q.io.submit(Op::Timer { at });
            let e = exchange(&mut q, socket, &frame(8, 0)[..part], PLAIN, draw);
            assert_eq!(Ok(Done::Fired), q.next(&[guard]).result);
            (Vec::new(), e)
        }
        Kind::Linger => {
            let f = frame(64, i as u64);
            let e = exchange(&mut q, socket, &f, PLAIN, draw);
            (f, e)
        }
    };
    q.close(socket);
    Seen {
        kind,
        from,
        sent,
        e,
    }
}

/// What a run of [`serve`] observed: when its call ran and its server shut down, the most bytes
/// a connection held, the sockets left open and each client.
#[derive(Debug, Default)]
struct Run {
    ran: Option<Instant>,
    down: Option<Instant>,
    most: usize,
    open: Option<usize>,
    seen: Vec<Seen>,
}

/// Admit a call on `sched` and wait for it to run. Returns when it ran.
fn call(rt: &SimRuntime, sched: &Scheduler<SimRuntime>) -> Instant {
    let entry = Entry {
        caller: Caller::Process,
        priority: Priority::Regular,
        rank: 0,
        start: rt.now(),
        bytes: 0,
        deadline: None,
    };
    let ran = Arc::new(Mutex::new(None));
    let note = Note {
        ran: ran.clone(),
        rt: rt.clone(),
        main: rt.current(),
    };
    sched
        .admit(entry, Box::new(note))
        .expect("the call is admitted");
    loop {
        let at = *ran.lock().unwrap();
        if let Some(at) = at {
            return at;
        }
        rt.park();
    }
}

/// Serve the clients of `seed` under `fault`.
fn serve(seed: u64, fault: Fault) -> Run {
    let mut draw = Draw(seed);
    let workers = 1 + draw.below(2) as usize;
    let kinds: Vec<Kind> = (0..3 + draw.below(4))
        .map(|_| match draw.below(4) {
            0 | 1 => Kind::Echo {
                pause: draw.below(4) != 0,
            },
            2 => Kind::Silent {
                part: draw.below(6) as usize,
            },
            _ => Kind::Linger,
        })
        .chain([Kind::Silent { part: 0 }, Kind::Linger])
        .collect();
    let cut = Duration::from_micros(draw.below(LIMIT.as_micros() as u64 / 2));
    let partition = Duration::from_micros(200 + draw.below(4000));
    let out = Arc::new(Mutex::new(Run::default()));
    let run = out.clone();
    Sim::new(seed, Config::default()).run(move |rt| {
        rt.set_net_faults(fault.faults());
        let sched = Unwound::new(Scheduler::start(rt.clone(), workers));
        let server = Server::new(
            rt.clone(),
            sched.get().clone(),
            || Box::new(Echo::default()),
        );
        let server = Unwound::new(server);
        let settings = Settings {
            handshake: LIMIT,
            bounds: BOUNDS,
            ..Settings::default()
        };
        let at = Endpoint::Unix(PathBuf::from("/run/adtb/loop.sock"));
        let addr = (server.get().listen(at, settings)).expect("the server listens");
        let main = rt.current();
        let started = Arc::new(AtomicUsize::new(0));
        let (mut finishing, mut lingering) = (Vec::new(), Vec::new());
        for (i, kind) in kinds.iter().copied().enumerate() {
            let (rt2, addr, run, started) =
                (rt.clone(), addr.clone(), run.clone(), started.clone());
            let mut draw = Draw(seed ^ ((i as u64 + 1) << 32));
            let t = rt.spawn(&format!("client {i}"), move || {
                let ready = || {
                    started.fetch_add(1, Ordering::AcqRel);
                    rt2.unpark(main);
                };
                let seen = client(&rt2, kind, i, &mut draw, &addr, &ready);
                run.lock().unwrap().seen.push(seen);
            });
            match kind {
                Kind::Linger => lingering.push(t),
                _ => finishing.push(t),
            }
        }
        await_count(&rt, &started, kinds.len());
        run.lock().unwrap().ran = Some(call(&rt, sched.get()));
        if fault == Fault::Partition {
            let mut q = Q::new(&rt);
            sleep(&mut q, cut);
            rt.partition(&[Node(0)], &[Node(1)]);
            sleep(&mut q, partition);
            rt.heal();
        }
        for t in finishing {
            rt.join(t);
        }
        run.lock().unwrap().down = Some(rt.now());
        server.get().shutdown(Duration::from_millis(5));
        run.lock().unwrap().most = server.get().most_held();
        for t in lingering {
            rt.join(t);
        }
        run.lock().unwrap().open = Some(rt.open_sockets());
    });
    std::mem::take(&mut *out.lock().unwrap())
}

/// Check each client's outcome of `run` under `fault`, counting what it reached.
fn judge(seed: u64, fault: Fault, run: Run, reached: &mut Reached) {
    let ran = run.ran.expect("the call ran");
    let down = run.down.expect("the server shut down");
    let most = run.most;
    assert_eq!(
        Some(0),
        run.open,
        "seed {seed} {fault:?}: a socket is left open"
    );
    assert!(
        most <= BOUNDS.read + BOUNDS.out,
        "seed {seed} {fault:?}: a connection held {most} bytes"
    );
    reached.backpressure += usize::from(most >= BOUNDS.out);
    for Seen {
        kind,
        from,
        sent,
        e,
    } in run.seen
    {
        let at = e
            .at
            .unwrap_or_else(|| panic!("seed {seed} {fault:?} {kind:?}: the stream did not end"));
        let k = kind_index(kind);
        assert!(
            e.send_failed.is_none_or(|err| err == IoError::Reset),
            "seed {seed} {fault:?} {kind:?}: {e:?}"
        );
        assert!(
            sent.starts_with(&e.got),
            "seed {seed} {fault:?} {kind:?}: the replies are no prefix of the frames sent"
        );
        let failed = e.send_failed.is_some() || e.end == Some(Err(IoError::Reset));
        match e.end {
            Some(Ok(())) if !failed => {
                assert_eq!(
                    sent.len(),
                    e.got.len(),
                    "seed {seed} {fault:?} {kind:?}: the stream ended early"
                );
                match kind {
                    Kind::Silent { .. } => assert!(
                        at >= from + LIMIT,
                        "seed {seed} {fault:?}: a silent connection closed before the limit"
                    ),
                    Kind::Linger => assert!(
                        at >= down,
                        "seed {seed} {fault:?}: a lingering connection closed before shutdown"
                    ),
                    Kind::Echo { pause } => {
                        reached.paused_past_limit += usize::from(pause && at >= from + LIMIT);
                    }
                }
                reached.whole[k] += 1;
            }
            Some(_) if failed && fault.fails() => {
                reached.failed[k] += 1;
                reached.stalled += usize::from(fault == Fault::Partition);
            }
            end => panic!("seed {seed} {fault:?} {kind:?}: ended {end:?}, {e:?}"),
        }
        if let Kind::Silent { .. } = kind {
            assert!(
                ran < from + LIMIT,
                "seed {seed} {fault:?}: the call ran only after a silent connection's limit"
            );
        }
    }
    reached.calls_beside_waiting += 1;
}

const FAULTS: [Fault; 5] = [
    Fault::Delay,
    Fault::Short,
    Fault::Reset,
    Fault::Drop,
    Fault::Partition,
];

#[test]
fn connections_on_the_workers_echo_in_order_or_fail_with_reset_and_close_at_their_limits() {
    let mut reached = Reached::default();
    let floors = |r: &Reached| {
        r.whole.iter().any(|&n| n < 4)
            || r.failed.iter().any(|&n| n < 4)
            || r.paused_past_limit < 4
            || r.stalled < 4
            || r.backpressure < 4
    };
    profile::draw_until(profile::sweep(0..8), 8..200, &mut |seed| {
        for fault in FAULTS {
            judge(seed, fault, serve(seed, fault), &mut reached);
        }
        floors(&reached)
    });
    for (i, kind) in ["echo", "silent", "linger"].iter().enumerate() {
        profile::assert_reached(&format!("{kind} whole"), reached.whole[i], 4);
        profile::assert_reached(&format!("{kind} failed"), reached.failed[i], 4);
    }
    profile::assert_reached("echo paused past the limit", reached.paused_past_limit, 4);
    profile::assert_reached("partition failures", reached.stalled, 4);
    profile::assert_reached("an outbound buffer full", reached.backpressure, 4);
    profile::assert_reached(
        "calls beside waiting connections",
        reached.calls_beside_waiting,
        8,
    );
}

/// Serve one echo client at `at` on `backend`, then shut down.
fn real(backend: Backend, dir: &Scratch, at: Endpoint) {
    let rt = OsRuntime::new(dir.path(), backend);
    let sched = Scheduler::start(rt.clone(), 2);
    let server = Server::new(rt.clone(), sched, || Box::new(Echo::default()));
    let addr = server
        .listen(at, Settings::default())
        .expect("the server listens");
    let mut q = Q::new(&rt);
    let socket = q.connect(&addr);
    let sent: Vec<u8> = (0..6).flat_map(|i| frame(3000 * i + 1, i as u64)).collect();
    let plan = Plan {
        shut: true,
        ..PLAIN
    };
    let e = exchange(&mut q, socket, &sent, plan, &mut Draw(1));
    assert_eq!(
        (sent.len(), Some(Ok(()))),
        (e.got.len(), e.end),
        "{backend:?}"
    );
    assert_eq!(sent, e.got, "{backend:?}");
    q.close(socket);
    server.shutdown(Duration::from_secs(1));
}

#[test]
fn the_loop_serves_a_real_connection_and_shuts_down_clean_on_each_backend() {
    let backends = [Some(Backend::Pool { threads: 2 }), backends::uring(8)];
    for backend in backends.into_iter().flatten() {
        let dir = Scratch::new("worker_loop", "real");
        let sockets = Scratch::short("worker-loop");
        real(backend, &dir, Endpoint::Unix(sockets.socket("s.sock")));
    }
}

/// A connection whose first step submits ops before, between and after waits for the device, each
/// wait handing on the completions that arrived, and which ends once every op has completed.
struct Waits {
    rt: SimRuntime,
    /// The waits of the first step, `true` for a wait and `false` for an op.
    order: Vec<bool>,
    sent: Option<usize>,
    done: usize,
    ended: Arc<AtomicUsize>,
    main: ThreadId,
}

impl Connection<SimRuntime> for Waits {
    fn step(&mut self, cx: &mut Cx<'_, SimRuntime>) -> bool {
        self.done += cx.completions().len();
        if self.sent.is_none() {
            let mut device = Q::new(&self.rt);
            for wait in &self.order {
                if *wait {
                    sleep(&mut device, 4 * STALL);
                    adtb_sys::worker::hand_on();
                } else {
                    cx.submit(Op::Timer {
                        at: cx.now() + STALL,
                    });
                }
            }
            self.sent = Some(self.order.iter().filter(|w| !**w).count());
        }
        let ended = self.sent == Some(self.done);
        if ended {
            self.ended.fetch_add(1, Ordering::AcqRel);
            self.rt.unpark(self.main);
        }
        ended
    }

    fn fatal(&mut self, failure: FatalIo) {
        panic!("no op of the connection fails: {failure}");
    }
}

/// The ops of a connection complete whatever the order in which its step submits them and waits
/// for the device.
#[test]
fn a_step_submits_ops_and_waits_for_the_device_in_any_order() {
    const LENGTH: u32 = 4;
    let mut early = 0;
    for bits in 0..1u32 << LENGTH {
        let order: Vec<bool> = (0..LENGTH).map(|i| bits >> i & 1 == 1).collect();
        early += usize::from(order.windows(2).any(|w| w == [false, true]));
        let outcome = Sim::new(u64::from(bits), Config::default()).run(move |rt| {
            let sched = Scheduler::start(rt.clone(), 2);
            let ended = Arc::new(AtomicUsize::new(0));
            let conn = Waits {
                rt: rt.clone(),
                order,
                sent: None,
                done: 0,
                ended: ended.clone(),
                main: rt.current(),
            };
            let attached = sched.attach(Box::new(conn));
            let _linked = attached.unwrap_or_else(|_| panic!("the scheduler has shut down"));
            await_count(&rt, &ended, 1);
            sched.shutdown();
        });
        assert_eq!(adtb_sim::Outcome::Finished, outcome, "order {bits:04b}");
    }
    profile::assert_reached("an op submitted before a wait", early, 8);
}

/// Where and when a step ran.
type Ran = Arc<Mutex<Option<(ThreadId, Instant)>>>;

fn ran(rt: &SimRuntime, at: &Ran) {
    *at.lock().unwrap() = Some((rt.current(), rt.now()));
}

/// Nap until `at` names a step that ran. Returns it.
fn after(rt: &SimRuntime, at: &Ran) -> (ThreadId, Instant) {
    let mut q = Q::new(rt);
    loop {
        let found = *at.lock().unwrap();
        if let Some(found) = found {
            return found;
        }
        sleep(&mut q, Duration::from_micros(50));
    }
}

/// A connection whose first step submits a timer due in [`STALL`] and whose next ends it.
struct Timed {
    rt: SimRuntime,
    submitted: Ran,
    completed: Ran,
}

impl Connection<SimRuntime> for Timed {
    fn step(&mut self, cx: &mut Cx<'_, SimRuntime>) -> bool {
        if cx.completions().is_empty() {
            let at = cx.now() + STALL;
            cx.submit(Op::Timer { at });
            ran(&self.rt, &self.submitted);
            return false;
        }
        ran(&self.rt, &self.completed);
        true
    }

    fn fatal(&mut self, failure: FatalIo) {
        panic!("no op of the connection fails: {failure}");
    }
}

/// A connection whose one step waits for the log to be durable.
struct Flushes {
    rt: SimRuntime,
    pager: Pager<SimRuntime>,
    began: Ran,
    ended: Ran,
}

impl Connection<SimRuntime> for Flushes {
    fn step(&mut self, _: &mut Cx<'_, SimRuntime>) -> bool {
        ran(&self.rt, &self.began);
        self.pager.flush_log();
        ran(&self.rt, &self.ended);
        true
    }

    fn fatal(&mut self, failure: FatalIo) {
        panic!("no flush fails: {failure}");
    }
}

/// A completion for one connection that arrives on the queue of a worker asleep behind another
/// thread's flush of the log runs its connection on an idle worker before the flush ends.
#[test]
fn a_completion_reaching_a_worker_asleep_behind_a_flush_runs_its_connection_during_the_flush() {
    for seed in 0..profile::count(4) {
        let outcome = Sim::new(seed, Config::default()).run(move |rt| {
            let pager = Pager::create(rt.clone(), &Options::new("waits.adt")).expect("create");
            let sched = Scheduler::start(rt.clone(), 2);
            let [busy, submitted, completed, began, ended, led] =
                std::array::from_fn(|_| Ran::default());
            let (rt2, busy2, began2) = (rt.clone(), busy.clone(), began.clone());
            // Keeps the second worker busy until the first one waits for the flush.
            sched.submit(Box::new(move || {
                ran(&rt2, &busy2);
                after(&rt2, &began2);
            }));
            after(&rt, &busy);
            let timed = Timed {
                rt: rt.clone(),
                submitted: submitted.clone(),
                completed: completed.clone(),
            };
            pager.commit(1, &[], |_| {}).expect("the commit appends");
            let force = Match::kind(OpKind::Sync).containing("-log/");
            rt.plan(adtb_sim::Plan::new().rule(force, Action::Slow(20 * STALL)));
            let (rt2, leading, led2) = (rt.clone(), pager.clone(), led.clone());
            let leader = rt.spawn("leader", move || {
                leading.flush_log();
                ran(&rt2, &led2);
            });
            sleep(&mut Q::new(&rt), STALL);
            pager.commit(2, &[], |_| {}).expect("the commit appends");
            let flushes = Flushes {
                rt: rt.clone(),
                pager,
                began: began.clone(),
                ended: ended.clone(),
            };
            let attach = |conn: Box<dyn Connection<SimRuntime>>| {
                (sched.attach(conn)).unwrap_or_else(|_| panic!("the scheduler has shut down"))
            };
            let _timed = attach(Box::new(timed));
            let (worker, sent) = after(&rt, &submitted);
            let _flushes = attach(Box::new(flushes));
            let (asleep, from) = after(&rt, &began);
            let (by, at) = after(&rt, &completed);
            rt.join(leader);
            let (_, led) = after(&rt, &led);
            assert!(led < after(&rt, &ended).1, "seed {seed}: it waited");
            assert_eq!(worker, asleep, "seed {seed}: the waiting worker's queue");
            assert_ne!(worker, by, "seed {seed}: another worker ran it");
            assert!(from < sent + STALL, "seed {seed}: the wait began first");
            assert!(at < sent + 5 * STALL, "seed {seed}: {at:?} after {sent:?}");
            sched.shutdown();
        });
        assert_eq!(adtb_sim::Outcome::Finished, outcome, "seed {seed}");
    }
}

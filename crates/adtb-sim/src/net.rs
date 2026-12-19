//! Run the socket ops of a simulated process over a network held in memory.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use adtb_sys::runtime::{Addr, AlignedBuf, Creds, Done, IoError, Op, Peer, Shut, SocketId, Ticket};

use crate::Trace;
use crate::plan::Injected;
use crate::rng::Rng;
use crate::sim::{Event, ticket};

/// A machine of the simulated network. Every thread runs on node 0 until its run names another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Node(pub u32);

/// The faults the network injects into socket ops, drawn from a generator of its own.
#[derive(Clone, Debug, PartialEq)]
pub struct NetFaults {
    /// The range of delays, drawn per `Send`, before its bytes arrive.
    pub delay: (Duration, Duration),
    /// The chance that a `Recv` or `Send` moves a count drawn from one to all it could.
    pub short: f64,
    /// The chance that a `Recv` or `Send` resets its connection.
    pub reset: f64,
    /// The chance that a `Send` starts its connection dropping: the bytes of it and every later
    /// `Send` go nowhere, and the connection resets after a stall drawn from `stall`.
    pub drop: f64,
    pub stall: (Duration, Duration),
    /// How long a connection may be held by a partition before it resets.
    pub stall_limit: Duration,
}

impl Default for NetFaults {
    fn default() -> NetFaults {
        NetFaults {
            delay: (Duration::from_micros(10), Duration::from_micros(200)),
            short: 0.0,
            reset: 0.0,
            drop: 0.0,
            stall: (Duration::from_millis(1), Duration::from_millis(50)),
            stall_limit: Duration::from_secs(10),
        }
    }
}

/// The bytes each direction of a connection holds, sent and not yet received.
const BUFFER: usize = 64 << 10;

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).expect("a duration within the clock's range")
}

/// The network of one simulation: its fault policy, generator and user table, and the sockets of
/// the running process.
pub(crate) struct Net {
    rng: Rng,
    faults: NetFaults,
    users: BTreeMap<u32, String>,
    creds: Creds,
    nodes: BTreeMap<usize, Node>,
    socks: Vec<Option<Sock>>,
    names: BTreeMap<String, usize>,
    conns: Vec<Conn>,
    parked: Vec<Event>,
    partitions: Vec<Partition>,
}

enum Sock {
    Listener {
        name: String,
        node: Node,
        backlog: VecDeque<usize>,
    },
    Stream {
        conn: usize,
        end: usize,
    },
}

/// One connection: end 0 connected, end 1 was accepted.
struct Conn {
    name: String,
    nodes: [Node; 2],
    peer: Peer,
    /// The bytes from each end to the other.
    flow: [Flow; 2],
    /// Each end that shut its receiving side or closed.
    deaf: [bool; 2],
    /// Each end that shut its sending side or closed.
    shut: [bool; 2],
    closed: [bool; 2],
    reset: bool,
    /// When a dropping connection resets.
    dropping: Option<u64>,
}

#[derive(Default)]
struct Flow {
    chunks: VecDeque<(u64, Vec<u8>)>,
    held: usize,
    /// When the end of the stream arrives, once the sender shut its side.
    end: Option<u64>,
    last: u64,
}

impl Conn {
    /// Shut the sending side of `end`: its peer receives what was sent, then the end of the
    /// stream, unless the connection drops it.
    fn end(&mut self, end: usize, now: u64) {
        self.shut[end] = true;
        if self.dropping.is_none() {
            let flow = &mut self.flow[end];
            flow.end.get_or_insert(flow.last.max(now));
        }
    }
}

struct Partition {
    a: BTreeSet<Node>,
    b: BTreeSet<Node>,
    since: u64,
}

/// What became of an op the network ran.
pub(crate) enum Ran {
    Done(Event, Result<Done, IoError>),
    /// It waits; the network holds it, or queued it again.
    Waits,
}

/// The queues of the simulation an op the network wakes goes back to.
pub(crate) struct Queues<'a> {
    pub(crate) events: &'a mut BTreeMap<(u64, u64), Event>,
    pub(crate) held: &'a mut Vec<Event>,
    pub(crate) trace: &'a mut Trace,
    pub(crate) now: u64,
}

impl Queues<'_> {
    fn queue(&mut self, due: u64, event: Event) {
        self.events.insert((due, event.ticket), event);
    }
}

fn name_of(addr: &Addr) -> String {
    match addr {
        Addr::Unix(path) => path.to_string_lossy().into_owned(),
        Addr::Tcp(a) => a.to_string(),
    }
}

impl Net {
    pub(crate) fn new(rng: Rng) -> Net {
        Net {
            rng,
            faults: NetFaults::default(),
            users: BTreeMap::new(),
            creds: Creds {
                uid: 1000,
                gid: 1000,
                pid: 1,
            },
            nodes: BTreeMap::new(),
            socks: Vec::new(),
            names: BTreeMap::new(),
            conns: Vec::new(),
            parked: Vec::new(),
            partitions: Vec::new(),
        }
    }

    /// Close every socket and free every address, as the end of a process does.
    pub(crate) fn end_process(&mut self, process: u64) {
        self.nodes.clear();
        self.socks.clear();
        self.names.clear();
        self.conns.clear();
        self.parked.clear();
        self.partitions.clear();
        self.users.clear();
        self.creds = Creds {
            uid: 1000,
            gid: 1000,
            pid: i32::try_from(process).unwrap_or(i32::MAX),
        };
    }

    pub(crate) fn set_node(&mut self, thread: usize, node: Node) {
        self.nodes.insert(thread, node);
    }

    pub(crate) fn set_user(&mut self, uid: u32, name: &str) {
        self.users.insert(uid, name.to_owned());
    }

    fn node(&self, thread: usize) -> Node {
        self.nodes.get(&thread).copied().unwrap_or(Node(0))
    }

    /// Returns the address `op` names, as plans match it: a `Listen`'s or `Connect`'s, and for
    /// an op on a socket, the address its listener was asked for or it connected to.
    pub(crate) fn path_of(&self, op: &Op) -> Option<String> {
        match op {
            Op::Listen { addr } | Op::Connect { addr } => Some(name_of(addr)),
            Op::Accept { socket }
            | Op::Recv { socket, .. }
            | Op::Send { socket, .. }
            | Op::Shutdown { socket, .. }
            | Op::CloseSocket { socket } => match self.socks.get(socket.get() as usize)? {
                Some(Sock::Listener { name, .. }) => Some(name.clone()),
                Some(Sock::Stream { conn, .. }) => Some(self.conns[*conn].name.clone()),
                None => None,
            },
            _ => None,
        }
    }

    fn sock(&self, socket: SocketId) -> &Sock {
        self.socks
            .get(socket.get() as usize)
            .and_then(Option::as_ref)
            .unwrap_or_else(|| panic!("{socket:?} is not open in this process"))
    }

    fn stream(&self, socket: SocketId) -> (usize, usize) {
        match self.sock(socket) {
            Sock::Stream { conn, end } => (*conn, *end),
            Sock::Listener { .. } => panic!("{socket:?} is a listening socket"),
        }
    }

    fn open(&mut self, sock: Sock) -> SocketId {
        self.socks.push(Some(sock));
        SocketId::new(self.socks.len() - 1)
    }

    fn cut(&self, a: Node, b: Node) -> Option<u64> {
        self.partitions
            .iter()
            .filter(|p| {
                (p.a.contains(&a) && p.b.contains(&b)) || (p.a.contains(&b) && p.b.contains(&a))
            })
            .map(|p| p.since)
            .min()
    }

    /// Cut every path between `a` and `b` from `now` until [`Net::heal`].
    pub(crate) fn partition(&mut self, a: &[Node], b: &[Node], now: u64) {
        self.partitions.push(Partition {
            a: a.iter().copied().collect(),
            b: b.iter().copied().collect(),
            since: now,
        });
    }

    /// End every partition: what waited on one crosses in order, and a connection held past the
    /// stall limit resets.
    pub(crate) fn heal(&mut self, q: &mut Queues<'_>) {
        let limit = nanos(self.faults.stall_limit);
        for c in 0..self.conns.len() {
            let [a, b] = self.conns[c].nodes;
            if self.cut(a, b).is_some_and(|since| since + limit <= q.now) {
                self.reset(c);
            }
        }
        self.partitions.clear();
        self.wake_all(q);
    }

    /// Reset every connection to the listener at `addr`.
    pub(crate) fn reset_to(&mut self, addr: &Addr, q: &mut Queues<'_>) {
        let name = name_of(addr);
        for c in 0..self.conns.len() {
            if self.conns[c].name == name {
                self.reset(c);
            }
        }
        self.wake_all(q);
    }

    fn reset(&mut self, conn: usize) {
        let c = &mut self.conns[conn];
        c.reset = true;
        c.dropping = None;
        for flow in &mut c.flow {
            flow.chunks.clear();
            flow.held = 0;
        }
    }

    /// Queue again, due now, every op the network holds; each waits again unless it can go on.
    fn wake_all(&mut self, q: &mut Queues<'_>) {
        for event in std::mem::take(&mut self.parked) {
            q.queue(q.now, event);
        }
    }

    /// Queue again, due now, every op the network holds on a socket of `conn`, or on the
    /// listening socket `listener`.
    fn wake(&mut self, q: &mut Queues<'_>, conn: Option<usize>, listener: Option<usize>) {
        let parked = std::mem::take(&mut self.parked);
        let (woken, kept): (Vec<Event>, Vec<Event>) = parked.into_iter().partition(|e| {
            let on_conn = conn.is_some_and(|c| self.conn_of(&e.op).is_some_and(|(x, _)| x == c));
            let on_listener = listener.is_some_and(
                |l| matches!(&e.op, Op::Accept { socket } if socket.get() as usize == l),
            );
            on_conn || on_listener
        });
        self.parked = kept;
        for event in woken {
            q.queue(q.now, event);
        }
    }

    /// Run `event`, a network op due now.
    pub(crate) fn run(&mut self, mut event: Event, q: &mut Queues<'_>) -> Ran {
        let me = self.node(event.submitter);
        let injected = event.injected.take();
        let short = match injected {
            Some(Injected::Fail(error)) => {
                if error == IoError::Reset
                    && let Some((conn, _)) = self.conn_of(&event.op)
                {
                    self.reset(conn);
                    self.wake(q, Some(conn), None);
                }
                return Ran::Done(event, Err(error));
            }
            Some(Injected::Short(most)) => Some(most),
            Some(other) => unreachable!("{other:?} is planned only for a write"),
            None => None,
        };
        let result = match &mut event.op {
            Op::Listen { addr } => Some(self.listen(addr, me)),
            Op::Accept { socket } => self.accept(*socket),
            Op::Connect { addr } => self.connect(addr, me, q),
            Op::Recv { socket, buf } => {
                let (conn, end) = self.stream(*socket);
                self.recv(conn, end, buf, short, q)
            }
            Op::Send { socket, buf, bytes } => {
                let (conn, end) = self.stream(*socket);
                self.send(conn, end, &buf[bytes.clone()], short, q)
            }
            Op::Shutdown { socket, how } => Some(self.shutdown(*socket, *how, q)),
            Op::CloseSocket { socket } => Some(self.close(*socket, q)),
            Op::UserName { uid } => Some(
                self.users
                    .get(uid)
                    .map(|n| Done::UserName(n.clone()))
                    .ok_or(IoError::NotFound),
            ),
            op => unreachable!("{:?} is not run by the network", op.kind()),
        };
        match result {
            Some(result) => Ran::Done(event, result),
            None => self.wait(event, q),
        }
    }

    /// Hold `event` until the network wakes it, or queue it again at the next arrival on its
    /// connection.
    fn wait(&mut self, event: Event, q: &mut Queues<'_>) -> Ran {
        let due = match &event.op {
            Op::Recv { socket, .. } => {
                let (conn, end) = self.stream(*socket);
                let c = &self.conns[conn];
                let flow = &c.flow[1 - end];
                let next = flow.chunks.front().map(|(at, _)| *at).or(flow.end);
                let cut = self.cut(c.nodes[0], c.nodes[1]).is_some();
                c.dropping.or(next.filter(|_| !cut))
            }
            Op::Send { socket, .. } => self.conns[self.stream(*socket).0].dropping,
            _ => None,
        };
        let now = q.now;
        match due {
            Some(due) => {
                trace!(q.trace, "  waits until {due}");
                q.queue(due.max(now), event);
            }
            None => {
                trace!(q.trace, "  waits on its peer");
                self.parked.push(event);
            }
        }
        Ran::Waits
    }

    fn conn_of(&self, op: &Op) -> Option<(usize, usize)> {
        match op {
            Op::Recv { socket, .. } | Op::Send { socket, .. } | Op::Shutdown { socket, .. } => {
                match self.socks.get(socket.get() as usize)? {
                    Some(Sock::Stream { conn, end }) => Some((*conn, *end)),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn listen(&mut self, addr: &mut Addr, node: Node) -> Result<Done, IoError> {
        match addr {
            Addr::Unix(path) if !path.is_absolute() => return Err(IoError::Failed),
            Addr::Tcp(a) if a.port() == 0 => {
                let free = (1..=u16::MAX).find(|port| {
                    !self
                        .names
                        .contains_key(&SocketAddr::new(a.ip(), *port).to_string())
                });
                a.set_port(free.ok_or(IoError::Full)?);
            }
            _ => {}
        }
        let name = name_of(addr);
        if self.names.contains_key(&name) {
            return Err(IoError::Exists);
        }
        let socket = self.open(Sock::Listener {
            name: name.clone(),
            node,
            backlog: VecDeque::new(),
        });
        self.names.insert(name, socket.get() as usize);
        Ok(Done::Listening {
            socket,
            addr: addr.clone(),
        })
    }

    fn accept(&mut self, socket: SocketId) -> Option<Result<Done, IoError>> {
        let Some(Some(Sock::Listener { backlog, .. })) = self.socks.get_mut(socket.get() as usize)
        else {
            panic!("{socket:?} is not a listening socket");
        };
        let conn = backlog.pop_front()?;
        let peer = self.conns[conn].peer;
        let socket = self.open(Sock::Stream { conn, end: 1 });
        Some(Ok(Done::Accepted { socket, peer }))
    }

    fn connect(
        &mut self,
        addr: &Addr,
        me: Node,
        q: &mut Queues<'_>,
    ) -> Option<Result<Done, IoError>> {
        let name = name_of(addr);
        let Some(&listener) = self.names.get(&name) else {
            return Some(Err(match addr {
                Addr::Unix(_) => IoError::NotFound,
                Addr::Tcp(_) => IoError::Refused,
            }));
        };
        let Some(Sock::Listener { node, .. }) = &self.socks[listener] else {
            unreachable!("a name is held by a listening socket");
        };
        let node = *node;
        if self.cut(me, node).is_some() {
            return None;
        }
        let conn = self.conns.len();
        let peer = match addr {
            Addr::Unix(_) => Peer::Unix(self.creds),
            Addr::Tcp(_) => {
                let [hi, lo] = u16::try_from(me.0).unwrap_or(u16::MAX).to_be_bytes();
                let port = 49152 + u16::try_from(conn % 16384).expect("a port offset fits");
                Peer::Tcp(SocketAddr::V4(SocketAddrV4::new(
                    Ipv4Addr::new(10, 0, hi, lo),
                    port,
                )))
            }
        };
        self.conns.push(Conn {
            name,
            nodes: [me, node],
            peer,
            flow: [Flow::default(), Flow::default()],
            deaf: [false; 2],
            shut: [false; 2],
            closed: [false; 2],
            reset: false,
            dropping: None,
        });
        let Some(Sock::Listener { backlog, .. }) = &mut self.socks[listener] else {
            unreachable!("a name is held by a listening socket");
        };
        backlog.push_back(conn);
        self.wake(q, None, Some(listener));
        let socket = self.open(Sock::Stream { conn, end: 0 });
        Some(Ok(Done::Connected { socket }))
    }

    /// Reset `conn` once a partition has held it past the stall limit or its drop has stalled,
    /// or, when `draw` is set, when the reset fault strikes. Returns whether it is reset.
    fn struck(&mut self, conn: usize, draw: bool, q: &mut Queues<'_>) -> bool {
        let c = &self.conns[conn];
        let stalled = self
            .cut(c.nodes[0], c.nodes[1])
            .is_some_and(|since| since + nanos(self.faults.stall_limit) <= q.now);
        let dropped = c.dropping.is_some_and(|at| at <= q.now);
        if !c.reset && (stalled || dropped || (draw && self.rng.chance(self.faults.reset))) {
            trace!(q.trace, "  connection {conn} resets");
            self.reset(conn);
            self.wake(q, Some(conn), None);
        }
        self.conns[conn].reset
    }

    fn count(&mut self, most: usize, short: Option<usize>) -> usize {
        let most = short.map_or(most, |s| s.min(most));
        if most > 1 && self.rng.chance(self.faults.short) {
            self.rng.between(1, most as u64) as usize
        } else {
            most
        }
    }

    fn recv(
        &mut self,
        conn: usize,
        end: usize,
        buf: &mut [u8],
        short: Option<usize>,
        q: &mut Queues<'_>,
    ) -> Option<Result<Done, IoError>> {
        if self.struck(conn, false, q) {
            return Some(Err(IoError::Reset));
        }
        let c = &self.conns[conn];
        if self.cut(c.nodes[0], c.nodes[1]).is_some() {
            return c.deaf[end].then_some(Ok(Done::Received(0)));
        }
        let flow = &c.flow[1 - end];
        let arrived: usize = flow
            .chunks
            .iter()
            .take_while(|(at, _)| *at <= q.now)
            .map(|(_, b)| b.len())
            .sum();
        if arrived == 0 {
            let ended = flow.chunks.is_empty() && flow.end.is_some_and(|at| at <= q.now);
            return (ended || c.deaf[end]).then_some(Ok(Done::Received(0)));
        }
        if self.struck(conn, true, q) {
            return Some(Err(IoError::Reset));
        }
        let n = self.count(arrived.min(buf.len()), short);
        let flow = &mut self.conns[conn].flow[1 - end];
        let mut at = 0;
        while at < n {
            let (_, chunk) = flow.chunks.front_mut().expect("arrived bytes are held");
            let take = chunk.len().min(n - at);
            buf[at..at + take].copy_from_slice(&chunk[..take]);
            chunk.drain(..take);
            if chunk.is_empty() {
                flow.chunks.pop_front();
            }
            at += take;
        }
        flow.held -= n;
        self.wake(q, Some(conn), None);
        Some(Ok(Done::Received(n)))
    }

    fn send(
        &mut self,
        conn: usize,
        end: usize,
        bytes: &[u8],
        short: Option<usize>,
        q: &mut Queues<'_>,
    ) -> Option<Result<Done, IoError>> {
        let c = &self.conns[conn];
        if c.closed[1 - end] || c.shut[end] || self.struck(conn, false, q) {
            return Some(Err(IoError::Reset));
        }
        let dropping = self.conns[conn].dropping.is_some();
        let room = BUFFER - self.conns[conn].flow[end].held;
        if room == 0 && !dropping {
            return None;
        }
        if self.struck(conn, true, q) {
            return Some(Err(IoError::Reset));
        }
        if !dropping && self.rng.chance(self.faults.drop) {
            let (lo, hi) = self.faults.stall;
            let at = q.now + self.rng.between(nanos(lo), nanos(hi));
            trace!(q.trace, "  connection {conn} drops until {at}");
            self.conns[conn].dropping = Some(at);
            self.wake(q, Some(conn), None);
        }
        if self.conns[conn].dropping.is_some() {
            return Some(Ok(Done::Sent(self.count(bytes.len(), short))));
        }
        let n = self.count(bytes.len().min(room), short);
        let (lo, hi) = self.faults.delay;
        let at = q.now + self.rng.between(nanos(lo), nanos(hi));
        let flow = &mut self.conns[conn].flow[end];
        flow.last = flow.last.max(at);
        flow.chunks.push_back((flow.last, bytes[..n].to_vec()));
        flow.held += n;
        self.wake(q, Some(conn), None);
        Some(Ok(Done::Sent(n)))
    }

    fn shutdown(
        &mut self,
        socket: SocketId,
        how: Shut,
        q: &mut Queues<'_>,
    ) -> Result<Done, IoError> {
        let (conn, end) = self.stream(socket);
        self.conns[conn].end(end, q.now);
        let c = &mut self.conns[conn];
        if how == Shut::Both {
            c.deaf[end] = true;
        }
        self.wake(q, Some(conn), None);
        Ok(Done::Shut)
    }

    fn close(&mut self, socket: SocketId, q: &mut Queues<'_>) -> Result<Done, IoError> {
        let sock = self.socks[socket.get() as usize]
            .take()
            .unwrap_or_else(|| panic!("{socket:?} is not open in this process"));
        match sock {
            Sock::Listener { name, backlog, .. } => {
                self.names.remove(&name);
                for conn in backlog {
                    self.reset(conn);
                    self.wake(q, Some(conn), None);
                }
            }
            Sock::Stream { conn, end } => {
                let c = &mut self.conns[conn];
                c.closed[end] = true;
                c.deaf[end] = true;
                if c.flow[1 - end].held > 0 {
                    self.reset(conn);
                } else {
                    c.end(end, q.now);
                }
                self.wake(q, Some(conn), None);
            }
        }
        Ok(Done::Closed)
    }

    /// Returns why `op` breaks the precondition of a `CloseSocket`, when it closes a socket that
    /// an op the network holds or one of `pending` is on.
    pub(crate) fn busy<'a>(
        &self,
        op: &Op,
        mut pending: impl Iterator<Item = &'a Event>,
    ) -> Option<String> {
        let Op::CloseSocket { socket } = op else {
            return None;
        };
        let on = |e: &&Event| match &e.op {
            Op::Accept { socket: s }
            | Op::Recv { socket: s, .. }
            | Op::Send { socket: s, .. }
            | Op::Shutdown { socket: s, .. } => s == socket,
            _ => false,
        };
        let busy = self.parked.iter().find(on).or_else(|| pending.find(on))?;
        Some(format!(
            "{socket:?} is closed with a {:?} of thread {} in flight on it",
            busy.op.kind(),
            busy.submitter
        ))
    }

    /// Returns how many sockets are open.
    pub(crate) fn open_sockets(&self) -> usize {
        self.socks.iter().flatten().count()
    }

    /// Returns the ops the network holds, as a deadlock or an end of run names them.
    pub(crate) fn describe(&self, of: impl Fn(&Event) -> bool) -> String {
        let mut out = String::new();
        for e in self.parked.iter().filter(|e| of(e)) {
            let path = self.path_of(&e.op).unwrap_or_default();
            let sep = if out.is_empty() { "" } else { ", " };
            write!(
                out,
                "{sep}{:?} {path:?} of thread {}",
                e.op.kind(),
                e.submitter
            )
            .expect("a string accepts every write");
        }
        out
    }

    /// Withdraw the op `target` from the network, the queues and the held ops. Returns it, or
    /// `None` when it has completed.
    pub(crate) fn withdraw(&mut self, target: Ticket, q: &mut Queues<'_>) -> Option<Event> {
        let is = |e: &Event| ticket(e.ticket) == target;
        if let Some(i) = self.parked.iter().position(is) {
            return Some(self.parked.remove(i));
        }
        if let Some(i) = q.held.iter().position(is) {
            return Some(q.held.remove(i));
        }
        let key = q.events.iter().find(|(_, e)| is(e)).map(|(k, _)| *k)?;
        q.events.remove(&key)
    }
}

impl crate::SimRuntime {
    /// Run the calling thread on `node` from now on.
    pub fn set_node(&self, node: Node) {
        self.on_net(|net, _, me| net.set_node(me, node));
    }

    /// Return `creds` to every later `Accept` of a Unix connection.
    pub fn set_creds(&self, creds: Creds) {
        self.on_net(|net, _, _| net.creds = creds);
    }

    /// Answer a `UserName` of `uid` with `name` from now on.
    pub fn set_user(&self, uid: u32, name: &str) {
        self.on_net(|net, _, _| net.set_user(uid, name));
    }

    /// Inject `faults` into socket ops from now on, in this run and later ones.
    pub fn set_net_faults(&self, faults: NetFaults) {
        self.on_net(|net, _, _| net.faults = faults);
    }

    /// Carry nothing between the nodes of `a` and those of `b` until [`SimRuntime::heal`].
    ///
    /// [`SimRuntime::heal`]: crate::SimRuntime::heal
    pub fn partition(&self, a: &[Node], b: &[Node]) {
        self.on_net(|net, q, _| net.partition(a, b, q.now));
    }

    /// End every partition.
    pub fn heal(&self) {
        self.on_net(|net, q, _| net.heal(q));
    }

    /// Returns how many sockets of the process are open.
    pub fn open_sockets(&self) -> usize {
        self.on_net(|net, _, _| net.open_sockets())
    }

    /// Reset every connection to the listener at `addr`.
    pub fn reset_connections_to(&self, addr: &Addr) {
        self.on_net(|net, q, _| net.reset_to(addr, q));
    }
}

/// Returns the buffer `op` hands back and the bytes a `Send` or `Recv` moved, given `result`.
pub(crate) fn returned(
    op: Op,
    result: &Result<Done, IoError>,
) -> (Option<AlignedBuf>, Option<Vec<u8>>) {
    match (op, result) {
        (Op::Recv { buf, .. }, Ok(Done::Received(n))) => {
            let moved = buf[..*n].to_vec();
            (Some(buf), Some(moved))
        }
        (Op::Send { buf, bytes, .. }, Ok(Done::Sent(n))) => {
            let moved = buf[bytes.start..bytes.start + n].to_vec();
            (Some(buf), Some(moved))
        }
        (Op::Recv { buf, .. } | Op::Send { buf, .. }, _) => (Some(buf), Some(Vec::new())),
        _ => (None, None),
    }
}

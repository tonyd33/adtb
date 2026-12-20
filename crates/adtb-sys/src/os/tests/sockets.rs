use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::os::{Backend, OsIo, OsRuntime};
use crate::runtime::{
    Addr, AlignedBuf, Completion, Creds, Done, Io, IoError, Op, Peer, Runtime, Shut, SocketId,
    Ticket,
};

/// A directory under the host's temporary directory that this test owns, removed when dropped.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("adtb-sock-{}-{n}", std::process::id()));
        std::fs::create_dir(&path).expect("a fresh socket directory");
        Dir(path)
    }

    fn unix(&self, name: &str) -> Addr {
        Addr::Unix(self.0.join(name))
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0)
            && !std::thread::panicking()
        {
            panic!("the socket directory is not removed: {e}");
        }
    }
}

fn loopback() -> Addr {
    Addr::Tcp(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
}

/// Returns the backends the host runs: the pool, and io_uring unless the host refuses it and
/// `ADTB_URING` is `absent`.
fn backends() -> Vec<Backend> {
    let uring = Backend::Uring { entries: 8 };
    let mut out = vec![Backend::Pool { threads: 2 }];
    match OsRuntime::try_new(std::env::temp_dir(), uring) {
        Ok(_) => out.push(uring),
        Err(_) if std::env::var("ADTB_URING").as_deref() == Ok("absent") => {}
        Err(e) => panic!("{e}; set ADTB_URING=absent on a host without io_uring"),
    }
    out
}

/// One queue of a runtime, driven from the test's thread.
struct Q {
    rt: OsRuntime,
    io: OsIo,
    done: HashMap<Ticket, Completion>,
    order: Vec<Ticket>,
}

/// How many times a wait parks for [`NAP`] before it fails.
const NAPS: u32 = 400;
const NAP: Duration = Duration::from_millis(50);

impl Q {
    fn new(backend: Backend, dir: &Dir) -> Q {
        let rt = OsRuntime::new(&dir.0, backend);
        let io = rt.io();
        Q {
            rt,
            io,
            done: HashMap::new(),
            order: Vec::new(),
        }
    }

    fn submit(&mut self, op: Op) -> Ticket {
        self.io.submit(op)
    }

    fn drain(&mut self) {
        while let Some(c) = self.io.poll() {
            self.order.push(c.ticket);
            self.done.insert(c.ticket, c);
        }
    }

    fn wait(&mut self, t: Ticket) -> Completion {
        for _ in 0..NAPS {
            self.drain();
            if let Some(c) = self.done.remove(&t) {
                return c;
            }
            std::thread::park_timeout(NAP);
        }
        panic!("{t:?} did not complete in {NAPS} naps");
    }

    /// Returns the next completion of `tickets` to arrive.
    fn any(&mut self, tickets: &[Ticket]) -> Completion {
        for _ in 0..NAPS {
            self.drain();
            if let Some(t) = tickets.iter().find(|t| self.done.contains_key(t)) {
                return self.done.remove(t).expect("a completion found is held");
            }
            std::thread::park_timeout(NAP);
        }
        panic!("none of {tickets:?} completed in {NAPS} naps");
    }

    fn run(&mut self, op: Op) -> Result<Done, IoError> {
        let t = self.submit(op);
        self.wait(t).result
    }

    fn listen(&mut self, addr: Addr) -> (SocketId, Addr) {
        match self.run(Op::Listen { addr }) {
            Ok(Done::Listening { socket, addr }) => (socket, addr),
            other => panic!("a Listen gave {other:?}"),
        }
    }

    /// Returns a connected pair through `listener` at `addr`: the connecting socket, the
    /// accepted one and its peer.
    fn pair(&mut self, listener: SocketId, addr: &Addr) -> (SocketId, SocketId, Peer) {
        let accept = self.submit(Op::Accept { socket: listener });
        let client = match self.run(Op::Connect { addr: addr.clone() }) {
            Ok(Done::Connected { socket }) => socket,
            other => panic!("a Connect gave {other:?}"),
        };
        match self.wait(accept).result {
            Ok(Done::Accepted { socket, peer }) => (client, socket, peer),
            other => panic!("an Accept gave {other:?}"),
        }
    }

    fn close(&mut self, socket: SocketId) {
        assert_eq!(Ok(Done::Closed), self.run(Op::CloseSocket { socket }));
    }

    fn send(&mut self, socket: SocketId, bytes: &[u8]) -> Result<Done, IoError> {
        let op = Op::Send {
            socket,
            buf: AlignedBuf::from_slice(bytes),
            bytes: 0..bytes.len(),
        };
        self.run(op)
    }

    fn recv(&mut self, socket: SocketId, len: usize) -> (Vec<u8>, Result<Done, IoError>) {
        let t = self.submit(Op::Recv {
            socket,
            buf: AlignedBuf::zeroed(len),
        });
        let c = self.wait(t);
        let buf = c.buf.expect("a Recv returns its buffer");
        let got = match c.result {
            Ok(Done::Received(n)) => buf[..n].to_vec(),
            _ => Vec::new(),
        };
        (got, c.result)
    }

    /// Returns every byte `socket` receives up to the end of its peer's stream.
    fn recv_to_end(&mut self, socket: SocketId) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            match self.recv(socket, 4096) {
                (_, Ok(Done::Received(0))) => return out,
                (got, Ok(Done::Received(_))) => out.extend(got),
                other => panic!("a Recv gave {other:?}"),
            }
        }
    }
}

/// Run `body` on every backend over a Unix socket and over TCP loopback, naming the case in
/// each assertion through the label it is given.
fn each(body: impl Fn(&mut Q, &Dir, Addr, &str)) {
    let mut cases = 0;
    for backend in backends() {
        for unix in [true, false] {
            let dir = Dir::new();
            let mut q = Q::new(backend, &dir);
            let addr = if unix { dir.unix("s.sock") } else { loopback() };
            let label = format!("{backend:?} unix={unix}");
            body(&mut q, &dir, addr, &label);
            cases += 1;
        }
    }
    assert!(cases >= 2, "the pool ran over both transports");
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 7 % 251) as u8).collect()
}

#[test]
#[cfg_attr(miri, ignore = "Miri runs no sockets")]
fn a_stream_arrives_in_order_whole_under_short_counts() {
    each(|q, _, addr, label| {
        let (listener, addr) = q.listen(addr);
        let (client, server, _) = q.pair(listener, &addr);
        let sent = pattern(4 << 20);
        let chunk = 256 << 10;
        let (mut at, mut got) = (0, Vec::new());
        let mut short_recvs = 0;
        let mut send = Some(q.submit(Op::Send {
            socket: client,
            buf: AlignedBuf::from_slice(&sent[..chunk]),
            bytes: 0..chunk,
        }));
        let mut recv = q.submit(Op::Recv {
            socket: server,
            buf: AlignedBuf::zeroed(1 << 20),
        });
        while got.len() < sent.len() {
            let live: Vec<Ticket> = send.into_iter().chain([recv]).collect();
            let c = q.any(&live);
            let buf = c.buf.expect("a Send or Recv returns its buffer");
            match c.result {
                Ok(Done::Sent(n)) => {
                    assert!(n > 0, "{label}: a Send moves a byte");
                    at += n;
                    send = (at < sent.len()).then(|| {
                        let end = sent.len().min(at + chunk);
                        q.submit(Op::Send {
                            socket: client,
                            buf: AlignedBuf::from_slice(&sent[at..end]),
                            bytes: 0..end - at,
                        })
                    });
                }
                Ok(Done::Received(n)) => {
                    assert!(n > 0, "{label}: the stream ended before its last byte");
                    short_recvs += usize::from(n < buf.len());
                    got.extend_from_slice(&buf[..n]);
                    recv = q.submit(Op::Recv {
                        socket: server,
                        buf,
                    });
                }
                other => panic!("{label}: {other:?}"),
            }
        }
        assert!(
            sent == got,
            "{label}: the bytes received differ from those sent"
        );
        assert!(short_recvs >= 1, "{label}: no Recv was short");
        assert_eq!(
            Ok(Done::Shut),
            q.run(Op::Shutdown {
                socket: client,
                how: Shut::Both
            })
        );
        assert!(
            matches!(q.wait(recv).result, Ok(Done::Received(0))),
            "{label}: the end of the stream"
        );
        for s in [client, server, listener] {
            q.close(s);
        }
    });
}

#[test]
#[cfg_attr(miri, ignore = "Miri runs no sockets")]
fn the_end_of_a_stream_follows_every_byte_sent_before_shutdown() {
    each(|q, _, addr, label| {
        let (listener, addr) = q.listen(addr);
        let (client, server, _) = q.pair(listener, &addr);
        assert_eq!(Ok(Done::Sent(5)), q.send(client, b"hello"), "{label}");
        assert_eq!(
            Ok(Done::Shut),
            q.run(Op::Shutdown {
                socket: client,
                how: Shut::Send
            })
        );
        assert_eq!(b"hello".to_vec(), q.recv_to_end(server), "{label}");
        assert_eq!(
            Ok(Done::Sent(3)),
            q.send(server, b"bye"),
            "{label}: the other way stays open"
        );
        assert_eq!(b"bye".to_vec(), q.recv(client, 16).0, "{label}");
        for s in [client, server, listener] {
            q.close(s);
        }
    });
}

#[test]
#[cfg_attr(miri, ignore = "Miri runs no sockets")]
fn a_peer_closing_with_bytes_unread_resets_the_connection() {
    each(|q, _, addr, label| {
        let (listener, addr) = q.listen(addr);
        let (client, server, _) = q.pair(listener, &addr);
        assert_eq!(Ok(Done::Sent(4)), q.send(client, b"lost"), "{label}");
        q.close(server);
        assert_eq!(Err(IoError::Reset), q.recv(client, 16).1, "{label}: Recv");
        for s in [client, listener] {
            q.close(s);
        }
    });
}

#[test]
#[cfg_attr(miri, ignore = "Miri runs no sockets")]
fn shutting_both_sides_completes_the_ops_in_flight() {
    each(|q, _, addr, label| {
        let (listener, addr) = q.listen(addr);
        let (client, server, _) = q.pair(listener, &addr);
        let recv = q.submit(Op::Recv {
            socket: server,
            buf: AlignedBuf::zeroed(16),
        });
        assert_eq!(
            Ok(Done::Shut),
            q.run(Op::Shutdown {
                socket: server,
                how: Shut::Both
            })
        );
        let r = q.wait(recv).result;
        assert!(
            matches!(r, Ok(Done::Received(0)) | Err(IoError::Reset)),
            "{label}: {r:?}"
        );
        for s in [client, server, listener] {
            q.close(s);
        }
    });
}

/// Returns the completions of `target` and its `Cancel`, asserting the target's arrives first.
fn cancel(q: &mut Q, target: Ticket, label: &str) -> Result<Done, IoError> {
    let cancel = q.submit(Op::Cancel { target });
    let settled = q.wait(cancel);
    assert_eq!(Ok(Done::Settled), settled.result, "{label}");
    let target_at = q.order.iter().position(|t| *t == target);
    let cancel_at = q.order.iter().position(|t| *t == cancel);
    assert!(
        target_at < cancel_at,
        "{label}: the target completes before its Cancel"
    );
    q.wait(target).result
}

#[test]
#[cfg_attr(miri, ignore = "Miri runs no sockets")]
fn a_cancel_takes_a_waiting_accept_or_recv_and_the_listener_accepts_again() {
    each(|q, _, addr, label| {
        let (listener, addr) = q.listen(addr);
        let accept = q.submit(Op::Accept { socket: listener });
        assert_eq!(
            Err(IoError::Canceled),
            cancel(q, accept, label),
            "{label}: Accept"
        );
        let (client, server, _) = q.pair(listener, &addr);
        let recv = q.submit(Op::Recv {
            socket: server,
            buf: AlignedBuf::zeroed(16),
        });
        assert_eq!(
            Err(IoError::Canceled),
            cancel(q, recv, label),
            "{label}: Recv"
        );
        let done = q.submit(Op::Cancel { target: recv });
        assert_eq!(
            Ok(Done::Settled),
            q.wait(done).result,
            "{label}: a Cancel of a completed op"
        );
        for s in [client, server, listener] {
            q.close(s);
        }
    });
}

/// Returns a TCP listener on loopback whose accept queue is full, so a connect to it waits,
/// with its address and the connection that fills it.
fn full_listener() -> (OwnedFd, SocketAddr, std::net::TcpStream) {
    let std = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a loopback listener");
    let addr = std.local_addr().expect("its address");
    let fd = OwnedFd::from(std);
    // SAFETY: listen takes no pointers.
    assert_eq!(0, unsafe { libc::listen(fd.as_raw_fd(), 0) });
    let filler = std::net::TcpStream::connect(addr).expect("the one connection the queue holds");
    (fd, addr, filler)
}

#[test]
#[cfg_attr(miri, ignore = "Miri runs no sockets")]
fn a_cancel_takes_a_waiting_connect() {
    for backend in backends() {
        let dir = Dir::new();
        let mut q = Q::new(backend, &dir);
        let (_listener, addr, _filler) = full_listener();
        let connect = q.submit(Op::Connect {
            addr: Addr::Tcp(addr),
        });
        let label = format!("{backend:?}");
        assert_eq!(
            Err(IoError::Canceled),
            cancel(&mut q, connect, &label),
            "{label}"
        );
    }
}

#[test]
#[cfg_attr(miri, ignore = "Miri runs no sockets")]
fn an_accepted_unix_socket_carries_the_peers_credentials() {
    each(|q, _, addr, label| {
        let unix = matches!(addr, Addr::Unix(_));
        let (listener, addr) = q.listen(addr);
        let (client, server, peer) = q.pair(listener, &addr);
        let me = Creds {
            // SAFETY: getuid takes no pointers and cannot fail.
            uid: unsafe { libc::getuid() },
            // SAFETY: getgid takes no pointers and cannot fail.
            gid: unsafe { libc::getgid() },
            pid: i32::try_from(std::process::id()).expect("a pid fits an i32"),
        };
        if unix {
            assert_eq!(Peer::Unix(me), peer, "{label}");
        } else {
            assert!(
                matches!(peer, Peer::Tcp(a) if a.ip() == Ipv4Addr::LOCALHOST),
                "{label}: {peer:?}"
            );
        }
        for s in [client, server, listener] {
            q.close(s);
        }
    });
}

#[test]
#[cfg_attr(miri, ignore = "Miri runs no sockets")]
fn every_tcp_socket_is_set_nodelay() {
    for backend in backends() {
        let dir = Dir::new();
        let mut q = Q::new(backend, &dir);
        let (listener, addr) = q.listen(loopback());
        let (client, server, _) = q.pair(listener, &addr);
        for s in [client, server] {
            let fd = q.rt.backend.sockets().get(s).fd();
            let on: libc::c_int =
                super::get(fd, libc::IPPROTO_TCP, libc::TCP_NODELAY).expect("the option reads");
            assert_eq!(1, on, "{backend:?} {s:?}");
        }
        for s in [client, server, listener] {
            q.close(s);
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "Miri runs no sockets")]
fn a_unix_path_is_replaced_only_when_nobody_accepts_on_it() {
    for backend in backends() {
        let dir = Dir::new();
        let mut q = Q::new(backend, &dir);
        let addr = dir.unix("s.sock");
        let (live, _) = q.listen(addr.clone());
        assert_eq!(
            Err(IoError::Exists),
            q.run(Op::Listen { addr: addr.clone() }),
            "{backend:?}: live"
        );
        q.close(live);
        assert_eq!(
            Err(IoError::Refused),
            q.run(Op::Connect { addr: addr.clone() }),
            "{backend:?}: a stale path"
        );
        let (again, _) = q.listen(addr.clone());
        q.close(again);
        let file = dir.0.join("file");
        std::fs::write(&file, b"").expect("a regular file");
        assert_eq!(
            Err(IoError::Exists),
            q.run(Op::Listen {
                addr: Addr::Unix(file)
            }),
            "{backend:?}: a regular file"
        );
    }
}

#[test]
#[cfg_attr(miri, ignore = "Miri runs no sockets")]
fn a_connect_with_nobody_listening_fails_by_transport() {
    for backend in backends() {
        let dir = Dir::new();
        let mut q = Q::new(backend, &dir);
        assert_eq!(
            Err(IoError::NotFound),
            q.run(Op::Connect {
                addr: dir.unix("absent")
            }),
            "{backend:?}"
        );
        let (listener, addr) = q.listen(loopback());
        q.close(listener);
        assert_eq!(
            Err(IoError::Refused),
            q.run(Op::Connect { addr }),
            "{backend:?}"
        );
        assert_eq!(
            Err(IoError::Failed),
            q.run(Op::Listen {
                addr: Addr::Unix(PathBuf::from("relative.sock"))
            }),
            "{backend:?}: a relative path"
        );
    }
}

/// Returns the name `getent passwd` gives user `uid`, `None` when it finds none.
fn host_user(uid: u32) -> Option<String> {
    let out = std::process::Command::new("getent")
        .args(["passwd", &uid.to_string()])
        .output()
        .expect("getent runs");
    match out.status.code() {
        Some(0) => {
            let line = String::from_utf8(out.stdout).expect("getent prints UTF-8");
            let name = line.split(':').next().expect("a passwd entry has a name");
            Some(name.to_owned())
        }
        Some(2) => None,
        other => panic!("getent passwd {uid} ended with {other:?}"),
    }
}

/// The ids of a user the host names and of one it does not.
const NAMED: u32 = 0;
const UNNAMED: u32 = 4_000_000_000;

#[test]
#[cfg_attr(miri, ignore = "Miri reads no user database")]
fn a_user_name_is_the_hosts() {
    let named = host_user(NAMED).expect("the host names uid 0");
    assert_eq!(None, host_user(UNNAMED), "the host names no uid {UNNAMED}");
    for backend in backends() {
        let dir = Dir::new();
        let mut q = Q::new(backend, &dir);
        assert_eq!(
            Ok(Done::UserName(named.clone())),
            q.run(Op::UserName { uid: NAMED })
        );
        assert_eq!(Err(IoError::NotFound), q.run(Op::UserName { uid: UNNAMED }));
    }
}

const CHILD: &str = "ADTB_SYS_SOCKET_CHILD";

/// The child of `a_send_to_a_failed_connection_raises_no_signal` and
/// `no_socket_reaches_a_spawned_process`; passes at once in any other process.
#[test]
fn socket_child() {
    match std::env::var(CHILD).as_deref() {
        Ok("sigpipe") => send_until_reset(),
        Ok("fds") => {
            let sockets = std::fs::read_dir("/proc/self/fd")
                .expect("the process's descriptors")
                .filter_map(|e| std::fs::read_link(e.expect("an entry").path()).ok())
                .filter(|l| l.to_string_lossy().starts_with("socket:"))
                .count();
            println!("sockets inherited: {sockets}");
        }
        _ => {}
    }
}

fn send_until_reset() {
    // SAFETY: restoring the default action of SIGPIPE touches no memory.
    assert_ne!(libc::SIG_ERR, unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL)
    });
    for backend in backends() {
        let dir = Dir::new();
        let mut q = Q::new(backend, &dir);
        let (listener, addr) = q.listen(loopback());
        let (client, server, _) = q.pair(listener, &addr);
        q.close(server);
        let mut sends = 0;
        let r = loop {
            sends += 1;
            match q.send(client, b"after") {
                Ok(Done::Sent(_)) if sends < 100 => {}
                r => break r,
            }
        };
        assert_eq!(Err(IoError::Reset), r, "{backend:?} after {sends} sends");
        for s in [client, listener] {
            q.close(s);
        }
    }
    println!("no signal");
}

fn child(mode: &str) -> std::process::Output {
    std::process::Command::new(std::env::current_exe().expect("the test binary"))
        .args(["--exact", "os::sockets::tests::socket_child", "--nocapture"])
        .env(CHILD, mode)
        .output()
        .expect("the child starts")
}

#[test]
#[cfg_attr(miri, ignore = "Miri spawns no process")]
fn a_send_to_a_failed_connection_raises_no_signal() {
    let out = child("sigpipe");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{:?}\n{stdout}\n{stderr}", out.status);
    assert!(stdout.lines().any(|l| l == "no signal"), "{stdout}");
}

#[test]
#[cfg_attr(miri, ignore = "Miri spawns no process")]
fn no_socket_reaches_a_spawned_process() {
    for backend in backends() {
        let dir = Dir::new();
        let mut q = Q::new(backend, &dir);
        let (unix, unix_addr) = q.listen(dir.unix("s.sock"));
        let (tcp, tcp_addr) = q.listen(loopback());
        let (a, b, _) = q.pair(unix, &unix_addr);
        let (c, d, _) = q.pair(tcp, &tcp_addr);
        let out = child("fds");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{backend:?}: {stdout}");
        assert!(
            stdout.lines().any(|l| l == "sockets inherited: 0"),
            "{backend:?}: {stdout}"
        );
        for s in [a, b, c, d, unix, tcp] {
            q.close(s);
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "Miri runs no sockets")]
fn a_socket_op_waiting_on_its_peer_holds_no_backend_thread() {
    let uring = backends()
        .into_iter()
        .filter(|b| matches!(b, Backend::Uring { .. }));
    for backend in [Backend::Pool { threads: 1 }].into_iter().chain(uring) {
        let dir = Dir::new();
        let mut q = Q::new(backend, &dir);
        let (listener, addr) = q.listen(loopback());
        let (client, server, _) = q.pair(listener, &addr);
        let recvs: Vec<Ticket> = [client, server]
            .into_iter()
            .map(|socket| {
                q.submit(Op::Recv {
                    socket,
                    buf: AlignedBuf::zeroed(16),
                })
            })
            .collect();
        let accept = q.submit(Op::Accept { socket: listener });
        let dir_op = Op::CreateDir {
            dir: "d".to_owned(),
        };
        assert_eq!(Ok(Done::Created), q.run(dir_op), "{backend:?}");
        let listed = q.run(Op::List { dir: String::new() });
        assert_eq!(
            Ok(Done::Listed(vec!["d".to_owned()])),
            listed,
            "{backend:?}"
        );
        let removed = q.run(Op::RemoveDir {
            path: "d".to_owned(),
        });
        assert_eq!(Ok(Done::Removed), removed, "{backend:?}");
        assert_eq!(
            Ok(Done::UserName(
                host_user(NAMED).expect("the host names uid 0")
            )),
            q.run(Op::UserName { uid: NAMED })
        );
        assert_eq!(
            Err(IoError::Canceled),
            cancel(&mut q, accept, "accept"),
            "{backend:?}"
        );
        assert_eq!(
            Ok(Done::Shut),
            q.run(Op::Shutdown {
                socket: client,
                how: Shut::Both
            })
        );
        assert_eq!(
            Ok(Done::Shut),
            q.run(Op::Shutdown {
                socket: server,
                how: Shut::Both
            })
        );
        for t in recvs {
            let r = q.wait(t).result;
            assert!(
                matches!(r, Ok(Done::Received(0)) | Err(IoError::Reset)),
                "{backend:?}: {r:?}"
            );
        }
        for s in [client, server, listener] {
            q.close(s);
        }
    }
}

//! The simulated network: a seed replays it, its faults keep a stream's bytes in order or fail it
//! with `Reset`, and a wait across a connection that nothing can end fails the run.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adtb::runtime::{
    Addr, AlignedBuf, Clock, Completion, Creds, Done, Entropy, Io, IoError, Op, OpKind, Peer,
    Runtime, Shut, SocketId, Threads,
};
use adtb_sim::{Action, Config, Match, NetFaults, Node, Plan, Planned, Sim, SimRuntime};
use adtb_testkit::profile;

fn complete(rt: &SimRuntime, io: &mut <SimRuntime as Runtime>::Io, op: Op) -> Completion {
    let ticket = io.submit(op);
    loop {
        if let Some(c) = io.poll() {
            assert_eq!(ticket, c.ticket);
            return c;
        }
        rt.park();
    }
}

fn done(rt: &SimRuntime, io: &mut <SimRuntime as Runtime>::Io, op: Op) -> Result<Done, IoError> {
    complete(rt, io, op).result
}

fn sleep(rt: &SimRuntime, io: &mut <SimRuntime as Runtime>::Io, d: Duration) {
    let at = rt.now() + d;
    assert_eq!(Ok(Done::Fired), done(rt, io, Op::Timer { at }));
}

fn server_addr() -> Addr {
    Addr::Unix(PathBuf::from("/run/adtb/server.sock"))
}

const STREAM: usize = 24 << 10;
const CHUNK: usize = 4 << 10;

fn pattern() -> Vec<u8> {
    (0..STREAM).map(|i| (i * 7 % 251) as u8).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    Delay,
    Short,
    Reset,
    Drop,
    /// A partition shorter than the stall limit.
    Partition,
    /// A partition held past the stall limit.
    Stall,
}

impl Fault {
    fn faults(self) -> NetFaults {
        let base = NetFaults {
            delay: (Duration::from_micros(1), Duration::from_millis(2)),
            ..NetFaults::default()
        };
        match self {
            Fault::Delay | Fault::Partition => base,
            Fault::Short => NetFaults { short: 0.5, ..base },
            Fault::Reset => NetFaults {
                reset: 0.05,
                ..base
            },
            Fault::Drop => NetFaults { drop: 0.05, ..base },
            Fault::Stall => NetFaults {
                stall_limit: Duration::from_millis(1),
                ..base
            },
        }
    }
}

/// What one stream across the network came to.
#[derive(Debug, Default, PartialEq, Eq)]
struct Stream {
    got: Vec<u8>,
    /// How the receiver's stream ended: `Ok` at its end, else the error.
    ended: Option<Result<(), IoError>>,
    /// The error a `Send` of the sender failed with.
    send_failed: Option<IoError>,
    short: usize,
}

/// Send [`pattern`] from a client on node 1 to a server on node 0 under `fault`, then shut the
/// client's side; with a partition, cut the nodes apart once a drawn count of chunks has been
/// sent, until a drawn time after the last.
fn exchange(sim: &mut Sim, fault: Fault) -> Stream {
    let out = Arc::new(Mutex::new(Stream::default()));
    let seen = Arc::clone(&out);
    sim.run(move |rt| {
        rt.set_net_faults(fault.faults());
        let mut io = rt.io();
        let Ok(Done::Listening {
            socket: listener,
            addr,
        }) = done(
            &rt,
            &mut io,
            Op::Listen {
                addr: server_addr(),
            },
        )
        else {
            panic!("the listener starts");
        };
        let server = rt.clone();
        let into = Arc::clone(&seen);
        let receiver = rt.spawn("server", move || receive(&server, listener, &into));
        rt.set_node(Node(1));
        let Ok(Done::Connected { socket }) = done(&rt, &mut io, Op::Connect { addr }) else {
            panic!("the client connects");
        };
        let failed = send(&rt, &mut io, socket, fault, &seen);
        seen.lock().unwrap().send_failed = failed;
        assert_eq!(
            Ok(Done::Shut),
            done(
                &rt,
                &mut io,
                Op::Shutdown {
                    socket,
                    how: Shut::Send
                }
            )
        );
        rt.join(receiver);
        assert_eq!(
            Ok(Done::Closed),
            done(&rt, &mut io, Op::CloseSocket { socket })
        );
    });
    Arc::try_unwrap(out).unwrap().into_inner().unwrap()
}

fn send(
    rt: &SimRuntime,
    io: &mut <SimRuntime as Runtime>::Io,
    socket: SocketId,
    fault: Fault,
    seen: &Mutex<Stream>,
) -> Option<IoError> {
    let sent = pattern();
    let partitioned = matches!(fault, Fault::Partition | Fault::Stall);
    let cut = CHUNK * (rt.next_u64() % (STREAM / CHUNK) as u64) as usize;
    let least = if fault == Fault::Stall { 2_000 } else { 100 };
    let heal = Duration::from_micros(least + rt.next_u64() % 8_000);
    let mut at = 0;
    while at < sent.len() {
        let end = sent.len().min(at + CHUNK);
        let op = Op::Send {
            socket,
            buf: AlignedBuf::from_slice(&sent[at..end]),
            bytes: 0..end - at,
        };
        let before = at;
        match done(rt, io, op) {
            Ok(Done::Sent(n)) => {
                seen.lock().unwrap().short += usize::from(n < end - at);
                at += n;
            }
            Err(e) => return Some(e),
            other => panic!("a Send gave {other:?}"),
        }
        if partitioned && before <= cut && at > cut {
            rt.partition(&[Node(0)], &[Node(1)]);
        }
    }
    if partitioned {
        sleep(rt, io, heal);
        rt.heal();
    }
    None
}

fn receive(rt: &SimRuntime, listener: SocketId, into: &Mutex<Stream>) {
    let mut io = rt.io();
    let Ok(Done::Accepted { socket, .. }) = done(rt, &mut io, Op::Accept { socket: listener })
    else {
        panic!("the server accepts");
    };
    let ended = loop {
        let c = complete(
            rt,
            &mut io,
            Op::Recv {
                socket,
                buf: AlignedBuf::zeroed(CHUNK),
            },
        );
        match c.result {
            Ok(Done::Received(0)) => break Ok(()),
            Ok(Done::Received(n)) => {
                let mut s = into.lock().unwrap();
                s.short += usize::from(n < CHUNK);
                s.got.extend_from_slice(&c.buf.unwrap()[..n]);
            }
            Err(e) => break Err(e),
            other => panic!("a Recv gave {other:?}"),
        }
    };
    into.lock().unwrap().ended = Some(ended);
    for socket in [socket, listener] {
        assert_eq!(
            Ok(Done::Closed),
            done(rt, &mut io, Op::CloseSocket { socket })
        );
    }
}

#[test]
fn a_seed_replays_the_bytes_and_the_trace() {
    let mut a = Sim::new(7, Config::default());
    let mut b = Sim::new(7, Config::default());
    let log = a.logged(Match::kind(OpKind::Recv));
    let first = exchange(&mut a, Fault::Short);
    let second = exchange(&mut b, Fault::Short);
    assert_eq!(pattern(), first.got, "the stream arrives whole");
    assert!(first.short > 0, "the short count fault struck");
    assert_eq!(first, second);
    assert_eq!(a.trace(), b.trace());
    let logged: Vec<u8> = log
        .entries()
        .iter()
        .flat_map(|e| e.bytes().expect("a completed Recv logs its bytes").to_vec())
        .collect();
    assert_eq!(
        pattern(),
        logged,
        "the logged Recvs hold the bytes they moved"
    );
}

/// What a sweep of [`exchange`] reached under each fault.
#[derive(Debug, Default)]
struct Reached {
    whole: [usize; 6],
    failed: [usize; 6],
    short: usize,
}

const FAULTS: [Fault; 6] = [
    Fault::Delay,
    Fault::Short,
    Fault::Reset,
    Fault::Drop,
    Fault::Partition,
    Fault::Stall,
];

impl Reached {
    /// Returns whether a floor is still unmet.
    fn short_of_floors(&self) -> bool {
        let fails = [Fault::Reset, Fault::Drop, Fault::Stall];
        FAULTS.iter().enumerate().any(|(i, f)| {
            let whole = !matches!(f, Fault::Stall) && self.whole[i] < 4;
            whole || (fails.contains(f) && self.failed[i] < 4)
        }) || self.short < 4
    }
}

#[test]
fn a_stream_arrives_in_order_or_fails_with_reset_under_every_fault() {
    let mut reached = Reached::default();
    profile::draw_until(profile::sweep(0..16), 16..400, &mut |seed| {
        for (i, fault) in FAULTS.into_iter().enumerate() {
            let s = exchange(&mut Sim::new(seed, Config::default()), fault);
            let sent = pattern();
            assert!(
                sent.starts_with(&s.got),
                "seed {seed} {fault:?}: the bytes received are no prefix of those sent"
            );
            match s.ended {
                Some(Ok(())) => {
                    assert_eq!(
                        sent.len(),
                        s.got.len(),
                        "seed {seed} {fault:?}: ended early"
                    );
                    assert_eq!(None, s.send_failed, "seed {seed} {fault:?}");
                    reached.whole[i] += 1;
                }
                Some(Err(e)) => {
                    assert_eq!(IoError::Reset, e, "seed {seed} {fault:?}");
                    assert!(
                        matches!(fault, Fault::Reset | Fault::Drop | Fault::Stall),
                        "seed {seed} {fault:?}: a stream failed without a fault that fails it"
                    );
                    reached.failed[i] += 1;
                }
                None => panic!("seed {seed} {fault:?}: the receiver did not finish"),
            }
            assert!(
                s.send_failed.is_none_or(|e| e == IoError::Reset),
                "seed {seed} {fault:?}: {:?}",
                s.send_failed
            );
            if fault == Fault::Short {
                reached.short += s.short;
            }
        }
        reached.short_of_floors()
    });
    for (i, fault) in FAULTS.iter().enumerate() {
        if *fault != Fault::Stall {
            profile::assert_reached(&format!("{fault:?} whole"), reached.whole[i], 4);
        }
        if matches!(fault, Fault::Reset | Fault::Drop | Fault::Stall) {
            profile::assert_reached(&format!("{fault:?} failed"), reached.failed[i], 4);
        }
    }
    profile::assert_reached("short counts", reached.short, 4);
}

fn panic_text(run: impl FnOnce()) -> String {
    let payload = catch_unwind(AssertUnwindSafe(run)).expect_err("the run fails");
    payload
        .downcast_ref::<String>()
        .cloned()
        .expect("the run fails with a message")
}

#[test]
fn a_recv_nothing_can_end_deadlocks_the_run_and_is_named() {
    let mut sim = Sim::new(1, Config::default());
    let text = panic_text(|| {
        sim.run(|rt| {
            let mut io = rt.io();
            let Ok(Done::Listening { addr, .. }) = done(
                &rt,
                &mut io,
                Op::Listen {
                    addr: server_addr(),
                },
            ) else {
                panic!("the listener starts");
            };
            let Ok(Done::Connected { socket }) = done(&rt, &mut io, Op::Connect { addr }) else {
                panic!("the client connects");
            };
            let buf = AlignedBuf::zeroed(16);
            done(&rt, &mut io, Op::Recv { socket, buf }).ok();
        });
    });
    assert_eq!(
        "deadlock: thread 0 \"main\" Parked; socket ops waiting on their peers: Recv \
         \"/run/adtb/server.sock\" of thread 0",
        text
    );
}

#[test]
fn a_run_ending_with_a_socket_op_in_flight_fails_naming_it() {
    let mut sim = Sim::new(1, Config::default());
    let text = panic_text(|| {
        sim.run(|rt| {
            let mut io = rt.io();
            let Ok(Done::Listening { socket, .. }) = done(
                &rt,
                &mut io,
                Op::Listen {
                    addr: server_addr(),
                },
            ) else {
                panic!("the listener starts");
            };
            io.submit(Op::Accept { socket });
            sleep(&rt, &mut io, Duration::from_millis(1));
        });
    });
    assert_eq!(
        "the run ends with a socket op in flight: Accept \"/run/adtb/server.sock\" of thread 0",
        text
    );
}

#[test]
fn an_accepted_unix_socket_carries_the_creds_and_names_the_run_states() {
    let mut sim = Sim::new(3, Config::default());
    sim.run(|rt| {
        let creds = Creds {
            uid: 501,
            gid: 20,
            pid: 4242,
        };
        rt.set_creds(creds);
        rt.set_user(501, "ada");
        let mut io = rt.io();
        let Ok(Done::Listening { socket, addr }) = done(
            &rt,
            &mut io,
            Op::Listen {
                addr: server_addr(),
            },
        ) else {
            panic!("the listener starts");
        };
        assert_eq!(
            Err(IoError::Exists),
            done(&rt, &mut io, Op::Listen { addr: addr.clone() })
        );
        let accept = io.submit(Op::Accept { socket });
        let Ok(Done::Connected { socket: client }) = done(&rt, &mut io, Op::Connect { addr })
        else {
            panic!("the client connects");
        };
        let accepted = loop {
            if let Some(c) = io.poll() {
                assert_eq!(accept, c.ticket);
                break c.result;
            }
            rt.park();
        };
        let Ok(Done::Accepted {
            socket: server,
            peer,
        }) = accepted
        else {
            panic!("an Accept gave {accepted:?}");
        };
        assert_eq!(Peer::Unix(creds), peer);
        assert_eq!(
            Ok(Done::UserName("ada".to_owned())),
            done(&rt, &mut io, Op::UserName { uid: 501 })
        );
        assert_eq!(
            Err(IoError::NotFound),
            done(&rt, &mut io, Op::UserName { uid: 0 })
        );
        let absent = Addr::Unix(PathBuf::from("/run/adtb/absent.sock"));
        assert_eq!(
            Err(IoError::NotFound),
            done(&rt, &mut io, Op::Connect { addr: absent })
        );
        for s in [client, server, socket] {
            assert_eq!(
                Ok(Done::Closed),
                done(&rt, &mut io, Op::CloseSocket { socket: s })
            );
        }
    });
}

#[test]
fn a_plan_shortens_a_send_and_resets_the_connection_at_a_recv() {
    let mut sim = Sim::new(5, Config::default());
    let at = |kind| Match::kind(kind).path("/run/adtb/server.sock");
    sim.plan(
        Plan::new()
            .first(at(OpKind::Send), Action::Short(3))
            .first(at(OpKind::Recv), Action::Fail(IoError::Reset)),
    );
    let sends = sim.logged(Match::kind(OpKind::Send));
    let s = exchange(&mut sim, Fault::Delay);
    assert_eq!(Some(Err(IoError::Reset)), s.ended);
    assert_eq!(Vec::<u8>::new(), s.got);
    assert_eq!(Some(IoError::Reset), s.send_failed);
    let first = &sends.entries()[0];
    assert_eq!(Some(Planned::Short), first.planned());
    assert_eq!(Some(&pattern()[..3]), first.bytes());
}

#[test]
fn a_cancel_completes_a_waiting_recv_before_itself() {
    let mut sim = Sim::new(9, Config::default());
    sim.run(|rt| {
        let mut io = rt.io();
        let Ok(Done::Listening {
            socket: listener,
            addr,
        }) = done(
            &rt,
            &mut io,
            Op::Listen {
                addr: server_addr(),
            },
        )
        else {
            panic!("the listener starts");
        };
        let Ok(Done::Connected { socket }) = done(&rt, &mut io, Op::Connect { addr }) else {
            panic!("the client connects");
        };
        let recv = io.submit(Op::Recv {
            socket,
            buf: AlignedBuf::zeroed(16),
        });
        let cancel = io.submit(Op::Cancel { target: recv });
        let mut order = Vec::new();
        while order.len() < 2 {
            match io.poll() {
                Some(c) => order.push((c.ticket, c.result)),
                None => rt.park(),
            }
        }
        assert_eq!(
            vec![(recv, Err(IoError::Canceled)), (cancel, Ok(Done::Settled))],
            order
        );
        for s in [socket, listener] {
            assert_eq!(
                Ok(Done::Closed),
                done(&rt, &mut io, Op::CloseSocket { socket: s })
            );
        }
    });
}

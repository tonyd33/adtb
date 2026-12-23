//! The Rust client against a scripted server over the simulated network, for the messages this
//! server sends only as it stops: an Error on stream 0. Each
//! expected value is the one wire.md and catalog.md's constructor ids state.

use std::sync::Mutex;

use adtb::runtime::ThreadId;
use adtb_client as client;
use adtb_wire::wire::Begin;

use super::*;

type Conn = client::Client<SimRuntime>;

/// Returns the frame of message `body` of `kind` on `stream` from the server, with `more` unset
/// on the last frame of a message.
fn sent(stream: u32, kind: u8, more: bool, body: &[u8]) -> Vec<u8> {
    let length = u32::try_from(body.len()).expect("a short body");
    [
        &length.to_le_bytes()[..],
        &stream.to_le_bytes(),
        &[kind, u8::from(more), 0, 0],
        body,
    ]
    .concat()
}

const READY: u8 = 0x41;
const END: u8 = 0x54;
const ERROR: u8 = 0x55;
const TXN_OPENED: u8 = 0x56;

/// An End of no rows after one attempt, with no position and no option.
const ENDED: [u8; 12] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0];

fn ready_body() -> Vec<u8> {
    let ready = Ready {
        proto: Proto { major: 1, minor: 0 },
        features: Vec::new(),
        codec: String::new(),
        max_frame: 16384,
        max_streams: 8,
        connection: 1,
        server: "scripted".into(),
        edition: "2026-10".into(),
        last: Vec::new(),
        lease_until: None,
        stream_idle: 30_000_000,
        txn_limit: None,
        idle_limit: None,
    };
    ready.write().expect("Ready encodes")
}

fn error_body(value: &[u8]) -> Vec<u8> {
    let mut w = wire::Writer::new();
    w.bytes(value);
    w.into_bytes()
}

/// Serve one connection on `listener`: send `greeting` after Ready in the same write, then the
/// bytes `answer` returns for each message, until the client closes. Returns whether it did.
fn scripted(
    rt: &SimRuntime,
    listener: SocketId,
    greeting: &[u8],
    answer: &mut dyn FnMut(&Message) -> Vec<u8>,
) -> bool {
    let mut io = rt.io();
    let mut done = |op: Op| {
        let t = io.submit(op);
        loop {
            if let Some(c) = io.poll() {
                assert_eq!(t, c.ticket, "one op at a time");
                return c;
            }
            rt.park();
        }
    };
    let Ok(Done::Accepted { socket, .. }) = done(Op::Accept { socket: listener }).result else {
        panic!("the server accepts");
    };
    let mut decoder = Decoder::new(Direction::Client, 1 << 16);
    let mut messages = Reassembler::new(MessageLimits {
        message_bytes: 1 << 20,
        buffered_bytes: 1 << 20,
        partial_streams: 8,
    });
    let mut preface = PREFACE.len();
    let closed = loop {
        let c = done(Op::Recv {
            socket,
            buf: AlignedBuf::zeroed(4 << 10),
        });
        let n = match c.result {
            Ok(Done::Received(0)) | Err(IoError::Reset) => break true,
            Ok(Done::Received(n)) => n,
            other => panic!("a Recv completed as {other:?}"),
        };
        let buf = c.buf.expect("a Recv returns its buffer");
        let skipped = preface.min(n);
        preface -= skipped;
        let mut input = &buf[skipped..n];
        let mut out = Vec::new();
        while let Some(f) = decoder
            .next(&mut input)
            .expect("the client's frames decode")
        {
            let Some(m) = messages.push(f).expect("the client's messages reassemble") else {
                continue;
            };
            if m.kind == Kind::Hello {
                out.extend(sent(0, READY, false, &ready_body()));
                out.extend_from_slice(greeting);
            } else {
                out.extend(answer(&m));
            }
        }
        let mut at = 0;
        while at < out.len() {
            let op = Op::Send {
                socket,
                buf: AlignedBuf::from_slice(&out[at..]),
                bytes: 0..out.len() - at,
            };
            match done(op).result {
                Ok(Done::Sent(n)) => at += n,
                Err(IoError::Reset) => break,
                other => panic!("a Send completed as {other:?}"),
            }
        }
    };
    assert_eq!(Ok(Done::Closed), done(Op::CloseSocket { socket }).result);
    closed
}

/// Run `body` with a client of a server that sends `greeting` after Ready and answers each
/// message after the Hello with `answer`'s bytes, and return what `body` returned and the kinds
/// of the messages the server received after the Hello.
fn against<T: Send + 'static>(
    greeting: Vec<u8>,
    mut answer: impl FnMut(&Message) -> Vec<u8> + Send + 'static,
    body: impl FnOnce(&mut Conn) -> T + Send + 'static,
) -> (T, Vec<Kind>) {
    let out = Arc::new(Mutex::new(None));
    let slot = out.clone();
    let outcome = Sim::new(1, adtb_sim::Config::default()).run(move |rt| {
        let addr = Addr::Unix(PathBuf::from("/run/adtb/scripted.sock"));
        let mut io = rt.io();
        let mut done = |op: Op| {
            io.submit(op);
            loop {
                if let Some(c) = io.poll() {
                    return c.result;
                }
                rt.park();
            }
        };
        let Ok(Done::Listening { socket, addr }) = done(Op::Listen { addr }) else {
            panic!("the server listens");
        };
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (server, kinds) = (rt.clone(), asked.clone());
        let thread: ThreadId = rt.spawn("scripted", move || {
            let mut answer = |m: &Message| {
                kinds.lock().expect("unpoisoned").push(m.kind);
                answer(m)
            };
            assert!(scripted(&server, socket, &greeting, &mut answer));
        });
        let options = client::Options::peer("web", None);
        let mut c = Conn::connect(&rt, &addr, &options).expect("the client connects");
        let got = body(&mut c);
        c.close().expect("the socket closes");
        rt.join(thread);
        assert_eq!(Ok(Done::Closed), done(Op::CloseSocket { socket }));
        let asked = asked.lock().expect("unpoisoned").clone();
        *slot.lock().expect("unpoisoned") = Some((got, asked));
    });
    assert_eq!(Outcome::Finished, outcome);
    let got = out.lock().expect("unpoisoned").take();
    got.expect("the client's body returned")
}

/// Returns the End, or the Error `value` on `stream`, a scripted server answers Commit with after
/// opening transaction 42.
fn committing(stream: Option<u32>, value: Vec<u8>) -> impl FnMut(&Message) -> Vec<u8> {
    move |m| match m.kind {
        Kind::Begin => sent(m.stream.0, TXN_OPENED, false, &42u64.to_le_bytes()),
        Kind::Commit => sent(
            stream.unwrap_or(m.stream.0),
            ERROR,
            false,
            &error_body(&value),
        ),
        _ => Vec::new(),
    }
}

#[test]
fn an_error_on_stream_0_leaves_a_numbered_commit_unsettled_and_one_on_its_stream_answers_it() {
    let malformed = reason(FATAL, MALFORMED, &[1, b'x']);
    let cancelled = reason(REJECTED, CANCELLED, &[]);
    for (stream, value, unsettled) in [
        (Some(0), malformed.clone(), true),
        (Some(0), cancelled.clone(), true),
        (None, malformed, false),
        (None, cancelled, false),
        (None, reason(RETRY, SHUTDOWN, &[]), true),
    ] {
        let case = format!("{value:?} on {stream:?}");
        let answer = committing(stream, value.clone());
        let ((got, later), _) = against(Vec::new(), answer, |c| {
            let mut numbers = client::Numbers::after(811);
            let got = c.transact(&Begin::default(), 1, Some(&mut numbers), |_, _| Ok(()));
            (got, c.ping())
        });
        let e = got.expect_err("the Commit fails");
        let cause = match e {
            client::Error::Unsettled { request, cause } => {
                assert!(unsettled, "{case}");
                assert_eq!(812, request.number(), "{case}");
                *cause
            }
            e => {
                assert!(!unsettled, "{case}: {e:?}");
                e
            }
        };
        let answered = match &cause {
            client::Error::Server(f) if stream.is_none() => f,
            client::Error::Ended(f) if stream == Some(0) => {
                let unwritten = client::Error::Unwritten(IoError::Reset);
                assert_eq!(Err(unwritten), later, "{case}: the connection has ended");
                f
            }
            e => panic!("{case}: {e:?}"),
        };
        assert_eq!(value, answered.value, "{case}");
    }
}

/// Every request open when the connection ends fails with the Error that ended it, and a reply
/// that came before it stands.
#[test]
fn an_error_on_stream_0_ends_each_request_open_and_no_reply_received_before_it() {
    let value = reason(FATAL, MALFORMED, &[1, b'x']);
    let ending = error_body(&value);
    let answer = move |m: &Message| match m.stream.0 {
        3 => [sent(1, END, false, &ENDED), sent(0, ERROR, false, &ending)].concat(),
        _ => Vec::new(),
    };
    let (got, _) = against(Vec::new(), answer, |c| {
        let mut open = || c.send_text("t", Vec::new(), CallOptions::default());
        let ids = [open(), open(), open()].map(|id| id.expect("the request is written"));
        ids.map(|id| c.reply(id).map(|r| r.end.attempts))
    });
    let [first, second, third] = got;
    assert_eq!(Ok(1), first);
    for e in [second, third] {
        match e {
            Err(client::Error::Ended(f)) => assert_eq!(value, f.value),
            e => panic!("{e:?}"),
        }
    }
}

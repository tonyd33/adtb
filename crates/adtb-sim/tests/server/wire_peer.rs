//! The Rust client against a scripted server over the simulated network, for the messages this
//! server does not send yet or sends only as it stops: a Push, and an Error on stream 0. Each
//! expected value is the one wire.md and catalog.md's constructor ids state.

use std::sync::Mutex;

use adtb::runtime::ThreadId;
use adtb_client as client;
use adtb_wire::wire::{Begin, Position};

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
const PUSH: u8 = 0x43;
const ROWS: u8 = 0x51;
const END: u8 = 0x54;
const ERROR: u8 = 0x55;
const TXN_OPENED: u8 = 0x56;

/// Returns an End of `rows` rows after one attempt, at the commit position 7/9.
fn ended(rows: u64) -> Vec<u8> {
    let end = End {
        rows,
        attempts: 1,
        commit: Some(Position {
            epoch: 7,
            lsn: 9,
            history: 5,
        }),
        snapshot: None,
        incomplete: false,
    };
    end.write()
}

fn ready_body() -> Vec<u8> {
    let ready = Ready {
        proto: Proto { major: 2, minor: 0 },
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

/// Serve one connection on `listener`: send the bytes `answer` returns for each message, the
/// Hello first, until the client closes. Returns whether it did.
fn scripted(
    rt: &SimRuntime,
    listener: SocketId,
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
            out.extend(answer(&m));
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
    answer: impl FnMut(&Message) -> Vec<u8> + Send + 'static,
    body: impl FnOnce(&mut Conn) -> T + Send + 'static,
) -> (T, Vec<Kind>) {
    let greeting = [sent(0, READY, false, &ready_body()), greeting].concat();
    greeted(greeting, answer, |connected| {
        let mut c = connected.expect("the client connects");
        let got = body(&mut c);
        c.close().expect("the socket closes");
        got
    })
}

/// Run `body` with what the connect of a client returns to a server that answers its Hello with the
/// bytes `greeting` and each message after with `answer`'s. Returns as [`against`] does.
fn greeted<T: Send + 'static>(
    greeting: Vec<u8>,
    mut answer: impl FnMut(&Message) -> Vec<u8> + Send + 'static,
    body: impl FnOnce(Result<Conn, client::Error>) -> T + Send + 'static,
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
                if m.kind == Kind::Hello {
                    return greeting.clone();
                }
                kinds.lock().expect("unpoisoned").push(m.kind);
                answer(m)
            };
            assert!(scripted(&server, socket, &mut answer));
        });
        let options = client::Options::peer("web", None);
        let got = body(Conn::connect(&rt, &addr, &options));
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

/// Contract: a client and a server of other major versions part at the greeting, and the client's error
/// names the versions of both and the side to upgrade, once.
#[test]
fn a_server_of_another_major_version_is_left_at_the_greeting_naming_both() {
    let newer = "3.0..3.0, and the client offers 2.0..2.0: upgrade the client";
    for (range, message) in [
        (
            "1.0..1.0",
            "1.0..1.0, and this client speaks 2.0: upgrade the server",
        ),
        (newer, newer),
    ] {
        let refusal = [&[1, 0, range.len() as u8][..], range.as_bytes()].concat();
        let refused = sent(0, ERROR, false, &refusal);
        let (got, asked) = greeted(refused, |_| Vec::new(), |connected| connected.map(drop));
        let want = Refused {
            reason: Refusal::UnsupportedProtocol,
            message: message.to_owned(),
        };
        assert_eq!(Err(client::Error::Handshake(want)), got);
        assert_eq!(Vec::<Kind>::new(), asked);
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
        (None, reason(RETRY, SHUTDOWN, &[]), false),
        (None, reason(FATAL, QUARANTINED, &[1, b'x']), false),
        (None, reason(FATAL, STORAGE, &[1, b'x']), true),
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
        3 => [
            sent(1, END, false, &ended(0)),
            sent(0, ERROR, false, &ending),
        ]
        .concat(),
        _ => Vec::new(),
    };
    let (got, _) = against(Vec::new(), answer, |c| {
        let mut ask = || c.send_text("t", Vec::new(), CallOptions::default());
        let ids = [ask(), ask(), ask()].map(|id| id.expect("the request is written"));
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

/// Returns `text` as wire.md's `text`: its length, then its bytes.
fn short_text(text: &str) -> Vec<u8> {
    let length = u8::try_from(text.len()).expect("a short text");
    [&[length][..], text.as_bytes()].concat()
}

/// A value of each constructor of the prelude's `Notice`.
fn notices() -> Vec<Vec<u8>> {
    let at = 1i64.to_le_bytes().to_vec();
    let b = short_text("web");
    vec![
        [vec![109], b.clone(), at.clone()].concat(),
        [vec![110], at].concat(),
        [vec![111], short_text("shop::customers"), short_text("Gold")].concat(),
        [vec![112], b.clone()].concat(),
        [vec![113], b.clone(), 7i64.to_le_bytes().to_vec()].concat(),
        [vec![114], b].concat(),
    ]
}

fn row(text: &str) -> Vec<u8> {
    [vec![1], short_text(text)].concat()
}

#[test]
fn a_push_of_each_notice_is_dropped_between_frames_of_a_call_and_inside_a_transaction() {
    let pushes: Vec<Vec<u8>> = (notices().iter())
        .map(|n| sent(0, PUSH, false, &error_body(n)))
        .collect();
    let all = pushes.concat();
    let greeting = all.clone();
    let answer = move |m: &Message| {
        let id = m.stream.0;
        let reply = match m.kind {
            Kind::Begin => sent(id, TXN_OPENED, false, &42u64.to_le_bytes()),
            Kind::Call => {
                let rows = row("ab");
                [
                    sent(id, ROWS, true, &rows[..2]),
                    all.clone(),
                    sent(id, ROWS, false, &rows[2..]),
                    sent(id, END, false, &ended(1)),
                ]
                .concat()
            }
            Kind::Commit => sent(id, END, false, &ended(0)),
            Kind::Ping => sent(0, 0x42, false, &m.body),
            _ => return Vec::new(),
        };
        [all.clone(), reply].concat()
    };
    let (got, asked) = against(greeting, answer, |c| {
        let done = c.transact(&Begin::default(), 1, None, |c, txn| {
            let options = CallOptions {
                txn: Some(txn),
                ..CallOptions::default()
            };
            c.call(1, Vec::new(), options)
        });
        (done.map(|d| d.value.results), c.ping())
    });
    let results = client::Results {
        result_type: None,
        rows: vec![row("ab")],
    };
    assert_eq!((Ok(vec![results]), Ok(())), got);
    let requests: Vec<Kind> = (asked.into_iter()).filter(|k| *k != Kind::Credit).collect();
    assert_eq!(
        [Kind::Begin, Kind::Call, Kind::Commit, Kind::Ping],
        *requests
    );
}

/// A server splits a data message at any byte, an empty frame included, while other streams'
/// frames come between.
#[test]
fn data_messages_split_at_every_byte_join_and_grant_their_bytes_back() {
    let described = [0x08, 0x00];
    let long = row(&"x".repeat(20));
    let whole = long.clone();
    let answer = move |m: &Message| {
        if m.kind != Kind::CallText || m.stream.0 != 2 {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (kind, body) in [(0x50, &described[..]), (ROWS, &long)] {
            for at in 0..body.len() {
                for id in [1, 2] {
                    out.extend(sent(id, kind, true, &body[at..=at]));
                }
            }
            for id in [1, 2] {
                out.extend(sent(id, kind, false, &[]));
            }
        }
        for id in [1, 2] {
            out.extend(sent(id, END, false, &ended(1)));
        }
        out
    };
    let (got, asked) = against(Vec::new(), answer, |c| {
        let mut ask = || c.send_text("t", Vec::new(), CallOptions::default());
        let ids = [ask(), ask()].map(|id| id.expect("the request is written"));
        ids.map(|id| c.reply(id).map(|r| r.results))
    });
    let results = client::Results {
        result_type: Some(described.to_vec()),
        rows: vec![whole],
    };
    assert_eq!([Ok(vec![results.clone()]), Ok(vec![results])], got);
    assert!(asked.contains(&Kind::Credit), "{asked:?}");
}

const RESULT_TYPE: u8 = 0x50;
const PONG: u8 = 0x42;

/// An End of one row that states `incomplete`.
const CUT: [u8; 14] = [1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 1, 0];

/// Answer the request on stream 1 with `reply`, and every Ping with its Pong.
fn replying(reply: Vec<u8>) -> impl FnMut(&Message) -> Vec<u8> {
    move |m| match (m.kind, m.stream.0) {
        (Kind::Ping, _) => sent(0, PONG, false, &m.body),
        (Kind::Credit, _) => Vec::new(),
        (_, 1) => reply.clone(),
        _ => Vec::new(),
    }
}

/// Contract: a client reads an Error and a Push at the types the prelude gives them.
#[test]
fn the_error_and_the_notice_a_client_reads_are_those_of_the_prelude() {
    let Ok(schema) = adtb_lang::schema::build(&[]) else {
        panic!("the prelude builds");
    };
    let wired = |def| {
        let ty = adtb_lang::types::Ty::Data {
            def,
            args: Vec::new(),
            ctors: None,
        };
        adtb::wire_type(&schema, &ty)
    };
    let prelude = schema.prelude();
    let error = wired(prelude.error());
    assert_eq!(error.as_ref(), Some(client::prelude::error()));
    let notice = wired(prelude.notice());
    assert_eq!(notice.as_ref(), Some(client::prelude::notice()));
}

/// Contract: no error of the client shows what a request or a server's name holds, which can be a
/// password.
#[test]
fn an_error_shows_no_byte_of_a_request_or_of_a_server_name() {
    let (shown, _) = against(
        Vec::new(),
        |_| Vec::new(),
        |c| {
            let mut numbers = client::Numbers::after(811);
            let text = "alter role web password \"hunter2\"";
            let request = c.text_request(&mut numbers, text, Vec::new(), CallOptions::default());
            let request = request.expect("the request encodes");
            let cause = Box::new(client::Error::Closed);
            client::Error::Unsettled {
                request: Box::new(request),
                cause,
            }
            .to_string()
        },
    );
    let want = "Unsettled { request: Request { number: 812, kind: CallText, bytes: 55 }, \
                cause: Closed }";
    assert_eq!(want, shown);
    let named = client::Tls::new(&[], "web:hunter2@db.internal", None).map(drop);
    let why = "the server's name is no DNS name and no IP address".to_owned();
    assert_eq!(Err(why), named);
}

/// Contract: an Error, or an End that states `incomplete`, inside a message ends the stream, no
/// part of that message reaches the caller, and the connection serves the next call.
#[test]
fn a_reply_that_ends_inside_a_message_returns_whole_messages_alone() {
    let refusal = reason(REJECTED, CANCELLED, &[]);
    let whole = [
        sent(1, RESULT_TYPE, false, &[0x08, 0x00]),
        sent(1, ROWS, false, &row("ab")),
    ]
    .concat();
    let long = row("abcd");
    let described = client::Results {
        result_type: Some(vec![0x08, 0x00]),
        rows: vec![row("ab")],
    };
    for (cut, part) in [
        (RESULT_TYPE, &[0x08][..]),
        (ROWS, &long[..1]),
        (ROWS, &long[..4]),
        (ROWS, &long),
        (ROWS, &[]),
    ] {
        for (last, body) in [(ERROR, error_body(&refusal)), (END, CUT.to_vec())] {
            let case = format!("{last:#x} after {part:?} of {cut:#x}");
            let reply = [
                whole.clone(),
                sent(1, cut, true, part),
                sent(1, last, false, &body),
            ];
            let ((first, later), _) = against(Vec::new(), replying(reply.concat()), |c| {
                let first = c.call_text("t", Vec::new(), CallOptions::default());
                (first, c.ping())
            });
            assert_eq!(Ok(()), later, "{case}: the connection serves on");
            match first {
                Ok(reply) => {
                    assert_eq!((END, true), (last, reply.end.incomplete), "{case}");
                    assert_eq!(vec![described.clone()], reply.results, "{case}");
                }
                Err(client::Error::Server(f)) => {
                    assert_eq!((ERROR, &refusal), (last, &f.value), "{case}");
                }
                Err(e) => panic!("{case}: {e:?}"),
            }
        }
    }
}

#[path = "wire_peer_fuzz.rs"]
mod fuzz;
#[path = "wire_malformed.rs"]
mod malformed;

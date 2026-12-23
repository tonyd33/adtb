//! The Rust client against a scripted server over the simulated network, for the messages this
//! server does not send yet or sends only as it stops: a Push, and an Error on stream 0. Each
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
const PUSH: u8 = 0x43;
const ROWS: u8 = 0x51;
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
                if m.kind == Kind::Hello {
                    return [sent(0, READY, false, &ready_body()), greeting.clone()].concat();
                }
                kinds.lock().expect("unpoisoned").push(m.kind);
                answer(m)
            };
            assert!(scripted(&server, socket, &mut answer));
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
                    sent(id, END, false, &ENDED),
                ]
                .concat()
            }
            Kind::Commit => sent(id, END, false, &ENDED),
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

#[test]
fn a_malformed_push_closes_the_connection() {
    let notice = &notices()[3];
    let short = wire::Error::Incomplete { needed: 1 };
    let long = wire::Error::TrailingBytes(1);
    let bodies = [
        ("no length", Vec::new(), short.clone()),
        ("no constructor", error_body(&[]), short.clone()),
        (
            "another sum's",
            error_body(&[78]),
            wire::Error::UnknownTag(78),
        ),
        ("none's", error_body(&[115]), wire::Error::UnknownTag(115)),
        ("cut short", error_body(&notice[..notice.len() - 1]), short),
        (
            "a byte past the value",
            error_body(&[&notice[..], &[0]].concat()),
            long.clone(),
        ),
        (
            "a byte past the body",
            [error_body(notice), vec![0]].concat(),
            long,
        ),
        (
            "a text that is no UTF-8",
            error_body(&[112, 1, 0xff]),
            wire::Error::InvalidUtf8,
        ),
    ];
    for (case, body, why) in bodies {
        let answer = move |m: &Message| match m.kind {
            Kind::CallText => [
                sent(0, PUSH, false, &body),
                sent(m.stream.0, END, false, &ENDED),
            ]
            .concat(),
            _ => Vec::new(),
        };
        let ((first, later), _) = against(Vec::new(), answer, |c| {
            let first = c.call_text("t", Vec::new(), CallOptions::default());
            (first, c.ping())
        });
        assert_eq!(Err(client::Error::Malformed(why)), first, "{case}");
        let unwritten = client::Error::Unwritten(IoError::Reset);
        assert_eq!(Err(unwritten), later, "{case}");
    }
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
            out.extend(sent(id, END, false, &ENDED));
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

/// An End that states `incomplete`.
const CUT: [u8; 14] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 1, 0];

/// Returns a well-formed body of the message kind `kind`.
fn body_of(kind: u8) -> Vec<u8> {
    match kind {
        READY => ready_body(),
        PONG | TXN_OPENED => 42u64.to_le_bytes().to_vec(),
        PUSH => error_body(&notices()[0]),
        RESULT_TYPE => vec![0x08, 0x00],
        ROWS => row("ab"),
        END => ENDED.to_vec(),
        ERROR => error_body(&reason(REJECTED, CANCELLED, &[])),
        _ => vec![0],
    }
}

/// Send a request of `kind` on stream 1 and wait for its reply. Returns what it failed with.
fn asked(c: &mut Conn, kind: Kind) -> Option<client::Error> {
    match kind {
        Kind::Call => c.call(1, Vec::new(), CallOptions::default()).err(),
        Kind::CallText => c.call_text("t", Vec::new(), CallOptions::default()).err(),
        Kind::Begin => c.begin(&Begin::default()).err(),
        Kind::Commit => {
            let commit = wire::Commit {
                txn: 42,
                request: None,
                durability: None,
            };
            c.commit(&commit).err()
        }
        Kind::Rollback => c.rollback(42).err(),
        kind => panic!("no request of {kind:?}"),
    }
}

/// Answer the request on stream 1 with `reply`, and every Ping with its Pong.
fn replying(reply: Vec<u8>) -> impl FnMut(&Message) -> Vec<u8> {
    move |m| match (m.kind, m.stream.0) {
        (Kind::Ping, _) => sent(0, PONG, false, &m.body),
        (Kind::Credit, _) => Vec::new(),
        (_, 1) => reply.clone(),
        _ => Vec::new(),
    }
}

/// Contract: the client closes the connection on every message kind a request does not take, and
/// serves on after each it takes.
#[test]
fn each_kind_a_request_does_not_take_closes_the_connection() {
    let control = [0x40, READY, PONG, PUSH];
    let mut taken = Vec::new();
    for kind in [
        Kind::Call,
        Kind::CallText,
        Kind::Begin,
        Kind::Commit,
        Kind::Rollback,
    ] {
        for got in (0x40..=0x43).chain(0x50..=0x59) {
            let case = format!("{got:#x} to {kind:?}");
            let reply = [
                sent(1, got, false, &body_of(got)),
                sent(
                    1,
                    if kind == Kind::Begin { TXN_OPENED } else { END },
                    false,
                    &body_of(if kind == Kind::Begin { TXN_OPENED } else { END }),
                ),
            ];
            let last = [END, ERROR, TXN_OPENED].contains(&got);
            let reply = if last {
                reply[0].clone()
            } else {
                reply.concat()
            };
            let ((first, later), _) = against(Vec::new(), replying(reply), move |c| {
                (asked(c, kind), c.ping())
            });
            let takes: &[u8] = match kind {
                Kind::Call => &[ROWS, END, ERROR],
                Kind::CallText => &[RESULT_TYPE, END, ERROR],
                Kind::Begin => &[TXN_OPENED, ERROR],
                _ => &[END, ERROR],
            };
            if takes.contains(&got) {
                assert_eq!((got == ERROR, Ok(())), (first.is_some(), later), "{case}");
                taken.push((kind, got));
                continue;
            }
            let named = Kind::try_from(got).expect("a kind of the table");
            let want = if control.contains(&got) {
                client::Error::Malformed(wire::Error::WrongStream {
                    kind: got,
                    stream: 1,
                })
            } else {
                client::Error::Unexpected {
                    stream: 1,
                    kind: named,
                }
            };
            assert_eq!(Some(want), first, "{case}");
            assert_eq!(
                Err(client::Error::Unwritten(IoError::Reset)),
                later,
                "{case}"
            );
        }
    }
    assert_eq!(12, taken.len(), "{taken:?}");
}

#[test]
fn a_malformed_or_unasked_reply_closes_the_connection() {
    let ended = sent(1, END, false, &ENDED);
    let refused = |value: &[u8]| sent(1, ERROR, false, &error_body(value));
    let cases = [
        ("an End cut short", sent(1, END, false, &ENDED[1..])),
        (
            "an End of an unknown option",
            sent(1, END, false, &[&ENDED[..11], &[1, 2, 0]].concat()),
        ),
        ("an unknown class", refused(&[52, 78])),
        ("no reason", refused(&[50])),
        ("a reject reason to Retry", refused(&[49, 78])),
        ("a retry reason to Rejected", refused(&[50, 59])),
        ("a reject reason to Fatal", refused(&[51, 78])),
        ("an id no sum has", refused(&reason(REJECTED, 1023, &[]))),
        (
            "an unknown reason on stream 0",
            sent(0, ERROR, false, &error_body(&[50, 59])),
        ),
        (
            "a ResultType of no kind",
            sent(1, RESULT_TYPE, false, &[0x7f, 0]),
        ),
        ("Rows before a ResultType", sent(1, ROWS, false, &row("a"))),
        ("a stream never opened", sent(2, END, false, &ENDED)),
        ("a stream closed", [ended.clone(), ended.clone()].concat()),
        ("a Pong to no Ping", sent(0, PONG, false, &[0; 8])),
        ("a second Ready", sent(0, READY, false, &ready_body())),
        (
            "an End inside a message",
            [sent(1, RESULT_TYPE, true, &[0x08]), ended].concat(),
        ),
    ];
    for (case, reply) in cases {
        let (later, _) = against(Vec::new(), replying(reply), |c| {
            let first = asked(c, Kind::CallText);
            (first, c.ping(), c.ping())
        });
        let (first, second, third) = later;
        let answered = case == "a stream closed";
        assert_eq!(answered, first.is_none(), "{case}: {first:?}");
        let e = first.or(second.err()).expect("one of them fails");
        assert!(e.is_unsettled() || answered, "{case}: {e:?}");
        let unwritten = client::Error::Unwritten(IoError::Reset);
        assert_eq!(Err(unwritten), third, "{case}: the connection is closed");
    }
}

/// Contract: a client reads an Error of every reason its class has in the prelude, and no other.
#[test]
fn an_error_reads_exactly_when_the_prelude_gives_its_class_the_reason() {
    let Ok(prelude) = adtb_lang::schema::build(&[]) else {
        panic!("the prelude builds");
    };
    let error = adtb_lang::types::Ty::Data {
        def: prelude.prelude().error(),
        args: Vec::new(),
        ctors: None,
    };
    let Some(Type::Sum { ctors, .. }) = adtb::wire_type(&prelude, &error) else {
        panic!("`Error` is a sum");
    };
    let mut held = std::collections::BTreeSet::new();
    for c in &ctors {
        let Type::Sum { ctors: reasons, .. } = &c.fields[0].ty else {
            panic!("a reason is a sum: {c:?}");
        };
        held.extend(reasons.iter().map(|r| (c.tag, r.tag)));
    }
    let read = (0..=64u64).flat_map(|class| (0..1024).map(move |r| (class, r)));
    let got: std::collections::BTreeSet<(u64, u64)> = read
        .filter(|(class, r)| client::Failure::read(&error_body(&reason(*class, *r, &[]))).is_ok())
        .collect();
    assert_eq!(held, got);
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

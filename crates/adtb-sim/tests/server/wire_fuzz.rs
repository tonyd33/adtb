//! Arbitrary and mutated bytes on a connection: whatever a client sends, the server answers
//! with messages that decode, and it either serves the connection on, refuses it with a typed
//! error, or waits for the rest of a frame.

use adtb_testkit::{Rng, profile};
use adtb_wire::wire::HANDSHAKE_FRAME;

use super::*;

/// The message kinds whose decoders the search must reach with mutated bodies.
const DECODERS: [Kind; 10] = [
    Kind::Hello,
    Kind::Call,
    Kind::CallText,
    Kind::Begin,
    Kind::Commit,
    Kind::Rollback,
    Kind::Ping,
    Kind::Credit,
    Kind::Cancel,
    Kind::Goodbye,
];

/// The kinds a client may send, with the ones the server does not serve.
const CLIENT_KINDS: [Kind; 16] = [
    Kind::Hello,
    Kind::AuthResponse,
    Kind::Ping,
    Kind::Cancel,
    Kind::Credit,
    Kind::Goodbye,
    Kind::Call,
    Kind::CallText,
    Kind::Begin,
    Kind::Commit,
    Kind::Rollback,
    Kind::Subscribe,
    Kind::FeedAck,
    Kind::Append,
    Kind::AppendData,
    Kind::AppendEnd,
];

/// The kinds a server sends after Ready.
const SERVED_KINDS: [Kind; 6] = [
    Kind::Pong,
    Kind::ResultType,
    Kind::Rows,
    Kind::End,
    Kind::Error,
    Kind::TxnOpened,
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    /// Mutated bytes in place of the handshake.
    Handshake,
    /// Mutated messages after a Ready.
    Served,
    /// A preface, perhaps mutated, then random bytes.
    Arbitrary,
}

/// Returns a well formed body of a message of `kind` on a stream the server serves.
fn body(rng: &mut Rng, kind: Kind) -> Vec<u8> {
    match kind {
        Kind::Hello => {
            let binding = if rng.below(2) == 0 { bound() } else { None };
            hello(binding, "peer", "web")
                .write()
                .expect("the Hello encodes")
        }
        Kind::Ping | Kind::Rollback => rng.next_u64().to_le_bytes().to_vec(),
        Kind::Credit => (CREDIT as u32).to_le_bytes().to_vec(),
        Kind::Cancel | Kind::Goodbye => Vec::new(),
        Kind::Call => match rng.below(3) {
            0 => call(1, &[], CREDIT, CallOptions::default()),
            1 => call(
                2,
                &text_arg("customer 0001"),
                CREDIT,
                CallOptions::default(),
            ),
            _ => call(3, &text_arg("fuzzed"), CREDIT, CallOptions::default()),
        },
        Kind::CallText => {
            let t = "from c in shop::customers where c.name == n select c.name";
            let n = Param {
                name: "n".into(),
                ty: Type::Text,
                value: Value::Text(name(1)),
            };
            text(t, vec![n], CREDIT)
        }
        Kind::Begin => wire::Begin {
            read_only: rng.below(2) == 0,
            priority: (rng.below(2) == 0).then_some(1),
            ..wire::Begin::default()
        }
        .write(),
        Kind::Commit => wire::Commit {
            txn: rng.next_u64(),
            request: None,
            durability: (rng.below(2) == 0).then_some(wire::Durability::Local),
        }
        .write(),
        _ => (0..rng.below(12)).map(|_| rng.next_u64() as u8).collect(),
    }
}

/// Change `bytes` in one of the ways a damaged or hostile client would.
fn mutate(rng: &mut Rng, bytes: &mut Vec<u8>) {
    let len = bytes.len() as u64;
    let at = |rng: &mut Rng| rng.below(len.max(1)) as usize;
    match rng.below(6) {
        0 if len > 0 => {
            let i = at(rng);
            bytes[i] ^= 1 << rng.below(8);
        }
        1 if len > 0 => {
            let i = at(rng);
            let any = rng.next_u64() as u8;
            bytes[i] = *rng.pick(&[0, 0x7F, 0x80, 0xFF, any]);
        }
        2 => bytes.truncate(at(rng)),
        3 => {
            let i = at(rng).min(bytes.len());
            let extra: Vec<u8> = (0..=rng.below(8)).map(|_| rng.next_u64() as u8).collect();
            bytes.splice(i..i, extra);
        }
        4 if len > 1 => {
            let i = at(rng);
            let end = (i + 1 + rng.below(8) as usize).min(bytes.len());
            bytes.drain(i..end);
        }
        _ => {
            let i = at(rng).min(bytes.len());
            let end = (i + rng.below(16) as usize).min(bytes.len());
            let copy = bytes[i..end].to_vec();
            bytes.splice(i..i, copy);
        }
    }
}

/// Returns the frames of a message, each header as wire.md lays it out whatever stream it names.
fn frames(stream: u32, kind: Kind, body: &[u8]) -> Vec<u8> {
    let parts: Vec<&[u8]> = if body.is_empty() {
        vec![body]
    } else {
        body.chunks(1 << 13).collect()
    };
    let mut out = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        let more = u8::from(i + 1 < parts.len());
        out.extend_from_slice(&(part.len() as u32).to_le_bytes());
        out.extend_from_slice(&stream.to_le_bytes());
        out.extend_from_slice(&[kind as u8, more, 0, 0]);
        out.extend_from_slice(part);
    }
    out
}

/// One input: the bytes sent and, for each message they hold, whether its body was mutated.
struct Input {
    mode: Mode,
    bytes: Vec<u8>,
    mutated: Vec<bool>,
}

fn draw(rng: &mut Rng) -> Input {
    let mode = *rng.pick(&[Mode::Handshake, Mode::Served, Mode::Served, Mode::Arbitrary]);
    let mut bytes = Vec::new();
    let mut mutated = Vec::new();
    if mode == Mode::Arbitrary {
        let mut preface = PREFACE.to_vec();
        if rng.below(5) == 0 {
            mutate(rng, &mut preface);
        }
        bytes.extend(preface);
        bytes.extend((0..rng.below(48)).map(|_| rng.next_u64() as u8));
        return Input {
            mode,
            bytes,
            mutated,
        };
    }
    if mode == Mode::Handshake {
        bytes.extend(PREFACE);
    }
    let mut stream: u32 = 1;
    for i in 0..=rng.below(4) {
        let kind = match (mode, i) {
            (Mode::Handshake, 0) if rng.below(5) != 0 => Kind::Hello,
            (Mode::Served, 0) if rng.below(2) == 0 => *rng.pick(&DECODERS[1..]),
            _ => *rng.pick(&CLIENT_KINDS),
        };
        let mut b = body(rng, kind);
        let changed = rng.below(5) < 3;
        if changed {
            for _ in 0..=rng.below(3) {
                mutate(rng, &mut b);
            }
        }
        let on = match kind {
            Kind::Hello | Kind::AuthResponse | Kind::Ping | Kind::Goodbye => 0,
            Kind::Credit | Kind::Cancel => stream.saturating_sub(2).max(1),
            _ => {
                stream += 2;
                stream - 2
            }
        };
        let on = if rng.below(10) == 0 {
            rng.below(8) as u32
        } else {
            on
        };
        bytes.extend(frames(on, kind, &b));
        mutated.push(changed);
    }
    if rng.below(4) == 0 {
        for _ in 0..=rng.below(2) {
            mutate(rng, &mut bytes);
        }
        mutated.iter_mut().for_each(|m| *m = true);
    }
    Input {
        mode,
        bytes,
        mutated,
    }
}

/// What the server must do with an input, read from the client's own decoding of it.
#[derive(Debug, Default)]
struct Expect {
    /// The first message, which the server decodes, and whether its body was mutated.
    first: Option<(Kind, bool)>,
    /// Whether the input ends between frames and messages, so a Ping after it is read whole.
    whole: bool,
    /// Whether it holds a Goodbye, after which the server closes unanswered.
    goodbye: bool,
    /// Whether its preface is wrong, which the server closes on unanswered.
    preface_wrong: bool,
}

fn expect(input: &Input) -> Expect {
    let mut bytes: &[u8] = &input.bytes;
    let mut e = Expect::default();
    if input.mode != Mode::Served {
        if bytes.len() < PREFACE.len() {
            return e;
        }
        if bytes[..PREFACE.len()] != PREFACE {
            e.preface_wrong = true;
            return e;
        }
        bytes = &bytes[PREFACE.len()..];
    }
    let max = if input.mode == Mode::Served {
        1 << 16
    } else {
        HANDSHAKE_FRAME
    };
    let mut decoder = Decoder::new(Direction::Client, max);
    let mut messages = Reassembler::new(MessageLimits {
        message_bytes: 1 << 20,
        buffered_bytes: 1 << 20,
        partial_streams: MAX_STREAMS as usize,
    });
    let mut seen = 0;
    let failed = loop {
        match decoder.next(&mut bytes) {
            Ok(Some(f)) => match messages.push(f) {
                Ok(Some(m)) => {
                    if seen == 0 {
                        let mutated = input.mutated.first().copied().unwrap_or(true);
                        e.first = Some((m.kind, mutated));
                        // A server that takes the Hello reads frames as large as Ready states.
                        if m.kind == Kind::Hello {
                            decoder = Decoder::new(Direction::Client, 1 << 16);
                        }
                    }
                    e.goodbye |=
                        m.kind == Kind::Goodbye && (seen > 0 || input.mode == Mode::Served);
                    seen += 1;
                }
                Ok(None) => {}
                Err(_) => break true,
            },
            Ok(None) => break false,
            Err(_) => break true,
        }
    };
    e.whole = failed || (decoder.finish().is_ok() && messages.partial_streams() == 0);
    e
}

/// How the server answered an input.
#[derive(Debug, PartialEq)]
enum Answer {
    /// It answered the Ping sent after the input.
    Served,
    /// It closed after a typed refusal or a stream 0 error.
    Refused,
    /// It closed unanswered, after a Goodbye or a wrong preface.
    Closed,
    /// It waits for the rest of a frame.
    Waiting,
}

/// Returns how the server at `addr` answers `input`, checking each message it sends decodes.
fn answer(rt: &SimRuntime, addr: &Addr, case: &str, input: &Input, e: &Expect) -> Answer {
    let mut c = Client::connect(rt, addr);
    c.case = case.to_owned();
    let mut ready = input.mode == Mode::Served;
    if ready {
        c.greet(&hello(bound(), "peer", "web"));
        assert_eq!(Kind::Ready, c.next().kind, "{case}");
    }
    c.send(&input.bytes);
    let nonce = 0x5EED_u64;
    if e.whole && !e.preface_wrong {
        c.message(0, Kind::Ping, &nonce.to_le_bytes());
    }
    let within = if e.whole { WAIT } else { IDLE * 2 };
    let mut refused = false;
    let answer = loop {
        let Some(m) = c.next_within(within) else {
            break if !c.ended {
                assert!(
                    !e.whole || e.preface_wrong,
                    "{case}: neither served nor refused {e:?}"
                );
                Answer::Waiting
            } else if refused {
                Answer::Refused
            } else {
                assert!(
                    e.goodbye || e.preface_wrong,
                    "{case}: closed unanswered {e:?}"
                );
                Answer::Closed
            };
        };
        assert!(
            !refused,
            "{case}: {m:?} after the connection's last message"
        );
        if ready {
            if served_message(case, &m, nonce, e) {
                break Answer::Served;
            }
            refused = m.kind == Kind::Error && m.stream == StreamId(0);
        } else if handshake(case, &m) {
            ready = true;
        } else {
            refused = true;
        }
    };
    c.close();
    answer
}

/// What the search reached.
#[derive(Debug, Default)]
struct Reached {
    /// Inputs whose first message was a mutated one of each of [`DECODERS`].
    decoders: [usize; DECODERS.len()],
    served: usize,
    refused: usize,
    closed: usize,
    waiting: usize,
}

const FLOOR: usize = 3;

impl Reached {
    fn short_of_floors(&self) -> bool {
        self.decoders.iter().any(|n| *n < FLOOR)
            || [self.served, self.refused, self.closed, self.waiting]
                .iter()
                .any(|n| *n < FLOOR)
    }
}

#[test]
fn every_input_is_served_refused_typed_or_waited_on_and_reaches_each_decoder() {
    served(13, 3, |rt, addr| {
        let mut reached = Reached::default();
        profile::draw_until(profile::sweep(0..60), 60..2000, &mut |seed| {
            let input = draw(&mut Rng::new(seed));
            let e = expect(&input);
            let case = format!("seed {seed} {:?} {:02x?}", input.mode, input.bytes);
            match answer(rt, addr, &case, &input, &e) {
                Answer::Served => reached.served += 1,
                Answer::Refused => reached.refused += 1,
                Answer::Closed => reached.closed += 1,
                Answer::Waiting => reached.waiting += 1,
            }
            // Before Ready the server decodes the body of a Hello alone.
            let decoded = |k: Kind| (k == Kind::Hello) == (input.mode == Mode::Handshake);
            let at = |k| DECODERS.iter().position(|d| *d == k);
            let first = e.first.filter(|(k, mutated)| *mutated && decoded(*k));
            if let Some(i) = first.and_then(|(k, _)| at(k)) {
                reached.decoders[i] += 1;
            }
            reached.short_of_floors()
        });
        for (k, n) in DECODERS.iter().zip(reached.decoders) {
            profile::assert_reached(&format!("mutated {k:?} first"), n, FLOOR);
        }
        profile::assert_reached("served", reached.served, FLOOR);
        profile::assert_reached("refused", reached.refused, FLOOR);
        profile::assert_reached("closed unanswered", reached.closed, FLOOR);
        profile::assert_reached("waiting for a frame", reached.waiting, FLOOR);
        Vec::new()
    });
}

/// Check `m`, sent before Ready, is Ready or a refusal, and returns whether it is Ready.
fn handshake(case: &str, m: &Message) -> bool {
    assert_eq!(StreamId(0), m.stream, "{case}: {m:?} before Ready");
    match m.kind {
        Kind::Ready => {
            Ready::read(&m.body).unwrap_or_else(|err| panic!("{case}: Ready: {err:?}"));
            true
        }
        Kind::Error => {
            Refused::read(&m.body).unwrap_or_else(|err| panic!("{case}: refusal: {err:?}"));
            false
        }
        other => panic!("{case}: {other:?} before Ready"),
    }
}

/// Check `m`, sent after Ready, decodes as its kind, and returns whether it is the Pong of the
/// Ping of `nonce` that a whole input is followed by.
fn served_message(case: &str, m: &Message, nonce: u64, e: &Expect) -> bool {
    assert!(SERVED_KINDS.contains(&m.kind), "{case}: {m:?}");
    match m.kind {
        Kind::Pong => return m.body == nonce.to_le_bytes() && e.whole,
        Kind::Error => {
            let mut r = Reader::new(&m.body, LIMITS);
            let err = (r.bytes()).unwrap_or_else(|err| panic!("{case}: Error body: {err:?}"));
            let ctor = (Reader::new(err, LIMITS).uvarint())
                .unwrap_or_else(|err| panic!("{case}: Error constructor: {err:?}"));
            r.finish()
                .unwrap_or_else(|err| panic!("{case}: past the Error: {err:?}"));
            assert!(
                [RETRY, REJECTED, FATAL].contains(&ctor),
                "{case}: an Error holding no prelude Error: {m:?}"
            );
        }
        Kind::End => {
            End::read(&m.body).unwrap_or_else(|err| panic!("{case}: End: {err:?}"));
        }
        Kind::TxnOpened => {
            wire::read_txn(&m.body).unwrap_or_else(|err| panic!("{case}: TxnOpened: {err:?}"));
        }
        _ => {}
    }
    false
}

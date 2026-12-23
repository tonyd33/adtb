//! Arbitrary and mutated bytes on a connection, before Ready, inside a SCRAM exchange and after
//! Ready: whatever a client sends, the server answers each message as wire.md states, judged
//! against a model that reads the same bytes. A message whose body does not read is answered
//! Malformed, on its stream or as the handshake's refusal, and every other is answered as its
//! kind is, never with a failure of the server.

use std::collections::BTreeMap;

use adtb_testkit::{Rng, profile};
use adtb_wire::scram;
use adtb_wire::wire::{ClientMessage, HANDSHAKE_FRAME, ResultType};

use super::*;

const SCRAM: &str = "SCRAM-SHA-256";

/// The constructor id of `RejectReason.Internal`.
const INTERNAL: u64 = 465;

/// How long after an input its last answer arrives.
const QUIET: Duration = Duration::from_millis(100);

/// The nonce of the Ping sent after an input.
const LAST_PING: u64 = 0x5EED;

/// Returns every message kind, of either side.
fn kinds() -> impl Iterator<Item = Kind> {
    (0..=u8::MAX).filter_map(|b| Kind::try_from(b).ok())
}

/// Returns the kinds a client may send, with the ones the server does not serve.
fn client_kinds() -> Vec<Kind> {
    let sent =
        |k: &Kind| ClientMessage::read(*k, &[]) != Err(wire::Error::WrongDirection(*k as u8));
    kinds().filter(sent).collect()
}

/// Returns the kinds whose bodies the server decodes.
fn decoders() -> Vec<Kind> {
    let unread = [Ok(ClientMessage::Feeds), Ok(ClientMessage::Arrow)];
    let read = |k: &Kind| !unread.contains(&ClientMessage::read(*k, &[]));
    client_kinds().into_iter().filter(read).collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    /// Mutated bytes in place of the handshake.
    Handshake,
    /// Mutated bytes in answer to a SCRAM challenge.
    Exchange,
    /// Mutated messages after a Ready.
    Served,
    /// A preface, perhaps mutated, then random bytes.
    Arbitrary,
}

/// Returns a client-first message without channel binding.
fn first_message(rng: &mut Rng) -> Vec<u8> {
    let mut nonce = [0; scram::NONCE];
    nonce.fill_with(|| rng.next_u64() as u8);
    scram::Client::first(&nonce, false).1
}

/// Returns whether RFC 5802 reads `first` as a client-first message with no user name and no
/// channel binding.
fn is_first(first: &[u8]) -> bool {
    let bare = first.strip_prefix(b"n,,").or(first.strip_prefix(b"y,,"));
    let nonce = bare.and_then(|b| b.strip_prefix(b"n=,r="));
    nonce.is_some_and(|n| !n.is_empty() && n.iter().all(|b| matches!(b, 0x21..=0x2b | 0x2d..=0x7e)))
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
        Kind::AuthResponse => wire::auth_body(b"c=biws,r=nonce,p=proof"),
        Kind::Ping | Kind::Rollback => rng.next_u64().to_le_bytes().to_vec(),
        Kind::Credit => (CREDIT as u32).to_le_bytes().to_vec(),
        Kind::Cancel | Kind::Goodbye | Kind::AppendEnd => Vec::new(),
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
        Kind::Subscribe | Kind::FeedAck | Kind::Append | Kind::AppendData => {
            (0..rng.below(12)).map(|_| rng.next_u64() as u8).collect()
        }
        Kind::AuthChallenge
        | Kind::Ready
        | Kind::Pong
        | Kind::Push
        | Kind::ResultType
        | Kind::Rows
        | Kind::ArrowSchema
        | Kind::ArrowBatch
        | Kind::End
        | Kind::Error
        | Kind::TxnOpened
        | Kind::FeedSnapshot
        | Kind::FeedSnapshotEnd
        | Kind::FeedChanges => panic!("a client sends no {kind:?}"),
    }
}

/// Change `bytes` in one of the ways a damaged or hostile client would.
pub(super) fn mutate(rng: &mut Rng, bytes: &mut Vec<u8>) {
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

/// The messages drawn for an input, and their bytes with some of them mutated.
#[derive(Default)]
struct Input {
    bytes: Vec<u8>,
    /// Each message as it was before any mutation.
    drawn: Vec<(Kind, Vec<u8>)>,
    /// The client-first message of its SCRAM Hello before any mutation.
    first: Option<Vec<u8>>,
    /// Whether it ends inside a message, with nothing sent after it.
    cut: bool,
}

impl Input {
    /// Append a message whose well formed body is `body`, sent as `sent`.
    fn push(&mut self, on: u32, kind: Kind, body: Vec<u8>, sent: &[u8]) {
        self.bytes.extend(frames(on, kind, sent));
        self.drawn.push((kind, body));
    }

    /// Append a message whose well formed body is `body`, mutated three times in five.
    fn message(&mut self, rng: &mut Rng, on: u32, kind: Kind, body: Vec<u8>) {
        let mut sent = body.clone();
        if rng.below(5) < 3 {
            for _ in 0..=rng.below(3) {
                mutate(rng, &mut sent);
            }
            while sent == body {
                mutate(rng, &mut sent);
            }
        }
        self.push(on, kind, body, &sent);
    }

    /// Append a Hello naming SCRAM, its client-first message mutated half the time.
    fn scram_hello(&mut self, rng: &mut Rng) {
        let first = first_message(rng);
        let mut initial = first.clone();
        if rng.below(2) == 0 {
            mutate(rng, &mut initial);
        }
        let role = *rng.pick(&["web", "nobody"]);
        let h = Hello {
            initial,
            ..hello(None, SCRAM, role)
        };
        let body = h.write().expect("the Hello encodes");
        self.first = Some(first);
        self.push(0, Kind::Hello, body.clone(), &body);
    }
}

fn draw(rng: &mut Rng, mode: Mode) -> Input {
    let mut input = Input::default();
    if mode == Mode::Arbitrary {
        input.bytes.extend(PREFACE);
        if rng.below(5) == 0 {
            mutate(rng, &mut input.bytes);
        }
        let more = rng.below(48);
        input.bytes.extend((0..more).map(|_| rng.next_u64() as u8));
        return input;
    }
    if mode == Mode::Handshake {
        input.bytes.extend(PREFACE);
        if rng.below(3) == 0 {
            input.scram_hello(rng);
        }
    }
    let (decoded, any) = (decoders(), client_kinds());
    let mut stream: u32 = 1;
    for i in 0..=rng.below(4) {
        let kind = match (mode, i) {
            (Mode::Handshake, 0) if input.first.is_none() && rng.below(5) != 0 => Kind::Hello,
            (Mode::Served, 0) if rng.below(2) == 0 => *rng.pick(&decoded),
            _ => *rng.pick(&any),
        };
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
        let b = body(rng, kind);
        input.message(rng, on, kind, b);
    }
    if rng.below(4) == 0 {
        for _ in 0..=rng.below(2) {
            mutate(rng, &mut input.bytes);
        }
    } else if rng.below(6) == 0 {
        input.cut = true;
        let past = 1 + rng.below(12) as usize;
        input.bytes.truncate(input.bytes.len().saturating_sub(past));
    }
    input
}

/// What a connection waits for, before its next message.
enum Phase {
    Hello,
    /// The client-final message, `Some` when a proof of the role's password answers it.
    Challenged(Option<Vec<u8>>),
    Serving,
    /// The server closed it.
    Ended(Answer),
}

/// How the server left the connection of an input.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Answer {
    /// It answered every message and reads on.
    Served,
    /// It closed after a typed refusal or a stream 0 error.
    Refused,
    /// It closed unanswered, after a Goodbye or a wrong preface.
    Closed,
    /// It waits for the rest of a frame or message.
    Waiting,
}

/// What the client sent on a stream that calls for a final message.
#[derive(Debug, Default)]
struct Asked {
    /// Requests, which the server answers in any way but a failure of its own.
    requests: usize,
    /// Messages it answers Malformed.
    malformed: usize,
    /// The type of a Call's rows; a CallText's come after their ResultType.
    rows: Option<Type>,
}

/// What the search reached in one decoder: bodies it read as drawn, mutated bodies, and bodies
/// it did not read.
type Decoded = [usize; 3];

#[derive(Debug, Default)]
struct Reached {
    decoders: BTreeMap<u8, Decoded>,
    /// Mutated client-first messages challenged and refused.
    first: [usize; 2],
    /// Mutated client-final messages of a whole AuthResponse refused, and proofs served.
    last: [usize; 2],
    /// Inputs by [`Answer`].
    answers: [usize; 4],
}

const FLOOR: usize = 3;

impl Reached {
    fn floors(&self) -> Vec<(String, usize)> {
        let mut all = Vec::new();
        for k in decoders() {
            let n = self.decoders.get(&(k as u8)).copied().unwrap_or_default();
            for (what, n) in ["as drawn", "mutated", "unread"].iter().zip(n) {
                all.push((format!("{k:?} {what}"), n));
            }
        }
        for (what, n) in [
            ("a mutated client-first message challenged", self.first[0]),
            ("a mutated client-first message refused", self.first[1]),
            ("a mutated client-final message refused", self.last[0]),
            ("a proof served", self.last[1]),
            ("served", self.answers[Answer::Served as usize]),
            ("refused", self.answers[Answer::Refused as usize]),
            ("closed unanswered", self.answers[Answer::Closed as usize]),
            ("waiting for bytes", self.answers[Answer::Waiting as usize]),
        ] {
            all.push((what.to_owned(), n));
        }
        all
    }
}

/// The model of one connection: what the client sent, read in order beside what it got.
struct Judge<'a> {
    case: &'a str,
    input: &'a Input,
    phase: Phase,
    /// What the server sent on stream 0 and the model has not called for yet.
    control: VecDeque<Message>,
    asked: BTreeMap<u32, Asked>,
    /// The highest stream a message used.
    highest: u32,
    reached: &'a mut Reached,
}

impl Judge<'_> {
    fn control(&mut self, to: &str) -> Message {
        let m = self.control.pop_front();
        m.unwrap_or_else(|| panic!("{}: {to} was ignored", self.case))
    }

    /// Call for the Malformed that ends the connection.
    fn malformed(&mut self, what: &str) {
        let m = self.control(what);
        let refused = match self.phase {
            Phase::Serving => is_malformed(&m),
            _ => refusal_of(self.case, &m).reason == Refusal::Malformed,
        };
        assert!(refused, "{}: {what} answered {m:?}", self.case);
        self.phase = Phase::Ended(Answer::Refused);
    }

    /// Read the bytes `sent` past the preface.
    fn read(&mut self, mut sent: &[u8]) {
        let mut decoder = Decoder::new(Direction::Client, HANDSHAKE_FRAME);
        let mut messages = Reassembler::new(MessageLimits {
            message_bytes: 1 << 20,
            buffered_bytes: 1 << 20,
            partial_streams: MAX_STREAMS as usize,
        });
        let mut serving = false;
        while !matches!(self.phase, Phase::Ended(_)) {
            if !serving && matches!(self.phase, Phase::Serving) {
                serving = true;
                decoder = Decoder::new(Direction::Client, 1 << 16);
            }
            let frame = match decoder.next(&mut sent) {
                Ok(Some(f)) => f,
                Ok(None) => {
                    let whole = decoder.finish().is_ok() && messages.partial_streams() == 0;
                    let answer = if whole {
                        Answer::Served
                    } else {
                        Answer::Waiting
                    };
                    self.phase = Phase::Ended(answer);
                    return;
                }
                Err(e) => return self.malformed(&format!("a frame of {e:?}")),
            };
            let stream = frame.header.stream;
            match messages.push(frame) {
                Ok(Some(m)) => self.message(&m),
                Ok(None) => {}
                Err(_) if serving && stream.0 != 0 => {
                    messages.discard(stream);
                    self.unread(stream.0);
                }
                Err(e) => self.malformed(&format!("a message of {e:?}")),
            }
        }
    }

    /// Note a malformed message on `stream`, not 0, after Ready.
    fn unread(&mut self, stream: u32) {
        self.asked.entry(stream).or_default().malformed += 1;
        self.highest = self.highest.max(stream);
    }

    fn message(&mut self, m: &Message) {
        let read = ClientMessage::read(m.kind, &m.body);
        let drawn = self
            .input
            .drawn
            .iter()
            .any(|(k, b)| (*k, b) == (m.kind, &m.body));
        let decoded = match self.phase {
            Phase::Hello => m.kind == Kind::Hello,
            Phase::Challenged(_) => m.kind == Kind::AuthResponse,
            _ => !matches!(m.kind, Kind::Hello | Kind::AuthResponse),
        };
        if decoded {
            let n = self.reached.decoders.entry(m.kind as u8).or_default();
            n[0] += usize::from(drawn && read.is_ok());
            n[1] += usize::from(!drawn);
            n[2] += usize::from(read.is_err());
        }
        match (&mut self.phase, read) {
            (Phase::Hello, Ok(ClientMessage::Hello(h))) => self.hello(&h, drawn),
            (Phase::Challenged(proof), Ok(ClientMessage::AuthResponse(last))) => {
                let proved = proof.as_ref() == Some(&last);
                self.proof(proved, drawn);
            }
            (Phase::Serving, read) => self.serve(m, read),
            _ => self.malformed("a handshake message"),
        }
    }

    /// Judge the answer to the Hello `h`, as `drawn` or mutated.
    fn hello(&mut self, h: &Hello, drawn: bool) {
        let m = self.control("a Hello");
        let scram = h.mechanism == SCRAM;
        let first = scram && is_first(&h.initial);
        let changed = scram && self.input.first.as_ref().is_some_and(|f| *f != h.initial);
        if m.kind == Kind::AuthChallenge {
            assert!(first, "{}: challenged {h:?}", self.case);
            let challenge = wire::read_auth(&m.body).expect("the challenge reads");
            let nonce = &h.initial[b"n,,n=,".len()..];
            assert!(
                challenge.starts_with(nonce) && challenge[nonce.len()] != b',',
                "{}: the challenge extends the client's nonce",
                self.case
            );
            self.reached.first[0] += usize::from(changed);
            self.phase = Phase::Challenged(None);
            return;
        }
        if m.kind == Kind::Ready {
            assert_eq!("peer", h.mechanism, "{}", self.case);
            Ready::read(&m.body).unwrap_or_else(|e| panic!("{}: Ready: {e:?}", self.case));
            self.phase = Phase::Serving;
            return;
        }
        let refused = refusal_of(self.case, &m).reason;
        assert!(scram || !drawn, "{}: {refused:?} to {h:?}", self.case);
        assert_ne!(Refusal::Internal, refused, "{}: {h:?}", self.case);
        assert!(
            refused != Refusal::Malformed || (!h.initial.is_empty() && !scram),
            "{}: a Hello that reads is Malformed: {h:?}",
            self.case
        );
        if refused == Refusal::AuthFailed {
            assert!(!first, "{}: refused before its proof: {h:?}", self.case);
            self.reached.first[1] += usize::from(changed);
        }
        self.phase = Phase::Ended(Answer::Refused);
    }

    /// Judge the answer to an AuthResponse that reads, whose message is the role's proof when
    /// `proved`, as `drawn` or mutated.
    fn proof(&mut self, proved: bool, drawn: bool) {
        let m = self.control("an AuthResponse");
        if proved {
            assert_eq!(Kind::Ready, m.kind, "{}: a proof", self.case);
            self.reached.last[1] += 1;
            self.phase = Phase::Serving;
            return;
        }
        let refused = refusal_of(self.case, &m).reason;
        assert_eq!(Refusal::AuthFailed, refused, "{}: no proof", self.case);
        self.reached.last[0] += usize::from(!drawn);
        self.phase = Phase::Ended(Answer::Refused);
    }

    /// Judge the answer to `m`, read as `read`, after Ready.
    fn serve(&mut self, m: &Message, read: Result<ClientMessage, wire::Error>) {
        let stream = m.stream.0;
        match read {
            Ok(ClientMessage::Ping(nonce)) => {
                let pong = self.control("a Ping");
                assert_eq!(
                    (Kind::Pong, &nonce.to_le_bytes()[..]),
                    (pong.kind, &pong.body[..]),
                    "{}",
                    self.case
                );
            }
            Ok(ClientMessage::Goodbye) => self.phase = Phase::Ended(Answer::Closed),
            Ok(ClientMessage::Credit(_) | ClientMessage::Cancel) => {}
            Ok(
                ref request @ (ClientMessage::Call(_)
                | ClientMessage::CallText(_)
                | ClientMessage::Begin(_)
                | ClientMessage::Commit(_)
                | ClientMessage::Rollback(_)),
            ) if stream > self.highest => {
                self.highest = stream;
                let asked = self.asked.entry(stream).or_default();
                asked.requests += 1;
                asked.rows = match request {
                    ClientMessage::Call(c) if c.ordinal == 3 => Some(Type::I64),
                    ClientMessage::Call(_) => Some(Type::Text),
                    _ => None,
                };
            }
            _ if stream != 0 => self.unread(stream),
            read => self.malformed(&format!("{:?} read as {read:?}", m.kind)),
        }
    }
}

/// Returns the refusal of the handshake `m` holds.
fn refusal_of(case: &str, m: &Message) -> Refused {
    assert_eq!(Kind::Error, m.kind, "{case}: {m:?} before Ready");
    Refused::read(&m.body).unwrap_or_else(|e| panic!("{case}: refusal: {e:?}"))
}

/// Check that the messages `got` on a stream answer `asked` there, each decoding as its kind and
/// none a failure of the server. An unread message and a request of one stream may each be
/// answered first, and the request of a connection that `ended` may go unanswered.
fn check_stream(case: &str, asked: &Asked, got: &[Message], ended: bool) {
    let (mut finals, mut malformed) = (0, 0);
    let mut rows = asked.rows.clone();
    for m in got {
        match m.kind {
            Kind::ResultType => {
                let mut r = Reader::new(&m.body, LIMITS);
                let read = ResultType::read(&mut r).and_then(|t| r.finish().map(|()| t));
                let read = read.unwrap_or_else(|e| panic!("{case}: ResultType: {e:?}"));
                rows = Some(read.ty);
            }
            Kind::Rows => {
                let ty = rows.as_ref();
                let ty = ty.unwrap_or_else(|| panic!("{case}: Rows before a ResultType"));
                rows_of(m, ty);
            }
            Kind::End => {
                End::read(&m.body).unwrap_or_else(|e| panic!("{case}: End: {e:?}"));
                finals += 1;
            }
            Kind::TxnOpened => {
                wire::read_txn(&m.body).unwrap_or_else(|e| panic!("{case}: TxnOpened: {e:?}"));
                finals += 1;
            }
            Kind::Error => {
                let e = error_of(m);
                let is = |class, why| e.starts_with(&reason(class, why, &[]));
                assert!(
                    !is(REJECTED, INTERNAL) && (e[0] != FATAL as u8 || is_malformed(m)),
                    "{case}: the server failed: {e:02x?}"
                );
                assert!(
                    [RETRY, REJECTED, FATAL].contains(&u64::from(e[0])),
                    "{case}: an Error holding no prelude Error: {m:?}"
                );
                malformed += usize::from(is_malformed(m));
                finals += 1;
            }
            _ => panic!("{case}: {m:?} on a request's stream"),
        }
    }
    let most = asked.malformed + asked.requests;
    let least = if ended || asked.malformed > 0 {
        asked.malformed
    } else {
        asked.requests
    };
    assert!(
        malformed >= asked.malformed && (least..=most).contains(&finals),
        "{case}: {asked:?} answered {got:?}"
    );
}

/// Begin a SCRAM exchange on `c` as a drawn role, proving `password`. Returns the input that
/// answers its challenge and the phase it leaves the connection in.
fn exchange(rng: &mut Rng, c: &mut Client, password: &str) -> (Input, Phase) {
    let mut input = Input::default();
    let role = *rng.pick(&["web", "web", "nobody"]);
    let mut nonce = [0; scram::NONCE];
    nonce.fill_with(|| rng.next_u64() as u8);
    let (mut client, initial) = scram::Client::first(&nonce, false);
    c.greet(&Hello {
        initial,
        ..hello(bound(), SCRAM, role)
    });
    let m = c.next();
    assert_eq!(Kind::AuthChallenge, m.kind, "{}", c.case);
    let challenge = wire::read_auth(&m.body).expect("the challenge reads");
    let last = (client.last(password, &challenge, &[])).expect("the client answers");
    let mut sent = last.clone();
    match rng.below(6) {
        0 => mutate(rng, &mut sent),
        1 => sent.push(b','),
        _ => {}
    }
    let (whole, sent) = (wire::auth_body(&last), wire::auth_body(&sent));
    if whole == sent {
        input.message(rng, 0, Kind::AuthResponse, whole);
    } else {
        input.push(0, Kind::AuthResponse, whole, &sent);
    }
    (input, Phase::Challenged((role == "web").then_some(last)))
}

/// Send the input of `seed` to the server at `addr`, whose role `web` has the password
/// `password`, and judge its answers.
fn run(rt: &SimRuntime, addr: &Addr, seed: u64, password: &str, reached: &mut Reached) {
    let mut rng = Rng::new(seed);
    let mode = *rng.pick(&[
        Mode::Handshake,
        Mode::Handshake,
        Mode::Exchange,
        Mode::Served,
        Mode::Served,
        Mode::Served,
        Mode::Arbitrary,
    ]);
    let mut c = Client::connect(rt, addr);
    c.case = format!("seed {seed} {mode:?}");
    let (input, phase) = match mode {
        Mode::Handshake | Mode::Arbitrary => (draw(&mut rng, mode), Phase::Hello),
        Mode::Exchange => exchange(&mut rng, &mut c, password),
        Mode::Served => {
            c.greet(&hello(bound(), "peer", "web"));
            assert_eq!(Kind::Ready, c.next().kind, "{}", c.case);
            (draw(&mut rng, mode), Phase::Serving)
        }
    };
    let mut sent = input.bytes.clone();
    if !input.cut {
        sent.extend(frames(0, Kind::Ping, &LAST_PING.to_le_bytes()));
    }
    let case = format!("seed {seed} {mode:?} {sent:02x?}");
    c.case.clone_from(&case);
    c.send(&sent);
    let mut got: BTreeMap<u32, Vec<Message>> = BTreeMap::new();
    while let Some(m) = c.next_within(QUIET) {
        got.entry(m.stream.0).or_default().push(m);
    }
    let mut judge = Judge {
        case: &case,
        input: &input,
        phase,
        control: got.remove(&0).unwrap_or_default().into(),
        asked: BTreeMap::new(),
        highest: 0,
        reached,
    };
    if !matches!(mode, Mode::Handshake | Mode::Arbitrary) {
        judge.read(&sent);
    } else if let Some(rest) = sent.strip_prefix(&PREFACE) {
        judge.read(rest);
    } else {
        judge.phase = Phase::Ended(Answer::Closed);
    }
    let Phase::Ended(answer) = judge.phase else {
        panic!("{case}: the model read every byte")
    };
    assert!(
        judge.control.is_empty(),
        "{case}: {:?} answers nothing",
        judge.control
    );
    let closed = matches!(answer, Answer::Refused | Answer::Closed);
    assert_eq!(closed, c.ended, "{case}: {answer:?}, closed or not");
    let mut asked = judge.asked;
    for (stream, got) in got {
        let asked = asked.remove(&stream).unwrap_or_default();
        check_stream(&case, &asked, &got, closed);
    }
    for (stream, asked) in asked {
        check_stream(&format!("{case} stream {stream}"), &asked, &[], closed);
    }
    reached.answers[answer as usize] += 1;
    c.close();
}

/// Contract: wire.md's malformed messages. Each whole message a client sends whose body does not
/// read is answered Malformed on its stream, or as the refusal of the handshake, and closes the
/// connection when that is stream 0; each that reads is answered as its kind is.
#[test]
fn every_message_is_answered_as_it_reads_and_each_decoder_is_reached() {
    let password = scram::base64(&Rng::new(13).next_u64().to_le_bytes());
    let proved = password.clone();
    served_to(
        13,
        3,
        Ending::Shutdown,
        move |_, db| {
            let set = db.role_authority().set_password("web", &password);
            set.expect("the password is set");
            db
        },
        move |rt, addr| {
            let mut reached = Reached::default();
            profile::draw_until(profile::sweep(0..120), 120..4000, &mut |seed| {
                run(rt, addr, seed, &proved, &mut reached);
                reached.floors().iter().any(|(_, n)| *n < FLOOR)
            });
            eprintln!("{:?}", reached.floors());
            for (what, n) in reached.floors() {
                profile::assert_reached(&what, n, FLOOR);
            }
            Vec::new()
        },
    );
}

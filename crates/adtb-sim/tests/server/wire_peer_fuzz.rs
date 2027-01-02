//! Arbitrary and mutated bodies of each message the Rust client decodes, from a scripted server:
//! the client gives the reply the body states or the error that names what is wrong with it, and
//! closes the connection on a body that does not read.

use std::collections::BTreeMap;

use adtb_testkit::{Rng, profile};
use adtb_wire::scram;
use adtb_wire::wire::{Ctor, Field, ResultType, Writer};

use super::super::fuzz::mutate;
use super::*;

const AUTH_CHALLENGE: u8 = 0x40;

/// What the client decodes of a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Decoded {
    Challenge,
    Ready,
    /// The SCRAM server-final message inside Ready.
    ServerFinal,
    Pong,
    Push,
    ResultType,
    Rows,
    End,
    /// An Error before Ready.
    Refusal,
    /// An Error on the stream of a request.
    Error,
    /// An Error on stream 0 after Ready.
    Ending,
    TxnOpened,
}

/// Returns what the client decodes of a message of `kind`.
fn decoded(kind: Kind) -> &'static [Decoded] {
    match kind {
        Kind::AuthChallenge => &[Decoded::Challenge],
        Kind::Ready => &[Decoded::Ready, Decoded::ServerFinal],
        Kind::Pong => &[Decoded::Pong],
        Kind::Push => &[Decoded::Push],
        Kind::ResultType => &[Decoded::ResultType],
        Kind::Rows => &[Decoded::Rows],
        Kind::End => &[Decoded::End],
        Kind::Error => &[Decoded::Refusal, Decoded::Error, Decoded::Ending],
        Kind::TxnOpened => &[Decoded::TxnOpened],
        // The client refuses the server's by kind, and the rest are its own.
        Kind::ArrowSchema
        | Kind::ArrowBatch
        | Kind::FeedSnapshot
        | Kind::FeedSnapshotEnd
        | Kind::FeedChanges
        | Kind::Hello
        | Kind::AuthResponse
        | Kind::Ping
        | Kind::Cancel
        | Kind::Credit
        | Kind::Goodbye
        | Kind::Call
        | Kind::CallText
        | Kind::Begin
        | Kind::Commit
        | Kind::Rollback
        | Kind::Subscribe
        | Kind::FeedAck
        | Kind::Append
        | Kind::AppendData
        | Kind::AppendEnd => &[],
    }
}

fn every() -> Vec<Decoded> {
    let kinds = (0..=u8::MAX).filter_map(|b| Kind::try_from(b).ok());
    kinds.flat_map(|k| decoded(k).iter().copied()).collect()
}

/// Returns `body` with some bytes changed, or other bytes altogether.
fn altered(rng: &mut Rng, body: &[u8]) -> Vec<u8> {
    if rng.below(5) == 0 {
        return (0..rng.below(48)).map(|_| rng.next_u64() as u8).collect();
    }
    let mut out = body.to_vec();
    for _ in 0..=rng.below(3) {
        mutate(rng, &mut out);
    }
    out
}

fn field(name: &str, ty: Type) -> Field {
    Field {
        name: name.to_owned(),
        ty,
    }
}

fn record(fields: Vec<Field>) -> Type {
    Type::Record {
        name: String::new(),
        fields,
    }
}

/// Returns a type and the encodings of some of its values.
fn typed(rng: &mut Rng) -> (Type, Vec<Vec<u8>>) {
    let ctor = |tag, name: &str, fields| Ctor {
        tag,
        name: name.to_owned(),
        fields,
    };
    let short = |rng: &mut Rng| short_text(&"ab".repeat(rng.below(4) as usize));
    let some = 1 + rng.below(3) as usize;
    match rng.below(5) {
        0 => (record(Vec::new()), vec![Vec::new()]),
        1 => (Type::Text, (0..some).map(|_| short(rng)).collect()),
        2 => {
            let ty = record(vec![
                field("amount", Type::I64),
                field("remark", Type::Text),
            ]);
            let row = |rng: &mut Rng| [rng.next_u64().to_le_bytes().to_vec(), short(rng)].concat();
            (ty, (0..some).map(|_| row(rng)).collect())
        }
        3 => {
            let ty = Type::Sum {
                name: "Status".to_owned(),
                ctors: vec![
                    ctor(2, "Active", Vec::new()),
                    ctor(300, "Suspended", vec![field("reason", Type::Text)]),
                ]
                .into_iter()
                .collect(),
            };
            let row = |rng: &mut Rng| match rng.below(2) {
                0 => vec![2],
                _ => [uv(300), short(rng)].concat(),
            };
            (ty, (0..some).map(|_| row(rng)).collect())
        }
        _ => {
            let ty = Type::Set(Box::new(Type::I8));
            (ty, (0..some).map(|n| vec![2, n as u8, 9]).collect())
        }
    }
}

fn result_type(ty: &Type) -> Vec<u8> {
    let mut w = Writer::new();
    let described = ResultType {
        ty: ty.clone(),
        ordered: false,
    };
    described.write(&mut w).expect("the type encodes");
    w.into_bytes()
}

/// Read the count of the Rows message `r` holds: at most as many as the bytes after it, or one,
/// since a set holds one element of no bytes at most.
fn count(r: &mut Reader<'_>) -> Result<u64, wire::Error> {
    let actual = r.uvarint()?;
    let max = r.remaining().len().max(1) as u64;
    if actual > max {
        return Err(wire::Error::Limit {
            resource: "rows",
            actual,
            max,
        });
    }
    Ok(actual)
}

/// Read `body` as one Rows message of elements of `ty`: its count, then the elements to its end.
fn rows(ty: &Type, body: &[u8]) -> Result<Vec<Value>, wire::Error> {
    let mut r = reader(body);
    let read = (0..count(&mut r)?)
        .map(|_| wire::decode(ty, &mut r))
        .collect::<Result<_, _>>()?;
    r.finish()?;
    Ok(read)
}

/// Returns the rows the Rows message `body` counts, 0 when its count does not read.
fn counted(body: &[u8]) -> u64 {
    reader(body).uvarint().unwrap_or(0)
}

/// Returns the bounds a reader of `body` holds its lengths and counts to.
fn limits(body: &[u8]) -> Limits {
    Limits {
        bytes: body.len(),
        items: body.len() + 1,
    }
}

fn reader(body: &[u8]) -> Reader<'_> {
    Reader::new(body, limits(body))
}

/// Read `body` as a Push: one value of the sum `Notice` of catalog.md, as bytes.
fn push(body: &[u8]) -> Result<(), wire::Error> {
    let mut r = reader(body);
    let value = r.bytes()?;
    r.finish()?;
    let mut v = Reader::new(value, limits(body));
    let texts = match v.uvarint()? {
        109 | 113 => (1, true),
        110 => (0, true),
        111 => (2, false),
        112 | 114 => (1, false),
        tag => return Err(wire::Error::UnknownTag(tag)),
    };
    for _ in 0..texts.0 {
        v.text()?;
    }
    if texts.1 {
        v.i64()?;
    }
    v.finish()
}

/// Returns why a client that offers protocol 1.0 alone, no feature and no codec, and proves no
/// password does not take the Ready `body`, `None` when it does.
fn unoffered(body: &[u8]) -> Option<wire::Error> {
    let ready = match Ready::read(body) {
        Ok(ready) => ready,
        Err(e) => return Some(e),
    };
    let field = if ready.proto != (Proto { major: 3, minor: 0 }) {
        "proto"
    } else if !ready.features.is_empty() {
        "features"
    } else if !ready.codec.is_empty() {
        "codec"
    } else if ready.last.is_empty() {
        return None;
    } else {
        "final"
    };
    Some(wire::Error::InvalidField(field))
}

/// Returns why `body` is not the End of the rows that `whole` counts, `None` when it is.
fn unended(whole: &[u8], body: &[u8]) -> Option<wire::Error> {
    let rows = End::read(whole).expect("the End drawn reads").rows;
    match End::read(body) {
        Ok(end) if end.rows == rows => None,
        Ok(_) => Some(wire::Error::InvalidField("rows")),
        Err(e) => Some(e),
    }
}

/// Returns why `body`, sent in place of `whole`, does not read as what `of` decodes, `None` when
/// it does.
fn unread(of: Decoded, whole: &[u8], body: &[u8]) -> Option<wire::Error> {
    match of {
        Decoded::Challenge => wire::read_auth(body).err(),
        Decoded::Ready | Decoded::ServerFinal => unoffered(body),
        Decoded::Pong => wire::read_nonce(body).err(),
        Decoded::Push => push(body).err(),
        Decoded::ResultType => {
            let mut r = reader(body);
            ResultType::read(&mut r).and_then(|_| r.finish()).err()
        }
        // A client reads the elements when its caller asks for them at a type.
        Decoded::Rows => count(&mut reader(body)).err(),
        Decoded::End => unended(whole, body),
        Decoded::Refusal => Refused::read(body).err(),
        Decoded::Error | Decoded::Ending => client::Failure::read(body).err(),
        Decoded::TxnOpened => wire::read_opened(body).err(),
    }
}

/// The scripted server's side of one connection, sending one altered body.
struct Script {
    of: Decoded,
    rng: Rng,
    verifier: scram::Verifier,
    exchange: Option<scram::Server>,
    /// Whether it leaves its challenge as it is and answers the proof with another.
    again: bool,
    ty: Type,
    rows: Vec<Vec<u8>>,
    /// The body it altered, before and after.
    sent: Arc<Mutex<Option<Altered>>>,
}

/// A body as it was drawn, and as it was sent.
type Altered = (Vec<u8>, Vec<u8>);

impl Script {
    /// Returns `body`, altered when it is the first of what `of` decodes.
    fn body(&mut self, of: Decoded, body: Vec<u8>) -> Vec<u8> {
        if of != self.of {
            return body;
        }
        let mut sent = self.sent.lock().expect("unpoisoned");
        if sent.is_some() {
            return body;
        }
        let changed = if of == Decoded::Rows && self.rng.below(4) == 0 {
            let count = self.rng.next_u64() >> self.rng.below(64);
            [uv(count), self.rows.concat()].concat()
        } else if of == Decoded::ServerFinal && self.rng.below(4) == 0 {
            [&body[..], b","].concat()
        } else {
            altered(&mut self.rng, &body)
        };
        *sent = Some((body, changed.clone()));
        changed
    }

    fn ready(&mut self, last: &[u8]) -> Vec<u8> {
        let mut ready = Ready::read(&ready_body()).expect("Ready reads");
        ready.last = self.body(Decoded::ServerFinal, last.to_vec());
        let body = ready.write().expect("Ready encodes");
        let body = self.body(Decoded::Ready, body);
        sent(0, READY, false, &body)
    }

    fn hello(&mut self, m: &Message) -> Vec<u8> {
        let hello = Hello::read(&m.body).expect("the client's Hello reads");
        if self.of == Decoded::Refusal {
            let refused = Refused {
                reason: Refusal::Denied,
                message: "no call grant".to_owned(),
            };
            let body = refused.write().expect("the refusal encodes");
            let body = self.body(Decoded::Refusal, body);
            return sent(0, ERROR, false, &body);
        }
        if hello.initial.is_empty() {
            return self.ready(&[]);
        }
        let nonce = [7; scram::NONCE];
        let begun = scram::Server::challenge(&hello.initial, self.verifier.clone(), &nonce, false);
        let exchange = begun.expect("the client's first message reads");
        let body = wire::auth_body(exchange.server_first());
        self.exchange = Some(exchange);
        let body = if self.again {
            *self.sent.lock().expect("unpoisoned") = Some((body.clone(), body.clone()));
            body
        } else {
            self.body(Decoded::Challenge, body)
        };
        sent(0, AUTH_CHALLENGE, false, &body)
    }

    /// Returns what it answers `m` with.
    fn answer(&mut self, m: &Message) -> Vec<u8> {
        let id = m.stream.0;
        match m.kind {
            Kind::Hello => self.hello(m),
            Kind::AuthResponse => {
                let last = wire::read_auth(&m.body).expect("the client's final message reads");
                let exchange = self.exchange.as_ref().expect("a challenge came first");
                if self.again {
                    let body = wire::auth_body(exchange.server_first());
                    return sent(0, AUTH_CHALLENGE, false, &body);
                }
                match exchange.finish(&last, &[]) {
                    Ok(server_final) => self.ready(&server_final),
                    Err(_) => {
                        let refused = Refused {
                            reason: Refusal::AuthFailed,
                            message: String::new(),
                        };
                        let body = refused.write().expect("the refusal encodes");
                        sent(0, ERROR, false, &body)
                    }
                }
            }
            Kind::Ping => {
                let body = self.body(Decoded::Pong, m.body.clone());
                sent(0, PONG, false, &body)
            }
            Kind::Begin => {
                let body = self.body(Decoded::TxnOpened, 42u64.to_le_bytes().to_vec());
                sent(id, TXN_OPENED, false, &body)
            }
            Kind::CallText => self.reply(id),
            _ => Vec::new(),
        }
    }

    fn reply(&mut self, id: u32) -> Vec<u8> {
        let refusal = error_body(&reason(FATAL, MALFORMED, &short_text("a broken message")));
        if self.of == Decoded::Error {
            let body = self.body(Decoded::Error, refusal);
            return sent(id, ERROR, false, &body);
        }
        if self.of == Decoded::Ending {
            let body = self.body(Decoded::Ending, refusal);
            return sent(0, ERROR, false, &body);
        }
        let notice = self.rng.pick(&notices()).clone();
        let push = self.body(Decoded::Push, error_body(&notice));
        let described = self.body(Decoded::ResultType, result_type(&self.ty));
        let rows = [uv(self.rows.len() as u64), self.rows.concat()].concat();
        let rows = self.body(Decoded::Rows, rows);
        let end = self.body(Decoded::End, ended(counted(&rows)));
        [
            sent(0, PUSH, false, &push),
            sent(id, RESULT_TYPE, false, &described),
            sent(id, ROWS, false, &rows),
            sent(id, END, false, &end),
        ]
        .concat()
    }
}

/// What a client got from a connection that sent it one altered body.
struct Got {
    connected: Result<Ready, client::Error>,
    /// What its requests returned: a Ping's, a Begin's or a text's, then a Ping's.
    pinged: Option<Result<(), client::Error>>,
    opened: Option<Result<u64, client::Error>>,
    replied: Option<Result<client::Reply, client::Error>>,
    later: Option<Result<(), client::Error>>,
}

fn talk(rt: &SimRuntime, addr: &Addr, of: Decoded, password: &str) -> Got {
    let mut options = client::Options::peer("web", None);
    if matches!(of, Decoded::Challenge | Decoded::ServerFinal) {
        options.auth = client::Auth::Scram(client::Password(password.to_owned()));
    }
    let mut got = Got {
        connected: Err(client::Error::Closed),
        pinged: None,
        opened: None,
        replied: None,
        later: None,
    };
    let mut c = match Conn::connect(rt, addr, &options) {
        Ok(c) => c,
        Err(e) => {
            got.connected = Err(e);
            return got;
        }
    };
    got.connected = Ok(c.ready().clone());
    match of {
        Decoded::Pong => got.pinged = Some(c.ping()),
        Decoded::TxnOpened => got.opened = Some(c.begin(&Begin::default())),
        _ => got.replied = Some(c.call_text("t", Vec::new(), CallOptions::default())),
    }
    got.later = Some(c.ping());
    c.close().expect("the socket closes");
    got
}

/// What the search reached for one decoder: altered bodies that read, and those that did not.
#[derive(Debug, Default)]
struct Reached {
    read: BTreeMap<Decoded, usize>,
    unread: BTreeMap<Decoded, usize>,
    /// Row counts past what the body can hold.
    counts: usize,
    /// Second challenges.
    again: usize,
}

const FLOOR: usize = 3;

impl Reached {
    fn floors(&self) -> Vec<(String, usize)> {
        let n = |of: &BTreeMap<Decoded, usize>, d| of.get(&d).copied().unwrap_or(0);
        let mut all = vec![
            ("a row count past the body".to_owned(), self.counts),
            ("a second challenge".to_owned(), self.again),
        ];
        for d in every() {
            // Every other server-final message is refused.
            if d != Decoded::ServerFinal {
                all.push((format!("{d:?} read"), n(&self.read, d)));
            }
            all.push((format!("{d:?} not read"), n(&self.unread, d)));
        }
        all
    }
}

/// What the server sent: the decoder `of` of the client `body` is for, sent in place of `whole`,
/// and the type of its rows.
struct Case<'a> {
    name: &'a str,
    of: Decoded,
    ty: &'a Type,
    whole: &'a [u8],
    body: &'a [u8],
}

/// What a request fails with on a connection the client closed.
fn closed() -> Option<Result<(), client::Error>> {
    Some(Err(client::Error::Unwritten(IoError::Reset)))
}

/// Judge what the client `got`. Returns whether the body read.
fn judge(c: &Case<'_>, got: Got) -> bool {
    if matches!(
        c.of,
        Decoded::Challenge | Decoded::ServerFinal | Decoded::Refusal
    ) {
        return judge_refusal(c, got.connected.map(drop));
    }
    let Some(e) = unread(c.of, c.whole, c.body) else {
        return judge_read(c, got);
    };
    let e = client::Error::Malformed(e);
    if c.of == Decoded::Ready {
        assert_eq!(Err(e), got.connected.map(drop), "{}", c.name);
        return false;
    }
    let failed = [
        got.pinged.and_then(Result::err),
        got.opened.and_then(Result::err),
        got.replied.and_then(Result::err),
    ];
    let failed: Vec<client::Error> = failed.into_iter().flatten().collect();
    assert_eq!(vec![e], failed, "{}", c.name);
    assert_eq!(closed(), got.later, "{}: the connection is closed", c.name);
    false
}

/// Judge how the client `connected` to a server whose handshake ends in a refusal of one side.
/// Returns whether the body read.
fn judge_refusal(c: &Case<'_>, connected: Result<(), client::Error>) -> bool {
    let name = c.name;
    if c.of == Decoded::ServerFinal {
        let stated = std::str::from_utf8(c.body).is_ok_and(|t| t.starts_with("v="));
        let why = if stated {
            scram::Failure::Signature
        } else {
            scram::Failure::Malformed
        };
        let want = if c.whole == c.body {
            Ok(())
        } else {
            Err(client::Error::Scram(why))
        };
        assert_eq!(want, connected, "{name}");
        return c.whole == c.body;
    }
    if let Some(e) = unread(c.of, c.whole, c.body) {
        assert_eq!(Err(client::Error::Malformed(e)), connected, "{name}");
        return false;
    }
    if c.of == Decoded::Refusal {
        let mut refused = Refused::read(c.body).expect("the refusal reads");
        if refused.reason == Refusal::UnsupportedProtocol
            && !refused.message.contains("the client offers")
        {
            refused.message += ", and this client speaks 3.0: upgrade the server";
        }
        let want = Err(client::Error::Handshake(refused));
        assert_eq!(want, connected, "{name}");
        return true;
    }
    match connected {
        Ok(()) => assert_eq!(c.whole, c.body, "{name}: a proof of another challenge"),
        Err(client::Error::Scram(_)) => assert_ne!(c.whole, c.body, "{name}"),
        Err(client::Error::Handshake(r)) => {
            assert_ne!(c.whole, c.body, "{name}");
            assert_eq!(Refusal::AuthFailed, r.reason, "{name}");
        }
        Err(e) => panic!("{name}: {e:?}"),
    }
    true
}

/// Judge what the client `got` of a body after its Hello that reads. Returns whether its rows
/// read too.
fn judge_read(c: &Case<'_>, got: Got) -> bool {
    let (name, body) = (c.name, c.body);
    let ready = (got.connected).unwrap_or_else(|e| panic!("{name}: {e:?}"));
    let another = c.of == Decoded::Pong && c.whole != body;
    let later = if another || c.of == Decoded::Ending {
        closed()
    } else {
        Some(Ok(()))
    };
    assert_eq!(later, got.later, "{name}: the connection closed or not");
    match c.of {
        Decoded::Ready => assert_eq!(Ready::read(body), Ok(ready), "{name}"),
        Decoded::Pong => {
            let want = client::Error::Unexpected {
                stream: 0,
                kind: Kind::Pong,
            };
            let want = if another { Err(want) } else { Ok(()) };
            assert_eq!(Some(want), got.pinged, "{name}");
        }
        Decoded::TxnOpened => {
            let id = wire::read_opened(body).expect("the id reads");
            assert_eq!(Some(Ok(id)), got.opened, "{name}");
        }
        Decoded::Error | Decoded::Ending => {
            let f = client::Failure::read(body).expect("the Error reads");
            let want = if c.of == Decoded::Error {
                client::Error::Server(f)
            } else {
                client::Error::Ended(f)
            };
            assert_eq!(Some(Err(want)), got.replied, "{name}");
            return true;
        }
        _ => {}
    }
    got.replied.is_none_or(|replied| {
        let reply = replied.unwrap_or_else(|e| panic!("{name}: {e:?}"));
        judge_reply(c, &reply)
    })
}

/// Judge the `reply` to a text of one result. Returns whether its rows read at their type.
fn judge_reply(c: &Case<'_>, reply: &client::Reply) -> bool {
    let (name, body) = (c.name, c.body);
    let [result] = &reply.results[..] else {
        panic!("{name}: one result: {:?}", reply.results)
    };
    let whole = ended(counted(&result.rows[0]));
    let end = if c.of == Decoded::End { body } else { &whole };
    assert_eq!(End::read(end), Ok(reply.end), "{name}");
    let described = result.described().map(|d| d.map(|d| d.ty));
    if c.of == Decoded::ResultType {
        let read = ResultType::read(&mut reader(body)).map(|d| d.ty);
        assert_eq!(Some(read), described, "{name}");
        return true;
    }
    assert_eq!(Some(Ok(c.ty.clone())), described, "{name}");
    if c.of == Decoded::Rows {
        assert_eq!(vec![body.to_vec()], result.rows, "{name}");
    }
    let read = rows(c.ty, &result.rows[0]);
    assert_eq!(read, result.elements(c.ty), "{name}");
    read.is_ok()
}

/// Contract: wire.md's malformed messages, for a client. Each body the client decodes, altered
/// or arbitrary, gives the reply it states or an error naming why it does not read, within the
/// client's wait and with rows bounded by the bytes that hold them.
#[test]
fn every_altered_body_gives_its_reply_or_a_typed_error_and_each_decoder_is_reached() {
    let outcome = Sim::new(17, adtb_sim::Config::default()).run(|rt| {
        let addr = Addr::Unix(PathBuf::from("/run/adtb/altered.sock"));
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
        let password = scram::base64(&Rng::new(17).next_u64().to_le_bytes());
        let verifier = scram::Verifier::new(&password, &[3; scram::SALT], scram::ITERATIONS);
        let of = every();
        let mut reached = Reached::default();
        profile::draw_until(profile::sweep(0..360), 360..12_000, &mut |seed| {
            let mut rng = Rng::new(seed);
            let of = of[seed as usize % of.len()];
            let (ty, rows) = typed(&mut rng);
            let again = of == Decoded::Challenge && rng.below(4) == 0;
            let sent = Arc::new(Mutex::new(None));
            let mut script = Script {
                of,
                rng,
                verifier: verifier.clone(),
                exchange: None,
                again,
                ty: ty.clone(),
                rows,
                sent: sent.clone(),
            };
            let server = rt.clone();
            let thread = rt.spawn("scripted", move || {
                assert!(scripted(&server, socket, &mut |m| script.answer(m)));
            });
            let got = talk(&rt, &addr, of, &password);
            rt.join(thread);
            let (whole, body) = (sent.lock().expect("unpoisoned").take()).expect("a body was sent");
            let case = format!("seed {seed} {of:?} at {ty:?}: {body:02x?} for {whole:02x?}");
            let second = client::Error::Unexpected {
                stream: 0,
                kind: Kind::AuthChallenge,
            };
            if again {
                assert_eq!(
                    Some(second),
                    got.connected.err(),
                    "{case}: a second challenge"
                );
                reached.again += 1;
                return true;
            }
            let c = Case {
                name: &case,
                of,
                ty: &ty,
                whole: &whole,
                body: &body,
            };
            let read = judge(&c, got);
            if whole != body {
                let all = if read {
                    &mut reached.read
                } else {
                    &mut reached.unread
                };
                *all.entry(of).or_default() += 1;
                let past = matches!(count(&mut reader(&body)), Err(wire::Error::Limit { .. }));
                reached.counts += usize::from(of == Decoded::Rows && past);
            }
            reached.floors().iter().any(|(_, n)| *n < FLOOR)
        });
        eprintln!("{:?}", reached.floors());
        for (what, n) in reached.floors() {
            profile::assert_reached(&what, n, FLOOR);
        }
        assert_eq!(Ok(Done::Closed), done(Op::CloseSocket { socket }));
    });
    assert_eq!(Outcome::Finished, outcome);
}

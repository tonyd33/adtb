//! The wire protocol over the simulated network: the preface, Hello and Ready with peer
//! authentication and binding, then Call and CallText with their rows, End and Error, Credit,
//! Cancel, Ping, Goodbye, the stream idle limit and shutdown. Each expected value is the one
//! wire.md and catalog.md's constructor ids state.

use adtb_testkit::hex;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use adtb::runtime::{
    Addr, AlignedBuf, Clock, Completion, Done, FatalIo, Instant, Io, IoError, Op, OpKind, Runtime,
    SocketId, ThreadId, Threads, Ticket,
};
use adtb::testing::{Damage, Plant};
use adtb::{Database, Log, OpenOptions, Registration};
use adtb_server::{Config, Endpoint, Server, Settings, Wire};
use adtb_sim::{Action, Match, Outcome, Plan, Sim, SimRuntime};
use adtb_simkit::open;
use adtb_testkit::Unwound;
use adtb_wire::wire::{
    self, Bind, Call, CallOptions, CallText, Chunks, Decoder, Direction, End, Hello, Kind, Limits,
    Message, MessageLimits, PREFACE, Param, Proto, Reader, Ready, Reassembler, Refusal, Refused,
    StreamId, Type, Value, Version,
};

const SCHEMA: &str = "module shop
add module shop
add type Customer = { id: Key customers, name: Text }
add relation customers : Customer key id generate sequence
";

const GRANTS: &str =
    "module shop\ngrant read customers, insert customers, update customers to web\n";

const LOG: &[&str] = &[SCHEMA, GRANTS];

/// Ordinals: `names` 1, `named` 2, `add` 3.
const APP: &str = "import shop
query names () -> Set Text = from c in customers select c.name
query named (n: Text) -> Set Text = from c in customers where c.name == n select c.name
txn add (n: Text) -> Key customers =
  transact
    let c = insert customers { name: n }
    return key c
";

const BUNDLE: &str = "web-1.0";
const IDLE: Duration = Duration::from_secs(1);
const MAX_STREAMS: u32 = 3;
const MAX_MESSAGE: usize = 1 << 20;
/// How long a stream that sends nothing is taken to wait for its client.
const PAUSE: Duration = Duration::from_millis(5);
const CREDIT: u64 = 16384;
const WORKERS: usize = 2;

/// Returns the version hash of [`LOG`], computed once in the process.
fn version_hash() -> [u8; 32] {
    static HASH: OnceLock<[u8; 32]> = OnceLock::new();
    *HASH.get_or_init(|| {
        let mut source = adtb_lang::evolve::Source::default();
        for text in LOG {
            let options = adtb_lang::parse::Options::default();
            let file = (adtb_lang::parse::parse_migration(text, options).ok())
                .expect("the migration parses");
            source = source.migrate(&file, text).expect("the migration applies");
        }
        adtb::version_hash(&source).expect("the log resolves")
    })
}

fn version() -> Version {
    Version {
        number: LOG.len() as u64,
        hash: version_hash(),
    }
}

/// A Hello of role `role` by `mechanism`, bound to `binding`.
fn hello(binding: Option<Bind>, mechanism: &str, role: &str) -> Hello {
    Hello {
        proto_min: Proto { major: 3, minor: 0 },
        proto_max: Proto { major: 3, minor: 0 },
        features: Vec::new(),
        codecs: Vec::new(),
        max_frame: 1 << 16,
        client_id: [0; 16],
        client_name: "wire test".into(),
        database: String::new(),
        binding,
        mechanism: mechanism.into(),
        role: role.into(),
        initial: Vec::new(),
        edition: None,
    }
}

fn bound() -> Option<Bind> {
    Some(Bind {
        bundle: BUNDLE.into(),
        version: version(),
        catalog: None,
    })
}

/// How a served database and its server end once the client's body returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ending {
    /// Shut the server down, then close the database.
    Shutdown,
    /// Shut the server down, which returns within `Settings::default().linger` and a second of
    /// the simulated clock, then close the database.
    Prompt,
    /// Drop the server, then close the database.
    Drop,
    /// Close the database, then drop the server.
    Close,
    /// Shut the server down and drop it, then close the database a fatal I/O failure stopped,
    /// which raises that failure.
    Stopped,
}

fn served(
    seed: u64,
    rows: usize,
    body: impl FnOnce(&SimRuntime, &Addr) -> Vec<ThreadId> + Send + 'static,
) {
    served_to(seed, rows, Ending::Shutdown, |_, db| db, body);
}

/// A database with the bundle registered, `web` mapped from the OS user `tester` on the
/// listener `local` and called `ann` there too, `web` holding `adhoc` and the bundle's call
/// grant, and a server listening on the database `prepare` returns from it; `body` runs as the
/// client, then the server and the database end as `end` states.
fn served_to(
    seed: u64,
    rows: usize,
    end: Ending,
    prepare: impl FnOnce(&SimRuntime, Database<SimRuntime>) -> Database<SimRuntime> + Send + 'static,
    body: impl FnOnce(&SimRuntime, &Addr) -> Vec<ThreadId> + Send + 'static,
) {
    served_with(MAX_MESSAGE, seed, rows, end, prepare, unix, body);
}

fn unix(server: &Server<SimRuntime>) -> Addr {
    let at = Endpoint::Unix(PathBuf::from("/run/adtb/wire.sock"));
    (server.listen(at, Settings::default())).expect("it listens")
}

/// As [`served_to`], the server listening where `listen` has it listen and taking messages of at
/// most `max_message` bytes.
fn served_with(
    max_message: usize,
    seed: u64,
    rows: usize,
    end: Ending,
    prepare: impl FnOnce(&SimRuntime, Database<SimRuntime>) -> Database<SimRuntime> + Send + 'static,
    listen: impl FnOnce(&Server<SimRuntime>) -> Addr + Send + 'static,
    body: impl FnOnce(&SimRuntime, &Addr) -> Vec<ThreadId> + Send + 'static,
) {
    let outcome = Sim::new(seed, adtb_sim::Config::default()).run(move |rt| {
        let at = |log: &[&str]| {
            open::opened(
                &rt,
                "wire.adt",
                &Log::new(log.iter().copied()),
                &open::options(WORKERS),
            )
        };
        let db = at(&LOG[..1]);
        db.role_authority().create_role("web").expect("the role");
        db.close().expect("it closes");
        let db = at(LOG);
        let authority = db.role_authority();
        authority
            .grant_capability("web", adtb::Capability::Adhoc, false)
            .expect("the capability");
        authority
            .map_peer("test*", "local", "web")
            .expect("the mapping");
        let text = format!(
            "bundle {BUNDLE} pins {} ({}) edition \"2026-10\" lease 8d\n{APP}",
            LOG.len(),
            hex(&version_hash())
        );
        let owner = authority.session("owner").expect("the owner");
        let reg = Registration::bundle(text).expect("the bundle parses");
        authority.register(&owner, &reg).expect("it registers");
        authority
            .grant(&owner, &format!("grant call {BUNDLE} to web"))
            .expect("it grants");
        write(
            &db,
            &format!(
                "set setting StreamIdleLimit = {{ limit: {}ms }}",
                IDLE.as_millis()
            ),
        );
        if rows > 0 {
            let names: Vec<String> = (0..rows).map(|i| format!("{:?}", name(i))).collect();
            let names = names.join(", ");
            write(
                &db,
                &format!("insert shop::customers from (from n in [{names}] select {{ name: n }})"),
            );
        }
        let db = prepare(&rt, db);
        rt.set_user(1000, "tester");
        let config = Arc::new(Config {
            db: db.clone(),
            database: "wire".into(),
            release: "adtb test".into(),
            max_frame: 1 << 16,
            max_streams: MAX_STREAMS,
            max_message,
        });
        let sched = db.scheduler().expect("the scheduler");
        let server = Server::new(rt.clone(), sched, move || {
            Box::new(Wire::new(config.clone()))
        });
        let addr = listen(&server);
        let (mut server, mut db) = (Unwound::new(server), Unwound::new(db));
        let threads = body(&rt, &addr);
        match end {
            Ending::Shutdown | Ending::Prompt => shut(&rt, server.get(), end),
            Ending::Stopped => {
                server.get().shutdown(Duration::from_millis(50));
                drop(server.take());
            }
            Ending::Drop => drop(server.take()),
            Ending::Close => {
                db.take().close().expect("it closes");
                drop(server.take());
            }
        }
        for t in threads {
            rt.join(t);
        }
        if end == Ending::Close {
            return;
        }
        let db = db.take();
        if end == Ending::Stopped {
            let closed = catch_unwind(AssertUnwindSafe(|| db.close()));
            let payload = closed.expect_err("the close raises the failure that stopped it");
            let failure =
                (payload.downcast_ref::<FatalIo>()).expect("the close raises a fatal I/O failure");
            assert_eq!(IoError::Failed, failure.cause());
        } else {
            db.close().expect("it closes");
        }
    });
    assert_eq!(Outcome::Finished, outcome, "seed {seed}, {end:?}");
}

/// Shut `server` down with a drain of 50 ms, which for `Ending::Prompt` returns within the linger
/// limit and a second of the simulated clock.
fn shut(rt: &SimRuntime, server: &Server<SimRuntime>, end: Ending) {
    let start = rt.now();
    server.shutdown(Duration::from_millis(50));
    let took = rt.now().saturating_since(start);
    let limit = Settings::default().linger + Duration::from_secs(1);
    assert!(
        end != Ending::Prompt || took <= limit,
        "the shutdown took {took:?}"
    );
}

fn write(db: &Database<SimRuntime>, text: &str) {
    db.query_text(text, &[], &adtb::CallOptions::default())
        .expect("the write commits");
}

/// A client's socket, its queue and the messages it has read.
struct Client {
    rt: SimRuntime,
    io: <SimRuntime as Runtime>::Io,
    socket: SocketId,
    /// Timers it stopped waiting for, whose completions it skips.
    stale: Vec<Ticket>,
    decoder: Decoder,
    messages: Reassembler,
    /// The header of each frame received, in order.
    frames: Vec<wire::Header>,
    got: VecDeque<Message>,
    ended: bool,
    /// What a failure to decode the server's bytes names.
    case: String,
}

const WAIT: Duration = Duration::from_secs(5);

impl Client {
    fn connect(rt: &SimRuntime, addr: &Addr) -> Client {
        let mut io = rt.io();
        let t = io.submit(Op::Connect { addr: addr.clone() });
        let socket = loop {
            if let Some(c) = io.poll() {
                assert_eq!(t, c.ticket, "a fresh queue completes only its Connect");
                let Ok(Done::Connected { socket }) = c.result else {
                    panic!("the client connects: {:?}", c.result);
                };
                break socket;
            }
            rt.park();
        };
        Client {
            rt: rt.clone(),
            io,
            socket,
            stale: Vec::new(),
            decoder: Decoder::new(Direction::Server, 1 << 16),
            messages: Reassembler::new(MessageLimits {
                message_bytes: 1 << 24,
                buffered_bytes: 1 << 24,
                partial_streams: 64,
            }),
            frames: Vec::new(),
            got: VecDeque::new(),
            ended: false,
            case: String::new(),
        }
    }

    /// Returns the completion of the first of `tickets` to complete.
    fn wait(&mut self, tickets: &[Ticket]) -> Completion {
        loop {
            while let Some(c) = self.io.poll() {
                if let Some(i) = self.stale.iter().position(|t| *t == c.ticket) {
                    self.stale.swap_remove(i);
                    continue;
                }
                assert!(
                    tickets.contains(&c.ticket),
                    "the client polled {:?}",
                    c.ticket
                );
                return c;
            }
            self.rt.park();
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        let mut at = 0;
        while at < bytes.len() {
            let buf = AlignedBuf::from_slice(&bytes[at..]);
            let t = self.io.submit(Op::Send {
                socket: self.socket,
                buf,
                bytes: 0..bytes.len() - at,
            });
            match self.wait(&[t]).result {
                Ok(Done::Sent(n)) => at += n,
                Err(_) => return,
                other => panic!("a send completed as {other:?}"),
            }
        }
    }

    fn message(&mut self, stream: u32, kind: Kind, body: &[u8]) {
        let bytes = framed(stream, kind, body);
        self.send(&bytes);
    }

    fn greet(&mut self, h: &Hello) {
        self.send(&PREFACE);
        self.message(0, Kind::Hello, &h.write().expect("the Hello encodes"));
    }

    /// Returns the next message, or `None` once the server has closed or `d` has passed.
    fn next_within(&mut self, d: Duration) -> Option<Message> {
        let by = self.rt.now() + d;
        while self.got.is_empty() && !self.ended && self.rt.now() < by {
            if let Some(bytes) = self.recv(by) {
                self.take(&bytes);
            }
        }
        self.got.pop_front()
    }

    /// Returns how `op` completed, cancelled at `by`.
    fn until(&mut self, op: Op, by: Instant) -> Completion {
        let op = self.io.submit(op);
        let timer = self.io.submit(Op::Timer { at: by });
        let c = self.wait(&[op, timer]);
        if c.ticket == op {
            self.stale.push(timer);
            return c;
        }
        let cancel = self.io.submit(Op::Cancel { target: op });
        let first = self.wait(&[op, cancel]);
        let second = self.wait(&[op, cancel]);
        if first.ticket == op { first } else { second }
    }

    /// Returns the bytes one receive got by `by`, or `None` when it got none, setting `ended`
    /// once the server has closed.
    fn recv(&mut self, by: Instant) -> Option<Vec<u8>> {
        let c = self.until(
            Op::Recv {
                socket: self.socket,
                buf: AlignedBuf::zeroed(4 << 10),
            },
            by,
        );
        match c.result {
            Err(IoError::Canceled) => None,
            Ok(Done::Received(0)) | Err(_) => {
                self.ended = true;
                None
            }
            Ok(Done::Received(n)) => Some(c.buf.expect("a Recv returns its buffer")[..n].to_vec()),
            other => panic!("a Recv completed as {other:?}"),
        }
    }

    fn take(&mut self, mut input: &[u8]) {
        loop {
            let f = (self.decoder.next(&mut input))
                .unwrap_or_else(|e| panic!("{}: the server's frames decode: {e:?}", self.case));
            let Some(f) = f else { return };
            self.frames.push(f.header);
            let m = (self.messages.push(f)).unwrap_or_else(|e| {
                panic!("{}: the server's messages reassemble: {e:?}", self.case)
            });
            self.got.extend(m);
        }
    }

    #[track_caller]
    fn next(&mut self) -> Message {
        self.next_within(WAIT).expect("a message arrives")
    }

    /// Returns whether the server closed the connection within `d` with nothing more sent.
    fn closed_within(&mut self, d: Duration) -> bool {
        self.next_within(d).is_none() && self.ended
    }

    fn close(mut self) {
        let t = self.io.submit(Op::CloseSocket {
            socket: self.socket,
        });
        assert_eq!(Ok(Done::Closed), self.wait(&[t]).result);
    }
}

/// Returns the frames of message `body` of `kind` on `stream`.
fn framed(stream: u32, kind: Kind, body: &[u8]) -> Vec<u8> {
    let chunks = Chunks::new(StreamId(stream), kind, body, Direction::Client, 1 << 14)
        .expect("the client's message frames");
    let mut bytes = Vec::new();
    for f in chunks {
        let head = (f.header.encode(Direction::Client, 1 << 14)).expect("the header encodes");
        bytes.extend_from_slice(&head);
        bytes.extend_from_slice(&f.body);
    }
    bytes
}

fn name(i: usize) -> String {
    format!("customer {i:04}")
}

const LIMITS: Limits = Limits {
    bytes: 1 << 24,
    items: 1 << 20,
};

/// Returns `n` as a `uvarint`.
fn uv(n: u64) -> Vec<u8> {
    let mut w = wire::Writer::new();
    w.uvarint(n);
    w.into_bytes()
}

/// The constructor ids of catalog.md's prelude sums.
const RETRY: u64 = 49;
const REJECTED: u64 = 50;
const FATAL: u64 = 51;
const OVERLOADED: u64 = 61;
const STREAM_IDLE: u64 = 62;
const SHUTDOWN: u64 = 481;
const CANCELLED: u64 = 78;
const UNKNOWN_QUERY: u64 = 84;
const UNKNOWN_TRANSACTION: u64 = 85;
const MALFORMED: u64 = 104;
const QUARANTINED: u64 = 105;
const STORAGE: u64 = 107;

/// Returns the encoding of the prelude `Error` of constructor `ctor` and reason `reason`, its
/// fields encoded as `fields`.
fn reason(ctor: u64, reason: u64, fields: &[u8]) -> Vec<u8> {
    [uv(ctor), uv(reason), fields.to_vec()].concat()
}

/// Returns the encoded prelude `Error` of Error message `m`.
fn error_of(m: &Message) -> Vec<u8> {
    assert_eq!(Kind::Error, m.kind, "an Error, not {m:?}");
    let mut r = Reader::new(&m.body, LIMITS);
    let value = r.bytes().expect("an Error body is bytes").to_vec();
    r.finish().expect("an Error body is its bytes alone");
    value
}

/// Returns whether Error message `m` is `Fatal { Malformed }` with some detail.
fn is_malformed(m: &Message) -> bool {
    has_detail(m, FATAL, MALFORMED)
}

/// Returns whether `m` is an Error of constructor `ctor` and reason `why`, whose one field is a
/// text.
fn has_detail(m: &Message, ctor: u64, why: u64) -> bool {
    let e = error_of(m);
    let head = reason(ctor, why, &[]);
    e.starts_with(&head) && {
        let mut r = Reader::new(&e[head.len()..], LIMITS);
        r.text().is_ok() && r.finish().is_ok()
    }
}

/// Returns the elements of Rows message `m`, each of type `ty`.
fn rows_of(m: &Message, ty: &Type) -> Vec<Value> {
    assert_eq!(Kind::Rows, m.kind, "Rows, not {m:?}");
    let mut r = Reader::new(&m.body, LIMITS);
    let n = r.uvarint().expect("a row count");
    let rows = (0..n)
        .map(|_| wire::decode(ty, &mut r).expect("a row of the type"))
        .collect();
    r.finish().expect("nothing past the rows");
    rows
}

fn texts(values: Vec<Value>) -> Vec<String> {
    (values.into_iter())
        .map(|v| match v {
            Value::Text(t) => t,
            other => panic!("a text, not {other:?}"),
        })
        .collect()
}

/// Returns the bytes of a call of `ordinal` with `args`, granting `credit`.
fn call(ordinal: u64, args: &[u8], credit: u64, options: CallOptions) -> Vec<u8> {
    let c = Call {
        ordinal,
        format: wire::Format::Rows,
        credit,
        args: args.to_vec(),
        options,
    };
    c.write().expect("the Call encodes")
}

fn text(t: &str, params: Vec<Param>, credit: u64) -> Vec<u8> {
    text_with(t, params, credit, CallOptions::default())
}

fn text_with(t: &str, params: Vec<Param>, credit: u64, options: CallOptions) -> Vec<u8> {
    let c = CallText {
        text: t.into(),
        format: wire::Format::Rows,
        credit,
        params,
        options,
    };
    c.write().expect("the CallText encodes")
}

fn text_arg(t: &str) -> Vec<u8> {
    let mut w = wire::Writer::new();
    w.text(t).expect("NFC");
    w.into_bytes()
}

/// Returns a client of `addr` bound to the bundle, past its Ready.
#[track_caller]
fn ready(rt: &SimRuntime, addr: &Addr, binding: Option<Bind>) -> (Client, Ready) {
    let mut c = Client::connect(rt, addr);
    c.greet(&hello(binding, "peer", "web"));
    let m = c.next();
    assert_eq!((StreamId(0), Kind::Ready), (m.stream, m.kind), "{m:?}");
    (c, Ready::read(&m.body).expect("Ready decodes"))
}

/// Returns the messages of stream `stream` up to and with its final one, and the data bytes,
/// those of its ResultType and Rows bodies.
#[track_caller]
fn until_final(c: &mut Client, stream: u32) -> (Vec<Message>, Message) {
    let mut data = Vec::new();
    loop {
        let m = c.next();
        assert_eq!(StreamId(stream), m.stream, "{m:?}");
        if matches!(m.kind, Kind::End | Kind::Error) {
            return (data, m);
        }
        data.push(m);
    }
}

fn end_of(m: &Message) -> End {
    assert_eq!(Kind::End, m.kind, "End, not {m:?}");
    End::read(&m.body).expect("End decodes")
}

#[test]
fn ready_states_the_session_a_peer_mapped_role_opens() {
    served(1, 0, |rt, addr| {
        let (c, r) = ready(rt, addr, bound());
        let want = Ready {
            proto: Proto { major: 3, minor: 0 },
            features: Vec::new(),
            codec: String::new(),
            max_frame: 1 << 16,
            max_streams: MAX_STREAMS,
            connection: r.connection,
            server: "adtb test".into(),
            edition: "2026-10".into(),
            last: Vec::new(),
            lease_until: r.lease_until,
            stream_idle: IDLE.as_micros() as i64,
            txn_limit: Some(5_000_000),
            idle_limit: None,
        };
        assert_eq!(want, r);
        assert!(r.lease_until.is_some(), "a bound Ready states the lease");
        c.close();
        let (c, r) = ready(rt, addr, None);
        assert_eq!((None, "2026-10"), (r.lease_until, r.edition.as_str()));
        c.close();
        Vec::new()
    });
}

/// Returns Hellos the server refuses, each with the reason and, where wire.md or the server
/// states it, the message.
fn refusals() -> Vec<(Hello, Refusal, Option<&'static str>)> {
    let v1 = Version {
        number: 1,
        ..version()
    };
    let pinned = |version, catalog| {
        Some(Bind {
            bundle: BUNDLE.into(),
            version,
            catalog,
        })
    };
    vec![
        (
            Hello {
                proto_min: Proto { major: 2, minor: 0 },
                proto_max: Proto { major: 2, minor: 3 },
                ..hello(bound(), "peer", "web")
            },
            Refusal::UnsupportedProtocol,
            Some("3.0..3.0, and the client offers 2.0..2.3: upgrade the client"),
        ),
        (
            Hello {
                proto_min: Proto { major: 3, minor: 1 },
                proto_max: Proto { major: 4, minor: 0 },
                ..hello(bound(), "peer", "web")
            },
            Refusal::UnsupportedProtocol,
            Some("3.0..3.0, and the client offers 3.1..4.0: upgrade the server"),
        ),
        (
            hello(bound(), "SCRAM-SHA-256", "web"),
            Refusal::AuthFailed,
            Some(""),
        ),
        (
            hello(bound(), "certificate", "web"),
            Refusal::AuthFailed,
            Some(""),
        ),
        (
            hello(bound(), "peer", "owner"),
            Refusal::AuthFailed,
            Some(""),
        ),
        (
            Hello {
                database: "other".into(),
                ..hello(bound(), "peer", "web")
            },
            Refusal::UnknownDatabase,
            Some("other"),
        ),
        (
            Hello {
                edition: Some("2026-10".into()),
                ..hello(bound(), "peer", "web")
            },
            Refusal::EditionLocked,
            Some(""),
        ),
        (
            Hello {
                edition: Some("1999-01".into()),
                ..hello(None, "peer", "web")
            },
            Refusal::UnknownEdition,
            Some("1999-01"),
        ),
        (
            hello(pinned(v1, None), "peer", "web"),
            Refusal::VersionMismatch,
            None,
        ),
        (
            hello(pinned(version(), Some(version())), "peer", "web"),
            Refusal::CatalogMismatch,
            None,
        ),
        (
            hello(
                Some(Bind {
                    bundle: "web-9.9".into(),
                    version: version(),
                    catalog: None,
                }),
                "peer",
                "web",
            ),
            Refusal::Denied,
            None,
        ),
        (
            Hello {
                initial: vec![1],
                ..hello(bound(), "peer", "web")
            },
            Refusal::Malformed,
            None,
        ),
    ]
}

#[test]
fn a_hello_the_server_does_not_serve_answers_one_refusal_and_closes() {
    served(10, 0, |rt, addr| {
        for (h, want, message) in refusals() {
            let mut c = Client::connect(rt, addr);
            c.greet(&h);
            let m = c.next();
            assert_eq!((StreamId(0), Kind::Error), (m.stream, m.kind), "{h:?}");
            let got = Refused::read(&m.body).expect("a refusal before Ready decodes");
            assert_eq!(want, got.reason, "{h:?}: {got:?}");
            assert!(message.is_none_or(|t| t == got.message), "{h:?}: {got:?}");
            assert!(
                c.closed_within(WAIT),
                "{h:?}: the server closes after its refusal"
            );
            c.close();
        }
        Vec::new()
    });
}

/// A Hello whose peer mapping or role the server cannot read, here for an unreadable page of the
/// catalog relation holding it, is refused `Internal`, not as a failed authentication.
#[test]
fn a_hello_whose_mapping_or_role_cannot_be_read_is_refused_internal() {
    for (seed, relation, ctor) in [
        (16, "catalog::peer_mappings", "PeerMapping"),
        (17, "catalog::roles", "Role"),
    ] {
        let unreadable = move |rt: &SimRuntime, db: Database<SimRuntime>| {
            db.close().expect("it closes");
            let options = OpenOptions {
                pool_bytes: Some(1),
                ..open::options(2)
            };
            let db = open::opened(rt, "wire.adt", &Log::new(LOG.iter().copied()), &options);
            let t = db.testing();
            let heap = t.heap(relation, ctor).expect("the catalog declares it");
            for page in t.owned(heap).expect("its pages") {
                let damage = Damage::Unreadable;
                t.plant(Plant::Refuse { page, damage }).expect("the damage");
            }
            db
        };
        served_to(seed, 0, Ending::Shutdown, unreadable, move |rt, addr| {
            let mut c = Client::connect(rt, addr);
            c.greet(&hello(None, "peer", "web"));
            let m = c.next();
            assert_eq!((StreamId(0), Kind::Error), (m.stream, m.kind), "{relation}");
            let got = Refused::read(&m.body).expect("a refusal before Ready decodes");
            assert_eq!(Refusal::Internal, got.reason, "{relation}: {got:?}");
            assert!(c.closed_within(WAIT), "{relation}");
            c.close();
            Vec::new()
        });
    }
}

/// A fatal I/O failure a bound Hello's step meets ends that connection unanswered and not its
/// worker: each later Hello, past the number of workers, ends so too, and the server shuts down.
#[test]
fn a_fatal_failure_in_a_hello_closes_its_connection_unanswered() {
    served_to(
        13,
        0,
        Ending::Stopped,
        |_, db| db,
        |rt, addr| {
            rt.plan(Plan::new().rule(
                Match::kinds([OpKind::Write, OpKind::Sync]).prefixed("wire.adt-log"),
                Action::Fail(IoError::Failed),
            ));
            let denied = Bind {
                bundle: "web-9.9".into(),
                version: version(),
                catalog: None,
            };
            for i in 0..3 {
                let mut c = Client::connect(rt, addr);
                c.greet(&hello(Some(denied.clone()), "peer", "web"));
                assert!(c.closed_within(WAIT), "Hello {i} closes with no reply");
                c.close();
            }
            Vec::new()
        },
    );
}

#[test]
fn a_malformed_hello_is_refused_and_a_bad_preface_or_silence_closes_unanswered() {
    served(11, 0, |rt, addr| {
        let mut short = hello(bound(), "peer", "web")
            .write()
            .expect("the Hello encodes");
        short[8..12].copy_from_slice(&100u32.to_le_bytes());
        for (i, (kind, body)) in [(Kind::Hello, short), (Kind::Ping, vec![1; 8])]
            .into_iter()
            .enumerate()
        {
            let mut c = Client::connect(rt, addr);
            c.send(&PREFACE);
            c.message(0, kind, &body);
            let m = c.next();
            let got = Refused::read(&m.body).expect("a refusal before Ready decodes");
            assert_eq!(Refusal::Malformed, got.reason, "case {i}: {got:?}");
            assert!(c.closed_within(WAIT), "case {i}");
            c.close();
        }
        let mut c = Client::connect(rt, addr);
        c.send(b"adt\x01");
        assert!(
            c.closed_within(WAIT),
            "another preface closes with no reply"
        );
        c.close();
        let mut c = Client::connect(rt, addr);
        let limit = Settings::default().handshake;
        assert!(
            c.closed_within(limit * 2),
            "no Hello closes at the handshake limit unanswered"
        );
        c.close();
        let accepted = rt.now();
        let mut c = Client::connect(rt, addr);
        let (_, first) = adtb_wire::scram::Client::first(&[7; adtb_wire::scram::NONCE], false);
        c.greet(&Hello {
            initial: first,
            ..hello(None, "SCRAM-SHA-256", "web")
        });
        assert_eq!(Kind::AuthChallenge, c.next().kind);
        assert!(
            c.closed_within(limit * 2) && rt.now() >= accepted + limit,
            "a client silent after AuthChallenge closes at the handshake limit unanswered"
        );
        c.close();
        Vec::new()
    });
}

#[test]
fn a_call_answers_its_rows_then_end() {
    served(2, 3, |rt, addr| {
        let (mut c, _) = ready(rt, addr, bound());
        c.message(1, Kind::Call, &call(1, &[], CREDIT, CallOptions::default()));
        let (data, last) = until_final(&mut c, 1);
        let mut got: Vec<String> = data
            .iter()
            .flat_map(|m| texts(rows_of(m, &Type::Text)))
            .collect();
        got.sort();
        assert_eq!((0..3).map(name).collect::<Vec<_>>(), got);
        let end = end_of(&last);
        assert_eq!((3, 1, None), (end.rows, end.attempts, end.commit));
        assert!(end.snapshot.is_some() && !end.incomplete, "{end:?}");
        c.message(
            3,
            Kind::Call,
            &call(3, &text_arg("zed"), CREDIT, CallOptions::default()),
        );
        let (data, last) = until_final(&mut c, 3);
        let keys: Vec<Value> = data.iter().flat_map(|m| rows_of(m, &Type::I64)).collect();
        assert_eq!(
            vec![Value::Int(4)],
            keys,
            "the fourth customer's sequence key"
        );
        let end = end_of(&last);
        assert_eq!(
            (1, 1, None, false),
            (end.rows, end.attempts, end.snapshot, end.incomplete)
        );
        assert!(end.commit.is_some(), "{end:?}");
        c.close();
        Vec::new()
    });
}

#[test]
fn a_refused_call_answers_one_error_on_its_stream() {
    served(12, 0, |rt, addr| {
        let (mut c, _) = ready(rt, addr, bound());
        let refused: Vec<(Vec<u8>, Vec<u8>)> = vec![
            (
                call(9, &[], CREDIT, CallOptions::default()),
                reason(REJECTED, UNKNOWN_QUERY, &[]),
            ),
            (
                call(
                    1,
                    &[],
                    CREDIT,
                    CallOptions {
                        txn: Some(7),
                        ..CallOptions::default()
                    },
                ),
                reason(REJECTED, UNKNOWN_TRANSACTION, &[]),
            ),
        ];
        let mut stream = 5;
        for (body, want) in refused {
            c.message(stream, Kind::Call, &body);
            let (data, last) = until_final(&mut c, stream);
            assert_eq!(
                (Vec::new(), want),
                (data, error_of(&last)),
                "stream {stream}"
            );
            stream += 2;
        }
        let malformed = [
            call(2, &[5], CREDIT, CallOptions::default()),
            call(
                2,
                &[text_arg("zed"), vec![0]].concat(),
                CREDIT,
                CallOptions::default(),
            ),
            call(1, &[], CREDIT - 1, CallOptions::default()),
            {
                let mut b = call(1, &[], CREDIT, CallOptions::default());
                b[1] = 1;
                b
            },
        ];
        for body in malformed {
            c.message(stream, Kind::Call, &body);
            let (data, last) = until_final(&mut c, stream);
            assert!(
                data.is_empty() && is_malformed(&last),
                "stream {stream}: {last:?}"
            );
            stream += 2;
        }
        c.message(
            stream - 2,
            Kind::Call,
            &call(1, &[], CREDIT, CallOptions::default()),
        );
        let (data, last) = until_final(&mut c, stream - 2);
        assert!(
            data.is_empty() && is_malformed(&last),
            "a reused stream id: {last:?}"
        );
        let unserved = [
            (Kind::Begin, FATAL, MALFORMED),
            (Kind::Commit, FATAL, MALFORMED),
            (Kind::Rollback, FATAL, MALFORMED),
            (Kind::Append, FATAL, MALFORMED),
            (Kind::AppendData, FATAL, MALFORMED),
            (Kind::AppendEnd, FATAL, MALFORMED),
            (Kind::Subscribe, FATAL, MALFORMED),
            (Kind::FeedAck, FATAL, MALFORMED),
        ];
        for (kind, ctor, why) in unserved {
            c.message(stream, kind, &[]);
            let (data, last) = until_final(&mut c, stream);
            assert!(
                data.is_empty() && has_detail(&last, ctor, why),
                "{kind:?}: {last:?}"
            );
            stream += 2;
        }
        c.close();
        let (mut c, _) = ready(rt, addr, None);
        c.message(1, Kind::Call, &call(1, &[], CREDIT, CallOptions::default()));
        let (_, last) = until_final(&mut c, 1);
        assert_eq!(
            reason(REJECTED, UNKNOWN_QUERY, &[]),
            error_of(&last),
            "an ad hoc session"
        );
        c.close();
        Vec::new()
    });
}

#[test]
fn a_call_text_answers_a_result_type_before_its_rows() {
    served(3, 3, |rt, addr| {
        let (mut c, _) = ready(rt, addr, None);
        let all = "from c in shop::customers select c.name";
        c.message(1, Kind::CallText, &text(all, Vec::new(), CREDIT));
        let (data, last) = until_final(&mut c, 1);
        assert_eq!(
            (Kind::ResultType, vec![0x08, 0x00]),
            (data[0].kind, data[0].body.clone())
        );
        let mut got: Vec<String> = data[1..]
            .iter()
            .flat_map(|m| texts(rows_of(m, &Type::Text)))
            .collect();
        got.sort();
        assert_eq!((0..3).map(name).collect::<Vec<_>>(), got);
        assert_eq!((3, None), (end_of(&last).rows, end_of(&last).commit));
        let one = "from c in shop::customers where c.name == n select c.name";
        let n = Param {
            name: "n".into(),
            ty: Type::Text,
            value: Value::Text(name(1)),
        };
        c.message(3, Kind::CallText, &text(one, vec![n], CREDIT));
        let (data, last) = until_final(&mut c, 3);
        assert_eq!(vec![name(1)], texts(rows_of(&data[1], &Type::Text)));
        assert_eq!(1, end_of(&last).rows);
        c.close();
        Vec::new()
    });
}

/// Returns the data messages of `stream` that arrive before it stalls for want of credit, and
/// its final message if it came.
fn until_stalled(c: &mut Client, stream: u32) -> (Vec<Message>, Option<Message>) {
    let mut got = Vec::new();
    while let Some(m) = c.next_within(PAUSE) {
        assert_eq!(StreamId(stream), m.stream, "{m:?}");
        if matches!(m.kind, Kind::End | Kind::Error) {
            return (got, Some(m));
        }
        got.push(m);
    }
    (got, None)
}

fn data_bytes(ms: &[Message]) -> u64 {
    ms.iter().map(|m| m.body.len() as u64).sum()
}

/// The bytes of one Rows message holding one of the names: its count, length and text.
const ONE_ROW: u64 = 1 + 1 + 13;

#[test]
fn credit_bounds_the_result_bytes_and_more_credit_resumes_them() {
    const ROWS: usize = 3000;
    served(4, ROWS, |rt, addr| {
        let (mut c, _) = ready(rt, addr, bound());
        c.message(1, Kind::Call, &call(1, &[], CREDIT, CallOptions::default()));
        let (mut granted, mut sent, mut got, mut stalls) = (CREDIT, 0, Vec::new(), 0);
        let last = loop {
            let (data, last) = until_stalled(&mut c, 1);
            sent += data_bytes(&data);
            assert!(sent <= granted, "{sent} bytes past the {granted} granted");
            got.extend(data.iter().flat_map(|m| texts(rows_of(m, &Type::Text))));
            if let Some(last) = last {
                break last;
            }
            stalls += 1;
            assert!(
                granted - sent < ONE_ROW,
                "it stalled at {sent} of {granted}"
            );
            c.message(1, Kind::Credit, &(CREDIT as u32).to_le_bytes());
            granted += CREDIT;
        };
        assert!(
            stalls >= 2,
            "the result outran the credit only {stalls} times"
        );
        got.sort();
        assert_eq!((0..ROWS).map(name).collect::<Vec<_>>(), got);
        assert_eq!(ROWS as u64, end_of(&last).rows);
        c.close();
        Vec::new()
    });
}

/// A text that writes, so its rows follow its commit, and then reads every name.
const WRITE_THEN_READ: &str =
    "insert shop::customers { name: \"late\" }\nfrom c in shop::customers select c.name";

#[test]
fn cancel_stops_a_read_with_cancelled_and_leaves_a_commit_incomplete() {
    served(5, 3000, |rt, addr| {
        let (mut c, _) = ready(rt, addr, bound());
        c.message(1, Kind::Call, &call(1, &[], CREDIT, CallOptions::default()));
        let (data, last) = until_stalled(&mut c, 1);
        assert!(
            !data.is_empty() && last.is_none(),
            "the read stalls on its credit"
        );
        c.message(1, Kind::Cancel, &[]);
        let (data, last) = until_final(&mut c, 1);
        assert_eq!(
            (Vec::new(), reason(REJECTED, CANCELLED, &[])),
            (data, error_of(&last))
        );
        c.message(1, Kind::Cancel, &[]);
        c.message(0, Kind::Ping, &9u64.to_le_bytes());
        let pong = c.next();
        assert_eq!(
            (StreamId(0), Kind::Pong),
            (pong.stream, pong.kind),
            "a closed stream's Cancel is ignored"
        );
        c.message(
            3,
            Kind::CallText,
            &text(WRITE_THEN_READ, Vec::new(), CREDIT),
        );
        let (data, last) = until_stalled(&mut c, 3);
        assert!(
            !data.is_empty() && last.is_none(),
            "the committed text stalls on its credit"
        );
        c.message(3, Kind::Cancel, &[]);
        let (_, last) = until_final(&mut c, 3);
        let end = end_of(&last);
        assert!(end.commit.is_some() && end.incomplete, "{end:?}");
        c.close();
        Vec::new()
    });
}

#[test]
fn ping_answers_pong_and_goodbye_closes() {
    served(6, 0, |rt, addr| {
        let (mut c, _) = ready(rt, addr, None);
        let nonce = 0x0102_0304_0506_0708u64;
        c.message(0, Kind::Ping, &nonce.to_le_bytes());
        let pong = c.next();
        assert_eq!(
            (StreamId(0), Kind::Pong, nonce.to_le_bytes().to_vec()),
            (pong.stream, pong.kind, pong.body)
        );
        c.message(0, Kind::Goodbye, &[]);
        assert!(c.closed_within(WAIT), "Goodbye closes the connection");
        c.close();
        Vec::new()
    });
}

#[test]
fn a_stream_idle_past_the_limit_fails_before_commit_and_ends_incomplete_after() {
    served(7, 3000, |rt, addr| {
        let (mut c, _) = ready(rt, addr, bound());
        c.message(1, Kind::Call, &call(1, &[], CREDIT, CallOptions::default()));
        let (_, last) = until_final(&mut c, 1);
        let limit = (IDLE.as_micros() as i64).to_le_bytes();
        assert_eq!(reason(RETRY, STREAM_IDLE, &limit), error_of(&last));
        c.message(
            3,
            Kind::CallText,
            &text(WRITE_THEN_READ, Vec::new(), CREDIT),
        );
        let (data, last) = until_final(&mut c, 3);
        let end = end_of(&last);
        assert!(end.commit.is_some() && end.incomplete, "{end:?}");
        let rows: u64 = data
            .iter()
            .skip(1)
            .map(|m| rows_of(m, &Type::Text).len() as u64)
            .sum();
        assert_eq!(rows, end.rows, "End counts the rows sent");
        c.close();
        Vec::new()
    });
}

#[test]
fn streams_past_the_bound_are_overloaded() {
    served(8, 3000, |rt, addr| {
        let (mut c, _) = ready(rt, addr, bound());
        for s in 0..MAX_STREAMS {
            c.message(
                1 + 2 * s,
                Kind::Call,
                &call(1, &[], CREDIT, CallOptions::default()),
            );
        }
        let over = 1 + 2 * MAX_STREAMS;
        c.message(
            over,
            Kind::Call,
            &call(1, &[], CREDIT, CallOptions::default()),
        );
        let overloaded = loop {
            let m = c.next();
            if m.stream == StreamId(over) {
                break m;
            }
        };
        let none = 0i64.to_le_bytes();
        assert_eq!(reason(RETRY, OVERLOADED, &none), error_of(&overloaded));
        c.close();
        Vec::new()
    });
}

/// However the server or its database ends while a call runs, the call answers
/// `Retry { Shutdown }` and the connection closes: a server's shutdown, its drop and the close of
/// its database before the server.
#[test]
fn a_shutdown_drop_or_close_answers_a_running_call_with_retry_shutdown() {
    for (seed, end) in [
        (9, Ending::Shutdown),
        (14, Ending::Drop),
        (15, Ending::Close),
    ] {
        served_to(
            seed,
            3000,
            end,
            |_, db| db,
            move |rt, addr| {
                let (rt2, addr) = (rt.clone(), addr.clone());
                let main = rt.current();
                let stalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let seen = stalled.clone();
                let t = rt.spawn("client", move || {
                    let (mut c, _) = ready(&rt2, &addr, bound());
                    c.message(1, Kind::Call, &call(1, &[], CREDIT, CallOptions::default()));
                    let (data, last) = until_stalled(&mut c, 1);
                    assert!(
                        !data.is_empty() && last.is_none(),
                        "{end:?}: the read stalls on its credit"
                    );
                    seen.store(true, std::sync::atomic::Ordering::Release);
                    rt2.unpark(main);
                    let (_, last) = until_final(&mut c, 1);
                    assert_eq!(reason(RETRY, SHUTDOWN, &[]), error_of(&last), "{end:?}");
                    assert!(
                        c.closed_within(WAIT),
                        "{end:?}: the server closes once its streams end"
                    );
                    c.close();
                });
                while !stalled.load(std::sync::atomic::Ordering::Acquire) {
                    rt.park();
                }
                vec![t]
            },
        );
    }
}

/// A client's failed assertion, on the run's own thread or on a thread it spawned while it waits,
/// fails the run at once with the assertion's payload.
#[test]
fn a_failed_client_assertion_fails_the_run_with_its_payload() {
    const FAILED: &str = "the client's assertion fails";
    for spawned in [false, true] {
        let run = catch_unwind(AssertUnwindSafe(|| {
            served(20, 0, move |rt, addr| {
                if !spawned {
                    let _client = ready(rt, addr, bound());
                    std::panic::panic_any(FAILED);
                }
                let (rt2, addr) = (rt.clone(), addr.clone());
                let t = rt.spawn("client", move || {
                    let _client = ready(&rt2, &addr, bound());
                    std::panic::panic_any(FAILED);
                });
                rt.join(t);
                Vec::new()
            });
        }));
        let payload = run.expect_err("the run fails");
        let got = payload.downcast_ref::<&str>().copied();
        assert_eq!(Some(FAILED), got, "spawned {spawned}");
    }
}

#[path = "wire_fuzz.rs"]
mod fuzz;

#[path = "wire_txn.rs"]
mod txn;

#[path = "wire_stop.rs"]
mod stop;

#[path = "wire_faults.rs"]
mod faults;

#[path = "wire_auth.rs"]
mod auth;

#[path = "wire_credit.rs"]
mod credit;

#[path = "wire_peer.rs"]
mod peer;

#[path = "wire_switch.rs"]
mod switch;

#[path = "wire_waits.rs"]
mod waits;

#[path = "wire_requests.rs"]
mod requests;

#[path = "wire_ends.rs"]
mod ends;

#[path = "wire_hostile.rs"]
mod hostile;

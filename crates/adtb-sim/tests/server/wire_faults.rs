//! The Rust client and the server across network faults: delays, short counts, drops, resets at
//! drawn socket ops and partitions, under a workload of calls, text calls and interactive
//! transactions with Cancel from two clients, on a Unix socket or over TLS by the seed. Each
//! outcome is checked against the workload's own model of what its request may return, and the
//! rows at the end against every outcome. The writes `add`, a text pair and a transaction's
//! Commit carry request numbers, and one whose connection is lost before its reply is sent again
//! with its number on a new connection until it is answered.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use adtb::runtime::Instant;
use adtb_client as client;
use adtb_server::Tls;
use adtb_sim::{NetFaults, Node};
use adtb_testkit::certs::{Cert, Profile, always};
use adtb_testkit::{Rng, profile};
use adtb_wire::wire::{Begin, Commit};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use super::*;

type Conn = client::Client<SimRuntime>;

const NAMES: u64 = 1;
const NAMED: u64 = 2;
const ADD: u64 = 3;
const SERIALIZATION: u64 = 59;
const TRANSACTION_EXPIRED: u64 = 82;
/// The id of the prelude's `True`.
const TRUE: u64 = 2;
/// The interactive transaction idle limit the database sets.
const TXN_IDLE: Duration = Duration::from_millis(20);
/// How many times a write whose connection was lost is sent again before the client gives up.
const RESENDS: u32 = 8;
/// How many resends sent once their request's record committed the search reaches.
const FOUND: usize = 3;
/// Enough names that a read of them all passes [`CREDIT`].
const MANY: usize = 1500;
/// How long a client waits for the server's next bytes: past every partition and drop stall the
/// search draws, so a wait that ends is a hang.
const PATIENCE: Duration = Duration::from_secs(2);
/// The longest partition drawn, past both idle limits.
const LONGEST: Duration = Duration::from_millis(60);
const ATTEMPTS: u32 = 4;
/// The socket ops of the run a reset may be placed at.
const OPS: u64 = 300;
const CLIENTS: usize = 2;
const READ_TEXT: &str = "from c in shop::customers select c.name";

/// One request of the workload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    /// `add` of one name, with a request number.
    Add,
    /// A CallText inserting two names, with a request number.
    Pair,
    /// `names`, which reads every name.
    Read,
    /// A CallText reading every name.
    ReadText,
    /// `named`, then `add` of two names, in a transaction `transact` runs again on
    /// `Serialization`, its Commit with a request number.
    Txn,
    /// `add` with Cancel after the delay, in the call's own write when it is zero.
    CancelAdd(Duration),
    /// A transaction adding two names whose Commit has Cancel after it.
    CommitCancel,
    /// A transaction adding one name, then a second with Cancel after the delay, then Commit.
    CancelInside(Duration),
}

impl Ask {
    fn draw(rng: &mut Rng) -> Ask {
        let after = Duration::from_micros(rng.below(3) * rng.below(400));
        match rng.below(10) {
            0 | 3 => Ask::Add,
            1 => Ask::Pair,
            2 => Ask::Read,
            4 => Ask::ReadText,
            5 => Ask::Txn,
            6 => Ask::CancelAdd(after),
            7 | 8 => Ask::CommitCancel,
            _ => Ask::CancelInside(after),
        }
    }

    fn interactive(self) -> bool {
        matches!(self, Ask::Txn | Ask::CommitCancel | Ask::CancelInside(_))
    }

    fn reads(self) -> bool {
        matches!(self, Ask::Read | Ask::ReadText)
    }
}

/// What a request came to, as the workload's model judges it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Got {
    /// Answered with End carrying a commit position.
    Committed,
    /// Answered with the refusal of this reason, which applies nothing.
    Refused(u64),
    /// The names a read answered.
    Read(BTreeSet<String>),
    /// The connection ended before the answer; `committing` once a request that commits was
    /// sent.
    Lost { committing: bool },
    /// A transaction's request failed before the client wrote any byte of it, so it commits
    /// nothing.
    Unwritten,
    /// An outcome the request cannot have.
    Wrong(String),
}

/// One request and its outcome.
#[derive(Debug)]
struct Settled {
    client: usize,
    ask: Ask,
    /// The names it writes, all or none.
    names: Vec<String>,
    /// The names of a call answered `Cancelled`, which nothing holds.
    never: Vec<String>,
    sent: Instant,
    settled: Instant,
    /// When a transaction's client sent each of its requests.
    asked: Vec<Instant>,
    got: Got,
    /// Whether a Cancel was sent on the stream of a write that commits before its answer was
    /// read.
    cancelled: bool,
    attempts: u32,
    /// How many times it was sent again after its connection was lost.
    resends: u32,
    /// Whether a resend of it was sent once its request's record was committed.
    found: bool,
}

/// What one request's run returns to its client.
struct Step {
    got: Got,
    names: Vec<String>,
    never: Vec<String>,
    cancelled: bool,
    attempts: u32,
    /// Whether the connection can serve the next request.
    alive: bool,
    /// A write carrying a request number whose connection was lost before its reply.
    pending: Option<Pending>,
}

/// A write to send again on a new connection: the request, the result elements its reply holds
/// when known, and the refusals it may get.
struct Pending {
    request: client::Request,
    rows: Option<u64>,
    allowed: &'static [u64],
}

impl Step {
    fn new(got: Got, names: &[String]) -> Step {
        let alive = !matches!(got, Got::Lost { .. } | Got::Unwritten | Got::Wrong(_));
        Step {
            got,
            names: names.to_vec(),
            never: Vec::new(),
            cancelled: false,
            attempts: 1,
            alive,
            pending: None,
        }
    }

    /// Returns the step of write `pending`, failed with `e`: pending when its connection was
    /// lost.
    fn sent(e: client::Error, pending: Pending, names: &[String]) -> Step {
        let got = failed(e, pending.allowed, true);
        let lost = matches!(got, Got::Lost { .. });
        let mut step = Step::new(got, names);
        step.pending = lost.then_some(pending);
        step
    }
}

/// The faults of one seed.
#[derive(Clone, Debug)]
struct Faults {
    net: NetFaults,
    /// The numbers of the socket ops of the server's address that reset their connection.
    strikes: Vec<u64>,
    /// Each partition's start after the last one healed, and how long it holds.
    partitions: Vec<(Duration, Duration)>,
}

impl Faults {
    fn draw(rng: &mut Rng) -> Faults {
        let chance = |rng: &mut Rng, p: f64| if rng.below(2) == 0 { 0.0 } else { p };
        let net = NetFaults {
            delay: (Duration::from_micros(1), Duration::from_micros(500)),
            short: chance(rng, 0.3),
            reset: chance(rng, 0.003),
            drop: chance(rng, 0.003),
            ..NetFaults::default()
        };
        let strikes = (0..rng.below(4)).map(|_| 1 + rng.below(OPS)).collect();
        let longest = LONGEST.as_micros() as u64;
        let partitions = (0..rng.below(3))
            .map(|_| {
                let gap = Duration::from_micros(rng.below(8000));
                (gap, Duration::from_micros(2000 + rng.below(longest - 2000)))
            })
            .collect();
        Faults {
            net,
            strikes,
            partitions,
        }
    }
}

/// What one seed's run came to.
#[derive(Debug, Default)]
struct Run {
    settled: Vec<Settled>,
    /// When each partition started and healed.
    partitions: Vec<(Instant, Instant)>,
    /// When each Recv of each client that moved bytes completed.
    received: Vec<Vec<Instant>>,
    /// The name of each row at the end, read without faults, or why the read failed.
    end: Option<Result<Vec<String>, String>>,
    /// Whether its clients reached the server over TLS.
    tls: bool,
}

fn inside(txn: u64) -> CallOptions {
    CallOptions {
        txn: Some(txn),
        ..CallOptions::default()
    }
}

fn pause(rt: &SimRuntime, io: &mut <SimRuntime as Runtime>::Io, d: Duration) {
    if d.is_zero() {
        return;
    }
    let t = io.submit(Op::Timer { at: rt.now() + d });
    loop {
        if let Some(c) = io.poll() {
            assert_eq!((t, Ok(Done::Fired)), (c.ticket, c.result));
            return;
        }
        rt.park();
    }
}

/// Returns the reason of `f` when its whole value is a refusal the model admits.
fn admitted(f: &client::Failure) -> Option<u64> {
    let micros = |d: Duration| (d.as_micros() as i64).to_le_bytes().to_vec();
    let expired = [micros(TXN_IDLE), uv(TRUE)].concat();
    let whole = [
        (CANCELLED, reason(REJECTED, CANCELLED, &[])),
        (
            TRANSACTION_EXPIRED,
            reason(REJECTED, TRANSACTION_EXPIRED, &expired),
        ),
        (STREAM_IDLE, reason(RETRY, STREAM_IDLE, &micros(IDLE))),
        (
            UNKNOWN_TRANSACTION,
            reason(REJECTED, UNKNOWN_TRANSACTION, &[]),
        ),
    ];
    let serialization = reason(RETRY, SERIALIZATION, &[]);
    if f.value.starts_with(&serialization) {
        return Some(SERIALIZATION);
    }
    (whole.iter()).find_map(|(id, v)| (*v == f.value).then_some(*id))
}

/// Returns what failure `e` of a request comes to when `allowed` holds the refusals it may have.
fn failed(e: client::Error, allowed: &[u64], committing: bool) -> Got {
    match e {
        client::Error::Io(IoError::Reset)
        | client::Error::Unwritten(IoError::Reset)
        | client::Error::Closed => Got::Lost { committing },
        client::Error::Server(f) => match admitted(&f) {
            Some(id) if allowed.contains(&id) => Got::Refused(id),
            _ => Got::Wrong(format!("refused {f:?}")),
        },
        e => Got::Wrong(format!("{e:?}")),
    }
}

/// Returns what the End of a write outside a transaction comes to, given the result elements it
/// returns when known and whether a Cancel was sent on its stream, after which its rows may be
/// dropped unsent.
fn written(end: &End, rows: Option<u64>, cancelled: bool) -> Got {
    let sent = if end.incomplete {
        cancelled && rows.is_none_or(|r| end.rows < r)
    } else {
        rows.is_none_or(|r| end.rows == r)
    };
    if end.commit.is_some() && sent {
        Got::Committed
    } else {
        Got::Wrong(format!("a write ended {end:?}"))
    }
}

/// Returns the names a read's reply holds, or why it is no read of a set whose every element
/// was sent.
fn read(reply: &client::Reply, text: bool) -> Got {
    let mut names = BTreeSet::new();
    let mut elements = 0;
    for r in &reply.results {
        if text != r.result_type.is_some() {
            return Got::Wrong(format!("a result type on a text read only: {r:?}"));
        }
        match r.elements(&Type::Text) {
            Ok(vs) => {
                elements += vs.len();
                names.extend(texts(vs));
            }
            Err(e) => return Got::Wrong(format!("the rows do not read: {e:?}")),
        }
    }
    let counted = reply.end.rows == elements as u64 && names.len() == elements;
    if reply.end.commit.is_some() || reply.end.incomplete || !counted {
        return Got::Wrong(format!("a read ended {:?}", reply.end));
    }
    Got::Read(names)
}

/// Add `name` in transaction `txn`. Returns why its End is wrong in `wrong`.
fn add_in(
    c: &mut Conn,
    name: &str,
    txn: u64,
    wrong: &mut Option<String>,
) -> Result<(), client::Error> {
    let reply = c.call(ADD, text_arg(name), inside(txn))?;
    if reply.end.commit.is_some() || reply.end.rows != 1 || reply.end.incomplete {
        wrong.get_or_insert(format!("a call in a transaction ended {:?}", reply.end));
    }
    Ok(())
}

/// Roll back `txn` after a refusal inside it, which answers `got`.
fn abandon(c: &mut Conn, txn: u64, got: Got, names: &[String]) -> Step {
    let mut step = Step::new(got, names);
    match c.rollback(txn) {
        Ok(_) | Err(client::Error::Server(_)) => {}
        Err(_) => step.alive = false,
    }
    step
}

/// Send Commit of `txn`, with Cancel after it when `cancel`, and judge its reply.
fn commit(c: &mut Conn, txn: u64, cancel: bool, names: &[String]) -> Step {
    let body = Commit {
        txn,
        request: None,
        durability: None,
    }
    .write();
    let reply = c.request(Kind::Commit, &body).and_then(|stream| {
        if cancel {
            c.cancel(stream)?;
        }
        c.reply(stream)
    });
    let got = match reply {
        Ok(reply) => written(&reply.end, Some(0), cancel),
        Err(e) => failed(e, &[SERIALIZATION, TRANSACTION_EXPIRED], true),
    };
    let mut step = Step::new(got, names);
    step.cancelled = cancel;
    step
}

/// Send write `request`, whose reply holds `rows` result elements when known, and judge its
/// reply.
fn numbered(
    c: &mut Conn,
    request: Result<client::Request, client::Error>,
    rows: Option<u64>,
    names: &[String],
) -> Step {
    let request = match request {
        Ok(r) => r,
        Err(e) => {
            return Step::new(
                Got::Wrong(format!("the write does not encode: {e:?}")),
                names,
            );
        }
    };
    match c.send(&request) {
        Ok(reply) => Step::new(written(&reply.end, rows, false), names),
        Err(e) => {
            let allowed = &[SERIALIZATION];
            Step::sent(
                e,
                Pending {
                    request,
                    rows,
                    allowed,
                },
                names,
            )
        }
    }
}

fn single(c: &mut Conn, numbers: &mut client::Numbers, ask: Ask, names: &[String]) -> Step {
    let reads = [SERIALIZATION, STREAM_IDLE];
    let got = match ask {
        Ask::Add => {
            let request = c.call_request(numbers, ADD, text_arg(&names[0]), CallOptions::default());
            return numbered(c, request, Some(1), names);
        }
        Ask::Pair => {
            let text = (names.iter())
                .map(|n| format!("insert shop::customers {{ name: \"{n}\" }}"))
                .collect::<Vec<_>>()
                .join("\n");
            let request = c.text_request(numbers, &text, Vec::new(), CallOptions::default());
            return numbered(c, request, None, names);
        }
        Ask::Read => match c.call(NAMES, Vec::new(), CallOptions::default()) {
            Ok(reply) => read(&reply, false),
            Err(e) => failed(e, &reads, false),
        },
        Ask::ReadText => match c.call_text(READ_TEXT, Vec::new(), CallOptions::default()) {
            Ok(reply) => read(&reply, true),
            Err(e) => failed(e, &reads, false),
        },
        _ => unreachable!("{ask:?} runs in a transaction"),
    };
    Step::new(got, names)
}

fn cancel_add(
    rt: &SimRuntime,
    io: &mut <SimRuntime as Runtime>::Io,
    c: &mut Conn,
    after: Duration,
    names: &[String],
) -> Step {
    let args = text_arg(&names[0]);
    let reply = if after.is_zero() {
        c.send_call_cancelled(ADD, args, CallOptions::default())
            .and_then(|stream| c.reply(stream))
    } else {
        c.send_call(ADD, args, CallOptions::default())
            .and_then(|stream| {
                pause(rt, io, after);
                c.cancel(stream)?;
                c.reply(stream)
            })
    };
    let got = match reply {
        Ok(reply) => written(&reply.end, Some(1), true),
        Err(e) => failed(e, &[SERIALIZATION, CANCELLED], true),
    };
    let mut step = Step::new(got, names);
    step.cancelled = true;
    if step.got == Got::Refused(CANCELLED) {
        step.never = std::mem::take(&mut step.names);
    }
    step
}

fn transact(
    rt: &SimRuntime,
    c: &mut Conn,
    numbers: &mut client::Numbers,
    names: &[String],
    asked: &mut Vec<Instant>,
) -> Step {
    let mut wrong = None;
    asked.push(rt.now());
    let ran = c.transact(&Begin::default(), ATTEMPTS, Some(numbers), |c, txn| {
        asked.push(rt.now());
        c.call(NAMED, text_arg(&names[0]), inside(txn))?;
        for n in names {
            asked.push(rt.now());
            add_in(c, n, txn, &mut wrong)?;
        }
        asked.push(rt.now());
        Ok(())
    });
    let mut step = match ran {
        Ok(done) => {
            let mut step = Step::new(written(&done.end, Some(0), false), names);
            step.attempts = done.attempts;
            step
        }
        Err(client::Error::Unsettled { request, cause }) => {
            let allowed = &[SERIALIZATION, TRANSACTION_EXPIRED, UNKNOWN_TRANSACTION];
            let pending = Pending {
                request: *request,
                rows: Some(0),
                allowed,
            };
            let mut step = Step::sent(*cause, pending, names);
            step.attempts = 0;
            step
        }
        Err(client::Error::Unwritten(IoError::Reset)) => {
            let mut step = Step::new(Got::Unwritten, names);
            step.attempts = 0;
            step
        }
        Err(e) => {
            let mut step = Step::new(
                failed(e, &[SERIALIZATION, TRANSACTION_EXPIRED], true),
                names,
            );
            step.attempts = 0;
            step
        }
    };
    if let Some(why) = wrong {
        step.got = Got::Wrong(why);
        step.pending = None;
    }
    step
}

/// Run a transaction adding `names`, the last with Cancel after `cancel` when set, then Commit,
/// with Cancel after it when `cancel` is not set.
fn interactive(
    rt: &SimRuntime,
    io: &mut <SimRuntime as Runtime>::Io,
    c: &mut Conn,
    cancel: Option<Duration>,
    names: &[String],
    asked: &mut Vec<Instant>,
) -> Step {
    let refusals = [SERIALIZATION, TRANSACTION_EXPIRED];
    asked.push(rt.now());
    let txn = match c.begin(&Begin::default()) {
        Ok(txn) => txn,
        Err(e) => return Step::new(failed(e, &refusals, false), names),
    };
    let mut wrong = None;
    let (last, first) = names.split_last().expect("a transaction adds a name");
    for n in first {
        asked.push(rt.now());
        if let Err(e) = add_in(c, n, txn, &mut wrong) {
            return abandon(c, txn, failed(e, &refusals, false), names);
        }
    }
    asked.push(rt.now());
    let Some(after) = cancel else {
        if let Err(e) = add_in(c, last, txn, &mut wrong) {
            return abandon(c, txn, failed(e, &refusals, false), names);
        }
        asked.push(rt.now());
        let step = commit(c, txn, true, names);
        return Step {
            got: wrong.map_or(step.got.clone(), Got::Wrong),
            ..step
        };
    };
    let sent = if after.is_zero() {
        c.send_call_cancelled(ADD, text_arg(last), inside(txn))
    } else {
        c.send_call(ADD, text_arg(last), inside(txn))
            .and_then(|stream| {
                pause(rt, io, after);
                c.cancel(stream).map(|()| stream)
            })
    };
    let mut never = Vec::new();
    match sent.and_then(|stream| c.reply(stream)) {
        Ok(reply)
            if reply.end.commit.is_some() || reply.end.rows != u64::from(!reply.end.incomplete) =>
        {
            wrong.get_or_insert(format!(
                "a cancelled call in a transaction ended {:?}",
                reply.end
            ));
        }
        Ok(_) => {}
        Err(e) => match failed(e, &[SERIALIZATION, TRANSACTION_EXPIRED, CANCELLED], false) {
            Got::Refused(CANCELLED) => never.push(last.clone()),
            got => return abandon(c, txn, got, names),
        },
    }
    let kept: Vec<String> = names
        .iter()
        .filter(|n| !never.contains(n))
        .cloned()
        .collect();
    asked.push(rt.now());
    let mut step = commit(c, txn, false, &kept);
    step.got = wrong.map_or(step.got, Got::Wrong);
    step.never = never;
    step
}

fn step(
    rt: &SimRuntime,
    io: &mut <SimRuntime as Runtime>::Io,
    c: &mut Conn,
    numbers: &mut client::Numbers,
    ask: Ask,
    names: &[String],
    asked: &mut Vec<Instant>,
) -> Step {
    match ask {
        Ask::Add | Ask::Pair | Ask::Read | Ask::ReadText => single(c, numbers, ask, names),
        Ask::CancelAdd(after) => cancel_add(rt, io, c, after, names),
        Ask::Txn => transact(rt, c, numbers, names, asked),
        Ask::CommitCancel => interactive(rt, io, c, None, names, asked),
        Ask::CancelInside(after) => interactive(rt, io, c, Some(after), names, asked),
    }
}

/// The password of `web` over TLS.
const PASSWORD: &str = "pencil";

/// Returns the options of a run's clients and the TLS its listener serves: `web` by peer
/// authentication on a Unix socket, or by SCRAM with channel binding over TLS when `tls`.
fn transport(tls: bool) -> (client::Options, Option<Tls>) {
    let mut opts = client::Options::peer("web", bound());
    opts.wait = PATIENCE;
    if !tls {
        return (opts, None);
    }
    let (not_before, not_after) = always();
    let ca = Cert::authority("adtb test authority");
    let server = ca.issue(&Profile {
        subject: &[("CN", "db.test")],
        server: Some("db.test"),
        not_before,
        not_after,
    });
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(server.key));
    let served = Tls::new(vec![CertificateDer::from(server.der)], key, Vec::new());
    let roots = [CertificateDer::from(ca.der)];
    opts.tls = Some(client::Tls::new(&roots, "db.test", None).expect("the client's TLS loads"));
    opts.auth = client::Auth::ScramPlus(client::Password(PASSWORD.to_owned()));
    (opts, Some(served.expect("the server's TLS loads")))
}

/// Returns a connection by `opts`, connecting again while a fault ends the handshake.
fn connect(rt: &SimRuntime, addr: &Addr, opts: &client::Options) -> Result<Conn, String> {
    for _ in 0..64 {
        match Conn::connect(rt, addr, opts) {
            Ok(c) => return Ok(c),
            Err(
                client::Error::Io(IoError::Reset)
                | client::Error::Unwritten(IoError::Reset)
                | client::Error::Closed,
            ) => {}
            Err(e) => return Err(format!("the handshake fails: {e:?}")),
        }
    }
    Err("64 handshakes in a row lost their connection".into())
}

/// Returns the names client `me` writes in its request `i` of `ask`.
fn names_of(me: usize, i: usize, ask: Ask) -> Vec<String> {
    let parts: &[&str] = match ask {
        Ask::Read | Ask::ReadText => &[],
        Ask::Add | Ask::CancelAdd(_) => &["a"],
        _ => &["a", "b"],
    };
    parts.iter().map(|p| format!("c{me} r{i} {p}")).collect()
}

/// Returns whether `catalog::requests` holds a committed record of request `number`, read in
/// process by the owner.
fn recorded(db: &Database<SimRuntime>, number: u64) -> bool {
    let text = format!("count(r for r in catalog::requests where r.number == {number})");
    match adtb_simkit::api::query(db, &text).as_slice() {
        [n] if n == "0" => false,
        [n] if n == "1" => true,
        other => panic!("request {number} has {other:?} records"),
    }
}

/// Send the write `s` leaves pending again, each time on a new connection, until it is answered
/// or [`RESENDS`] resends were lost, keeping in `conn` the connection of the last that answered.
/// A resend sent once its request's record committed must get the recorded reply.
fn resend(
    rt: &SimRuntime,
    addr: &Addr,
    opts: &client::Options,
    db: &Database<SimRuntime>,
    conn: &mut Option<Conn>,
    s: &mut Step,
) -> (u32, bool) {
    let (mut resends, mut found) = (0, false);
    while let Some(p) = s.pending.take() {
        if resends == RESENDS {
            break;
        }
        let was = recorded(db, p.request.number());
        resends += 1;
        let mut c = match connect(rt, addr, opts) {
            Ok(c) => c,
            Err(why) => {
                s.got = Got::Wrong(why);
                break;
            }
        };
        let rows = p.rows;
        let step = match c.send(&p.request) {
            Ok(reply) => Step::new(written(&reply.end, rows, false), &s.names),
            Err(e) => Step::sent(e, p, &s.names),
        };
        (s.got, s.pending) = (step.got, step.pending);
        if was && !matches!(s.got, Got::Committed | Got::Lost { .. }) {
            s.got = Got::Wrong(format!("a resend of a committed request got {:?}", s.got));
        }
        found |= was && s.got == Got::Committed;
        if step.alive {
            *conn = Some(c);
        } else if c.close().is_err() {
            // A connection a fault ended is not read again.
        }
    }
    (resends, found)
}

/// Run `asks` as client `me`, connecting again after each connection lost.
fn client(
    rt: &SimRuntime,
    addr: &Addr,
    opts: &client::Options,
    db: &Database<SimRuntime>,
    me: usize,
    asks: &[Ask],
) -> Vec<Settled> {
    rt.set_node(Node(1));
    let mut io = rt.io();
    let mut opts = opts.clone();
    opts.client_id = [u8::try_from(me + 1).expect("fewer than 255 clients"); 16];
    let opts = &opts;
    let last = (u64::try_from(me).expect("a client's index fits") + 1) << 32;
    let mut numbers = client::Numbers::after(last);
    let mut conn: Option<Conn> = None;
    let mut out = Vec::new();
    for (i, &ask) in asks.iter().enumerate() {
        let names = names_of(me, i, ask);
        let c = match conn.take() {
            Some(c) => Ok(c),
            None => connect(rt, addr, opts),
        };
        let sent = rt.now();
        let mut asked = Vec::new();
        let mut s = match c {
            Ok(mut c) => {
                let s = step(rt, &mut io, &mut c, &mut numbers, ask, &names, &mut asked);
                if s.alive {
                    conn = Some(c);
                } else if c.close().is_err() {
                    // A connection a fault ended is not read again.
                }
                s
            }
            Err(why) => Step::new(Got::Wrong(why), &names),
        };
        let (resends, found) = resend(rt, addr, opts, db, &mut conn, &mut s);
        let stop = matches!(s.got, Got::Wrong(_));
        out.push(Settled {
            client: me,
            ask,
            names: s.names,
            never: s.never,
            sent,
            settled: rt.now(),
            asked,
            got: s.got,
            cancelled: s.cancelled,
            attempts: s.attempts,
            resends,
            found,
        });
        if stop {
            break;
        }
    }
    if let Some(c) = conn
        && c.close().is_err()
    {
        // A connection a fault ended is not read again.
    }
    out
}

/// Cut node 1 from node 0 for each drawn partition. Returns when each started and healed.
fn partition(rt: &SimRuntime, drawn: &[(Duration, Duration)]) -> Vec<(Instant, Instant)> {
    let mut io = rt.io();
    let mut out = Vec::new();
    for &(gap, held) in drawn {
        pause(rt, &mut io, gap);
        let from = rt.now();
        rt.partition(&[Node(0)], &[Node(1)]);
        pause(rt, &mut io, held);
        rt.heal();
        out.push((from, rt.now()));
    }
    out
}

/// Returns the name of each row of `shop::customers`, read on a new connection.
fn rows(rt: &SimRuntime, addr: &Addr, opts: &client::Options) -> Result<Vec<String>, String> {
    let mut c = connect(rt, addr, opts)?;
    let reply = (c.call_text(
        "from c in shop::customers select c",
        Vec::new(),
        CallOptions::default(),
    ))
    .map_err(|e| format!("the end's read fails: {e:?}"))?;
    let mut out = Vec::new();
    for r in &reply.results {
        let ty = match r.described() {
            Some(Ok(t)) => t.ty,
            other => return Err(format!("the end's read has no result type: {other:?}")),
        };
        let Type::Record { fields, .. } = &ty else {
            return Err(format!("a customer is a record, not {ty:?}"));
        };
        let at = (fields.iter().position(|f| f.name == "name")).ok_or("no field name")?;
        for v in r.elements(&ty).map_err(|e| format!("{e:?}"))? {
            match v {
                Value::Record(mut vs) if at < vs.len() => match vs.swap_remove(at) {
                    Value::Text(t) => out.push(t),
                    other => return Err(format!("a name is {other:?}")),
                },
                other => return Err(format!("a customer is {other:?}")),
            }
        }
    }
    c.goodbye()
        .map_err(|e| format!("the end's Goodbye fails: {e:?}"))?;
    Ok(out)
}

/// Run the workload of `seed` under its drawn faults.
fn run(seed: u64) -> Run {
    let mut rng = Rng::new(seed);
    let faults = Faults::draw(&mut rng);
    let asks: Vec<Vec<Ask>> = (0..CLIENTS)
        .map(|_| (0..6).map(|_| Ask::draw(&mut rng)).collect())
        .collect();
    let tls = rng.below(2) == 0;
    let (opts, served) = transport(tls);
    let out = Arc::new(Mutex::new(Run {
        tls,
        ..Run::default()
    }));
    let opened: Arc<Mutex<Option<Database<SimRuntime>>>> = Arc::default();
    let (kept, held) = (out.clone(), opened.clone());
    let limits = move |_: &SimRuntime, db: Database<SimRuntime>| {
        *held.lock().unwrap() = Some(db.clone());
        if tls {
            (db.role_authority().set_password("web", PASSWORD)).expect("the password");
        }
        let ms = TXN_IDLE.as_millis();
        write(
            &db,
            &format!("set setting IdleLimit = {{ limit: Some {{ value: {ms}ms }} }}"),
        );
        db
    };
    let listen = move |server: &Server<SimRuntime>| {
        let (at, settings) = match served {
            Some(tls) => (
                Endpoint::Tcp("127.0.0.1:0".parse().expect("an address"), tls),
                Settings {
                    name: Arc::from("tls"),
                    ..Settings::default()
                },
            ),
            None => (
                Endpoint::Unix(PathBuf::from("/run/adtb/wire.sock")),
                Settings::default(),
            ),
        };
        server.listen(at, settings).expect("it listens")
    };
    served_with(
        MAX_MESSAGE,
        seed,
        MANY,
        Ending::Shutdown,
        limits,
        listen,
        move |rt, addr| {
            let path = match addr {
                Addr::Unix(path) => path.to_string_lossy().into_owned(),
                Addr::Tcp(at) => at.to_string(),
            };
            let logs: Vec<_> = (0..CLIENTS)
                .map(|i| {
                    rt.logged(
                        Match::kind(OpKind::Recv)
                            .path(&path)
                            .on_thread(&format!("client {i}")),
                    )
                })
                .collect();
            rt.set_net_faults(faults.net.clone());
            rt.arm(Match::kinds([OpKind::Send, OpKind::Recv]).path(&path));
            let strikes = (faults.strikes.iter())
                .fold(Plan::new(), |p, &at| p.at(at, Action::Fail(IoError::Reset)));
            rt.extend(strikes);
            let db = (opened.lock().unwrap().clone()).expect("the database opened");
            let clients: Vec<_> = asks
                .into_iter()
                .enumerate()
                .map(|(i, asks)| {
                    let (rt2, addr, kept) = (rt.clone(), addr.clone(), kept.clone());
                    let (opts, db) = (opts.clone(), db.clone());
                    rt.spawn(&format!("client {i}"), move || {
                        let settled = client(&rt2, &addr, &opts, &db, i, &asks);
                        kept.lock().unwrap().settled.extend(settled);
                    })
                })
                .collect();
            let parted = partition(rt, &faults.partitions);
            for t in clients {
                rt.join(t);
            }
            rt.disarm();
            rt.set_net_faults(NetFaults::default());
            let mut run = kept.lock().unwrap();
            run.partitions = parted;
            run.received = (logs.iter())
                .map(|log| {
                    (log.entries().iter())
                        .filter(|e| e.bytes().is_some_and(|b| !b.is_empty()))
                        .filter_map(adtb_sim::Submitted::completed)
                        .collect()
                })
                .collect();
            run.end = Some(rows(rt, addr, &opts));
            Vec::new()
        },
    );
    std::mem::take(&mut *out.lock().unwrap())
}

/// What the search reached.
#[derive(Debug, Default)]
struct Reached {
    mid_result: usize,
    mid_commit: usize,
    within_idle: usize,
    past_idle: usize,
    cancel_crossing: usize,
    retried: usize,
    tls: usize,
    resent: usize,
    found: usize,
    /// Transactions whose request failed before a byte of it was written.
    unwritten: usize,
}

/// Returns how long `parts` cut the network between `from` and `to`.
fn partitioned(parts: &[(Instant, Instant)], from: Instant, to: Instant) -> Duration {
    (parts.iter())
        .map(|&(a, b)| b.min(to).saturating_since(a.max(from)))
        .sum()
}

/// Returns a bound on how long a transaction of `s` was idle at the server: the longest time from
/// the client's send of one request, before which the server had not ended it, to the reply to the
/// next, by which the server had received that one.
fn idled(s: &Settled) -> Duration {
    let ends = s.asked.iter().skip(2).chain([&s.settled]);
    (s.asked.iter().zip(ends))
        .map(|(&from, &to)| to.saturating_since(from))
        .max()
        .unwrap_or_default()
}

/// Check each refusal and loss of `run` against the faults that can explain it, and count what
/// it reached.
fn judge_requests(seed: u64, run: &Run, reached: &mut Reached) {
    for s in &run.settled {
        let at = format!("seed {seed} client {} {:?} {:?}", s.client, s.ask, s.names);
        let cut = partitioned(&run.partitions, s.sent, s.settled);
        match &s.got {
            Got::Wrong(why) => panic!("{at}: {why}"),
            Got::Refused(STREAM_IDLE) => assert!(
                !cut.is_zero() && s.settled.saturating_since(s.sent) >= IDLE,
                "{at}: StreamIdle with the network cut {cut:?}"
            ),
            Got::Refused(TRANSACTION_EXPIRED) => {
                let idle = idled(s);
                // A connection that drops what is sent stalls, then resets, and the write is resent.
                let stalled = !cut.is_zero() || s.resends > 0;
                assert!(
                    stalled && idle >= TXN_IDLE,
                    "{at}: TransactionExpired idle at most {idle:?} with the network cut {cut:?}"
                );
                reached.past_idle += usize::from(s.ask.interactive() && !cut.is_zero());
            }
            Got::Committed if s.ask.interactive() => {
                let short = (run.partitions.iter()).any(|&(a, b)| {
                    a >= s.sent && b <= s.settled && b.saturating_since(a) < TXN_IDLE
                });
                reached.within_idle += usize::from(short);
            }
            Got::Lost { .. } if s.ask.reads() => {
                let started =
                    (run.received[s.client].iter()).any(|&t| s.sent < t && t <= s.settled);
                reached.mid_result += usize::from(started);
            }
            _ => {}
        }
        reached.cancel_crossing += usize::from(s.cancelled && s.got == Got::Committed);
        reached.retried += usize::from(s.attempts > 1);
        reached.resent += usize::from(s.resends > 0);
        reached.found += usize::from(s.found);
    }
}

/// Check the rows at the end of `run` and every read against the outcomes of the writes.
fn judge_rows(seed: u64, run: &Run, reached: &mut Reached) {
    let end = match &run.end {
        Some(Ok(end)) => end,
        other => panic!("seed {seed}: the end's read: {other:?}"),
    };
    let mut held: BTreeMap<&str, usize> = BTreeMap::new();
    for n in end {
        *held.entry(n).or_default() += 1;
    }
    let initial: BTreeSet<String> = (0..MANY).map(name).collect();
    let mut written: BTreeSet<&str> = BTreeSet::new();
    for s in &run.settled {
        written.extend(s.names.iter().chain(&s.never).map(String::as_str));
    }
    for (n, count) in &held {
        assert!(*count == 1, "seed {seed}: {n:?} is held {count} times");
        assert!(
            initial.contains(*n) || written.contains(n),
            "seed {seed}: {n:?} was never written"
        );
    }
    for n in &initial {
        assert!(held.contains_key(n.as_str()), "seed {seed}: {n:?} is gone");
    }
    judge_writes(seed, run, &held, reached);
    judge_reads(seed, run, &held, &initial);
}

/// Check that the rows at the end, `held`, hold each write of `run` all or none, as its outcome
/// allows.
fn judge_writes(seed: u64, run: &Run, held: &BTreeMap<&str, usize>, reached: &mut Reached) {
    for s in &run.settled {
        let at = format!("seed {seed} client {} {:?}", s.client, s.ask);
        let present: Vec<bool> = s
            .names
            .iter()
            .map(|n| held.contains_key(n.as_str()))
            .collect();
        let all = present.iter().all(|p| *p);
        assert!(
            all || !present.iter().any(|p| *p),
            "{at}: {:?} is held in part: {present:?}",
            s.names
        );
        for n in &s.never {
            assert!(
                !held.contains_key(n.as_str()),
                "{at}: the cancelled {n:?} is held"
            );
        }
        match s.got {
            Got::Committed => {
                assert!(all, "{at}: the committed {:?} is not held", s.names);
                reached.mid_commit += usize::from(s.found);
            }
            Got::Refused(_) | Got::Lost { committing: false } | Got::Unwritten => {
                reached.unwritten += usize::from(s.got == Got::Unwritten);
                assert!(
                    !present.contains(&true),
                    "{at}: {:?} is held, never committed",
                    s.names
                );
            }
            Got::Lost { committing: true } => {
                reached.mid_commit += usize::from(all && !s.names.is_empty());
            }
            Got::Read(_) | Got::Wrong(_) => {}
        }
    }
}

/// Check each read of `run`: it holds every name committed before it was sent, only names
/// written before it was answered and held at the end, and each write's names all or none.
fn judge_reads(seed: u64, run: &Run, held: &BTreeMap<&str, usize>, initial: &BTreeSet<String>) {
    for r in &run.settled {
        let Got::Read(got) = &r.got else { continue };
        let at = format!(
            "seed {seed} client {} {:?} at {:?}",
            r.client, r.ask, r.sent
        );
        assert!(
            got.is_superset(initial),
            "{at}: a name of the database is missing"
        );
        for n in got {
            assert!(
                held.contains_key(n.as_str()),
                "{at}: {n:?} is read and gone at the end"
            );
        }
        for w in &run.settled {
            for n in &w.never {
                assert!(!got.contains(n), "{at}: the cancelled {n:?} is read");
            }
            if w.names.is_empty() {
                continue;
            }
            let seen: Vec<bool> = w.names.iter().map(|n| got.contains(n)).collect();
            assert!(
                seen.iter().all(|s| *s) || !seen.iter().any(|s| *s),
                "{at}: {:?} is read in part",
                w.names
            );
            if w.got == Got::Committed && w.settled <= r.sent {
                assert!(
                    seen.iter().all(|s| *s),
                    "{at}: {:?} committed before it and is not read",
                    w.names
                );
            }
            if w.sent > r.settled {
                assert!(
                    !seen.iter().any(|s| *s),
                    "{at}: {:?} is read before it was sent",
                    w.names
                );
            }
        }
    }
}

#[test]
fn calls_across_network_faults_settle_as_in_process_and_keep_every_commit() {
    let mut reached = Reached::default();
    let short = |r: &Reached| {
        r.mid_result < 1
            || r.mid_commit < 1
            || r.within_idle < 1
            || r.past_idle < 1
            || r.cancel_crossing < 1
            || r.retried < 1
            || r.tls < 1
            || r.found < FOUND
            || r.unwritten < 1
    };
    profile::draw_until(profile::sweep(122..146), 146..498, &mut |seed| {
        let run = run(seed);
        reached.tls += usize::from(run.tls);
        judge_requests(seed, &run, &mut reached);
        judge_rows(seed, &run, &mut reached);
        short(&reached)
    });
    profile::assert_reached("a reset mid-result", reached.mid_result, 1);
    profile::assert_reached("a reset mid-commit", reached.mid_commit, 1);
    profile::assert_reached(
        "a partition healed within the idle limit",
        reached.within_idle,
        1,
    );
    profile::assert_reached(
        "a partition healed past the idle limit",
        reached.past_idle,
        1,
    );
    profile::assert_reached("a Cancel crossing a commit", reached.cancel_crossing, 1);
    profile::assert_reached(
        "a transaction run again after Serialization",
        reached.retried,
        1,
    );
    profile::assert_reached("a run over TLS", reached.tls, 1);
    profile::assert_reached(
        "a write sent again after its connection was lost",
        reached.resent,
        1,
    );
    profile::assert_reached(
        "a resend sent once its request's record committed",
        reached.found,
        FOUND,
    );
    profile::assert_reached(
        "a transaction whose request failed before a byte of it was written",
        reached.unwritten,
        1,
    );
}

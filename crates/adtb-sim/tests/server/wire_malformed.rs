//! The Rust client against every row of the table of what a server may send that all clients are
//! held to: the bytes of each row in each phase of a connection, and what the client then does.

use adtb_testkit::Rng;
use adtb_wire::scram;
use serde_json::Value as Json;

use super::*;

const TABLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../sdk/malformed.json");

/// What stands in a row for the server's proof that it holds the password's verifier.
const FINAL: &str = "$final";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// After a Hello naming the mechanism `peer`.
    Peer,
    /// After a Hello beginning a SCRAM exchange.
    Scram,
    /// After the response to the challenge.
    Answered,
    /// In the write that holds Ready.
    Idle,
    /// After a request of this kind, on stream 1.
    Asked(Kind),
    /// After a CallText and the ResultType of its first item.
    Described,
    Ping,
    Goodbye,
}

impl Phase {
    /// Returns the phase the table names `name`, failing on one this runner cannot reach.
    fn named(name: &str) -> Phase {
        match name {
            "peer" => Phase::Peer,
            "scram" => Phase::Scram,
            "answered" => Phase::Answered,
            "idle" => Phase::Idle,
            "Call" => Phase::Asked(Kind::Call),
            "CallText" => Phase::Asked(Kind::CallText),
            "described" => Phase::Described,
            "Begin" => Phase::Asked(Kind::Begin),
            "Commit" => Phase::Asked(Kind::Commit),
            "Rollback" => Phase::Asked(Kind::Rollback),
            "Ping" => Phase::Ping,
            "Goodbye" => Phase::Goodbye,
            name => panic!("no phase is named {name}"),
        }
    }

    /// Returns the kind of the message the row's bytes answer.
    fn asked(self) -> Kind {
        match self {
            Phase::Peer | Phase::Scram | Phase::Idle => Kind::Hello,
            Phase::Answered => Kind::AuthResponse,
            Phase::Asked(kind) => kind,
            Phase::Described => Kind::CallText,
            Phase::Ping => Kind::Ping,
            Phase::Goodbye => Kind::Goodbye,
        }
    }

    fn handshake(self) -> bool {
        matches!(self, Phase::Peer | Phase::Scram | Phase::Answered)
    }

    /// Returns whether its request carries a number.
    fn numbered(self) -> bool {
        matches!(
            self,
            Phase::Described | Phase::Asked(Kind::Call | Kind::CallText | Kind::Commit)
        )
    }
}

#[derive(Debug)]
struct Row {
    what: String,
    phases: Vec<Phase>,
    send: Vec<String>,
    /// Whether the bytes break the protocol.
    malformed: bool,
    closes: bool,
    /// Whether the outcome of the request open is known then, none when it is still open.
    settled: Option<bool>,
    /// Whether only a client that knows the result's type can tell, which this one leaves to its
    /// caller.
    typed: bool,
}

/// Returns the rows of the table, failing on one this runner does not know how to send.
fn table() -> Vec<Row> {
    let text = std::fs::read_to_string(TABLE).expect("the table is there");
    let table: Json = serde_json::from_str(&text).expect("the table is JSON");
    let strings = |j: &Json| -> Vec<String> {
        let all = j.as_array().expect("an array").iter();
        all.map(|s| s.as_str().expect("a string").to_owned())
            .collect()
    };
    let flag = |j: &Json| j.as_bool().expect("a boolean");
    let read = |row: &Json| {
        let row = row.as_object().expect("a row is an object");
        for key in row.keys() {
            let known = [
                "what",
                "section",
                "phases",
                "send",
                "malformed",
                "closes",
                "settled",
                "typed",
            ];
            assert!(known.contains(&key.as_str()), "a row holds {key}");
        }
        Row {
            what: row["what"].as_str().expect("a name").to_owned(),
            phases: (strings(&row["phases"]).iter())
                .map(|p| Phase::named(p))
                .collect(),
            send: strings(&row["send"]),
            malformed: flag(&row["malformed"]),
            closes: flag(&row["closes"]),
            settled: (!row["settled"].is_null()).then(|| flag(&row["settled"])),
            typed: row.get("typed").is_some_and(flag),
        }
    };
    let rows = table["rows"].as_array().expect("the table holds rows");
    rows.iter().map(read).collect()
}

/// Returns the frames `send` spells: pairs of hexadecimal digits, `*N` after one repeating it, and
/// `$final`, which stands for `proof`.
fn bytes_of(send: &[String], proof: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for token in send.iter().flat_map(|s| s.split(' ')) {
        if token == FINAL {
            assert!(!proof.is_empty(), "a proof stands in no other phase");
            out.extend_from_slice(proof);
            continue;
        }
        let (digits, times) = token.split_once('*').unwrap_or((token, "1"));
        assert!(!digits.is_empty(), "a token of no bytes: {send:?}");
        let pairs = digits.as_bytes().chunks(2).map(|pair| {
            let pair = std::str::from_utf8(pair).expect("ASCII");
            assert_eq!(2, pair.len(), "a digit alone: {token}");
            u8::from_str_radix(pair, 16).expect("hexadecimal digits")
        });
        let bytes: Vec<u8> = pairs.collect();
        out.extend(bytes.repeat(times.parse().expect("a count")));
    }
    out
}

/// Returns an End of no rows after one attempt that carries a commit position.
fn committed() -> Vec<u8> {
    let end = End {
        rows: 0,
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

/// The scripted server's side of one connection, sending one row in one phase.
struct Script {
    phase: Phase,
    send: Vec<String>,
    /// Whether the row leaves its request open, which the server then answers.
    open: bool,
    verifier: scram::Verifier,
    exchange: Option<scram::Server>,
    /// Whether the row's bytes went out.
    sent: bool,
}

impl Script {
    fn answer(&mut self, m: &Message) -> Vec<u8> {
        if m.kind == self.phase.asked() && !self.sent {
            self.sent = true;
            return self.row(m);
        }
        match m.kind {
            Kind::Hello if self.phase == Phase::Answered => {
                let hello = Hello::read(&m.body).expect("the client's Hello reads");
                let nonce = [7; scram::NONCE];
                let begun =
                    scram::Server::challenge(&hello.initial, self.verifier.clone(), &nonce, false);
                let exchange = begun.expect("the client's first message reads");
                let body = wire::auth_body(exchange.server_first());
                self.exchange = Some(exchange);
                sent(0, 0x40, false, &body)
            }
            Kind::Hello => sent(0, READY, false, &ready_body()),
            Kind::Ping => sent(0, PONG, false, &m.body),
            _ => Vec::new(),
        }
    }

    fn row(&self, m: &Message) -> Vec<u8> {
        let proof = self.exchange.as_ref().map(|exchange| {
            let last = wire::read_auth(&m.body).expect("the client's final message reads");
            exchange
                .finish(&last, &[])
                .expect("the client proves the password")
        });
        let bytes = bytes_of(&self.send, proof.as_deref().unwrap_or_default());
        let before = match self.phase {
            Phase::Idle => sent(0, READY, false, &ready_body()),
            Phase::Described => sent(1, RESULT_TYPE, false, &[0x08, 0x00]),
            _ => Vec::new(),
        };
        let after = match m.kind {
            _ if !self.open => Vec::new(),
            Kind::Hello | Kind::AuthResponse => Vec::new(),
            Kind::Ping => sent(0, PONG, false, &m.body),
            Kind::Begin => sent(1, TXN_OPENED, false, &42u64.to_le_bytes()),
            _ => sent(1, END, false, &committed()),
        };
        [before, bytes, after].concat()
    }
}

/// Make the request of `phase` and wait for its reply, a result's elements read as text. Returns
/// what it failed with, and why its elements do not read.
fn ask(c: &mut Conn, phase: Phase) -> (Option<client::Error>, Option<wire::Error>) {
    let mut numbers = client::Numbers::after(0);
    let options = CallOptions::default;
    let request = match phase {
        Phase::Asked(Kind::Call) => c.call_request(&mut numbers, 1, Vec::new(), options()),
        Phase::Asked(Kind::CallText) | Phase::Described => {
            c.text_request(&mut numbers, "t", Vec::new(), options())
        }
        Phase::Asked(Kind::Commit) => Ok(client::Request::commit(&mut numbers, 42, None)),
        Phase::Asked(Kind::Begin) => return (c.begin(&Begin::default()).err(), None),
        Phase::Asked(Kind::Rollback) => return (c.rollback(42).err(), None),
        Phase::Ping => return (c.ping().err(), None),
        phase => panic!("no request is open in {phase:?}"),
    };
    match c.send(&request.expect("the request encodes")) {
        Ok(reply) => {
            let read = reply.results.iter().map(|r| r.elements(&Type::Text));
            (None, read.filter_map(Result::err).next())
        }
        Err(e) => (Some(e), None),
    }
}

/// Returns whether `e` says that the server broke the protocol, failing on an error that says
/// neither that nor what the server refused or did not prove.
fn malformed(e: &client::Error, case: &str) -> bool {
    match e {
        client::Error::Malformed(_) | client::Error::Unexpected { .. } => true,
        client::Error::Handshake(_)
        | client::Error::Scram(_)
        | client::Error::Server(_)
        | client::Error::Ended(_) => false,
        e => panic!("{case}: {e:?}"),
    }
}

/// Assert that the connection has ended. A client that only now reads what ended it says so first.
fn ended(c: &mut Conn, row: &Row, case: &str) {
    let closed = client::Error::Unwritten(IoError::Reset);
    let first = c.ping().expect_err("the connection ended");
    if first != closed {
        assert_eq!(row.malformed, malformed(&first, case), "{case}: {first:?}");
    }
    assert_eq!(Err(closed), c.ping(), "{case}: the connection is closed");
    let why = c.failed().unwrap_or_else(|| panic!("{case}: why it ended"));
    assert_eq!(row.malformed, why.is_malformed(), "{case}: {why:?}");
}

fn connected(
    rt: &SimRuntime,
    addr: &Addr,
    phase: Phase,
    password: &str,
) -> Result<Conn, client::Error> {
    let auth = match phase {
        Phase::Scram | Phase::Answered => client::Auth::Scram(client::Password(password.into())),
        _ => client::Auth::Peer,
    };
    let options = client::Options {
        auth,
        client_id: [7; 16],
        max_frame: 65536,
        ..client::Options::peer("web", None)
    };
    Conn::connect(rt, addr, &options)
}

/// Judge what the request of `phase` got: that it `failed`, and that a result was `unread`.
fn judge_request(
    row: &Row,
    phase: Phase,
    (failed, unread): (Option<client::Error>, Option<wire::Error>),
    case: &str,
) {
    assert_eq!(row.typed, unread.is_some(), "{case}: {unread:?}");
    if row.typed || row.settled.is_none() {
        assert_eq!(None, failed, "{case}");
        return;
    }
    if phase.numbered() {
        let known = failed.as_ref().is_none_or(|e| !e.is_unsettled());
        assert_eq!(row.settled, Some(known), "{case}: {failed:?}");
    }
    if row.closes && row.settled == Some(false) {
        let e = failed.unwrap_or_else(|| panic!("{case}: a reply"));
        assert_eq!(row.malformed, malformed(&e, case), "{case}: {e:?}");
    }
}

fn judge(rt: &SimRuntime, addr: &Addr, row: &Row, phase: Phase, password: &str) {
    let case = format!("{}, {phase:?}", row.what);
    let closes = row.closes && !row.typed;
    let mut c = match connected(rt, addr, phase, password) {
        Ok(c) => c,
        Err(e) => {
            assert!(phase.handshake() && closes, "{case}: {e:?}");
            assert_eq!(row.malformed, malformed(&e, &case), "{case}: {e:?}");
            return;
        }
    };
    if phase == Phase::Goodbye {
        assert!(closes, "{case}: the server goes on after Goodbye");
        let failed = c.goodbye().err();
        let broke = failed.as_ref().is_some_and(|e| malformed(e, &case));
        assert_eq!(row.malformed, broke, "{case}: {failed:?}");
        return;
    }
    if !phase.handshake() && phase != Phase::Idle {
        judge_request(row, phase, ask(&mut c, phase), &case);
    }
    if closes {
        assert!(!phase.handshake(), "{case}: the client connects");
        ended(&mut c, row, &case);
    } else {
        assert_eq!(Ok(()), c.ping(), "{case}: the connection serves on");
    }
    c.close().expect("the socket closes");
}

/// Contract: what wire.md has a client do with each row of the table, in each of its phases.
#[test]
fn every_row_of_the_table_of_malformed_input_closes_the_connection_or_does_not_as_it_states() {
    let outcome = Sim::new(23, adtb_sim::Config::default()).run(|rt| {
        let addr = Addr::Unix(PathBuf::from("/run/adtb/table.sock"));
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
        let password = scram::base64(&Rng::new(23).next_u64().to_le_bytes());
        let verifier = scram::Verifier::new(&password, &[3; scram::SALT], scram::ITERATIONS);
        let mut ran = 0;
        for row in table() {
            for &phase in &row.phases {
                let mut script = Script {
                    phase,
                    send: row.send.clone(),
                    open: row.settled.is_none(),
                    verifier: verifier.clone(),
                    exchange: None,
                    sent: false,
                };
                let server = rt.clone();
                let thread = rt.spawn("scripted", move || {
                    assert!(scripted(&server, socket, &mut |m| script.answer(m)));
                    assert!(script.sent, "the row's bytes went out");
                });
                judge(&rt, &addr, &row, phase, &password);
                rt.join(thread);
                ran += 1;
            }
        }
        assert!(ran >= 1000, "{ran} runs");
        assert_eq!(Ok(Done::Closed), done(Op::CloseSocket { socket }));
    });
    assert_eq!(Outcome::Finished, outcome);
}

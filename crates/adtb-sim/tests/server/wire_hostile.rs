//! Clients that take no reply, beside a second client whose calls are answered within a stated
//! time.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::task::Waker;

use adtb_simkit::api::query;

use adtb_server::{Served, Service, Turn};
use adtb_wire::wire::Space;

use super::credit::param;
use super::stop::{nap, served_db};
use super::*;

/// How long a call that waits for nothing takes at most, on the simulated clock.
const PROMPT: Duration = Duration::from_millis(100);

/// Returns the body of a call that reads no row.
fn none() -> Vec<u8> {
    call(2, &text_arg("none"), CREDIT, CallOptions::default())
}

fn long_names(db: &Database<SimRuntime>) {
    let long = "x".repeat(2000);
    let text = "insert shop::customers from (from c in shop::customers select { name: c.name ++ ";
    write(db, &format!("{text}\"{long}\" }})"));
}

/// Let the clients' role stop another session.
pub(super) fn may_cancel(db: &Database<SimRuntime>) {
    let granted = (db.role_authority()).grant_capability("web", adtb::Capability::Cancel, false);
    granted.expect("it grants");
}

/// Terminate the session of the connection that got `r` by a call of `by` on `stream`.
pub(super) fn terminate(by: &mut Client, stream: u32, r: &Ready) {
    let stop = format!("terminate session sys::sessions.key({})", r.connection);
    by.message(stream, Kind::CallText, &text(&stop, vec![], CREDIT));
    end_of(&until_final(by, stream).1);
}

/// Returns the body of a call that reads every name on `credit`.
fn every(credit: u64) -> Vec<u8> {
    text("from c in shop::customers select c.name", vec![], credit)
}

/// Streams of two clients that take no byte hold the whole query memory for no longer than the idle
/// limit, whether they grant all the credit there is or a byte at a time, and `terminate session`
/// and `cancel call` run and free it before.
#[test]
fn a_client_that_takes_no_bytes_holds_up_another_for_the_idle_limit_or_until_it_is_stopped() {
    let hour = Duration::from_secs(3600);
    for (seed, stop) in [
        (40, None),
        (41, Some("terminate session")),
        (42, Some("cancel call")),
        (47, None),
    ] {
        let credit = if seed == 47 { CREDIT } else { 1 << 40 };
        let limit = if stop.is_some() { hour } else { IDLE };
        let prepare = move |db: &Database<SimRuntime>| {
            for c in [adtb::Capability::Cancel, adtb::Capability::Monitor] {
                (db.role_authority().grant_capability("web", c, false)).expect("it grants");
            }
            long_names(db);
            let ms = limit.as_millis();
            write(
                db,
                &format!("set setting StreamIdleLimit = {{ limit: {ms}ms }}"),
            );
        };
        served_db(seed, 60, Ending::Shutdown, prepare, move |rt, addr, db| {
            let (mut other, _) = ready(rt, addr, bound());
            let every = every(credit);
            let mut silent: Vec<(Client, Ready)> = Vec::new();
            let mut ids = String::new();
            for _ in 0..2 {
                let (mut c, r) = ready(rt, addr, bound());
                for s in 1..=MAX_STREAMS {
                    c.message(s, Kind::CallText, &every);
                }
                nap(rt, PAUSE);
                if silent.is_empty() && stop == Some("cancel call") {
                    ids = query(&db, "from c in sys::calls select c.id").join("\n");
                }
                silent.push((c, r));
            }
            other.message(1, Kind::Call, &none());
            if let Some(stop) = stop {
                assert!(
                    other.next_within(PROMPT).is_none(),
                    "{stop}: nothing is free"
                );
                let of = match stop {
                    "cancel call" => format!("sys::{}", ids.lines().next().expect("a call runs")),
                    _ => format!("sys::sessions.key({})", silent[0].1.connection),
                };
                other.message(
                    2,
                    Kind::CallText,
                    &text(&format!("{stop} {of}"), vec![], CREDIT),
                );
                let mut ends = 0;
                while ends < 2 {
                    let m = other.next_within(PROMPT).expect("both are answered");
                    assert_ne!(Kind::Error, m.kind, "{stop} {of}: {m:?}");
                    ends += usize::from(m.kind == Kind::End);
                }
            } else {
                nap(rt, limit / 2);
                for (c, _) in &mut silent {
                    (1..=MAX_STREAMS).for_each(|s| c.message(s, Kind::Credit, &[1, 0, 0, 0]));
                }
                let first = other.next_within(limit / 2 + PROMPT);
                end_of(&first.expect("the limit frees memory"));
                let idle = (limit.as_micros() as i64).to_le_bytes();
                for (at, (c, _)) in (3..).zip(silent.iter_mut().filter(|_| seed == 40)) {
                    for s in 1..=MAX_STREAMS {
                        c.message(MAX_STREAMS + s, Kind::CallText, &every);
                    }
                    nap(rt, limit / 4);
                    other.message(at, Kind::Call, &none());
                    end_of(&other.next_within(PROMPT).expect("new streams hold none"));
                }
                let (c, _) = &mut silent[0];
                let mut idled = 0;
                while idled < MAX_STREAMS {
                    let m = c.next();
                    if m.kind == Kind::Error {
                        assert_eq!(reason(RETRY, STREAM_IDLE, &idle), error_of(&m));
                        idled += 1;
                    }
                }
            }
            other.close();
            silent.into_iter().for_each(|(c, _)| c.close());
        });
    }
}

/// Streams that grant nothing past their first credit are stopped each at its own idle limit, with
/// nothing else running, and a client that reads no Pong and ends its sending side is closed at it.
#[test]
fn a_silent_client_has_each_stream_and_then_its_connection_ended_at_the_idle_limit() {
    served_db(48, 60, Ending::Shutdown, long_names, |rt, addr, db| {
        let sessions = || query(&db, "from s in sys::sessions select s.id").len();
        let (mut c, _) = ready(rt, addr, bound());
        let open = sessions();
        nap(rt, Settings::default().handshake);
        for s in 1..=MAX_STREAMS {
            c.message(s, Kind::CallText, &every(CREDIT));
            until_stalled(&mut c, s);
        }
        let idle = (IDLE.as_micros() as i64).to_le_bytes();
        for _ in 1..=MAX_STREAMS {
            let stopped = c.next_within(IDLE).expect("each is stopped");
            assert_eq!(reason(RETRY, STREAM_IDLE, &idle), error_of(&stopped));
        }
        // The answer leaves the Pongs room none fits in, so the server reads on past a full buffer.
        c.message(MAX_STREAMS + 1, Kind::Call, &[9; 3]);
        c.send(&framed(0, Kind::Ping, &[0; 8]).repeat(17_000));
        c.until(
            Op::Shutdown {
                socket: c.socket,
                how: adtb::runtime::Shut::Send,
            },
            rt.now() + PROMPT,
        );
        nap(rt, IDLE + PROMPT);
        assert_eq!(open - 1, sessions());
        c.close();
    });
}

/// Contract: once a stream was ended for want of credit, another without credit is ended after a
/// tenth of the limit counted from then, and after the whole of it once the connection granted
/// 16,384 bytes to streams without credit, none of it counted for a closed stream or one with some.
#[test]
fn a_connection_that_let_a_stream_end_for_want_of_credit_has_a_tenth_of_the_limit_until_it_grants()
{
    let second = Duration::from_secs(1);
    let prepare = |db: &Database<SimRuntime>| {
        long_names(db);
        write(db, "set setting StreamIdleLimit = { limit: 20s }");
    };
    served_db(54, 60, Ending::Shutdown, prepare, move |rt, addr, _| {
        let (mut c, _) = ready(rt, addr, bound());
        let stall = |c: &mut Client, s| {
            c.message(s, Kind::CallText, &every(CREDIT));
            until_stalled(c, s);
        };
        let ended = |c: &mut Client, s, due| {
            let began = rt.now();
            let m = c
                .next_within(due + PROMPT)
                .unwrap_or_else(|| panic!("{s} is not ended by {due:?}"));
            assert_eq!((StreamId(s), Kind::Error), (m.stream, m.kind));
            let took = rt.now().saturating_since(began);
            assert!(took.abs_diff(due) < PROMPT, "stream {s}: {took:?}");
        };
        let grant = |s, n: u64| framed(s, Kind::Credit, &(n as u32).to_le_bytes());
        stall(&mut c, 1);
        nap(rt, 15 * second);
        stall(&mut c, 2);
        ended(&mut c, 1, 5 * second);
        nap(rt, second);
        c.send(&[grant(2, 1), grant(2, CREDIT), grant(1, CREDIT)].concat());
        until_stalled(&mut c, 2);
        ended(&mut c, 2, 2 * second);
        stall(&mut c, 3);
        c.send(&grant(3, CREDIT));
        until_stalled(&mut c, 3);
        ended(&mut c, 3, 20 * second);
        c.close();
    });
}

/// A bad request and Pings whose answers the client does not take are read no further than the
/// bound on what the server holds of them, while another client is answered; once it reads, each is
/// answered in order.
#[test]
fn a_client_that_floods_and_does_not_read_is_read_within_a_bound_and_answered_once_it_does() {
    served(43, 0, |rt, addr| {
        let (mut other, _) = ready(rt, addr, bound());
        let (mut flood, _) = ready(rt, addr, bound());
        let ping = |n: u64| framed(0, Kind::Ping, &n.to_le_bytes());
        let pings: Vec<u8> = (0..45_000).flat_map(ping).collect();
        flood.message(1, Kind::Call, &[9; 3]);
        let mut taken = 0;
        while taken < pings.len() {
            let op = Op::Send {
                socket: flood.socket,
                buf: AlignedBuf::from_slice(&pings[taken..]),
                bytes: 0..pings.len() - taken,
            };
            match flood.until(op, rt.now() + PROMPT).result {
                Ok(Done::Sent(n)) => taken += n,
                _ => break,
            }
        }
        assert!(
            (64 << 10..800_000).contains(&taken),
            "it took {taken} bytes"
        );
        other.message(1, Kind::Call, &none());
        end_of(&other.next_within(PROMPT).expect("the other is answered"));
        let (m, each) = (flood.next(), ping(0).len());
        assert!(is_malformed(&m));
        let aside = (m.body.len() + 12) % each;
        assert_ne!(0, aside, "the Pongs leave room none fits in");
        for n in 0..(taken / each) as u64 {
            let m = flood.next();
            assert_eq!((Kind::Pong, &n.to_le_bytes()[..]), (m.kind, &m.body[..]));
        }
        other.close();
        flood.close();
        Vec::new()
    });
}

/// A listener serves no more connections than its bound, answering a later one Overloaded until
/// one ends, and closes the oldest of those that prove no role to let in another.
#[test]
fn a_listener_serves_its_bound_and_closes_the_oldest_silent_connection() {
    const MOST: usize = 8;
    let listen = |server: &Server<SimRuntime>| {
        let settings = Settings {
            handshake: Duration::from_secs(3600),
            max_connections: Some(MOST),
            ..Settings::default()
        };
        let at = Endpoint::Unix(PathBuf::from("/run/adtb/few.sock"));
        server.listen(at, settings).expect("it listens")
    };
    let body = |rt: &SimRuntime, addr: &Addr| {
        let mut served: Vec<Client> = (0..MOST).map(|_| ready(rt, addr, bound()).0).collect();
        let mut late = Client::connect(rt, addr);
        late.greet(&hello(bound(), "peer", "web"));
        let refused = Refused::read(&late.next().body).expect("a refusal before Ready");
        assert_eq!(Refusal::Overloaded, refused.reason);
        late.close();
        // One the server ends, its replies unread, leaves its place to the last client below.
        let long = param("x".repeat(200_000));
        served[0].message(1, Kind::CallText, &text("p", long, 1 << 40));
        nap(rt, PROMPT);
        served[0].message(0, Kind::Hello, &[]);
        let mut silent: Vec<Client> = Vec::new();
        for _ in 0..2 * MOST {
            silent.push(Client::connect(rt, addr));
            nap(rt, PROMPT);
            if silent.len() > MOST / 4 {
                assert!(silent[0].closed_within(PROMPT), "the oldest is closed");
                silent.remove(0).close();
            }
            assert!(!silent[0].closed_within(PROMPT), "the others are kept");
        }
        served.push(ready(rt, addr, bound()).0);
        (served.into_iter().chain(silent)).for_each(Client::close);
        Vec::new()
    };
    served_with(
        MAX_MESSAGE,
        44,
        0,
        Ending::Shutdown,
        |_, db| db,
        listen,
        body,
    );
}

/// Returns `db` open again with a constraint no customer keeps, whose report names each five times.
fn low(rt: &SimRuntime, db: Database<SimRuntime>) -> Database<SimRuntime> {
    const LOW: &str = "module shop
add constraint low = from c in customers select { x: c, a: c.name, b: c.name, d: c.name, e: c.name }
";
    db.close().expect("it closes");
    let log = Log::new([SCHEMA, GRANTS, LOW]);
    open::opened(rt, "wire.adt", &log, &open::options(WORKERS))
}

/// Contract: a call whose report its client has not taken is in `sys::calls` with its grant until it
/// has, waits, and is none that a stop of it or of its session stops.
#[test]
fn a_call_is_listed_with_its_grant_until_its_client_has_its_report() {
    let slot = Arc::new(Mutex::new(None));
    let kept = slot.clone();
    let low = move |rt: &SimRuntime, db| {
        let db = low(rt, db);
        *kept.lock().expect("unpoisoned") = Some(db.clone());
        db
    };
    served_to(53, 0, Ending::Shutdown, low, move |rt, addr| {
        let db = slot.lock().expect("unpoisoned").take().expect("it is open");
        let (mut c, r) = ready(rt, addr, bound());
        let long = param("x".repeat(1_000_000));
        let insert = text("insert shop::customers { name: p }", long, CREDIT);
        c.message(1, Kind::CallText, &insert);
        nap(rt, IDLE / 2);
        let listed = "from c in sys::calls where c.grant > 0 and c.state == Waiting { on: \
                      Internal { what: \"its client to take its report\" } } select c.id";
        let id = query(&db, listed).concat();
        let cancel = format!("cancel call sys::{id}");
        let terminate = format!("terminate session sys::sessions.key({})", r.connection);
        for none in [&cancel, &terminate, "from c in sys::calls select c.id"] {
            assert_eq!(Vec::<String>::new(), query(&db, none));
            if none == terminate {
                assert_eq!(5, error_of(&c.next()).len() / 1_000_000);
                nap(rt, PAUSE);
            }
        }
        c.close();
        Vec::new()
    });
}

/// A client that reads gets each report whole that the grant of its call holds, each of them past
/// what the server holds outside grants, and as many at once as it has streams. A message past the
/// bound on one is answered once, whatever of it still comes.
#[test]
fn a_client_that_reads_gets_each_report_whole_and_one_answer_to_a_message_too_long() {
    const MOST: usize = 1 << 16;
    served_with(MOST, 46, 0, Ending::Shutdown, low, unix, |rt, addr| {
        let (mut c, _) = ready(rt, addr, bound());
        let long = "x".repeat(MOST - 999);
        let insert = text(
            "insert shop::customers { name: p }",
            param(long.clone()),
            CREDIT,
        );
        (1..=MAX_STREAMS).for_each(|s| c.message(s, Kind::CallText, &insert));
        for _ in 0..MAX_STREAMS {
            assert_eq!(5, error_of(&c.next()).len() / long.len());
        }
        c.message(4, Kind::CallText, &vec![0; 2 * MOST]);
        c.message(5, Kind::Call, &none());
        let m = c.next();
        assert!(m.stream == StreamId(4) && is_malformed(&m), "{m:?}");
        end_of(&c.next());
        c.close();
        Vec::new()
    });
}

/// Contract: values that take more memory than a call may wait with are refused by that bound, a
/// parameter's and an argument's.
#[test]
fn values_are_decoded_within_the_largest_call() {
    let _largest = adtb_exec::exec::LARGEST_CALL.hold(1 << 18);
    served_db(
        49,
        0,
        Ending::Shutdown,
        |_| (),
        |rt, addr, _| {
            let (mut c, _) = ready(rt, addr, bound());
            let many = Param {
                name: "p".into(),
                ty: Type::Set(Box::new(Type::I16)),
                value: Value::Set((0..20_000).map(Value::Int).collect()),
            };
            c.message(1, Kind::CallText, &text("1", vec![many], CREDIT));
            let long = text_arg(&"n".repeat(1 << 18 | 1));
            c.message(
                2,
                Kind::Call,
                &call(2, &long, CREDIT, CallOptions::default()),
            );
            for _ in 0..2 {
                let past = error_of(&c.next());
                let most = (1i64 << 18).to_le_bytes();
                assert!(past.windows(8).any(|w| w == most), "{past:?}");
            }
            c.close();
        },
    );
}

/// Contract: a role is judged, with a row of the audit, before the values and the options of its
/// request are read, but for a request sent again, which its record answers. A request of a
/// transaction that is not open is answered alike with values and without.
#[test]
fn a_role_is_judged_before_its_request_is_read_but_for_a_request_sent_again() {
    const DENIED: u64 = 72;
    const REQUEST_COMMITTED: u64 = 491;
    const INSERT: &str = "insert shop::customers { name: p }";
    served_db(
        45,
        0,
        Ending::Shutdown,
        |_| (),
        |rt, addr, db| {
            let mut c = Client::connect(rt, addr);
            c.greet(&Hello {
                client_id: [7; 16],
                ..hello(bound(), "peer", "web")
            });
            assert_eq!(Kind::Ready, c.next().kind);
            let called = |ordinal, args: &[u8], o| (Kind::Call, call(ordinal, args, CREDIT, o));
            let sent = |t, params, o| (Kind::CallText, text_with(t, params, CREDIT, o));
            let plain = CallOptions::default;
            let numbered = |n| {
                let [a, b] = [n, n + 1].map(|n| CallOptions {
                    request: Some(n),
                    ..plain()
                });
                let bob = param("bob".into());
                [called(3, &text_arg("ann"), a), sent(INSERT, bob, b)]
            };
            let unopened = || CallOptions {
                txn: Some(99),
                ..plain()
            };
            let inside = [
                called(1, &[], unopened()),
                called(2, &text_arg("x"), unopened()),
                sent("1", vec![], unopened()),
                sent("p", param("x".into()), unopened()),
            ];
            let mut stream = 0;
            let mut refused = |(kind, body): &(Kind, Vec<u8>)| {
                stream += 1;
                c.message(stream, *kind, body);
                let last = until_final(&mut c, stream).1;
                (last.kind == Kind::Error).then(|| error_of(&last))
            };
            let starts = |e: Option<Vec<u8>>, why| {
                let e = e.expect("it is refused");
                assert!(e.starts_with(&reason(REJECTED, why, &[])), "{why}: {e:?}");
            };
            assert_eq!([None, None], numbered(1).map(|r| refused(&r)));
            for r in &inside {
                starts(refused(r), UNKNOWN_TRANSACTION);
            }
            let authority = db.role_authority();
            let owner = authority.session("owner").expect("the owner");
            for right in ["adhoc".to_owned(), format!("call {BUNDLE}")] {
                let revoked = authority.revoke(&owner, &format!("revoke {right} from web"));
                revoked.expect("it revokes");
            }
            for r in &numbered(1) {
                starts(refused(r), REQUEST_COMMITTED);
            }
            let below = CallOptions {
                limit: Some(-1),
                ..plain()
            };
            let mut cut = sent("p", vec![], plain());
            *cut.1.last_mut().expect("a count") = 1;
            let unread = [called(2, &[0xff], plain()), sent("1", vec![], below), cut];
            for r in numbered(3).iter().chain(&inside).chain(&unread) {
                starts(refused(r), DENIED);
            }
            let rows = query(&db, "from a in catalog::audit.Denied select a.seq");
            assert_eq!(2 + 9, rows.len());
            c.close();
        },
    );
}

/// Contract: a terminated session's connection closes once each of its streams is answered, one with
/// no stream at once.
#[test]
fn a_terminated_session_answers_its_streams_and_closes_its_connection() {
    const TERMINATED: u64 = 79;
    let prepare = |db: &Database<SimRuntime>| {
        (db.role_authority()
            .grant_capability("web", adtb::Capability::Cancel, false))
        .expect("it grants");
        long_names(db);
    };
    served_db(50, 60, Ending::Shutdown, prepare, |rt, addr, _| {
        let (mut other, _) = ready(rt, addr, bound());
        for (at, streams) in [(1, 0), (2, MAX_STREAMS)] {
            let (mut c, r) = ready(rt, addr, bound());
            for s in 1..=streams {
                c.message(s, Kind::CallText, &every(CREDIT));
                until_stalled(&mut c, s);
            }
            terminate(&mut other, at, &r);
            for _ in 0..streams {
                let m = c.next_within(PROMPT).expect("each is answered");
                assert_eq!(reason(REJECTED, TERMINATED, &[]), error_of(&m));
            }
            assert!(c.closed_within(PROMPT), "{streams} streams");
            c.close();
        }
        other.close();
    });
}

/// Contract: a terminated session's connection closes within the drain limit of its listener,
/// whatever its client still sends and however little of what it is sent the client takes.
#[test]
fn a_terminated_client_that_sends_on_and_takes_little_is_closed_at_the_drain_limit() {
    let prepare = |db: &Database<SimRuntime>| {
        (db.role_authority()
            .grant_capability("web", adtb::Capability::Cancel, false))
        .expect("it grants");
    };
    served_db(52, 60, Ending::Shutdown, prepare, |rt, addr, _| {
        let (mut other, _) = ready(rt, addr, bound());
        let (mut c, r) = ready(rt, addr, bound());
        let bad: Vec<u8> = (1..100_000)
            .flat_map(|s| framed(s, Kind::Call, &[9; 3]))
            .collect();
        let mut sent = 0;
        let mut send = |c: &mut Client| loop {
            let op = Op::Send {
                socket: c.socket,
                buf: AlignedBuf::from_slice(&bad[sent..]),
                bytes: 0..bad.len() - sent,
            };
            match c.until(op, rt.now() + PROMPT / 10).result {
                Ok(Done::Sent(n)) => sent += n,
                _ => return,
            }
        };
        send(&mut c);
        terminate(&mut other, 1, &r);
        let terminated = rt.now();
        while !c.ended && rt.now() < terminated + 4 * Settings::default().linger {
            send(&mut c);
            c.recv(rt.now() + PROMPT);
            nap(rt, PROMPT / 2);
        }
        let took = rt.now().saturating_since(terminated);
        assert!(
            c.ended && took <= Settings::default().linger + PROMPT,
            "{took:?}"
        );
        c.close();
        other.close();
    });
}

/// The most bytes a call waits with in the tests of the room messages decode in.
const LARGEST: usize = 1 << 18;
const DEADLINE_EXCEEDED: u64 = 80;

/// Take all of the room messages decode in, for a session of its own.
fn whole(db: &Database<SimRuntime>) -> [adtb::Decoding; 2] {
    let other = (db.role_authority().session("owner")).expect("the owner");
    [3 * LARGEST, 3 * LARGEST / 2].map(|bytes| {
        let room = other.decoding(Waker::noop()).expect("the database is open");
        let taken = room.decoded(
            &Cell::new(false),
            || Ok(()),
            || Ok(Space::take(&room, bytes).is_ok()),
        );
        assert_eq!(Ok(Some(true)), taken, "all of the room is free");
        room
    })
}

/// Returns the options of a call of transaction `txn` that has `d` from now.
fn within(rt: &SimRuntime, d: Duration, txn: Option<u64>) -> CallOptions {
    let by = (rt.wall() + d).duration_since(std::time::UNIX_EPOCH);
    CallOptions {
        deadline: Some(by.expect("after the epoch").as_micros() as i64),
        txn,
        ..CallOptions::default()
    }
}

/// Contract: a transaction is not idle while a request of it that was received waits to be let in,
/// for room or behind another of its connection, and its idle time starts anew once none does. Each
/// request that waits is answered at its own deadline.
#[test]
fn a_transaction_is_not_idle_while_its_request_waits_and_each_keeps_its_deadline() {
    const TRANSACTION_EXPIRED: u64 = 82;
    let _largest = adtb_exec::exec::LARGEST_CALL.hold(LARGEST);
    let limit = 4 * PROMPT;
    let prepare = move |db: &Database<SimRuntime>| {
        write(db, "set setting TransactionLimit = { limit: None }");
        let ms = limit.as_millis();
        write(
            db,
            &format!("set setting IdleLimit = {{ limit: Some {{ value: {ms}ms }} }}"),
        );
    };
    served_db(53, 0, Ending::Shutdown, prepare, move |rt, addr, db| {
        let (mut c, _) = ready(rt, addr, None);
        let [x, y] = [1, 2].map(|stream| {
            c.message(stream, Kind::Begin, &wire::Begin::default().write());
            wire::read_txn(&c.next().body).expect("a transaction id")
        });
        let inside = |txn| CallOptions {
            txn: Some(txn),
            ..CallOptions::default()
        };
        let sent = |c: &mut Client, stream, n, options| {
            let body = text_with("1", param("x".repeat(n)), CREDIT, options);
            c.message(stream, Kind::CallText, &body);
        };
        let refused = |m: Option<Message>, why| {
            let e = error_of(&m.expect("it is answered"));
            assert!(e.starts_with(&reason(REJECTED, why, &[])), "{why}: {e:?}");
        };
        let held = whole(&db);
        sent(&mut c, 3, 100_000, inside(x));
        sent(&mut c, 4, 10, within(rt, 2 * PROMPT, Some(y)));
        sent(&mut c, 5, 10, within(rt, PROMPT, Some(x)));
        for (stream, after) in [(5, PROMPT), (4, PROMPT)] {
            let m = c.next_within(after + PROMPT / 2);
            assert_eq!(Some(stream), m.as_ref().map(|m| m.stream.0));
            refused(m, DEADLINE_EXCEEDED);
        }
        sent(&mut c, 6, 10, inside(y));
        assert!(c.next_within(3 * limit).is_none(), "both wait");
        drop(held);
        let mut ended = BTreeSet::new();
        while ended.len() < 2 {
            let m = c.next();
            if !matches!(m.kind, Kind::ResultType | Kind::Rows) {
                end_of(&m);
                ended.insert(m.stream.0);
            }
        }
        assert_eq!(BTreeSet::from([3, 6]), ended);
        let held = whole(&db);
        sent(&mut c, 7, 100_000, inside(x));
        assert!(c.next_within(2 * limit).is_none(), "it waits");
        c.message(7, Kind::Cancel, &[]);
        refused(c.next_within(PROMPT), CANCELLED);
        nap(rt, limit - PROMPT);
        sent(&mut c, 8, 10, inside(x));
        end_of(&until_final(&mut c, 8).1);
        sent(&mut c, 9, 100_000, inside(x));
        assert!(c.next_within(2 * limit).is_none(), "it waits");
        c.message(9, Kind::Cancel, &[]);
        refused(c.next_within(PROMPT), CANCELLED);
        nap(rt, limit + PROMPT);
        for (stream, txn) in [(10, x), (11, y)] {
            sent(&mut c, stream, 10, inside(txn));
            refused(c.next_within(PROMPT), TRANSACTION_EXPIRED);
        }
        drop(held);
        c.close();
    });
}

/// A connection that a stop comes to during the turn that answers its second request with an Error.
struct Stopped {
    wire: Wire<SimRuntime>,
    /// The Errors each turn answered with before the stop.
    turns: Arc<Mutex<Vec<usize>>>,
}

impl Service for Stopped {
    fn serve(&mut self, turn: &mut Turn<'_>) -> Served {
        let mut turns = self.turns.lock().expect("unpoisoned");
        let stopped = turns.iter().sum::<usize>() >= 2;
        turn.draining |= stopped;
        let mut at = turn.out.len();
        let served = self.wire.serve(turn);
        let mut errors = 0;
        while let Some((head, _)) = turn.out[at..].split_first_chunk::<12>() {
            errors += usize::from(head[8] == Kind::Error as u8);
            let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
            at += head.len() + len as usize;
        }
        if !stopped {
            turns.push(errors);
        }
        served
    }

    fn fatal(&mut self, failure: &FatalIo) {
        self.wire.fatal(failure);
    }
}

/// Contract: a connection decodes at most one message past the free room in a turn, so a stop
/// beside many that wait finds at most one more decoded, and each other is answered `Shutdown`.
#[test]
fn a_stop_beside_many_waiting_messages_finds_at_most_one_more_decoded() {
    const SENT: u32 = 8;
    let _largest = adtb_exec::exec::LARGEST_CALL.hold(LARGEST);
    served_db(
        57,
        0,
        Ending::Shutdown,
        |_| (),
        |rt, _, db| {
            let config = Arc::new(Config {
                db: db.clone(),
                database: "wire".into(),
                release: "adtb test".into(),
                max_frame: 1 << 16,
                max_streams: SENT,
                max_message: MAX_MESSAGE,
            });
            let turns = Arc::new(Mutex::new(Vec::new()));
            let kept = turns.clone();
            let sched = db.scheduler().expect("the scheduler");
            let server = Server::new(rt.clone(), sched, move || {
                Box::new(Stopped {
                    wire: Wire::new(config.clone()),
                    turns: kept.clone(),
                })
            });
            let at = Endpoint::Unix(PathBuf::from("/run/adtb/stopped.sock"));
            let addr = server.listen(at, Settings::default()).expect("it listens");
            let (mut c, _) = ready(rt, &addr, None);
            let held = whole(&db);
            let malformed = [text("1", param("x".repeat(100_000)), CREDIT), vec![0]].concat();
            for stream in 1..=SENT {
                c.message(stream, Kind::CallText, &malformed);
            }
            assert!(c.next_within(PROMPT).is_none(), "each waits");
            drop(held);
            let answers: Vec<_> = (0..SENT).map(|_| c.next()).collect();
            let (decoded, others) = answers.split_at(2);
            assert!(decoded.iter().all(is_malformed), "{decoded:?}");
            for m in others {
                assert_eq!(reason(RETRY, SHUTDOWN, &[]), error_of(m));
            }
            let turns = turns.lock().expect("unpoisoned").clone();
            assert_eq!((2, Some(&1)), (turns.iter().sum(), turns.iter().max()));
            c.close();
            server.shutdown(Duration::from_millis(50));
        },
    );
}

/// Contract: a message that finds no room to decode in waits for its turn, every other request being
/// answered meanwhile, and holds none when it reads no further, its client is gone, it is cancelled
/// or its deadline passes. One that waits as the server shuts down is told so.
#[test]
fn a_message_that_finds_no_room_waits_for_its_turn_until_something_ends_it() {
    let largest = adtb_exec::exec::LARGEST_CALL.hold(LARGEST);
    let db = Arc::new(Mutex::new(None));
    let kept = db.clone();
    let prepare = move |_: &SimRuntime, db: Database<SimRuntime>| {
        *kept.lock().expect("unpoisoned") = Some(db.clone());
        db
    };
    served_to(51, 0, Ending::Prompt, prepare, move |rt, addr| {
        let db = db.lock().expect("unpoisoned").take().expect("prepared");
        let sized = |n| text("1", param("x".repeat(n)), CREDIT);
        let held = whole(&db);
        let [
            mut first,
            mut gone,
            mut cancelled,
            mut late,
            mut last,
            mut small,
        ] = [(); 6].map(|()| ready(rt, addr, bound()).0);
        for c in [&mut first, &mut gone, &mut cancelled, &mut last] {
            c.message(1, Kind::CallText, &sized(100_000));
        }
        let soon = within(rt, 2 * PROMPT, None);
        let timed = text_with("1", param("x".repeat(100_000)), CREDIT, soon);
        late.message(1, Kind::CallText, &timed);
        for stream in 1..5 {
            small.message(0, Kind::Ping, &[7; 8]);
            assert_eq!(Some(Kind::Pong), small.next_within(PROMPT).map(|m| m.kind));
            small.message(stream, Kind::CallText, &sized(100));
            end_of(&until_final(&mut small, stream).1);
        }
        cancelled.message(1, Kind::Cancel, &[]);
        let ended = |c: &mut Client, why| {
            let m = c.next_within(3 * PROMPT).expect("it is answered");
            assert_eq!(reason(REJECTED, why, &[]), error_of(&m));
        };
        ended(&mut cancelled, CANCELLED);
        ended(&mut late, DEADLINE_EXCEEDED);
        gone.close();
        for c in [&mut first, &mut last] {
            assert!(c.next_within(PROMPT).is_none(), "it waits");
        }
        drop(held);
        for c in [&mut first, &mut last] {
            end_of(&until_final(c, 1).1);
        }
        first.message(2, Kind::CallText, &[sized(100_000), vec![0]].concat());
        assert!(is_malformed(&first.next()));
        let held = whole(&db);
        last.message(2, Kind::CallText, &sized(100_000));
        assert!(last.next_within(PROMPT).is_none(), "it waits");
        [first, cancelled, late, small]
            .into_iter()
            .for_each(Client::close);
        vec![rt.spawn("client", move || {
            let m = last.next_within(IDLE).expect("it is answered");
            assert_eq!(reason(RETRY, SHUTDOWN, &[]), error_of(&m));
            last.close();
            drop((held, largest));
        })]
    });
}

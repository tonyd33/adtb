//! The server across a fatal stop of its database, a compaction's switch and a change of the
//! stream idle limit. Each expected value is the one wire.md and catalog.md's constructor ids
//! state.

use std::collections::BTreeMap;
use std::sync::Mutex;

use adtb::runtime::Instant;
use adtb_client as client;
use adtb_testkit::{Rng, profile};
use adtb_wire::wire::Begin;

use super::*;
use crate::embedding::{JOINED, LONG_RUN, SPILLING, cancel_bound, device_op};

/// Enough names that a read of them all passes [`CREDIT`].
const MANY: usize = 1500;

/// Serve a database as [`served_to`] does, `prepare` run on it first, and run `body` as the
/// client with a handle of it, which `body` drops before the server and the database end.
pub(super) fn served_db(
    seed: u64,
    rows: usize,
    end: Ending,
    prepare: impl FnOnce(&Database<SimRuntime>) + Send + 'static,
    body: impl FnOnce(&SimRuntime, &Addr, Database<SimRuntime>) + Send + 'static,
) {
    let slot = Arc::new(Mutex::new(None));
    let kept = slot.clone();
    served_to(
        seed,
        rows,
        end,
        move |_, db| {
            prepare(&db);
            *kept.lock().expect("unpoisoned") = Some(db.clone());
            db
        },
        move |rt, addr| {
            let db = (slot.lock().expect("unpoisoned").take()).expect("prepared");
            body(rt, addr, db);
            Vec::new()
        },
    );
}

/// Sleep `d` of the simulated clock.
pub(super) fn nap(rt: &SimRuntime, d: Duration) {
    let mut io = rt.io();
    io.submit(Op::Timer { at: rt.now() + d });
    while io.poll().is_none() {
        rt.park();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Req {
    /// A read of every name, which stalls on its initial credit.
    Stalled,
    /// A read of no name.
    Read,
    Write,
}

const REQS: [Req; 3] = [Req::Stalled, Req::Read, Req::Write];

fn send(c: &mut Client, stream: u32, r: Req) {
    let (ordinal, args) = match r {
        Req::Stalled => (1, Vec::new()),
        Req::Read => (2, text_arg("nobody")),
        Req::Write => (3, text_arg("added")),
    };
    let body = call(ordinal, &args, CREDIT, CallOptions::default());
    c.message(stream, Kind::Call, &body);
}

/// Returns whether `m` is `Fatal { Storage }` with some detail.
pub(super) fn is_storage(m: &Message) -> bool {
    m.kind == Kind::Error && has_detail(m, FATAL, STORAGE)
}

/// What the cases of the fatal stop search reached.
#[derive(Debug, Default)]
struct Stops {
    /// Streams without their final message when the stop's first answer arrived.
    open_at_stop: usize,
    /// Of those, reads stalled on credit mid-result.
    stalled_at_stop: usize,
    /// Requests sent after the stop's first answer and answered before the connection closed.
    after_stop: usize,
}

const FLOOR: usize = 3;

impl Stops {
    fn short(&self) -> bool {
        [self.open_at_stop, self.stalled_at_stop, self.after_stop]
            .iter()
            .any(|n| *n < FLOOR)
    }
}

/// The final message of each stream a client has received, and the highest stream that any
/// message came on.
#[derive(Default)]
struct Seen {
    finals: BTreeMap<u32, Message>,
    highest: u32,
}

impl Seen {
    /// Take the messages `c` receives until `done` holds, or the server closes the connection.
    #[track_caller]
    fn take(&mut self, c: &mut Client, case: &str, done: impl Fn(&Seen) -> bool) {
        while !done(self) {
            let Some(m) = c.next_within(WAIT) else {
                assert!(c.ended, "{case}: a message or the end within {WAIT:?}");
                return;
            };
            self.highest = self.highest.max(m.stream.0);
            if matches!(m.kind, Kind::End | Kind::Error) {
                assert!(
                    self.finals.insert(m.stream.0, m).is_none(),
                    "{case}: one final"
                );
            }
        }
    }

    /// Returns the first `Fatal { Storage }` received.
    fn stopped(&self) -> Option<&Message> {
        self.finals.values().find(|m| is_storage(m))
    }
}

/// Check the final message of each stream of `sent`: every stream up to the highest one the
/// server answered on has one, since the server reads requests in order and closes no
/// connection with a stream open. A read or write may have ended; every other stream, and each
/// read or write that failed, answers the one `Fatal { Storage }` the stop answers.
fn judge(case: &str, sent: &BTreeMap<u32, (Req, bool)>, seen: &Seen) {
    let stopped = seen
        .stopped()
        .unwrap_or_else(|| panic!("{case}: the stop is answered"));
    let failure = error_of(stopped);
    for (s, (r, before)) in sent {
        let Some(m) = seen.finals.get(s) else {
            assert!(
                *s > seen.highest,
                "{case}: stream {s} ends before the connection"
            );
            continue;
        };
        let failed = m.kind == Kind::Error && error_of(m) == failure;
        let ended = *before && matches!(r, Req::Read | Req::Write) && m.kind == Kind::End;
        assert!(failed || ended, "{case}: stream {s} answers {m:?}");
    }
}

/// Send each of `rs` on the next stream, noting it in `sent` with whether it goes `before` the
/// log's writes fail.
fn send_all(c: &mut Client, sent: &mut BTreeMap<u32, (Req, bool)>, rs: &[Req], before: bool) {
    for r in rs {
        let id = sent.last_key_value().map_or(1, |(id, _)| id + 2);
        send(c, id, *r);
        sent.insert(id, (*r, before));
    }
}

/// The requests a case sends before the log's writes fail, a stalled read among them half the
/// time.
const BEFORE: [Req; 4] = [Req::Stalled, Req::Stalled, Req::Read, Req::Write];

/// Run one case of the fatal stop search: requests, then the log's writes failing and a write
/// that stops the database, then requests after the stop's first answer.
fn stop_case(seed: u64, reached: &Arc<Mutex<Stops>>) {
    let reached = reached.clone();
    let mut rng = Rng::new(seed);
    let before: Vec<Req> = (0..=rng.below(2)).map(|_| *rng.pick(&BEFORE)).collect();
    let after: Vec<Req> = (0..=rng.below(2)).map(|_| *rng.pick(&REQS)).collect();
    let prepare = |db: &Database<SimRuntime>| {
        write(db, "set setting StreamIdleLimit = { limit: 600000ms }");
    };
    served_db(seed, MANY, Ending::Stopped, prepare, move |rt, addr, db| {
        let case = format!("seed {seed}, {before:?} then {after:?}");
        let (mut c, _) = ready(rt, addr, bound());
        let mut sent: BTreeMap<u32, (Req, bool)> = BTreeMap::new();
        send_all(&mut c, &mut sent, &before, true);
        rt.plan(Plan::new().rule(
            Match::kinds([OpKind::Write, OpKind::Sync]).prefixed("wire.adt-log"),
            Action::Fail(IoError::Failed),
        ));
        send_all(&mut c, &mut sent, &[Req::Write], false);
        let mut seen = Seen::default();
        seen.take(&mut c, &case, |s| s.stopped().is_some());
        let open: Vec<Req> = (sent.iter())
            .filter(|(s, (_, before))| *before && !seen.finals.contains_key(s))
            .map(|(_, (r, _))| *r)
            .collect();
        send_all(&mut c, &mut sent, &after, false);
        let all = sent.len();
        seen.take(&mut c, &case, |s| s.finals.len() == all);
        assert!(
            c.closed_within(WAIT),
            "{case}: the connection closes once its streams end"
        );
        c.close();
        drop(db);
        judge(&case, &sent, &seen);
        let mut r = reached.lock().expect("unpoisoned");
        r.open_at_stop += open.len();
        r.stalled_at_stop += open.iter().filter(|r| **r == Req::Stalled).count();
        let later = sent.len() - after.len();
        r.after_stop += (sent.keys().skip(later))
            .filter(|s| seen.finals.contains_key(s))
            .count();
    });
}

/// A fatal stop of the database at a random point among a connection's requests answers every
/// stream open at the stop, and each opened after it before the connection closes, with one
/// final message, `Fatal { Storage }` for each the stop cut short, and the connection closes once
/// they have.
#[test]
fn a_fatal_stop_answers_every_open_stream_and_closes_the_connection() {
    let reached = Arc::new(Mutex::new(Stops::default()));
    profile::draw_until(profile::sweep(0..8), 8..64, &mut |seed| {
        stop_case(seed, &reached);
        reached.lock().expect("unpoisoned").short()
    });
    let r = reached.lock().expect("unpoisoned");
    profile::assert_reached("streams open at the stop", r.open_at_stop, FLOOR);
    profile::assert_reached("stalled reads open at the stop", r.stalled_at_stop, FLOOR);
    profile::assert_reached("requests after the stop", r.after_stop, FLOOR);
}

/// Contract: a client whose numbered Commit meets the failure that stops the database is left with
/// the request to send again, its outcome unknown.
#[test]
fn a_commit_a_storage_failure_meets_is_unsettled_to_the_client() {
    served_db(
        18,
        0,
        Ending::Stopped,
        |_| {},
        |rt, addr, db| {
            let options = client::Options {
                client_id: [7; 16],
                ..client::Options::peer("web", None)
            };
            let mut c = client::Client::connect(rt, addr, &options).expect("the client connects");
            let mut numbers = client::Numbers::after(811);
            let got = c.transact(&Begin::default(), 3, Some(&mut numbers), |c, txn| {
                let options = CallOptions {
                    txn: Some(txn),
                    ..CallOptions::default()
                };
                c.call_text(
                    "insert shop::customers { name: \"ann\" }",
                    Vec::new(),
                    options,
                )?;
                rt.plan(Plan::new().rule(
                    Match::kinds([OpKind::Write, OpKind::Sync]).prefixed("wire.adt-log"),
                    Action::Fail(IoError::Failed),
                ));
                Ok(())
            });
            let Err(client::Error::Unsettled { request, cause }) = got else {
                panic!("the Commit's outcome is unknown: {got:?}");
            };
            assert_eq!(812, request.number());
            let client::Error::Server(failure) = *cause else {
                panic!("the server answers the Commit: {cause:?}");
            };
            assert_eq!(
                (client::Class::Fatal, STORAGE),
                (failure.class, failure.reason)
            );
            c.close().expect("the socket closes");
            drop(db);
        },
    );
}

/// Returns the sorted names a call of `names` on `stream` answers.
#[track_caller]
fn all_names(c: &mut Client, stream: u32) -> Vec<String> {
    c.message(
        stream,
        Kind::Call,
        &call(1, &[], CREDIT, CallOptions::default()),
    );
    let (data, last) = until_final(c, stream);
    end_of(&last);
    let mut got: Vec<String> = (data.iter())
        .flat_map(|m| texts(rows_of(m, &Type::Text)))
        .collect();
    got.sort();
    got
}

/// A connection accepted after an online compaction switched the database runs on the new
/// file's workers and reads its rows.
#[test]
fn a_connection_after_a_compaction_switch_is_served() {
    served_db(
        16,
        3,
        Ending::Shutdown,
        |_| {},
        |rt, addr, db| {
            let want: Vec<String> = (0..3).map(name).collect();
            let (mut c, _) = ready(rt, addr, bound());
            assert_eq!(want, all_names(&mut c, 1));
            c.close();
            write(&db, "compact into \"wire-copy.adt\"");
            let jobs = || {
                let mut r = (db.query_text("sys::jobs", &[], &adtb::CallOptions::default()))
                    .expect("sys::jobs reads");
                r.items.pop().expect("a result").count()
            };
            while jobs() > 0 {
                nap(rt, Duration::from_millis(1));
            }
            let (mut c, _) = ready(rt, addr, bound());
            assert_eq!(want, all_names(&mut c, 1));
            c.close();
        },
    );
}

/// A stream opened after `StreamIdleLimit` changes on a connection already Ready is cancelled
/// past the new limit and its `StreamIdle` names it.
#[test]
fn a_stream_opened_after_the_stream_idle_limit_changes_meets_the_new_limit() {
    served_db(
        17,
        MANY,
        Ending::Shutdown,
        |_| {},
        |rt, addr, db| {
            let (mut c, ready) = ready(rt, addr, bound());
            assert_eq!(IDLE.as_micros() as i64, ready.stream_idle);
            let longer = Duration::from_millis(120);
            write(&db, "set setting StreamIdleLimit = { limit: 120ms }");
            let sent: Instant = rt.now();
            c.message(1, Kind::Call, &call(1, &[], CREDIT, CallOptions::default()));
            let (_, last) = until_final(&mut c, 1);
            let limit = (longer.as_micros() as i64).to_le_bytes();
            assert_eq!(reason(RETRY, STREAM_IDLE, &limit), error_of(&last));
            assert!(rt.now() >= sent + longer, "it idled for the new limit");
            c.close();
        },
    );
}

/// A connection the server refused or never greeted, whose peer neither sends nor closes, is
/// closed by a shutdown within its linger limit.
#[test]
fn a_shutdown_closes_a_refused_or_ungreeted_connection_its_peer_leaves_open() {
    let unknown = Hello {
        database: "elsewhere".into(),
        ..hello(bound(), "peer", "web")
    };
    for (seed, greeting) in [(30, Some(unknown)), (31, None)] {
        served_to(
            seed,
            0,
            Ending::Prompt,
            |_, db| db,
            move |rt, addr| {
                let (rt2, addr) = (rt.clone(), addr.clone());
                let main = rt.current();
                let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let seen = started.clone();
                let t = rt.spawn("client", move || {
                    let mut c = Client::connect(&rt2, &addr);
                    if let Some(h) = &greeting {
                        c.greet(h);
                        let m = c.next();
                        let got = Refused::read(&m.body).expect("a refusal before Ready decodes");
                        assert_eq!(Refusal::UnknownDatabase, got.reason, "{h:?}");
                    }
                    seen.store(true, std::sync::atomic::Ordering::Release);
                    rt2.unpark(main);
                    nap(&rt2, Duration::from_secs(60));
                    c.close();
                });
                while !started.load(std::sync::atomic::Ordering::Acquire) {
                    rt.park();
                }
                vec![t]
            },
        );
    }
}

/// Past a cancelled statement's own bound, the device ops a Cancel waits for over the wire: the
/// spill op the statement starts at the check that hands the Cancel on, and the log write and
/// sync of the call's audit row.
const WIRE_OPS: u32 = 3;

/// A Cancel on the stream of a running CallText is answered `Cancelled` once the spill ops in
/// flight and the call's audit row end and the Cancel and the Error cross the network.
#[test]
fn a_cancel_stops_a_running_call_within_the_spill_ops_in_flight() {
    let spilling = |rt: &SimRuntime, db: Database<SimRuntime>| {
        db.close().expect("it closes");
        let opts = OpenOptions {
            query_memory: adtb::QueryMemory::default().with_per_query(Some(SPILLING)),
            ..open::options(2)
        };
        open::opened(rt, "wire.adt", &Log::new(LOG.iter().copied()), &opts)
    };
    served_to(38, JOINED, Ending::Shutdown, spilling, |rt, addr| {
        let hops = adtb_sim::NetFaults::default().delay.1 * 2;
        let bound = cancel_bound() + device_op() * WIRE_OPS + hops;
        let group = "from a in shop::customers, b in shop::customers \
            group a.name ++ b.name by b.name into g select { k: g.key, n: count(x for x in g) }";
        let (mut c, _) = ready(rt, addr, None);
        let started = rt.now();
        c.message(1, Kind::CallText, &text(group, Vec::new(), CREDIT));
        let (_, last) = until_final(&mut c, 1);
        end_of(&last);
        let took = rt.now().saturating_since(started);
        assert!(
            took >= bound * LONG_RUN,
            "the call ran {took:?}, under {LONG_RUN} times the bound {bound:?}"
        );
        c.message(3, Kind::CallText, &text(group, Vec::new(), CREDIT));
        nap(rt, took / 2);
        let at = rt.now();
        c.message(3, Kind::Cancel, &[]);
        let (_, last) = until_final(&mut c, 3);
        let lag = rt.now().saturating_since(at);
        assert_eq!(reason(REJECTED, CANCELLED, &[]), error_of(&last));
        assert!(
            lag <= bound,
            "answered {lag:?} after the Cancel, past {bound:?}"
        );
        c.close();
        Vec::new()
    });
}

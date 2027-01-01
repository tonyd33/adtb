//! More calls than the server has workers, all at a wait for a writer, beside connections whose
//! requests must still be answered. Each expected value is the one wire.md and
//! catalog.md's constructor ids state.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use adtb::testing::{Reindex, Step};
use adtb_testkit::profile;
use adtb_wire::wire::{Begin, read_txn};

use super::stop::nap;
use super::*;

/// More than one call for every worker, all at a wait at once.
const WAITERS: usize = 2 * WORKERS + 2;
/// Idle connections, whose `Recv` in flight each worker holds some of.
const IDLERS: usize = 6;
/// How soon a request of a connection nothing holds is answered.
const SOON: Duration = Duration::from_millis(100);
const LIMIT: Duration = Duration::from_millis(300);
const STATEMENT_LIMIT: u64 = 81;
/// The id of the limit `Time`.
const TIME: u64 = 462;

const VERIFY: &str = "verify";
const DEFERRABLE: &str = "transact read_only deferrable\n  \
                          return count(c for c in shop::customers)";
const LATER: &str = "explain from c in shop::customers select c\nverify";
const LAST: &str = "explain from c in shop::customers select c\n\
                    explain from c in shop::customers select c.name\nverify shop::customers";
const DEFERRED: &str = "transact read_only deferrable\n  \
                        return count(c for c in shop::customers)\nverify shop::customers";
const PLAIN: &str = "count(c for c in shop::customers)\nverify shop::customers";
/// Each text with the rows it answers once its wait has ended.
const TEXTS: [(&str, u64); 6] = [
    (VERIFY, 0),
    (DEFERRABLE, 1),
    (LATER, 1),
    (LAST, 2),
    (DEFERRED, 1),
    (PLAIN, 1),
];

/// What ends the wait of a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Cause {
    /// The writer's Rollback.
    Rollback,
    Cancel,
    Limit,
    Disconnect,
}

const CAUSES: [Cause; 4] = [
    Cause::Rollback,
    Cause::Cancel,
    Cause::Limit,
    Cause::Disconnect,
];

/// Returns the database `web` may verify, its transactions without a limit.
fn unlimited(_: &SimRuntime, db: Database<SimRuntime>) -> Database<SimRuntime> {
    db.role_authority()
        .grant_capability("web", adtb::Capability::Maintain, false)
        .expect("the capability");
    write(&db, "set setting TransactionLimit = { limit: None }");
    db
}

/// Returns a client with a transaction open that has written, and the transaction's id.
fn writer(rt: &SimRuntime, addr: &Addr) -> (Client, u64) {
    let (mut w, _) = ready(rt, addr, bound());
    w.message(1, Kind::Begin, &Begin::default().write());
    let t = read_txn(&w.next().body).expect("a transaction id");
    let inside = CallOptions {
        txn: Some(t),
        ..CallOptions::default()
    };
    w.message(3, Kind::Call, &call(3, &text_arg("held"), CREDIT, inside));
    end_of(&until_final(&mut w, 3).1);
    (w, t)
}

fn sent(c: &mut Client, text: &str, limit: Option<Duration>) {
    let options = CallOptions {
        limit: limit.map(|l| l.as_micros() as i64),
        ..CallOptions::default()
    };
    c.message(
        1,
        Kind::CallText,
        &text_with(text, Vec::new(), CREDIT, options),
    );
}

/// Returns how many rows the one query `text` answers.
fn shown(db: &Database<SimRuntime>, text: &str) -> usize {
    let shown = (db.query_text(text, &[], &adtb::CallOptions::default())).expect("the rows read");
    let rows: Vec<adtb::Value> = (shown.items.into_iter().flatten())
        .collect::<Result<_, _>>()
        .expect("each row reads");
    rows.len()
}

/// Returns how many calls the database shows waiting for a safe snapshot.
fn waiting(db: &Database<SimRuntime>) -> usize {
    let text = "from c in sys::calls where c.state == Waiting { on: SafeSnapshot } select c.id";
    shown(db, text)
}

#[track_caller]
fn pinged(c: &mut Client, case: &str) {
    c.message(0, Kind::Ping, &[7; 8]);
    let got = c.next_within(SOON).map(|m| m.kind);
    assert_eq!(Some(Kind::Pong), got, "{case}: an idle connection's Ping");
}

/// Returns the final message of stream `stream`, which arrives within `d`.
#[track_caller]
fn last_within(c: &mut Client, d: Duration, case: &str) -> Message {
    let by = c.rt.now() + d;
    loop {
        let left = by.saturating_since(c.rt.now());
        let m = c
            .next_within(left)
            .unwrap_or_else(|| panic!("{case}: no answer within {d:?}"));
        if matches!(m.kind, Kind::End | Kind::Error) {
            return m;
        }
    }
}

/// End the wait of the call of `c` as `end` says, before the writer ends, and require its answer.
fn ended(mut c: Client, end: Cause, case: &str) {
    let want = match end {
        Cause::Rollback => panic!("{case}: the writer's end is not this call's own"),
        Cause::Cancel => {
            c.message(1, Kind::Cancel, &[]);
            Some(reason(REJECTED, CANCELLED, &[]))
        }
        Cause::Limit => {
            let after = (LIMIT.as_micros() as i64).to_le_bytes();
            let time = [&uv(TIME)[..], &after].concat();
            Some(reason(REJECTED, STATEMENT_LIMIT, &time))
        }
        Cause::Disconnect => None,
    };
    if let Some(want) = want {
        let last = last_within(&mut c, LIMIT + SOON, case);
        assert_eq!(want, error_of(&last), "{case}");
    }
    c.close();
}

/// Hold [`WAITERS`] calls at a writer, ended in turn by each of [`CAUSES`], and require the requests of
/// every other connection answered meanwhile, the Rollback that lets the last ones go among them.
fn waits(seed: u64, reached: &Arc<Mutex<BTreeMap<(&'static str, Cause), usize>>>) {
    let db = Arc::new(Mutex::new(None));
    let (kept, reached) = (db.clone(), reached.clone());
    served_to(
        seed,
        0,
        Ending::Prompt,
        move |rt, db| {
            let db = unlimited(rt, db);
            *kept.lock().expect("unpoisoned") = Some(db.clone());
            db
        },
        move |rt, addr| {
            let db = db.lock().expect("unpoisoned").take().expect("prepared");
            let (mut w, t) = writer(rt, addr);
            let mut idle: Vec<Client> = (0..IDLERS).map(|_| ready(rt, addr, None).0).collect();
            let mut begun = ready(rt, addr, None).0;
            let mut calls: Vec<(Client, (&'static str, u64), Cause)> = (0..WAITERS)
                .map(|n| {
                    let nth = seed as usize * WAITERS + n;
                    let end = CAUSES[nth / TEXTS.len() % CAUSES.len()];
                    (ready(rt, addr, None).0, TEXTS[nth % TEXTS.len()], end)
                })
                .collect();
            for (c, (text, _), end) in &mut calls {
                sent(c, text, (*end == Cause::Limit).then_some(LIMIT));
            }
            let deferrable = Begin {
                read_only: true,
                deferrable: true,
                ..Begin::default()
            };
            begun.message(1, Kind::Begin, &deferrable.write());
            nap(rt, Duration::from_millis(50));
            let case = format!("seed {seed}");
            assert_eq!(WAITERS, waiting(&db), "{case}: every call waits at once");

            for c in &mut idle {
                pinged(c, &case);
            }
            let mut late = ready(rt, addr, bound()).0;
            late.message(1, Kind::Call, &call(1, &[], CREDIT, CallOptions::default()));
            let read = last_within(
                &mut late,
                SOON,
                &format!("{case}: a read of a new connection"),
            );
            assert_eq!(
                0,
                end_of(&read).rows,
                "{case}: the writer's row is not read"
            );

            let mut left = Vec::new();
            for (c, (text, rows), end) in calls {
                let case = format!("{case}, {text:?} ended by {end:?}");
                *(reached.lock().expect("unpoisoned"))
                    .entry((text, end))
                    .or_default() += 1;
                if end == Cause::Rollback {
                    left.push((c, rows, case));
                } else {
                    ended(c, end, &case);
                }
            }
            nap(rt, Duration::from_millis(20));
            assert_eq!(
                left.len(),
                waiting(&db),
                "{case}: only the writer's end is awaited"
            );
            assert_eq!(
                None,
                begun.next_within(Duration::from_millis(1)).map(|m| m.kind)
            );

            w.message(5, Kind::Rollback, &t.to_le_bytes());
            end_of(&last_within(&mut w, SOON, &format!("{case}: the Rollback")));
            for (c, rows, case) in &mut left {
                assert_eq!(*rows, end_of(&last_within(c, WAIT, case)).rows, "{case}");
            }
            assert_eq!(
                Kind::TxnOpened,
                begun.next().kind,
                "{case}: the deferrable Begin"
            );
            drop(db);
            (left.into_iter().map(|(c, ..)| c))
                .chain(idle)
                .chain([w, late, begun])
                .for_each(Client::close);
            Vec::new()
        },
    );
}

#[test]
fn more_calls_than_workers_wait_for_a_writer_and_every_other_connection_is_answered() {
    let reached = Arc::new(Mutex::new(BTreeMap::new()));
    let short = |r: &BTreeMap<(&'static str, Cause), usize>| {
        let all = TEXTS.iter().flat_map(|(t, _)| CAUSES.map(|e| (*t, e)));
        all.filter(|k| r.get(k).copied().unwrap_or(0) < 2)
            .collect::<Vec<_>>()
    };
    profile::sweep_until(60..69, &mut |seed| {
        waits(seed, &reached);
        !short(&reached.lock().expect("unpoisoned")).is_empty()
    });
    let reached = reached.lock().expect("unpoisoned");
    assert_eq!(Vec::<(&str, Cause)>::new(), short(&reached), "{reached:?}");
}

/// A command after the query of a deferrable read is answered, and the server serves on, beside a
/// writer that ends while the command waits too.
#[test]
fn a_command_after_a_deferrable_read_is_answered() {
    for (seed, held) in profile::sweep(120..122).flat_map(|s| [(s, false), (s, true)]) {
        served_to(seed, 0, Ending::Prompt, unlimited, move |rt, addr| {
            for command in ["verify", "verify shop::customers", "vacuum shop::customers"] {
                let case = format!("seed {seed}, held {held}: {command}");
                let mut c = ready(rt, addr, None).0;
                let text = format!("{DEFERRABLE}\n{command}");
                let w = held.then(|| writer(rt, addr));
                sent(&mut c, &text, None);
                if let Some((mut w, t)) = w {
                    nap(rt, Duration::from_millis(50));
                    w.message(5, Kind::Rollback, &t.to_le_bytes());
                    end_of(&last_within(&mut w, SOON, &case));
                    w.close();
                }
                end_of(&last_within(&mut c, WAIT, &case));
                pinged(&mut c, &case);
                c.close();
            }
            Vec::new()
        });
    }
}

/// Texts that wait for a vacuum that does not end, each as a text's first command and as a later
/// one.
const BEHIND: [&str; 9] = [
    "vacuum shop::customers",
    "explain from c in shop::customers select c\nvacuum shop::customers",
    "verify shop::customers",
    "explain from c in shop::customers select c\nverify shop::customers",
    "set setting RetryLimit = { retries: 3 }",
    "explain from c in shop::customers select c\nset setting RetryLimit = { retries: 3 }",
    DEFERRED,
    "transact read_only deferrable\n  return count(c for c in shop::customers)\n\
     vacuum shop::customers",
    "transact read_only deferrable\n  return count(c for c in shop::customers)\n\
     set setting RetryLimit = { retries: 3 }",
];

/// What ends a call that waits for a vacuum that does not end.
const ENDS: [Cause; 3] = [Cause::Cancel, Cause::Limit, Cause::Disconnect];

/// Returns the database `web` may maintain, with 200 dead rows and no vacuum making progress.
fn stalled(rt: &SimRuntime, db: Database<SimRuntime>) -> Database<SimRuntime> {
    let db = unlimited(rt, db);
    let authority = db.role_authority();
    (authority.grant_capability("web", adtb::Capability::Configure, false))
        .expect("the capability");
    let inserts: Vec<String> = (0..200)
        .map(|i| format!("insert shop::customers {{ name: \"{}\" }}", name(i)))
        .collect();
    write(&db, &inserts.join("\n"));
    write(&db, "delete c in shop::customers where true");
    write(&db, "set setting VacuumBudget = { io: 0.0, cpu: 1.0 }");
    db
}

/// Returns how many relations `sys::vacuums` shows a vacuum of.
fn vacuumed(db: &Database<SimRuntime>) -> usize {
    shown(db, "from v in sys::vacuums select v.relation")
}

/// Wait until no call runs, each of them waiting or ended.
fn settled(rt: &SimRuntime, db: &Database<SimRuntime>, case: &str) {
    let by = rt.now() + WAIT;
    while shown(
        db,
        "from c in sys::calls where c.state == Running select c.id",
    ) > 0
    {
        assert!(rt.now() < by, "{case}: a call runs on");
        nap(rt, Duration::from_millis(10));
    }
}

/// Hold a vacuum a call waits for at a budget of 0 beside two calls of each of [`BEHIND`], ended
/// by two of [`ENDS`] in turn. Every other connection is answered meanwhile, the vacuum runs while
/// its first call waits for it, and it stops once that call is cancelled.
fn behind(seed: u64, reached: &Arc<Mutex<BTreeMap<(&'static str, Cause), usize>>>) {
    let db = Arc::new(Mutex::new(None));
    let (kept, reached) = (db.clone(), reached.clone());
    served_to(
        seed,
        0,
        Ending::Prompt,
        move |rt, db| {
            let db = stalled(rt, db);
            *kept.lock().expect("unpoisoned") = Some(db.clone());
            db
        },
        move |rt, addr| {
            let db = db.lock().expect("unpoisoned").take().expect("prepared");
            let mut idle: Vec<Client> = (0..IDLERS).map(|_| ready(rt, addr, None).0).collect();
            let mut first = ready(rt, addr, None).0;
            let mut calls: Vec<(Client, &'static str, Cause)> = (0..2 * BEHIND.len())
                .map(|n| {
                    let (round, nth) = (n / BEHIND.len(), n % BEHIND.len());
                    let end = ENDS[(seed as usize + nth + round) % ENDS.len()];
                    (ready(rt, addr, None).0, BEHIND[nth], end)
                })
                .collect();
            sent(&mut first, BEHIND[0], None);
            nap(rt, Duration::from_millis(20));
            for (c, text, end) in &mut calls {
                sent(c, text, (*end == Cause::Limit).then_some(LIMIT));
            }
            nap(rt, Duration::from_millis(50));
            let case = format!("seed {seed}");
            settled(rt, &db, &case);
            let left = calls
                .iter()
                .filter(|(_, _, end)| *end != Cause::Limit)
                .count();
            assert!(
                shown(&db, "from c in sys::calls select c.id") > left,
                "{case}: the calls wait"
            );
            for c in &mut idle {
                pinged(c, &case);
            }
            for (c, text, end) in calls {
                let case = format!("{case}, {text:?} ended by {end:?}");
                *(reached.lock().expect("unpoisoned"))
                    .entry((text, end))
                    .or_default() += 1;
                ended(c, end, &case);
            }
            nap(rt, Duration::from_millis(200));
            assert_eq!(1, vacuumed(&db), "{case}: the first call's vacuum runs on");
            first.message(1, Kind::Cancel, &[]);
            let last = last_within(&mut first, SOON, &case);
            assert_eq!(reason(REJECTED, CANCELLED, &[]), error_of(&last), "{case}");
            nap(rt, Duration::from_millis(200));
            assert_eq!(
                0,
                vacuumed(&db),
                "{case}: no vacuum runs that no call waits for"
            );
            drop(db);
            idle.into_iter().chain([first]).for_each(Client::close);
            Vec::new()
        },
    );
}

#[test]
fn every_command_that_waits_for_a_vacuum_leaves_every_other_connection_answered() {
    let reached = Arc::new(Mutex::new(BTreeMap::new()));
    let short = |r: &BTreeMap<(&'static str, Cause), usize>| {
        let all = BEHIND.iter().flat_map(|t| ENDS.map(|e| (*t, e)));
        all.filter(|k| r.get(k).copied().unwrap_or(0) < 2)
            .collect::<Vec<_>>()
    };
    profile::sweep_until(120..126, &mut |seed| {
        behind(seed, &reached);
        !short(&reached.lock().expect("unpoisoned")).is_empty()
    });
    let reached = reached.lock().expect("unpoisoned");
    assert_eq!(Vec::<(&str, Cause)>::new(), short(&reached), "{reached:?}");
}

/// A vacuum that does not end lets a compaction switch: the vacuum stops, and the call that waits
/// for it ends as each call does whose scheduler shuts down, with `Retry { Shutdown }`.
#[test]
fn a_compaction_switches_beside_a_call_that_waits_for_its_vacuum() {
    let db = Arc::new(Mutex::new(None));
    let kept = db.clone();
    let prepare = move |rt: &SimRuntime, db: Database<SimRuntime>| {
        let db = stalled(rt, db);
        *kept.lock().expect("unpoisoned") = Some(db.clone());
        db
    };
    served_to(130, 0, Ending::Prompt, prepare, move |rt, addr| {
        let db = db.lock().expect("unpoisoned").take().expect("prepared");
        let mut c = ready(rt, addr, None).0;
        sent(&mut c, BEHIND[0], None);
        nap(rt, Duration::from_millis(50));
        write(&db, "compact into \"moved.adt\"");
        let by = rt.now() + WAIT;
        while shown(&db, "from j in sys::jobs select j.id") > 0 {
            assert!(rt.now() < by, "the compaction ends");
            nap(rt, Duration::from_millis(10));
        }
        let last = last_within(&mut c, LIMIT, "the call at the switch");
        assert_eq!(reason(RETRY, SHUTDOWN, &[]), error_of(&last));
        assert_eq!(0, vacuumed(&db), "no vacuum is left running");
        c.close();
        Vec::new()
    });
}

/// A server that shuts down beside a call waiting for a transaction without a limit or for a
/// vacuum that does not end returns, whether the call's client has left or waits for its answer,
/// which is then `Retry { Shutdown }`.
#[test]
fn a_shutdown_beside_a_waiting_call_returns() {
    let texts = [VERIFY, BEHIND[0], BEHIND[1]];
    let cases = texts.into_iter().flat_map(|t| [(t, false), (t, true)]);
    for (seed, (text, stays)) in
        profile::sweep(90..93).flat_map(|s| cases.clone().map(move |c| (s, c)))
    {
        let prepare = if text == VERIFY { unlimited } else { stalled };
        served_to(seed, 0, Ending::Prompt, prepare, move |rt, addr| {
            let (w, _) = writer(rt, addr);
            let mut v = ready(rt, addr, None).0;
            sent(&mut v, text, None);
            nap(rt, Duration::from_millis(50));
            if !stays {
                v.close();
                w.close();
                return Vec::new();
            }
            vec![rt.spawn("client", move || {
                let last = last_within(&mut v, WAIT, &format!("seed {seed}"));
                assert_eq!(reason(RETRY, SHUTDOWN, &[]), error_of(&last), "seed {seed}");
                v.close();
                w.close();
            })]
        });
    }
}

/// While one worker waits for a slow log write, the requests on its queue are answered by the
/// others.
#[test]
fn a_worker_waiting_for_the_device_hands_on_the_requests_it_receives() {
    const SLOW: Duration = Duration::from_secs(2);
    for seed in profile::sweep(100..102) {
        served_to(seed, 0, Ending::Shutdown, unlimited, move |rt, addr| {
            let mut idle: Vec<Client> = (0..2 * IDLERS).map(|_| ready(rt, addr, None).0).collect();
            let mut add = ready(rt, addr, bound()).0;
            nap(rt, Duration::from_millis(5));
            rt.plan(Plan::new().first(Match::kind(OpKind::Write), Action::Slow(SLOW)));
            let asked = rt.now();
            add.message(
                1,
                Kind::Call,
                &call(3, &text_arg("x"), CREDIT, CallOptions::default()),
            );
            nap(rt, Duration::from_millis(50));
            for c in &mut idle {
                pinged(c, &format!("seed {seed}"));
            }
            assert!(
                rt.now().saturating_since(asked) < SLOW,
                "seed {seed}: the write is slow yet"
            );
            end_of(&until_final(&mut add, 1).1);
            let took = rt.now().saturating_since(asked);
            assert!(
                took >= SLOW,
                "seed {seed}: the call waited for the write, not {took:?}"
            );
            idle.into_iter().chain([add]).for_each(Client::close);
            Vec::new()
        });
    }
}

/// A verify or a deferrable read in process, which parks its caller's thread for a writer, ends
/// at its statement limit and at its cancellation.
#[test]
fn a_parked_wait_in_process_ends_at_its_limit_and_its_cancellation() {
    let db = Arc::new(Mutex::new(None));
    let kept = db.clone();
    let prepare = move |rt: &SimRuntime, db: Database<SimRuntime>| {
        let db = unlimited(rt, db);
        *kept.lock().expect("unpoisoned") = Some(db.clone());
        db
    };
    served_to(110, 0, Ending::Shutdown, prepare, move |rt, addr| {
        let db = db.lock().expect("unpoisoned").take().expect("prepared");
        let (w, _) = writer(rt, addr);
        for (text, _) in TEXTS {
            let limited = adtb::CallOptions {
                limit: Some(LIMIT),
                ..adtb::CallOptions::default()
            };
            let want = adtb::RejectReason::StatementLimit {
                limit: adtb::Limit::Time { after: LIMIT },
            };
            let got = db.query_text(text, &[], &limited).map(|_| ());
            assert_eq!(Err(adtb::Error::Rejected { reason: want }), got, "{text:?}");
            let token = adtb::CancelToken::new();
            let (rt2, stop) = (rt.clone(), token.clone());
            let t = rt.spawn("canceller", move || {
                nap(&rt2, Duration::from_millis(50));
                stop.cancel();
            });
            let cancelled = adtb::CallOptions {
                cancel: Some(token),
                ..adtb::CallOptions::default()
            };
            let got = db.query_text(text, &[], &cancelled).map(|_| ());
            let want = adtb::RejectReason::Cancelled;
            assert_eq!(Err(adtb::Error::Rejected { reason: want }), got, "{text:?}");
            rt.join(t);
        }
        w.close();
        Vec::new()
    });
}

/// While one worker reads a page slowly and another waits for the page's latch, the requests
/// either has on its queue are answered by a third.
#[test]
fn a_worker_waiting_for_a_page_another_reads_hands_on_the_requests_it_receives() {
    const SLOW: Duration = Duration::from_millis(300);
    /// Each of the first reads of the two calls is the slow one in turn.
    const READS: u64 = 6;
    let cold = |rt: &SimRuntime, db: Database<SimRuntime>| {
        db.close().expect("it closes");
        let log = Log::new(LOG.iter().copied());
        open::opened(rt, "wire.adt", &log, &open::options(3))
    };
    let mut slowed = 0;
    for (seed, at) in profile::sweep(140..141).flat_map(|s| (0..READS).map(move |at| (s, at))) {
        let took = Arc::new(Mutex::new(Duration::ZERO));
        let out = took.clone();
        served_to(seed, 100, Ending::Shutdown, cold, move |rt, addr| {
            let case = format!("seed {seed}, read {at} slow");
            let mut idle: Vec<Client> = (0..3 * IDLERS).map(|_| ready(rt, addr, None).0).collect();
            let mut calls = [0; 2].map(|_| ready(rt, addr, None).0);
            nap(rt, Duration::from_millis(5));
            rt.arm(Match::kind(OpKind::Read));
            rt.plan(Plan::new().at(at, Action::Slow(SLOW)));
            let asked = rt.now();
            for c in &mut calls {
                sent(c, "count(c for c in shop::customers)", None);
            }
            nap(rt, Duration::from_millis(50));
            for c in &mut idle {
                pinged(c, &case);
            }
            for c in &mut calls {
                assert_eq!(1, end_of(&until_final(c, 1).1).rows, "{case}");
            }
            *out.lock().expect("unpoisoned") = rt.now().saturating_since(asked);
            idle.into_iter().chain(calls).for_each(Client::close);
            Vec::new()
        });
        slowed += usize::from(*took.lock().expect("unpoisoned") >= SLOW);
    }
    assert!(slowed >= 3, "{slowed} cases waited for the slow read");
}

/// What the engine does that a call or a step of a connection must wait for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Gate {
    /// An offline rebuild of `catalog::audit`.
    Audit,
    /// A compaction waiting for a call to end before it switches.
    Switch,
    /// Another write of the deployed bundles, waiting for the device.
    Writer,
}

/// The handshake limit of the listener a gate is held beside.
const HANDSHAKE: Duration = Duration::from_millis(600);

const GATES: [Gate; 3] = [Gate::Audit, Gate::Switch, Gate::Writer];

/// Statements that write rows of the engine's own, each naming its role or setting once.
const MANAGED: [&str; 5] = [
    "retire bundle tool-1.0",
    "create role made",
    "drop role spare",
    "set setting RetryLimit = { retries: 3 }",
    "map peer \"else*\" on local to web",
];
/// A text `web` may not run at [`Gate::Audit`], refused with a `Denied` row as it is submitted.
const DENIED: &str = "set setting RetryLimit = { retries: 3 }";
/// A text that does not check, refused with a `Call` row as it is submitted.
const UNCHECKED: &str = "from c in shop::absent select c";

fn texts_at(gate: Gate) -> &'static [&'static str] {
    match gate {
        Gate::Audit => &[
            PLAIN,
            "insert shop::customers { name: \"new\" }",
            DENIED,
            UNCHECKED,
        ],
        Gate::Switch => &[PLAIN, VERIFY, LATER, UNCHECKED],
        Gate::Writer => &MANAGED,
    }
}

/// The requests that run to their own reply whatever Cancel comes, those of them that wait at
/// `gate`.
fn controls_at(gate: Gate) -> &'static [Control] {
    match gate {
        Gate::Audit => &[Control::Begin, Control::Commit, Control::Rollback],
        Gate::Switch => &[Control::Begin],
        Gate::Writer => &[],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Control {
    Begin,
    Commit,
    Rollback,
}

impl Control {
    fn name(self) -> &'static str {
        match self {
            Control::Begin => "Begin",
            Control::Commit => "Commit",
            Control::Rollback => "Rollback",
        }
    }

    /// Returns a connection to send the request on, and its frame, on stream 5, with that of a
    /// Cancel of it. A Commit and a Rollback name a transaction that inserted a row.
    fn cancelled(self, rt: &SimRuntime, addr: &Addr) -> (Client, Vec<u8>) {
        let (c, kind, body) = match self {
            Control::Begin => (
                ready(rt, addr, None).0,
                Kind::Begin,
                Begin::default().write(),
            ),
            Control::Commit => {
                let (c, txn) = writer(rt, addr);
                let commit = wire::Commit {
                    txn,
                    request: None,
                    durability: None,
                };
                (c, Kind::Commit, commit.write())
            }
            Control::Rollback => {
                let (c, txn) = writer(rt, addr);
                (c, Kind::Rollback, txn.to_le_bytes().to_vec())
            }
        };
        let sent = [framed(5, kind, &body), framed(5, Kind::Cancel, &[])].concat();
        (c, sent)
    }

    /// Require the reply wire.md gives the request on `c`, held at `gate`, and roll back what a
    /// Begin began. A switch stops a Begin that waits.
    fn answered(self, gate: Gate, mut c: Client, case: &str) {
        let last = c
            .next_within(WAIT)
            .unwrap_or_else(|| panic!("{case}, {self:?}: no answer"));
        match self {
            Control::Begin if gate == Gate::Switch && last.kind == Kind::Error => {
                assert_eq!(reason(RETRY, SHUTDOWN, &[]), error_of(&last), "{case}");
            }
            Control::Begin => {
                assert_eq!(Kind::TxnOpened, last.kind, "{case}: {last:?}");
                c.message(7, Kind::Rollback, &last.body);
                end_of(&last_within(&mut c, WAIT, case));
            }
            Control::Commit | Control::Rollback => {
                assert_eq!(Kind::End, last.kind, "{case}, {self:?}: {last:?}");
                let committed = end_of(&last).commit.is_some();
                assert_eq!(self == Control::Commit, committed, "{case}, {self:?}");
            }
        }
        c.close();
    }
}

/// Send each of `controls` the frames beside it, and pass to `waits` each kind of request with no
/// answer 50 ms later.
fn held_controls(
    rt: &SimRuntime,
    controls: Vec<(Control, (Client, Vec<u8>))>,
    mut waits: impl FnMut(Control),
) -> Vec<(Control, Client)> {
    let mut sent = Vec::new();
    for (k, (mut c, frames)) in controls {
        c.send(&frames);
        sent.push((k, c));
    }
    nap(rt, Duration::from_millis(50));
    for (k, c) in &mut sent {
        match c.next_within(Duration::from_millis(1)) {
            Some(early) => c.got.push_front(early),
            None => waits(*k),
        }
    }
    sent
}

/// Returns whether `m`, the last message of a call held at `gate`, is an answer wire.md gives it:
/// its rows or, for a call that a switch stops, `Retry { Shutdown }`, or its refusal.
fn answers(gate: Gate, text: &str, m: &Message) -> bool {
    let refused = (gate == Gate::Audit && text == DENIED) || text == UNCHECKED;
    let stopped = gate == Gate::Switch
        && m.kind == Kind::Error
        && error_of(m) == reason(RETRY, SHUTDOWN, &[]);
    stopped || (if refused { Kind::Error } else { Kind::End }) == m.kind
}

/// Returns how many `Login` rows the audit holds.
fn logged_in(db: &Database<SimRuntime>) -> usize {
    shown(db, "from a in catalog::audit.Login select a.seq")
}

/// Run a call of the program's that ends once `stop` is cancelled, and wait until a compaction that
/// waits for it lets no other in. Returns its thread, and the thread of one it holds.
fn paused(
    rt: &SimRuntime,
    db: &Database<SimRuntime>,
    stop: &adtb::CancelToken,
    case: &str,
) -> [ThreadId; 2] {
    let (held, cancel) = (db.clone(), Some(stop.clone()));
    let holder = rt.spawn("holder", move || {
        let options = adtb::CallOptions {
            cancel,
            ..adtb::CallOptions::default()
        };
        let got = held.query_text(BEHIND[0], &[], &options).map(|_| ());
        let reason = adtb::RejectReason::Cancelled;
        assert_eq!(Err(adtb::Error::Rejected { reason }), got);
    });
    nap(rt, Duration::from_millis(5));
    write(db, "compact into \"moved.adt\"");
    let by = rt.now() + WAIT;
    loop {
        assert!(rt.now() < by, "{case}: the engine pauses its calls");
        let done = Arc::new(AtomicBool::new(false));
        let (db, set) = (db.clone(), done.clone());
        let t = rt.spawn("probe", move || {
            shown(&db, "from c in shop::customers select c");
            set.store(true, Ordering::Release);
        });
        nap(rt, Duration::from_millis(20));
        if !done.load(Ordering::Acquire) {
            return [holder, t];
        }
        rt.join(t);
    }
}

/// Returns a connection that sent a Hello `web` may make and one that sent one it may not, each
/// with the kind of its answer.
fn greeted(rt: &SimRuntime, addr: &Addr) -> [(Client, Kind); 2] {
    [("web", Kind::Ready), ("spare", Kind::Error)].map(|(role, kind)| {
        let mut c = Client::connect(rt, addr);
        c.greet(&hello(None, "peer", role));
        (c, kind)
    })
}

/// A gate held shut until it is opened.
struct Shut {
    go: Arc<AtomicBool>,
    stop: adtb::CancelToken,
    threads: Vec<ThreadId>,
}

/// Shut `gate` of `db`.
fn shut_gate(rt: &SimRuntime, db: &Database<SimRuntime>, gate: Gate, case: &str) -> Shut {
    let (at, go) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let stop = adtb::CancelToken::new();
    let threads = match gate {
        Gate::Switch => paused(rt, db, &stop, case).into(),
        Gate::Audit | Gate::Writer => {
            let held = match gate {
                Gate::Audit => Step::Reindex(Reindex::CatchUp),
                _ => Step::Logged,
            };
            let (rt2, at2, go) = (rt.clone(), at.clone(), go.clone());
            db.testing().on_step(move |s| {
                if s == held && !at2.swap(true, Ordering::AcqRel) {
                    while !go.load(Ordering::Acquire) {
                        nap(&rt2, Duration::from_millis(5));
                    }
                }
            });
            let writer = db.clone();
            let run = move || match gate {
                Gate::Audit => write(&writer, "reindex catalog::audit offline"),
                _ => (writer.role_authority().drop_role("gone")).expect("it drops"),
            };
            let by = rt.now() + WAIT;
            let thread = rt.spawn("holder", run);
            while !at.load(Ordering::Acquire) {
                assert!(rt.now() < by, "{case}: the gate is held");
                nap(rt, Duration::from_millis(1));
            }
            vec![thread]
        }
    };
    Shut { go, stop, threads }
}

/// Returns the database a search of `gate` runs on.
fn gated_db(rt: &SimRuntime, db: Database<SimRuntime>, gate: Gate) -> Database<SimRuntime> {
    let db = match gate {
        Gate::Switch => stalled(rt, db),
        Gate::Audit | Gate::Writer => unlimited(rt, db),
    };
    let authority = db.role_authority();
    authority.create_role("spare").expect("the role");
    authority.create_role("gone").expect("the role");
    if gate == Gate::Writer {
        for c in [adtb::Capability::Schema, adtb::Capability::Configure] {
            (authority.grant_capability("web", c, false)).expect("the capability");
        }
        let text = format!(
            "bundle tool-1.0 pins {} ({}) edition \"2026-10\" lease 8d\nquery one () -> I64 = 1\n",
            LOG.len(),
            hex(&version_hash())
        );
        let web = authority.session("web").expect("the session");
        let reg = Registration::bundle(text).expect("the bundle parses");
        authority.register(&web, &reg).expect("it registers");
    }
    db
}

/// Require the Ping of the connection of each of `calls` answered. Returns whether each call waits
/// yet.
fn waiting_calls(calls: &mut [(Client, &'static str)], case: &str) -> Vec<bool> {
    let is_last = |m: &Message| matches!(m.kind, Kind::End | Kind::Error);
    let waits = calls.iter_mut().map(|(c, text)| {
        c.message(0, Kind::Ping, &[7; 8]);
        let by = c.rt.now() + SOON;
        while !c.got.iter().any(|m| m.kind == Kind::Pong) && c.rt.now() < by {
            if let Some(bytes) = c.recv(by) {
                c.take(&bytes);
            }
        }
        let at = c.got.iter().position(|m| m.kind == Kind::Pong);
        let at = at.unwrap_or_else(|| panic!("{case}, {text:?}: the Ping of a waiting call"));
        c.got.remove(at);
        !c.got.iter().any(is_last)
    });
    waits.collect()
}

/// While the audit takes no row, require that the call of `early`, cancelled, is not answered, and
/// that `logins` end unanswered at the handshake limit with no `Login` row past the `before`.
fn unrecorded(
    early: &mut Client,
    logins: [(Client, Kind); 2],
    db: &Database<SimRuntime>,
    before: usize,
    case: &str,
) {
    early.message(1, Kind::Cancel, &[]);
    let got = early.next_within(SOON).map(|m| m.kind);
    assert_eq!(None, got, "{case}: a call is answered once its row commits");
    for (mut c, _) in logins {
        assert!(
            c.closed_within(2 * HANDSHAKE),
            "{case}: a login ends at the handshake limit"
        );
        c.close();
    }
    assert_eq!(
        before,
        logged_in(db),
        "{case}: no login unanswered is recorded"
    );
}

/// Hold `gate` beside calls and logins that wait for it, one call cancelled and one whose client
/// leaves among them, and beside each of [`controls_at`], cancelled as it is sent, and require the cancelled one, the Pings of every other connection and of each
/// that waits answered meanwhile; then open it and require every call and
/// login answered, with one `Login` row for each Hello answered.
fn gated(seed: u64, gate: Gate, reached: &Arc<Mutex<BTreeMap<(Gate, &'static str), usize>>>) {
    let db = Arc::new(Mutex::new(None));
    let (kept, reached) = (db.clone(), reached.clone());
    let prepare = move |rt: &SimRuntime, db: Database<SimRuntime>| {
        let db = gated_db(rt, db, gate);
        *kept.lock().expect("unpoisoned") = Some(db.clone());
        db
    };
    let listen = |server: &Server<SimRuntime>| {
        let at = Endpoint::Unix(PathBuf::from("/run/adtb/wire.sock"));
        let settings = Settings {
            handshake: HANDSHAKE,
            ..Settings::default()
        };
        server.listen(at, settings).expect("it listens")
    };
    served_with(
        MAX_MESSAGE,
        seed,
        0,
        Ending::Prompt,
        prepare,
        listen,
        move |rt, addr| {
            let db = db.lock().expect("unpoisoned").take().expect("prepared");
            let case = format!("seed {seed}, {gate:?}");
            let mut idle: Vec<Client> = (0..IDLERS).map(|_| ready(rt, addr, None).0).collect();
            let texts = texts_at(gate);
            let mut calls: Vec<(Client, &'static str)> = (0..texts.len())
                .map(|n| {
                    (
                        ready(rt, addr, None).0,
                        texts[(seed as usize + n) % texts.len()],
                    )
                })
                .collect();
            let mut early = ready(rt, addr, None).0;
            let [mut cancelled, mut left] = [0; 2].map(|_| ready(rt, addr, None).0);
            let mut w = (gate == Gate::Audit).then(|| writer(rt, addr));
            let controls: Vec<_> = (controls_at(gate).iter())
                .map(|k| (*k, k.cancelled(rt, addr)))
                .collect();
            if gate == Gate::Audit {
                sent(&mut early, VERIFY, None);
                nap(rt, Duration::from_millis(20));
            }
            let before = logged_in(&db);
            let shut = shut_gate(rt, &db, gate, &case);
            for (c, text) in &mut calls {
                sent(c, text, None);
            }
            let mut logins = greeted(rt, addr);
            sent(&mut cancelled, texts[0], None);
            sent(&mut left, texts[0], None);
            let controls = held_controls(rt, controls, |k| {
                *(reached.lock().expect("unpoisoned"))
                    .entry((gate, k.name()))
                    .or_default() += 1;
            });
            ended(cancelled, Cause::Cancel, &case);
            ended(left, Cause::Disconnect, &case);
            for c in &mut idle {
                pinged(c, &case);
            }
            let waits = waiting_calls(&mut calls, &case);
            if gate == Gate::Audit {
                unrecorded(&mut early, logins, &db, before, &case);
                logins = greeted(rt, addr);
            }
            shut.go.store(true, Ordering::Release);
            shut.stop.cancel();
            if let Some((w, t)) = &mut w {
                w.message(5, Kind::Rollback, &t.to_le_bytes());
            }
            controls
                .into_iter()
                .for_each(|(k, c)| k.answered(gate, c, &case));
            for ((mut c, text), waited) in calls.into_iter().zip(waits) {
                let last = last_within(&mut c, WAIT, &format!("{case}, {text:?}"));
                assert!(answers(gate, text, &last), "{case}, {text:?}: {last:?}");
                *(reached.lock().expect("unpoisoned"))
                    .entry((gate, text))
                    .or_default() += usize::from(waited);
                c.close();
            }
            let answered = logins.len();
            for (mut c, kind) in logins {
                assert_eq!(kind, c.next().kind, "{case}: a login is answered");
                c.close();
            }
            let recorded = logged_in(&db);
            assert_eq!(before + answered, recorded, "{case}: one row a login");
            if gate == Gate::Audit {
                let last = last_within(&mut early, WAIT, &case);
                assert_eq!(reason(REJECTED, CANCELLED, &[]), error_of(&last), "{case}");
            }
            shut.threads.into_iter().for_each(|t| rt.join(t));
            drop(db);
            (idle.into_iter().chain([early]))
                .chain(w.map(|(w, _)| w))
                .for_each(Client::close);
            Vec::new()
        },
    );
}

/// Hold each gate, and leave a worker free for every connection but those that wait.
#[test]
fn calls_and_logins_waiting_for_the_engine_leave_every_other_connection_answered() {
    let reached = Arc::new(Mutex::new(BTreeMap::new()));
    let short = |r: &BTreeMap<(Gate, &'static str), usize>| {
        let all = GATES.iter().flat_map(|g| {
            let controls = controls_at(*g).iter().map(|k| k.name());
            (texts_at(*g).iter().copied())
                .chain(controls)
                .map(|t| (*g, t))
        });
        all.filter(|k| r.get(k).copied().unwrap_or(0) < 2)
            .collect::<Vec<_>>()
    };
    profile::sweep_until(160..164, &mut |seed| {
        for gate in GATES {
            gated(seed, gate, &reached);
        }
        !short(&reached.lock().expect("unpoisoned")).is_empty()
    });
    let reached = reached.lock().expect("unpoisoned");
    assert_eq!(Vec::<(Gate, &str)>::new(), short(&reached), "{reached:?}");
}

#[path = "wire_vacuums.rs"]
mod vacuums;

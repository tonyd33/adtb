use adtb_lang::ids::engine_ctor as k;
use adtb_lang::schema::{Schema, ctor};
use adtb_lang::types::{Base, Ty};
use adtb_wire::wire::{Type, Writer};

use adtb_sim::{Config, Sim, SimRuntime};
use adtb_store::faults::{self, Step, armed};
use adtb_testkit::Rng;
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, draw_until, sweep};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Waker;
use std::time::Duration;

use super::super::gate::request_args;
use super::super::purge::{Next, Purge};
use super::super::session::text_hash;
use super::super::store;
use super::super::tables::CallOrigin;
use super::super::task::{Observation, Task, TaskOptions};
use super::{Admission, Completion, Now, RequestId, RequestRow, Resent};
use crate::api::entered::Enters;
use crate::api::wire::described;
use crate::api::{Database, Error, Log, OpenOptions, Position, RejectReason, Unreturned};
use crate::catalog::testing::{Sample, Sampled};
use crate::catalog::{Codec, engine_schema};
use crate::exec::Val;
use crate::key::Value;
use crate::runtime::{Clock as _, Threads as _};
use crate::test_world::api::query;
use crate::test_world::open;
use crate::testing::Knobs;

fn row(reply: Vec<u8>) -> RequestRow {
    RequestRow {
        client: [7; 16],
        number: 5,
        call: [8; 32],
        position: Position {
            epoch: 2,
            lsn: 4096,
            history: 7,
        },
        attempts: 3,
        committed: 1_000,
        reply: Some(reply),
    }
}

/// Returns the reply holding `rows` of wire type `ty`.
fn typed(ty: Type, rows: &[&[u8]]) -> Vec<u8> {
    let mut w = Writer::new();
    w.uvarint(1);
    w.fixed(&described(ty, false).unwrap());
    w.list(rows, |w, row| w.bytes(row));
    w.into_bytes()
}

/// Returns the rows of the resend of `reply` as a call taking `types` returns them.
fn resent(reply: Vec<u8>, types: Vec<Ty>, fixed: bool) -> Result<Vec<Vec<Val>>, Error> {
    let schema = engine_schema();
    let now = Now {
        schema: &schema,
        types,
        fixed,
    };
    let results = row(reply).results(&now)?;
    Ok(results.iter().map(|r| r.left().to_vec()).collect())
}

#[track_caller]
fn refused(why: Unreturned, reply: Vec<u8>, types: Vec<Ty>, fixed: bool) {
    let reason = RejectReason::RequestCommitted {
        position: row(Vec::new()).position,
        unreturned: why,
    };
    assert_eq!(Err(Error::rejected(reason)), resent(reply, types, fixed));
}

#[test]
fn a_reply_cut_short_or_run_on_is_refused_as_damaged() {
    let int = || vec![Ty::Base(Base::I8)];
    assert_eq!(Ok(Vec::new()), resent(vec![0], Vec::new(), false));
    let whole = typed(Type::I8, &[&[4]]);
    let read = resent(whole.clone(), int(), true);
    assert_eq!(Ok(vec![vec![Val::Int(4)]]), read);
    assert_eq!(None, row(whole.clone()).damage());
    for len in 0..whole.len() {
        refused(Unreturned::Damaged, whole[..len].to_vec(), int(), false);
    }
    refused(
        Unreturned::Damaged,
        [&whole[..], &[0]].concat(),
        int(),
        false,
    );
}

/// Returns the rows of `task` and the position it committed at.
fn answered(rt: &SimRuntime, task: &Task<SimRuntime>) -> Result<(Vec<Val>, Position), Error> {
    task.supply(usize::MAX);
    let mut rows = Vec::new();
    loop {
        match task.observe(Waker::noop()) {
            Observation::Pending => rt.yield_now(),
            Observation::Layout(_) => {}
            Observation::Batch(b) => rows.extend(b.rows().unwrap().iter().cloned()),
            Observation::End => task.drained(),
            Observation::Done(Completion::Committed { position, .. }) => {
                return Ok((rows, position));
            }
            Observation::Done(Completion::Failed(e)) => return Err(e),
            Observation::Done(done) => panic!("a write commits: {done:?}"),
        }
    }
}

/// A resend of a request whose stored reply is damaged is told that the request committed, each
/// time, and `verify` names the row and no other.
#[test]
fn a_damaged_reply_is_named_by_verify_and_a_resend_told_that_it_committed() {
    let log = Log::new([MODULE]);
    process::once(1, |rt| {
        let db = open::opened(&rt, open::FILE, &log, &open::options(1));
        let owner = db.role_authority().session("owner").unwrap();
        let send = |n: u64| {
            let opts = TaskOptions {
                request: Some(RequestId::new([7; 16], n).unwrap()),
                ..TaskOptions::default()
            };
            let text = "transact\n  let t = insert w::ts { n: 1 }\n  return t.n";
            answered(&rt, &owner.submit_text(text, &[], opts).unwrap())
        };
        let (rows, _) = send(1).unwrap();
        assert_eq!(vec![Val::Int(1)], rows);
        let (_, position) = send(2).unwrap();
        assert_eq!(Vec::<String>::new(), query(&db, "verify"));
        let e = db.tested();
        let e = e.enter().unwrap();
        let codec = Codec::<RequestRow>::new(e.schema());
        store::run(&e, true, &mut |e, tx, _, changes| {
            for held in e.db.relation_rows(tx, codec.relation(), None).unwrap() {
                let mut row = codec.decode_val(e.schema(), &held).unwrap();
                if row.number == 2 {
                    changes.delete(codec.relation(), held);
                    row.reply.as_mut().unwrap().pop();
                    changes.insert(codec.relation(), row.value(&codec));
                }
            }
            Ok(())
        })
        .unwrap();
        for _ in 0..2 {
            let reason = RejectReason::RequestCommitted {
                position,
                unreturned: Unreturned::Damaged,
            };
            assert_eq!(Err(Error::rejected(reason)), send(2));
        }
        assert_eq!(rows, send(1).unwrap().0);
        let named = query(&db, "verify");
        let row = "catalog::requests client 07070707070707070707070707070707, number 2: its reply does not decode";
        assert_eq!(1, named.len(), "{named:?}");
        assert!(named[0].contains(row), "{named:?}");
    });
}

#[test]
fn a_reply_is_refused_where_the_call_takes_another_type_or_its_zone_rules_changed() {
    let retyped = Unreturned::Retyped;
    let long = || vec![Ty::Base(Base::I64)];
    let reply = typed(Type::I8, &[&[4]]);
    assert_eq!(
        Ok(vec![vec![Val::Int(4)]]),
        resent(reply.clone(), long(), false)
    );
    refused(retyped, reply.clone(), long(), true);
    refused(retyped, reply, Vec::new(), true);
    let mut zoned = Writer::new();
    zoned.i64(0);
    zoned.text("UTC").unwrap();
    zoned.i32(3600);
    refused(
        Unreturned::ZoneRulesChanged,
        typed(Type::ZonedDateTime, &[&zoned.into_bytes()]),
        vec![Ty::Base(Base::ZonedDateTime)],
        false,
    );
}

const MODULE: &str = "module w\nadd module w\nadd type T = { id: Key ts, n: I64 }\nadd relation ts : T key id generate sequence\n";

const HOUR: i64 = 3_600_000_000;

/// Insert `rows` into `catalog::requests` of `db`.
fn store_rows(db: &Database<SimRuntime>, rows: &[RequestRow]) {
    let e = db.tested();
    let e = e.enter().unwrap();
    let codec = Codec::<RequestRow>::new(e.schema());
    store::run(&e, true, &mut |_, _, _, changes| {
        for row in rows {
            changes.insert(codec.relation(), row.value(&codec));
        }
        Ok(())
    })
    .unwrap();
}

/// A call of a request that commits between another's read of the records and its admission is
/// found by that admission, which reads none.
#[test]
fn a_request_that_commits_as_another_call_of_it_is_judged_does_not_run_again() {
    process::once(1, move |rt| {
        let db = open::opened(&rt, open::FILE, &Log::new([MODULE]), &open::options(1));
        let owner = db.role_authority().session("owner").unwrap();
        let handle = owner.engine.upgrade().unwrap();
        let text = "insert w::ts { n: 1 }";
        let id = RequestId::new([7; 16], 1).unwrap();
        let come = |text: &str| {
            let origin = CallOrigin::AdHoc(text_hash(text));
            let args = |schema: &Schema| request_args(schema, &[]);
            owner
                .sent(&handle, Some(id), &origin, args)
                .unwrap()
                .unwrap()
        };
        let (same, other) = (come(text), come("insert w::ts { n: 2 }"));
        assert!(same.resent.is_none() && other.resent.is_none());
        let opts = TaskOptions {
            request: Some(id),
            ..TaskOptions::default()
        };
        let (_, committed) = answered(&rt, &owner.submit_text(text, &[], opts).unwrap()).unwrap();
        counted();
        let e = handle.call().unwrap();
        let Ok(Admission::Resent(Resent::Replays(row))) = e.admit_commit(same) else {
            panic!("the call is answered by the record of the one that committed");
        };
        assert_eq!(committed, row.position);
        let refused = e.admit_commit(other).map(drop);
        let reused = Error::rejected(RejectReason::RequestReused);
        assert_eq!(Err(reused), refused);
        assert_eq!(0, reads());
        assert!(e.activity.requests.known.lock(&rt).is_empty());
    });
}

/// Returns the records of `client` in `db`.
fn stored_rows(db: &Database<SimRuntime>, client: [u8; 16]) -> Vec<RequestRow> {
    let mut rows = Vec::new();
    let e = db.tested();
    let e = e.enter().unwrap();
    e.each_request(client, i64::MIN..=i64::MAX, &mut |row, _| {
        rows.push(row);
        ControlFlow::Continue(())
    })
    .unwrap();
    rows
}

/// Count the page reads of this thread from now on.
fn counted() {
    armed::reached();
    faults::struck(Step::EndChange);
}

/// Returns how many pages this thread read since [`counted`].
fn reads() -> usize {
    armed::reads_after(Step::EndChange).len()
}

/// Purge the expired records of `db`, a whole pass.
fn purge(rt: &SimRuntime, db: &Database<SimRuntime>, purge: &mut Purge<SimRuntime>) {
    let engine = db.role_authority().session("owner").unwrap().engine;
    let engine = engine.upgrade().unwrap().own();
    while let Next::At(at) = purge.run(rt, &engine, &|| false) {
        sleep_until(rt, at);
    }
}

fn sleep_until(rt: &SimRuntime, at: crate::runtime::Instant) {
    adtb_testkit::common::sleep(rt, at.saturating_since(rt.now()));
}

fn numbered(client: [u8; 16], number: u64) -> TaskOptions {
    TaskOptions {
        request: Some(RequestId::new(client, number).unwrap()),
        ..TaskOptions::default()
    }
}

/// A numbered call reads as many pages whatever replies are stored, its own client's and others',
/// above its number and below, kept and purged, but for the height of the trees.
#[test]
fn a_numbered_call_reads_no_more_pages_with_twice_the_replies_stored() {
    const N: u64 = 60;
    const LOW: u64 = 1000;
    let [kept, aged] = [1, 2].map(|c| [c; 16]);
    process::once(1, move |rt| {
        let options = OpenOptions {
            testing: Knobs::without_own_work(),
            ..open::options(1)
        };
        let db = open::opened(&rt, open::FILE, &Log::new([MODULE]), &options);
        query(&db, "set setting RequestWindow = { keep: 1h }");
        let owner = db.role_authority().session("owner").unwrap();
        let now = db.tested().enter().unwrap().clock();
        let mut purges = Purge::new();
        let mut read = Vec::new();
        let mut unpurged = 0;
        for from in [LOW, LOW + N] {
            for (client, committed) in [(kept, now), (aged, now - 2 * HOUR)] {
                let rows: Vec<RequestRow> = (from..from + N)
                    .map(|number| RequestRow {
                        client,
                        number,
                        committed,
                        ..row(vec![7; 1024])
                    })
                    .collect();
                store_rows(&db, &rows);
            }
            if from == LOW {
                counted();
                let late = owner.submit_text("insert w::ts { n: 1 }", &[], numbered(kept, 2));
                unpurged = reads();
                assert_eq!(Ok(()), answered(&rt, &late.unwrap()).map(drop));
            }
            purge(&rt, &db, &mut purges);
            let expired = stored_rows(&db, aged)
                .into_iter()
                .filter(|r| r.committed < now);
            assert_eq!(1, expired.count());
            let expired = || Err(Error::rejected(RejectReason::RequestExpired));
            let calls = [
                ("new", kept, from + 2 * N, Ok(())),
                (
                    "sent again",
                    kept,
                    LOW,
                    Err(Error::rejected(RejectReason::RequestReused)),
                ),
                ("late", kept, from / 2, Ok(())),
                (
                    "of a client with none",
                    [from.to_le_bytes()[0]; 16],
                    1,
                    Ok(()),
                ),
                ("below the mark", aged, 1, expired()),
                ("purged", aged, from, expired()),
                ("new above the mark", aged, from + 2 * N, Ok(())),
            ];
            let mut reads_of = BTreeMap::new();
            for (what, client, number, answer) in calls {
                counted();
                let text = "insert w::ts { n: 1 }";
                let task = owner.submit_text(text, &[], numbered(client, number));
                reads_of.insert(what, reads());
                let got = task.and_then(|t| answered(&rt, &t)).map(drop);
                assert_eq!(answer, got, "{what}, from {from}");
            }
            read.push(reads_of);
        }
        println!("{read:?}, late before the first purge {unpurged}");
        assert!(unpurged > 0, "a late call reads before the first purge");
        for (what, once) in &read[0] {
            let twice = read[1][what];
            assert!(*once > 0, "{what}: no page is read");
            assert!(twice <= once + once / 4, "{what}: {once}, then {twice}");
        }
    });
}

/// What was sent of a number.
#[derive(Clone, Debug, Default)]
struct Sends {
    texts: BTreeSet<String>,
    committed: Option<Position>,
}

/// What the search knows of the requests of one client, over the opens of its database.
#[derive(Debug, Default)]
struct Sessions {
    next: u64,
    sent: BTreeMap<u64, Sends>,
    /// The numbers passed over, for a late call.
    late: Vec<u64>,
    /// The window set last, and the shortest since the open.
    set: i64,
    window: i64,
    met: BTreeMap<&'static str, usize>,
    /// The numbers of the calls under way.
    flying: Vec<u64>,
}

impl Sessions {
    fn meet(&mut self, what: &'static str) {
        *self.met.entry(what).or_default() += 1;
    }

    /// Returns the number and the text of the next call.
    fn draw(&mut self, rng: &mut Rng) -> (u64, String) {
        let known: Vec<u64> = self.sent.keys().copied().collect();
        let (number, other) = match rng.below(10) {
            0..=3 if !known.is_empty() => (*rng.pick(&known), false),
            4 if !known.is_empty() => (*rng.pick(&known), true),
            5..=6 if !self.late.is_empty() => {
                let at = rng.below(self.late.len() as u64) as usize;
                (self.late.swap_remove(at), false)
            }
            _ => {
                for _ in 0..rng.below(3) {
                    self.late.push(self.next);
                    self.next += 1;
                }
                self.next += 1;
                (self.next - 1, false)
            }
        };
        let text = format!("insert w::ts {{ n: {} }}", number.cast_signed());
        let text = if other { format!(" {text}") } else { text };
        let sends = self.sent.entry(number).or_default();
        sends.texts.insert(text.clone());
        (number, text)
    }
}

const CLIENT: [u8; 16] = [7; 16];

/// Returns the highest number of the rows of `rows` without a reply.
fn mark(rows: &[RequestRow]) -> Option<u64> {
    let marks = rows.iter().filter(|r| r.reply.is_none());
    marks.map(|r| r.number).max()
}

/// Send one call in a session of its own and check its answer by what is stored before and after.
fn call(rt: &SimRuntime, db: &Database<SimRuntime>, known: &Mutex<Sessions>, rng: &mut Rng) {
    let owner = db.role_authority().session("owner").unwrap();
    let (number, text) = known.lock().unwrap().draw(rng);
    let beside = || {
        let s = known.lock().unwrap();
        s.flying.iter().filter(|n| **n == number).count()
    };
    let mut joins = beside() > 0;
    known.lock().unwrap().flying.push(number);
    let before = stored_rows(db, CLIENT);
    joins |= beside() > 1;
    let own = |rows: &[RequestRow]| rows.iter().find(|r| r.number == number).cloned();
    let answer = (owner.submit_text(&text, &[], numbered(CLIENT, number)))
        .and_then(|task| answered(rt, &task));
    let after = stored_rows(db, CLIENT);
    let e = db.tested();
    let (clock, durable) = (e.enter().unwrap().clock(), e.pager.durable());
    let mut s = known.lock().unwrap();
    let at = s.flying.iter().position(|n| *n == number).unwrap();
    s.flying.swap_remove(at);
    let of = format!("{number} `{text}`: {answer:?}, before {before:?}, after {after:?}");
    let below = |rows: &[RequestRow]| mark(rows).is_some_and(|m| number < m);
    match &answer {
        Ok((_, position)) => {
            assert!(position.stored().lsn < durable, "not durable: {of}");
            assert!(
                joins || own(&before).is_some() || !below(&before),
                "below the mark: {of}"
            );
            let sends = s.sent.get_mut(&number).unwrap();
            let first = *sends.committed.get_or_insert(*position);
            assert_eq!(first, *position, "{of}");
            let met = match own(&before) {
                Some(_) => "sent again",
                None if before.iter().any(|r| r.number > number) => "late",
                None => "new",
            };
            s.meet(met);
        }
        Err(e) if *e == Error::rejected(RejectReason::RequestExpired) => {
            let own = own(&before).or_else(|| own(&after));
            if let Some(own) = own.filter(|r| r.reply.is_some()) {
                assert!(own.committed < clock.saturating_sub(s.window), "kept: {of}");
                s.meet("its own past the window");
            } else {
                let raised = e_tells(db, number);
                assert!(raised || mark(&after).is_some_and(|m| number <= m), "{of}");
                let committed = s.sent[&number].committed.is_some();
                s.meet(if committed {
                    "purged"
                } else {
                    "below the mark"
                });
            }
        }
        Err(e) => {
            assert_eq!(Error::rejected(RejectReason::RequestReused), *e, "{of}");
            assert!(s.sent[&number].texts.len() > 1, "{of}");
            s.meet("reused");
        }
    }
    let split = after
        .iter()
        .any(|r| r.reply.is_some() && below_mark(&after, r.number));
    if split {
        s.meet("a reply below the mark");
    }
    if number > i64::MAX.unsigned_abs() {
        s.meet("past i64::MAX");
    }
}

fn below_mark(rows: &[RequestRow], number: u64) -> bool {
    mark(rows).is_some_and(|m| number < m)
}

fn e_tells(db: &Database<SimRuntime>, number: u64) -> bool {
    let e = db.tested();
    let id = RequestId::new(CLIENT, number).unwrap();
    e.activity.requests.marks.lock(&e.rt).tells(id)
}

/// Sessions of one client send new numbers, late ones and numbers sent before, at once, while the
/// expired are purged, the window changes and the clock steps between opens. No number runs twice,
/// each answer is one the four rules of transactions.md give and durable, and once every record has
/// expired a purge leaves one row.
#[test]
fn the_sessions_of_a_client_run_each_number_once_while_its_records_are_purged() {
    const SESSIONS: usize = 4;
    const CALLS: usize = 5;
    // The wall clock of each open, in hours from the first.
    const WALLS: [i64; 3] = [0, -3, 10_000];
    const CASES: [&str; 9] = [
        "new",
        "late",
        "sent again",
        "its own past the window",
        "purged",
        "below the mark",
        "a reply below the mark",
        "reused",
        "past i64::MAX",
    ];
    let mut met: BTreeMap<&'static str, usize> = BTreeMap::new();
    let kept = sweep(40..42);
    draw_until(kept.clone(), kept.end..kept.end + 40, &mut |seed| {
        let known = Arc::new(Mutex::new(Sessions {
            next: 1,
            set: 24 * HOUR,
            ..Sessions::default()
        }));
        let mut files = BTreeMap::new();
        for (open, wall) in (0_u64..).zip(WALLS) {
            let default = Config::default();
            let step = Duration::from_secs(wall.unsigned_abs() * 3600);
            let config = Config {
                switch_rate: 0.1,
                latency: (Duration::from_micros(1), Duration::from_millis(2)),
                wall_origin: if wall < 0 {
                    default.wall_origin - step
                } else {
                    default.wall_origin + step
                },
                ..default
            };
            let mut sim = Sim::with_files(seed * 10 + open, config, files);
            let known_in = known.clone();
            let last = open == WALLS.len() as u64 - 1;
            process::run(&mut sim, move |rt| {
                let options = OpenOptions {
                    testing: Knobs::without_own_work(),
                    ..open::options(2)
                };
                let db = open::opened(&rt, open::FILE, &Log::new([MODULE]), &options);
                let mut purges = Purge::new();
                if last {
                    ends(&rt, &db, &known_in.lock().unwrap(), &mut purges);
                    return;
                }
                let mut rng = Rng::new(seed * 10 + open);
                if open == 1 {
                    known_in.lock().unwrap().next = (1 << 63) - 2;
                }
                let set = |rng: &mut Rng| {
                    let (micros, keep) =
                        *rng.pick(&[(1_000, "1ms"), (20_000, "20ms"), (HOUR, "1h")]);
                    let mut s = known_in.lock().unwrap();
                    s.window = s.window.min(micros);
                    s.set = micros;
                    drop(s);
                    query(
                        &db,
                        &format!("set setting RequestWindow = {{ keep: {keep} }}"),
                    );
                };
                {
                    let mut s = known_in.lock().unwrap();
                    s.window = s.set;
                }
                set(&mut rng);
                let left = Arc::new(AtomicUsize::new(SESSIONS));
                for i in 0..SESSIONS {
                    let (rt_in, db, known, left) =
                        (rt.clone(), db.clone(), known_in.clone(), left.clone());
                    let mut rng = Rng::new(seed * 1000 + open * 10 + i as u64);
                    rt.spawn("session", move || {
                        for _ in 0..CALLS {
                            call(&rt_in, &db, &known, &mut rng);
                        }
                        left.fetch_sub(1, Ordering::SeqCst);
                    });
                }
                while left.load(Ordering::SeqCst) > 0 {
                    purge(&rt, &db, &mut purges);
                    if rng.below(2) == 0 {
                        set(&mut rng);
                    }
                    sleep_until(&rt, rt.now() + Duration::from_micros(rng.below(16_000)));
                }
                db.close().unwrap();
            });
            files = sim.files();
        }
        for (what, n) in &known.lock().unwrap().met {
            *met.entry(what).or_default() += n;
        }
        CASES.iter().any(|what| !met.contains_key(what))
    });
    println!("{met:?}");
    for what in CASES {
        assert_reached(what, met.get(what).copied().unwrap_or(0), 1);
    }
}

/// Check what is left once every record has expired.
fn ends(
    rt: &SimRuntime,
    db: &Database<SimRuntime>,
    known: &Sessions,
    purges: &mut Purge<SimRuntime>,
) {
    let committed = |(n, s): (&u64, &Sends)| s.committed.map(|_| *n);
    let ran: BTreeSet<u64> = known.sent.iter().filter_map(committed).collect();
    let rows = query(db, "from t in w::ts select t.n");
    let mut stored: Vec<u64> = (rows.iter())
        .map(|n| n.parse::<i64>().unwrap().cast_unsigned())
        .collect();
    stored.sort_unstable();
    assert_eq!(ran.iter().copied().collect::<Vec<_>>(), stored);
    purge(rt, db, purges);
    let left = stored_rows(db, CLIENT);
    assert_eq!(
        (1, ran.last().copied()),
        (left.len(), mark(&left)),
        "{left:?}"
    );
}

impl Sampled for RequestRow {
    fn samples(_: &Schema) -> Vec<Sample<RequestRow>> {
        let row = |number, reply| RequestRow {
            number,
            reply,
            ..row(Vec::new())
        };
        let stored = |number: i64, reply| {
            vec![
                ("client", Value::Bytes(vec![7; 16])),
                ("number", Value::I64(number)),
                ("call", Value::Bytes(vec![8; 32])),
                (
                    "position",
                    Value::Record(vec![Value::I64(2), Value::I64(4096), Value::I64(7)]),
                ),
                ("attempts", Value::I32(3)),
                ("committed", Value::Instant(1_000)),
                ("reply", reply),
            ]
        };
        let some = Value::Sum {
            ctor: ctor::SOME,
            fields: vec![Value::Bytes(vec![1, 2])],
        };
        let none = Value::Sum {
            ctor: ctor::NONE,
            fields: Vec::new(),
        };
        vec![
            (k::REQUEST, stored(5, some), row(5, Some(vec![1, 2]))),
            (k::REQUEST, stored(4, none), row(4, None)),
        ]
    }
}

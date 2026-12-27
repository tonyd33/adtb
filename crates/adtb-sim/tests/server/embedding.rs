//! The calls in process over the simulator: cancellation tokens and deadlines, closing a database
//! with registrations and clones still held, and results as Arrow record batches.

use adtb_simkit::api;
use adtb_simkit::open;
use adtb_store::storage::read_dump;
use adtb_testkit::common::sleep;
use adtb_testkit::process::{once, run};
use adtb_testkit::profile::every_case;

use std::sync::{Arc, Mutex};
use std::task::Waker;
use std::time::Duration;

use adtb::batch::{Datum, Type};
use adtb::key::{Scalar, Value as Stored};
use adtb::runtime::{Clock, HostSize, HostUnread, Instant, ThreadId, Threads};
use adtb::{
    CallOptions, Called, CancelToken, Completion, Database, Error, Field, InTxn, LoadOptions, Log,
    Observation, OpenError, OpenOptions, Position, Registration, RejectReason, Task, TaskOptions,
    TxnCallOptions, TxnOptions, Value,
};
use adtb_sim::{Config, Sim, SimRuntime};

use adtb_simkit::open::options;
use api::{in_txn, printed, result};

const SHOP: &str = r"module shop
add module shop
add type Customer = { id: Key customers, name: Text }
add relation customers : Customer key id generate sequence
add type Payment { id: Key payments, customer: Key customers }
  = Card { last4: Text }
  | Invoice { due: Text }
add relation payments : Payment key id generate sequence
";

const APP: &str = r"import shop
query customers () -> Set Customer = from c in customers select c
query payments () -> Set Payment = from p in payments select p
query cards () -> Set Payment.Card = from c in payments.Card select c
query names () -> Set Text = from c in customers select c.name
txn sign_up (n: Text) -> Key customers =
  transact
    let c = insert customers { name: n }
    return key c
";

const CUSTOMERS: u32 = 1;
const PAYMENTS: u32 = 2;
const CARDS: u32 = 3;
const NAMES: u32 = 4;
const SIGN_UP: u32 = 5;

const RACE_SEED: u64 = 0;
/// The turns between two cancellations of a race's sweep under the default profile.
const RACE_STRIDE: u64 = 25;
/// The turns within which a raced write commits.
const RACE_TURNS: u64 = 20_000;

fn log() -> Log {
    Log::new([SHOP])
}

fn with_app() -> OpenOptions {
    OpenOptions {
        registrations: vec![Registration::new("app", APP)],
        ..options(4)
    }
}

fn names(db: &Database<SimRuntime>) -> Vec<String> {
    let mut out = printed(result(db, "from c in customers select c.name"));
    out.sort();
    out
}

fn reason(e: &Error) -> &RejectReason {
    match e {
        Error::Rejected { reason } => reason,
        other => panic!("not a rejection: {other:?}"),
    }
}

/// Assert that `got` is the refusal of a call on a closed database.
fn closed<T: std::fmt::Debug>(got: Result<T, Error>) {
    let closed = Error::Rejected {
        reason: RejectReason::Closed,
    };
    adtb_testkit::refused_as(got, &closed, "the database is closed");
}

fn cancelled(tok: &CancelToken) -> CallOptions {
    CallOptions {
        cancel: Some(tok.clone()),
        ..CallOptions::default()
    }
}

/// Text and calls in process return what the wire's End carries: the attempts and commit
/// position of what wrote, and the position of the snapshot of what only read, which is the
/// latest commit before it.
#[test]
fn text_and_calls_return_the_attempts_and_positions_their_end_carries() {
    once(0, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        let opts = CallOptions::default();
        let wrote = db
            .query_text(r#"insert customers { name: "ann" }"#, &[], &opts)
            .expect("ann is inserted");
        let first = wrote.commit.expect("text that wrote returns its commit");
        assert_eq!((1, None), (wrote.attempts, wrote.snapshot));
        let read = db
            .query_text("from c in customers select c.name", &[], &opts)
            .expect("the names");
        assert_eq!(
            (1, None, Some(first)),
            (read.attempts, read.commit, read.snapshot)
        );
        let app = db.registered("app").expect("app binds");
        let Called::Committed(signed) = app
            .call(SIGN_UP, &[Value::text("bob")], &opts)
            .expect("bob signs up")
        else {
            panic!("a registered transaction returns its commit")
        };
        assert_ne!(first, signed.position);
        let Called::Rows(names) = app.call(NAMES, &[], &opts).expect("the names") else {
            panic!("a query returns what it read")
        };
        assert_eq!(signed.position, names.snapshot);
        let mut t = db.begin(&TxnOptions::default()).expect("a transaction");
        let InTxn::Rows(inside) = t
            .call(&app, NAMES, &[], &TxnCallOptions::default())
            .expect("the names")
        else {
            panic!("a query returns what it read")
        };
        assert_eq!(signed.position, inside.snapshot);
        t.rollback().expect("the transaction rolls back");
    });
}

/// The position a read stated and the names it read.
type Stated = (Position, Vec<String>);

/// Returns what `task`, which reads the names, states and reads.
fn task_stated(rt: &SimRuntime, task: &Task<SimRuntime>) -> Stated {
    task.supply(usize::MAX);
    let mut names = Vec::new();
    loop {
        match task.observe(Waker::noop()) {
            Observation::Pending => sleep(rt, Duration::from_micros(10)),
            Observation::Layout(_) => {}
            Observation::Batch(b) => {
                let rows = b.rows().expect("a task of values");
                names.extend(rows.iter().map(|v| format!("{v:?}")));
            }
            Observation::End => task.drained(),
            Observation::Done(
                Completion::Read { snapshot } | Completion::Provisional { snapshot, .. },
            ) => return (snapshot, names),
            other => panic!("a read ends with its snapshot, not {other:?}"),
        }
    }
}

/// Read the names of the just opened database, calling the function given between the snapshot
/// and the read when the reader can place it there.
type Reads = fn(&SimRuntime, &Database<SimRuntime>, &mut dyn FnMut()) -> Stated;

const EVERY_NAME: &str = "from c in customers select c.name";

/// The reads that state the position of their snapshot, each with whether it calls the function
/// it is given.
const READS: [(&str, bool, Reads); 6] = [
    ("a transaction's call", true, |_, db, between| {
        let app = db.registered("app").expect("app binds");
        let mut t = db.begin(&TxnOptions::default()).expect("a transaction");
        between();
        let read = t.call(&app, NAMES, &[], &TxnCallOptions::default());
        let InTxn::Rows(read) = read.expect("the names") else {
            panic!("a query returns what it read")
        };
        t.rollback().expect("it rolls back");
        (read.snapshot, printed(read.value))
    }),
    (
        "the commit of a read-only transaction",
        true,
        |_, db, between| {
            let mut t = db
                .begin(&TxnOptions {
                    read_only: true,
                    ..TxnOptions::default()
                })
                .expect("a transaction");
            between();
            let names = in_txn(&mut t, EVERY_NAME);
            (t.commit(None).expect("it commits"), names)
        },
    ),
    (
        "a transaction's call through a session",
        true,
        |rt, db, between| {
            let owner = db.role_authority().session("owner").expect("a session");
            let begin = owner.begin(&TxnOptions::default()).expect("it is admitted");
            let id = loop {
                match begin.observe(Waker::noop()) {
                    Observation::Pending => sleep(rt, Duration::from_micros(10)),
                    Observation::End => begin.drained(),
                    Observation::Done(Completion::Begun { txn }) => break txn,
                    other => panic!("a Begin names its transaction, not {other:?}"),
                }
            };
            between();
            let read = owner.submit_text_in(id, EVERY_NAME, &[], TaskOptions::default());
            task_stated(rt, &read.expect("it is admitted"))
        },
    ),
    ("text of its own", false, |_, db, _| {
        let read = db.query_text(EVERY_NAME, &[], &CallOptions::default());
        let mut read = read.expect("the names");
        let names = printed(read.items.remove(0));
        (read.snapshot.expect("it only read"), names)
    }),
    ("a call of its own through a session", false, |rt, db, _| {
        let owner = db.role_authority().session("owner").expect("a session");
        let read = owner.submit_text(EVERY_NAME, &[], TaskOptions::default());
        task_stated(rt, &read.expect("it is admitted"))
    }),
    ("a dump", false, |rt, db, _| {
        db.query_text("dump to \"d\"", &[], &CallOptions::default())
            .expect("it dumps");
        let (manifest, entries) = read_dump(rt, "d", None).expect("the dump reads");
        let at = Position {
            epoch: manifest.snapshot.epoch,
            lsn: manifest.snapshot.lsn.get(),
        };
        let rows = entries["data/shop::customers.Customer.txt"].clone();
        let rows = String::from_utf8(rows).expect("a text entry");
        (at, rows.lines().map(str::to_owned).collect())
    }),
];

/// Run `read` on a thread of its own and `commit` `after` it started, or inside it when `inside`.
/// Returns what the read stated, the position committed and whether the commit returned while the
/// read ran.
fn read_across(
    rt: &SimRuntime,
    db: &Database<SimRuntime>,
    (inside, read): (bool, Reads),
    after: Duration,
    commit: fn(&Database<SimRuntime>) -> Position,
) -> (Stated, Position, bool) {
    if inside {
        let mut at = None;
        let stated = read(rt, db, &mut || at = Some(commit(db)));
        return (stated, at.expect("the read runs the commit"), true);
    }
    let ended = Arc::new(Mutex::new(None));
    let (rt2, db2, to) = (rt.clone(), db.clone(), ended.clone());
    let reader = rt.spawn("reader", move || {
        let stated = read(&rt2, &db2, &mut || {});
        *to.lock().unwrap() = Some(stated);
    });
    sleep(rt, after);
    let committed = commit(db);
    let during = ended.lock().unwrap().is_none();
    rt.join(reader);
    let stated = ended.lock().unwrap().take().expect("the read ended");
    (stated, committed, during)
}

/// The times after its start at which a commit runs beside a read, as steps of [`STEP`].
const STEPS: u32 = 4;
const STEP: Duration = Duration::from_micros(50);

/// A read whose snapshot was taken after an open and before any commit states a position at or
/// after every commit the snapshot holds and before the one it does not.
#[test]
fn a_read_beside_the_first_commit_since_the_open_states_a_position_it_reads_up_to() {
    let commit = |db: &Database<SimRuntime>| {
        let wrote = db.query_text(
            r#"insert customers { name: "bob" }"#,
            &[],
            &CallOptions::default(),
        );
        wrote.expect("bob is inserted").commit.expect("it wrote")
    };
    let mut sim = Sim::new(0, Config::default());
    let before = run(&mut sim, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        let many = format!(
            "insert customers from (from a in {d}, b in {d}, c in {d} \
             select {{ name: \"{wide}\" ++ print(a * 100 + b * 10 + c) }})",
            wide = "n".repeat(1000),
            d = "[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]"
        );
        let wrote = db.query_text(&many, &[], &CallOptions::default());
        let at = wrote.expect("the rows").commit.expect("it wrote");
        db.close().expect("it closes");
        at
    });
    let mut wrong = Vec::new();
    for (what, inside, read) in READS {
        let mut unread = 0;
        for i in 0..if inside { 1 } else { STEPS } {
            let mut sim = Sim::with_files(1, Config::default(), sim.files());
            run(&mut sim, |rt| {
                let db = open::opened(&rt, open::FILE, &log(), &with_app());
                let ((stated, names), committed, during) =
                    read_across(&rt, &db, (inside, read), STEP * i, commit);
                let holds = names.iter().any(|n| n.contains("bob"));
                unread += usize::from(during && !holds);
                if stated < before || holds != (committed <= stated) {
                    wrong.push((what, i, stated, committed, holds));
                }
                db.close().expect("it closes");
            });
        }
        adtb_testkit::profile::assert_reached(
            &format!("{what}: a commit while it ran that it did not read"),
            unread,
            1,
        );
    }
    assert!(wrong.is_empty(), "after {before:?}: {wrong:?}");
}

#[test]
fn a_token_once_cancelled_stays_cancelled_and_clones_share_it() {
    let tok = CancelToken::new();
    let other = tok.clone();
    assert!(!other.is_cancelled());
    tok.cancel();
    assert!(other.is_cancelled());
    assert!(other.is_cancelled(), "a cancelled token stays cancelled");
    assert!(!CancelToken::new().is_cancelled());
}

#[test]
fn a_call_started_with_a_cancelled_token_returns_cancelled_without_running() {
    once(0, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        let tok = CancelToken::new();
        tok.cancel();
        let got = db.query_text(r#"insert customers { name: "ann" }"#, &[], &cancelled(&tok));
        assert_eq!(
            Some(&RejectReason::Cancelled),
            got.as_ref().err().map(reason)
        );
        let app = db.registered("app").expect("app binds");
        let got = app.call(SIGN_UP, &[Value::text("bob")], &cancelled(&tok));
        assert_eq!(
            Some(&RejectReason::Cancelled),
            got.as_ref().err().map(reason)
        );
        assert!(names(&db).is_empty(), "a cancelled call has no effect");
    });
}

#[test]
fn a_cancelled_call_in_a_transaction_has_no_effect_and_leaves_it_open() {
    once(1, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        let tok = CancelToken::new();
        tok.cancel();
        let mut t = db.begin(&TxnOptions::default()).expect("begin");
        t.query_text(
            r#"insert customers { name: "ann" }"#,
            &[],
            &TxnCallOptions::default(),
        )
        .expect("an insert");
        let opts = TxnCallOptions {
            cancel: Some(tok),
            ..TxnCallOptions::default()
        };
        let got = t.query_text(r#"insert customers { name: "bob" }"#, &[], &opts);
        assert_eq!(
            Some(&RejectReason::Cancelled),
            got.as_ref().err().map(reason)
        );
        assert_eq!(
            vec![r#""ann""#],
            in_txn(&mut t, "from c in customers select c.name"),
            "the transaction stays open without the cancelled call's effects"
        );
        t.commit(None).expect("the transaction commits");
        assert_eq!(vec![r#""ann""#], names(&db));
    });
}

#[test]
fn a_call_whose_deadline_has_passed_returns_deadline_exceeded_without_running() {
    once(2, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        let opts = CallOptions {
            deadline: Some(rt.wall()),
            ..CallOptions::default()
        };
        let got = db.query_text(r#"insert customers { name: "ann" }"#, &[], &opts);
        assert_eq!(
            Some(&RejectReason::DeadlineExceeded),
            got.as_ref().err().map(reason)
        );
        assert!(names(&db).is_empty());
    });
}

#[test]
fn a_call_with_a_deadline_to_come_runs() {
    once(3, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        let opts = CallOptions {
            deadline: Some(rt.wall() + Duration::from_secs(60)),
            limit: Some(Duration::from_secs(60)),
            ..CallOptions::default()
        };
        db.query_text(r#"insert customers { name: "ann" }"#, &[], &opts)
            .expect("the call runs before its deadline");
        assert_eq!(vec![r#""ann""#], names(&db));
    });
}

#[test]
fn a_transaction_whose_deadline_has_passed_refuses_its_calls() {
    once(4, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        let opts = TxnOptions {
            deadline: Some(rt.wall() + Duration::from_secs(1)),
            ..TxnOptions::default()
        };
        let mut t = db.begin(&opts).expect("begin before the deadline");
        in_txn(&mut t, "from c in customers select c.name");
        sleep(&rt, Duration::from_secs(2));
        let got = t.query_text(
            r#"insert customers { name: "ann" }"#,
            &[],
            &TxnCallOptions::default(),
        );
        assert_eq!(
            Some(&RejectReason::DeadlineExceeded),
            got.as_ref().err().map(reason)
        );
    });
}

/// Run `write` with a token another thread cancels after `turns` turns of the scheduler, and
/// check that the write either commits, its row present then and after a reopen, or fails with
/// `Cancelled` and has no effect. Returns whether it committed.
fn racing(
    turns: u64,
    write: &impl Fn(&Database<SimRuntime>, &CallOptions) -> Result<(), Error>,
) -> bool {
    let mut sim = Sim::new(RACE_SEED, Config::default());
    let returned = run(&mut sim, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        let tok = CancelToken::new();
        let canceller = {
            let (rt2, tok) = (rt.clone(), tok.clone());
            rt.spawn("canceller", move || {
                for _ in 0..turns {
                    rt2.yield_now();
                }
                tok.cancel();
            })
        };
        let got = write(&db, &cancelled(&tok));
        rt.join(canceller);
        let present = names(&db) == vec![r#""ann""#];
        match &got {
            Ok(()) => assert!(present, "turn {turns}: a write that returned committed"),
            Err(e) => {
                assert_eq!(&RejectReason::Cancelled, reason(e), "turn {turns}");
                assert!(!present, "turn {turns}: a cancelled write has no effect");
            }
        }
        db.close().expect("close");
        got.is_ok()
    });
    let present = run(&mut sim, |rt| {
        names(&open::opened(&rt, open::FILE, &log(), &with_app())) == vec![r#""ann""#]
    });
    assert_eq!(returned, present, "turn {turns}: the reopened file agrees");
    returned
}

/// Race `write` against a cancellation after 0 turns, then after each `RACE_STRIDE` more, every
/// turn under the deep profile, until the write commits. Check that the cancellation before its
/// first turn cancels it.
fn swept(write: impl Fn(&Database<SimRuntime>, &CallOptions) -> Result<(), Error>) {
    let stride = if every_case() { 1 } else { RACE_STRIDE };
    let mut turns = 0;
    while !racing(turns, &write) {
        turns += stride;
        assert!(
            turns <= RACE_TURNS,
            "the write did not commit within {RACE_TURNS} turns"
        );
    }
    assert_ne!(
        0, turns,
        "a write cancelled before its first turn committed"
    );
}

#[test]
fn a_cancellation_racing_a_commit_either_commits_or_has_no_effect() {
    swept(|db, opts| {
        db.query_text(r#"insert customers { name: "ann" }"#, &[], opts)
            .map(drop)
    });
}

#[test]
fn a_cancellation_racing_a_registered_transaction_either_commits_or_has_no_effect() {
    swept(|db, opts| {
        let app = db.registered("app").expect("app binds");
        app.call(SIGN_UP, &[Value::text("ann")], opts).map(drop)
    });
}

#[test]
fn a_registration_held_past_close_refuses_its_calls_and_keeps_nothing_open() {
    let mut sim = Sim::new(5, Config::default());
    run(&mut sim, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        let app = db.registered("app").expect("app binds");
        db.close().expect("close");
        let got = app.call(NAMES, &[], &CallOptions::default());
        closed(got);
        assert_eq!("app", app.name());
        assert_eq!(Some(NAMES), app.ordinal("names"));
        let again = open::opened(&rt, open::FILE, &log(), &with_app());
        again
            .query_text(
                r#"insert customers { name: "ann" }"#,
                &[],
                &CallOptions::default(),
            )
            .expect("the reopened database writes");
        drop(app);
        again.close().expect("close");
    });
}

#[test]
fn closing_one_handle_closes_the_database_for_its_clones() {
    once(6, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        let other = db.clone();
        db.close().expect("close");
        let got = other.query_text("from c in customers select c", &[], &CallOptions::default());
        closed(got);
        let got = other.begin(&TxnOptions::default()).map(drop);
        closed(got);
        let got = other.registered("app");
        closed(got);
        let got = other.load(&LoadOptions::default()).map(drop);
        closed(got);
        other
            .close()
            .expect("closing a closed database again succeeds");
    });
}

#[test]
fn a_transaction_open_at_close_ends_uncommitted() {
    let mut sim = Sim::new(7, Config::default());
    run(&mut sim, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        let other = db.clone();
        let mut t = other.begin(&TxnOptions::default()).expect("begin");
        t.query_text(
            r#"insert customers { name: "ann" }"#,
            &[],
            &TxnCallOptions::default(),
        )
        .expect("an insert");
        db.close().expect("close");
        let got = t.commit(None);
        closed(got);
    });
    let after = run(&mut sim, |rt| {
        names(&open::opened(&rt, open::FILE, &log(), &with_app()))
    });
    assert!(
        after.is_empty(),
        "nothing of the open transaction committed"
    );
}

#[test]
fn a_dropped_transaction_of_a_closed_database_rolls_back_quietly() {
    once(8, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        let other = db.clone();
        let mut t = other.begin(&TxnOptions::default()).expect("begin");
        t.query_text(
            r#"insert customers { name: "ann" }"#,
            &[],
            &TxnCallOptions::default(),
        )
        .expect("the insert");
        db.close().expect("close");
        drop(t);
        let again = open::opened(&rt, open::FILE, &log(), &with_app());
        assert_eq!(Vec::<String>::new(), names(&again));
        again.close().expect("close");
    });
}

/// Returns the batches of call `ordinal` of `app` as Arrow, with their schema's fields.
fn arrow(db: &Database<SimRuntime>, ordinal: u32) -> (Vec<Field>, Vec<Vec<Datum>>) {
    let app = db.registered("app").expect("app binds");
    let stream = app
        .call_arrow(ordinal, &[], &CallOptions::default())
        .unwrap_or_else(|e| panic!("call {ordinal} as Arrow: {e:?}"));
    let fields = stream.schema().fields.clone();
    let mut rows = Vec::new();
    for b in stream {
        let b = b.expect("a batch");
        assert_eq!(
            b.schema().fields,
            fields,
            "every batch has the stream's schema"
        );
        for r in 0..b.num_rows() {
            rows.push(b.batch().datums(r));
        }
    }
    rows.sort_by_key(|r| format!("{r:?}"));
    (fields, rows)
}

fn seed_shop(db: &Database<SimRuntime>) {
    db.query_text(
        r#"transact
  let c = insert customers { name: "ann" }
  insert payments.Card { customer: key c, last4: "4242" }
  insert payments.Invoice { customer: key c, due: "may" }"#,
        &[],
        &CallOptions::default(),
    )
    .expect("the shop seeds");
}

fn text(t: &str) -> Datum {
    Datum::Scalar(Stored::Text(t.into()))
}

#[test]
fn a_record_result_is_one_column_per_field_in_declared_order() {
    once(9, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        seed_shop(&db);
        let (fields, rows) = arrow(&db, CUSTOMERS);
        let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(vec!["id", "name"], names);
        assert_eq!(
            Type::Scalar(Scalar::I64),
            fields[0].ty,
            "a sequence key is an I64"
        );
        assert_eq!(Type::Scalar(Scalar::Text), fields[1].ty);
        assert_eq!(1, rows.len());
        assert_eq!(text("ann"), rows[0][1]);
    });
}

#[test]
fn a_sum_result_is_one_union_column_whose_children_carry_constructor_ids() {
    once(10, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        seed_shop(&db);
        let (fields, rows) = arrow(&db, PAYMENTS);
        assert_eq!(1, fields.len());
        assert_eq!("row", fields[0].name);
        let Type::Sum(ctors) = &fields[0].ty else {
            panic!("a sum result is a union column: {:?}", fields[0].ty);
        };
        assert_eq!(
            2,
            ctors.len(),
            "one child per constructor, Card then Invoice"
        );
        assert_ne!(
            ctors[0].id, ctors[1].id,
            "each child carries its own constructor id"
        );
        let got: Vec<(u32, Datum)> = rows
            .iter()
            .map(|r| match &r[0] {
                Datum::Sum { ctor, fields } => (*ctor, fields[2].clone()),
                other => panic!("a row of a union column is a sum: {other:?}"),
            })
            .collect();
        assert_eq!(vec![(0, text("4242")), (1, text("may"))], got);
    });
}

#[test]
fn a_result_of_one_constructor_is_the_columns_of_its_fields() {
    once(11, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        seed_shop(&db);
        let (fields, rows) = arrow(&db, CARDS);
        let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(vec!["id", "customer", "last4"], names);
        assert_eq!(
            vec![text("4242")],
            rows.iter().map(|r| r[2].clone()).collect::<Vec<_>>()
        );
    });
}

#[test]
fn a_result_of_base_values_is_one_column_named_value() {
    once(12, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        seed_shop(&db);
        let (fields, rows) = arrow(&db, NAMES);
        assert_eq!(
            vec![Field {
                name: "value".into(),
                ty: Type::Scalar(Scalar::Text)
            }],
            fields
        );
        assert_eq!(vec![vec![text("ann")]], rows);
    });
}

#[test]
fn a_registered_transaction_as_arrow_returns_its_result() {
    once(13, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        let app = db.registered("app").expect("app binds");
        let stream = app
            .call_arrow(SIGN_UP, &[Value::text("ann")], &CallOptions::default())
            .expect("the transaction commits");
        assert_eq!("value", stream.schema().fields[0].name);
        let rows: usize = stream.map(|b| b.expect("a batch").num_rows()).sum();
        assert_eq!(1, rows);
        assert_eq!(vec![r#""ann""#], names(&db));
        let app = db.registered("app").expect("app binds");
        assert!(matches!(
            app.call(NAMES, &[], &CallOptions::default()),
            Ok(Called::Rows(_))
        ));
    });
}

#[test]
fn a_large_result_streams_in_several_batches_of_one_schema() {
    once(14, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        db.query_text(
            "insert customers from (from a in [0, 1, 2], b in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9], \
             c in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9], d in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9] \
             select { name: print(a * 1000 + b * 100 + c * 10 + d) })",
            &[],
            &CallOptions::default(),
        )
        .expect("the customers insert");
        let app = db.registered("app").expect("app binds");
        let stream = app
            .call_arrow(NAMES, &[], &CallOptions::default())
            .expect("the names");
        let sizes: Vec<usize> = stream.map(|b| b.expect("a batch").num_rows()).collect();
        assert!(sizes.len() > 1, "{sizes:?}");
        assert_eq!(3000, sizes.iter().sum::<usize>());
    });
}

#[test]
fn the_open_time_settings_show_read_only_in_sys_process_options() {
    once(15, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        let mut got = printed(result(
            &db,
            r#"from o in sys::process_options select o.name ++ "=" ++ o.value ++ (if o.derived then " derived" else "")"#,
        ));
        got.sort();
        assert!(got.contains(&r#""workers=4""#.to_owned()), "{got:?}");
        assert!(
            got.iter()
                .any(|o| o.starts_with(r#""query_memory_bytes="#) && o.ends_with(r#" derived""#)),
            "a setting the program gave none of is derived: {got:?}"
        );
        let refused = db.query_text(
            r#"insert sys::process_options { id: sys::process_options.key(99), name: "x", value: "y", derived: false }"#,
            &[],
            &CallOptions::default(),
        );
        let detail = "programs cannot write system relation `sys::process_options`";
        adtb_testkit::refused_as(
            refused,
            &Error::Rejected {
                reason: RejectReason::Denied {
                    detail: detail.to_owned(),
                },
            },
            &format!("denied: {detail}"),
        );
    });
}

/// Returns the pool, the query memory and the workers `sys::process_options` of `db` shows, each
/// with whether it is derived.
fn sizes(db: &Database<SimRuntime>) -> Vec<String> {
    let mut got = printed(result(
        db,
        r#"from o in sys::process_options where o.name == "pool_bytes" or o.name == "workers"
             or o.name == "query_memory_bytes" or o.name == "per_query_memory_bytes"
           select o.name ++ "=" ++ o.value ++ (if o.derived then " derived" else "")"#,
    ));
    got.sort();
    got
}

#[test]
fn the_pool_the_query_memory_and_the_workers_derive_from_the_host_unless_given() {
    once(18, |rt| {
        rt.set_host(Ok(HostSize::new(64 << 20, 6)));
        let derived = OpenOptions {
            pool_bytes: None,
            workers: None,
            ..with_app()
        };
        let db = open::opened(&rt, open::FILE, &log(), &derived);
        let (quarter, sixteenth) = (16 << 20, 4 << 20);
        assert_eq!(
            sizes(&db),
            [
                format!(r#""per_query_memory_bytes={sixteenth} derived""#),
                format!(r#""pool_bytes={quarter} derived""#),
                format!(r#""query_memory_bytes={quarter} derived""#),
                r#""workers=6 derived""#.to_owned()
            ]
        );
        db.close().expect("the database closes");
        let given = OpenOptions {
            pool_bytes: Some(12 << 20),
            query_memory: adtb::QueryMemory::default().with_budget(Some(20 << 20)),
            workers: Some(3),
            ..with_app()
        };
        rt.set_host(Err(HostUnread::new("memory size", "unanswered")));
        let db = open::opened(&rt, open::FILE, &log(), &given);
        let (twelve, twenty, five) = (12 << 20, 20 << 20, 5 << 20);
        assert_eq!(
            sizes(&db),
            [
                format!(r#""per_query_memory_bytes={five} derived""#),
                format!(r#""pool_bytes={twelve}""#),
                format!(r#""query_memory_bytes={twenty}""#),
                r#""workers=3""#.to_owned()
            ]
        );
        db.close().expect("the database closes");
        let Err(OpenError::Io(e)) = open::open(&rt, open::FILE, &log(), &derived) else {
            panic!("an open that derives a size from a host it cannot read is refused");
        };
        assert_eq!(
            e.to_string(),
            "the host's memory size could not be read: unanswered"
        );
    });
}

fn expired_at_five_seconds() -> Error {
    Error::Rejected {
        reason: RejectReason::TransactionExpired {
            limit: Duration::from_secs(5),
            idle: false,
        },
    }
}

const EXPIRED: &str = "the transaction ran for over 5s";

#[test]
fn a_transact_block_open_past_the_transaction_limit_fails_once_and_writes_nothing() {
    once(16, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        let mut runs = 0;
        let got = db.transact(&TxnOptions::default(), 3, |t| {
            runs += 1;
            t.query_text(
                r#"insert customers { name: "ann" }"#,
                &[],
                &TxnCallOptions::default(),
            )?;
            sleep(&rt, Duration::from_secs(5));
            t.query_text(
                r#"insert customers { name: "bo" }"#,
                &[],
                &TxnCallOptions::default(),
            )
        });
        adtb_testkit::refused_as(got.map(drop), &expired_at_five_seconds(), EXPIRED);
        assert_eq!(1, runs, "the engine does not rerun an expired block");
        assert!(names(&db).is_empty());
    });
}

#[test]
fn a_call_waiting_past_the_transaction_limit_fails_and_ends_its_transaction() {
    once(17, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &with_app());
        db.query_text(
            r#"insert customers { name: "ann" }"#,
            &[],
            &CallOptions::default(),
        )
        .expect("the insert");
        let rename = r#"update c in customers set { c with name: "bo" }"#;
        let set = |text: &str| {
            db.query_text(text, &[], &CallOptions::default())
                .unwrap_or_else(|e| panic!("`{text}` fails: {e:?}"));
        };
        set("set setting TransactionLimit = { limit: None }");
        let mut holder = db.begin(&TxnOptions::default()).expect("begin");
        set("set setting TransactionLimit = { limit: Some { value: 5s } }");
        holder
            .query_text(rename, &[], &TxnCallOptions::default())
            .expect("the holder's write");
        let outcome = Arc::new(Mutex::new(None));
        let waiter = {
            let (db, outcome) = (db.clone(), outcome.clone());
            rt.spawn("waiter", move || {
                let mut t = db.begin(&TxnOptions::default()).expect("begin");
                let waited = t.query_text(rename, &[], &TxnCallOptions::default());
                *outcome.lock().unwrap() = Some((waited.map(drop), t.commit(None).map(drop)));
            })
        };
        rt.join(waiter);
        let (waited, committed) = outcome.lock().unwrap().take().expect("the waiter ran");
        adtb_testkit::refused_as(waited, &expired_at_five_seconds(), EXPIRED);
        adtb_testkit::refused_as(committed, &expired_at_five_seconds(), EXPIRED);
        holder.rollback().expect("the holder's rollback");
        assert_eq!(vec![r#""ann""#], names(&db));
    });
}

/// How long after a transaction's limit the engine has ended it.
const ADMITTED: Duration = Duration::from_millis(10);

/// Run `text` outside a transaction, failing the race of `seed` when it fails.
fn ran(db: &Database<SimRuntime>, seed: u64, text: &str) {
    db.query_text(text, &[], &CallOptions::default())
        .unwrap_or_else(|e| panic!("seed {seed}: `{text}` fails: {e:?}"));
}

/// Race a waiter starting at `starts` on a row a holder has written against the holder passing
/// its idle limit after a second call when `idle`, else its transaction limit, with no call of
/// it running.
fn limit_race(rt: &SimRuntime, seed: u64, idle: bool, starts: Duration) {
    let db = open::opened(rt, open::FILE, &log(), &with_app());
    let (limit, text) = if idle {
        (2, "the transaction was idle for over 2s")
    } else {
        (3, "the transaction ran for over 3s")
    };
    let limit = Duration::from_secs(limit);
    if idle {
        ran(&db, seed, "set setting TransactionLimit = { limit: None }");
        ran(
            &db,
            seed,
            "set setting IdleLimit = { limit: Some { value: 2s } }",
        );
    } else {
        ran(
            &db,
            seed,
            "set setting TransactionLimit = { limit: Some { value: 3s } }",
        );
    }
    ran(&db, seed, r#"insert customers { name: "ann" }"#);
    let mut holder = db.begin(&TxnOptions::default()).expect("begin");
    let began = rt.now();
    api::in_txn_results(
        &mut holder,
        r#"update c in customers set { c with name: "bo" }"#,
    );
    let holding = db.testing().transactions().running();
    ran(&db, seed, "set setting TransactionLimit = { limit: None }");
    let outcome = Arc::new(Mutex::new(None));
    let waiter = {
        let (db, rt, outcome) = (db.clone(), rt.clone(), outcome.clone());
        rt.clone().spawn("waiter", move || {
            sleep(&rt, starts);
            let mut t = db.begin(&TxnOptions::default()).expect("begin");
            let bounded = TxnCallOptions {
                limit: Some(Duration::from_secs(30)),
                ..TxnCallOptions::default()
            };
            let rename = r#"update c in customers set { c with name: "cy" }"#;
            let waited = t.query_text(rename, &[], &bounded).map(drop);
            let at = rt.now();
            *outcome.lock().unwrap() = Some((waited, at, t.commit(None).map(drop)));
        })
    };
    let ends = if idle {
        sleep(rt, Duration::from_secs(1));
        in_txn(&mut holder, "from c in customers select c.name");
        rt.now() + limit
    } else {
        began + limit
    };
    rt.join(waiter);
    let (waited, at, committed) = outcome.lock().unwrap().take().expect("the waiter ran");
    let case = format!("seed {seed}, idle {idle}");
    assert_eq!(
        (Ok(()), Ok(())),
        (waited, committed),
        "{case}: the waiter's write and commit"
    );
    assert!(
        at >= ends && at <= ends + ADMITTED,
        "{case}: the waiter is admitted within {ADMITTED:?} of the holder's limit, {ends:?}, at \
         {at:?}"
    );
    assert!(
        db.testing().transactions().running().is_disjoint(&holding),
        "{case}: the holder's id ended untouched: {holding:?}"
    );
    assert_eq!(vec![r#""cy""#], names(&db), "{case}");
    let expired = Error::Rejected {
        reason: RejectReason::TransactionExpired { limit, idle },
    };
    let read = holder.query_text(
        "from c in customers select c",
        &[],
        &TxnCallOptions::default(),
    );
    adtb_testkit::refused_as(read.map(drop), &expired, text);
    adtb_testkit::refused_as(holder.commit(None).map(drop), &expired, text);
}

/// The interleavings of a waiter on a row a holder has written against the holder passing a
/// limit with no call of it running, drawn over each limit, the instant the waiter starts and
/// the simulation's schedule: the engine ends the holder within [`ADMITTED`] of its limit, the
/// waiter is admitted then and commits, and the holder's next call fails with the limit it
/// passed.
#[test]
fn a_waiter_on_a_transaction_past_its_limit_is_admitted_at_the_limit() {
    let mut admitted = [0, 0];
    for seed in adtb_testkit::profile::sweep(0..8) {
        let starts = Duration::from_millis(100 + seed * 397 % 1800);
        for idle in [false, true] {
            once(seed, |rt| limit_race(&rt, seed, idle, starts));
            admitted[usize::from(idle)] += 1;
        }
    }
    let reached = adtb_testkit::profile::assert_reached;
    reached("a waiter admitted at a transaction limit", admitted[0], 1);
    reached("a waiter admitted at an idle limit", admitted[1], 1);
}

/// What a holder does to its transaction as it reaches its limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum AtLimit {
    Call,
    /// A write of a read-only transaction, refused before it runs.
    Refused,
    Commit,
    Rollback,
}

/// Race `act` by a holder of a write a millisecond from its transaction limit, before it when
/// `early`, against the engine ending it at the limit, the write naming the row `h{n}`. Returns
/// whether the act succeeded.
fn act_at_limit(
    rt: &SimRuntime,
    db: &Database<SimRuntime>,
    act: AtLimit,
    early: bool,
    n: u32,
) -> bool {
    let offset = Duration::from_millis(1);
    let limit = Duration::from_secs(3);
    let case = format!("{act:?}, early {early}");
    let before = names(db);
    let read_only = act == AtLimit::Refused;
    let mut holder = db
        .begin(&TxnOptions {
            read_only,
            ..TxnOptions::default()
        })
        .expect("begin");
    let began = rt.now();
    let renamed = format!(r#"update c in customers set {{ c with name: "h{n}" }}"#);
    let read = "from c in customers select c.name";
    if read_only {
        in_txn(&mut holder, read);
    } else {
        api::in_txn_results(&mut holder, &renamed);
    }
    let holding = db.testing().transactions().running();
    let at = if early {
        began + (limit - offset)
    } else {
        began + limit + offset
    };
    sleep(rt, at.saturating_since(rt.now()));
    let expired = Error::Rejected {
        reason: RejectReason::TransactionExpired { limit, idle: false },
    };
    let text = "the transaction ran for over 3s";
    let done = match act {
        AtLimit::Refused => holder
            .query_text(&renamed, &[], &TxnCallOptions::default())
            .map(drop),
        AtLimit::Call => holder
            .query_text(read, &[], &TxnCallOptions::default())
            .map(drop),
        AtLimit::Commit => holder.commit(None).map(drop),
        AtLimit::Rollback => holder.rollback(),
    };
    let ok = done.is_ok();
    if act == AtLimit::Rollback {
        done.unwrap_or_else(|e| panic!("{case}: the rollback fails: {e:?}"));
    } else if act == AtLimit::Refused && early {
        let refused = Error::Rejected {
            reason: RejectReason::Invalid {
                detail: "a read-only transaction does not write".into(),
            },
        };
        adtb_testkit::refused_as(done, &refused, "a read-only transaction does not write");
    } else if !ok || !early {
        adtb_testkit::refused_as(done, &expired, text);
    }
    sleep(rt, ADMITTED);
    assert!(
        db.testing().transactions().running().is_disjoint(&holding),
        "{case}: the holder's id ended within the margin of its limit: {holding:?}"
    );
    let committed = act == AtLimit::Commit && ok;
    let want = if committed {
        vec![format!(r#""h{n}""#)]
    } else {
        before
    };
    assert_eq!(want, names(db), "{case}: the rows after the act");
    ok
}

/// The interleavings of a holder's call, call refused before it runs, commit and rollback
/// against the engine ending the holder at its transaction limit, each a millisecond before or
/// after the limit over the simulation's schedule: a call or commit after the limit fails with
/// the limit, a call or commit before it succeeds or fails with the limit, a refused call before
/// it fails with its refusal, a rollback succeeds, a commit commits only when it succeeds, and the
/// holder ends within [`ADMITTED`] of the limit whatever won.
#[test]
fn a_call_commit_or_rollback_racing_its_transaction_limit_ends_the_transaction_at_the_limit() {
    let mut won = std::collections::BTreeMap::new();
    for seed in adtb_testkit::profile::sweep(0..8) {
        once(seed, |rt| {
            let db = open::opened(&rt, open::FILE, &log(), &with_app());
            ran(&db, seed, r#"insert customers { name: "ann" }"#);
            ran(
                &db,
                seed,
                "set setting TransactionLimit = { limit: Some { value: 3s } }",
            );
            let mut n = 0;
            for act in [
                AtLimit::Call,
                AtLimit::Refused,
                AtLimit::Commit,
                AtLimit::Rollback,
            ] {
                for early in [true, false] {
                    n += 1;
                    let ok = act_at_limit(&rt, &db, act, early, n);
                    *won.entry((act, early, ok)).or_insert(0) += 1;
                }
            }
        });
    }
    let reached = adtb_testkit::profile::assert_reached;
    for act in [AtLimit::Call, AtLimit::Commit] {
        let count = |early, ok| won.get(&(act, early, ok)).copied().unwrap_or(0);
        reached(
            &format!("a {act:?} before the limit that succeeds"),
            count(true, true),
            1,
        );
        reached(
            &format!("a {act:?} after the limit"),
            count(false, false),
            1,
        );
    }
    let count = |act, early, ok| won.get(&(act, early, ok)).copied().unwrap_or(0);
    let refused = |early| count(AtLimit::Refused, early, false);
    reached("a refused call before the limit", refused(true), 1);
    reached("a refused call after the limit", refused(false), 1);
    reached(
        "a rollback before the limit",
        count(AtLimit::Rollback, true, true),
        1,
    );
    reached(
        "a rollback after the limit",
        count(AtLimit::Rollback, false, true),
        1,
    );
}

/// The device ops a cancelled statement waits for at most: the spill write or read in flight,
/// the spill file's close and its removal, and one more for the scheduling between them.
const CANCEL_OPS: u32 = 4;
/// How many times the cancellation bound an uncancelled run of each long statement takes, at
/// least.
pub(super) const LONG_RUN: u32 = 10;
/// The customers the long statements join with themselves.
pub(super) const JOINED: usize = 200;
/// The per-query memory under which the long statements spill.
pub(super) const SPILLING: u64 = 8 << 20;
/// The fractions of an uncancelled run's time, as divisors, after which a run is cancelled.
const CANCEL_AT: [u32; 2] = [3, 2];

/// Statements joining `JOINED` customers with themselves, each spilling as it runs: a probe, a
/// chain forked over a list's elements, and a grouping bound and unnested.
const LONG_STATEMENTS: [(&str, &str); 3] = [
    (
        "probe",
        "from a in customers, b in customers select a.name ++ b.name",
    ),
    (
        "fork",
        "from a in customers, x in [a.name, a.name ++ \"!\"], b in customers select x ++ b.name",
    ),
    (
        "group",
        "from a in customers, b in customers group a.name ++ b.name by b.name into g \
         select { k: g.key, n: count(x for x in g) }",
    ),
];

/// Returns how long after its cancellation a running statement returns at most: `CANCEL_OPS`
/// of the simulator's longest device op.
pub(super) fn cancel_bound() -> Duration {
    device_op() * CANCEL_OPS
}

/// Returns the longest device op of the simulator's default configuration.
pub(super) fn device_op() -> Duration {
    Config::default().latency.1
}

/// Returns the canceller, a thread that cancels `tok` once `after` has passed, and where it
/// leaves the instant it cancelled at.
fn cancel_after(
    rt: &SimRuntime,
    tok: &CancelToken,
    after: Duration,
) -> (ThreadId, Arc<Mutex<Option<Instant>>>) {
    let at = Arc::new(Mutex::new(None));
    let (rt2, tok, cancelled_at) = (rt.clone(), tok.clone(), at.clone());
    let canceller = rt.spawn("canceller", move || {
        sleep(&rt2, after);
        tok.cancel();
        *cancelled_at.lock().expect("unpoisoned") = Some(rt2.now());
    });
    (canceller, at)
}

/// A statement cancelled as it runs returns `Cancelled` once the spill ops in flight end.
#[test]
fn a_cancelled_statement_stops_within_the_spill_ops_in_flight() {
    let bound = cancel_bound();
    let mut sim = Sim::new(1, Config::default());
    run(&mut sim, |rt| {
        let opts = OpenOptions {
            query_memory: adtb::QueryMemory::default().with_per_query(Some(SPILLING)),
            ..with_app()
        };
        let db = open::opened(&rt, open::FILE, &log(), &opts);
        let names: Vec<String> = (0..JOINED).map(|i| format!("\"c{i}\"")).collect();
        let seed = format!(
            "insert customers from (from k in [{}] select {{ name: k }})",
            names.join(", ")
        );
        db.query_text(&seed, &[], &CallOptions::default())
            .expect("the customers insert");
        for (name, q) in LONG_STATEMENTS {
            let started = rt.now();
            db.query_text(q, &[], &CallOptions::default())
                .unwrap_or_else(|e| panic!("{name} runs: {e:?}"));
            let took = rt.now().saturating_since(started);
            assert!(
                took >= bound * LONG_RUN,
                "{name} ran {took:?}, under {LONG_RUN} times the bound {bound:?}"
            );
            for part in CANCEL_AT {
                let case = format!("{name} cancelled after 1/{part} of its run");
                let tok = CancelToken::new();
                let (canceller, at) = cancel_after(&rt, &tok, took / part);
                let got = db.query_text(q, &[], &cancelled(&tok)).map(drop);
                let returned = rt.now();
                rt.join(canceller);
                let at = (*at.lock().expect("unpoisoned")).expect("the canceller ran");
                let cancelled = Error::Rejected {
                    reason: RejectReason::Cancelled,
                };
                assert_eq!(Err(cancelled), got, "{case}");
                assert!(
                    at < returned,
                    "{case}: the statement had returned at {at:?}"
                );
                let lag = returned.saturating_since(at);
                assert!(
                    lag <= bound,
                    "{case}: returned {lag:?} after, past {bound:?}"
                );
            }
        }
    });
}

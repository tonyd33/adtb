//! Contract: requests of one interactive transaction sent without waiting for each other are
//! answered, and leave their transaction, as when each is sent once the one before it has ended;
//! and the admission queue bounds the ones that wait. The search over drawn requests is in
//! `search`, the answers it judges by in `model`.

mod model;
mod search;
mod steps;

use std::sync::Arc;
use std::task::{Wake, Waker};
use std::time::Duration;

use adtb::runtime::Threads;
use adtb::{
    Completion, ConflictOn, Error, Limit, Log, Observation, OpenOptions, Position, QueryMemory,
    RejectReason, RequestId, RetryReason, RoleSession, Task, TaskOptions, TxnId, TxnOptions, Value,
};
use adtb_exec::exec::LARGEST_CALL;
use adtb_lang::types::{Base, Ty};
use adtb_sim::SimRuntime;
use adtb_simkit::api::results;
use adtb_simkit::open::{FILE, open, options};
use adtb_testkit::common::sleep;
use adtb_testkit::process::once;
use adtb_testkit::profile::{assert_reached, every_case};

use crate::registry::answered_begin;
use model::{Answer, Item};
pub(crate) use search::meets_the_stop;

const APP: &str = "module app
add module app
add type Item = { id: Key a, v: I64 }
add relation a : Item key id generate sequence
";

/// The rows of `a` that stand before each transaction of the search: one for each batch to wait
/// on, then one no transaction writes.
const STOOD: i64 = search::BATCHES as i64 + 1;

fn rejected(reason: RejectReason) -> Error {
    Error::Rejected { reason }
}

struct Unpark {
    rt: SimRuntime,
    thread: adtb::runtime::ThreadId,
}

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.rt.unpark(self.thread);
    }
}

/// Returns the answer of `task`, its rows sorted.
fn answer(rt: &SimRuntime, task: &Task<SimRuntime>) -> Answer {
    answered(rt, task).0
}

/// Returns the answer of `task`, its rows sorted, with the position it committed at and the
/// attempts it took when it committed.
fn answered(rt: &SimRuntime, task: &Task<SimRuntime>) -> (Answer, Option<(Position, u32)>) {
    let waker = Waker::from(Arc::new(Unpark {
        rt: rt.clone(),
        thread: rt.current(),
    }));
    task.supply(usize::MAX);
    let mut rows = Vec::new();
    loop {
        match task.observe(&waker) {
            Observation::Pending => rt.park(),
            Observation::Layout(_) => {}
            Observation::Batch(b) => {
                let batch = b.rows().expect("a task of values");
                rows.extend(batch.iter().map(|v| format!("{v:?}")));
            }
            Observation::End => task.drained(),
            Observation::Done(Completion::Failed(e)) => return (Answer::Failed(e), None),
            Observation::Done(Completion::Provisional { incomplete, .. }) => {
                rows.sort();
                let cut = incomplete;
                return (Answer::Ended { rows, cut }, None);
            }
            Observation::Done(Completion::Committed {
                position,
                attempts,
                incomplete: cut,
            }) => {
                rows.sort();
                return (Answer::Ended { rows, cut }, Some((position, attempts)));
            }
            Observation::Done(_) => {
                return (Answer::Ended { rows, cut: false }, None);
            }
        }
    }
}

/// Returns the transaction the Begin `task` opens.
fn begun(rt: &SimRuntime, task: &Task<SimRuntime>) -> TxnId {
    loop {
        if let Some(id) = answered_begin(task) {
            return id;
        }
        rt.yield_now();
    }
}

/// The query memory of a call in the search below.
const GRANT: u64 = 16384;

/// Contract: a call refused for want of memory leaves nothing on its transaction, whether its
/// statements, its results or its audit row passed the grant. The sizes run from an answer that
/// fits with its row past one that fills the grant alone.
#[test]
fn a_call_whose_answer_passes_its_grant_leaves_nothing_on_its_transaction() {
    let (fit, refused) = once(5300, |rt| {
        let (rt, mut fit, mut refused) = (&rt, 0, 0);
        let opts = OpenOptions {
            query_memory: (QueryMemory::default())
                .with_budget(Some(GRANT))
                .with_per_query(Some(GRANT)),
            ..options(1)
        };
        let db = open(rt, FILE, &Log::new([APP]), &opts).expect("the database opens");
        let owner = db.role_authority().session("owner").expect("a session");
        let want = rejected(RejectReason::StatementLimit {
            limit: Limit::Memory {
                bytes: GRANT as i64,
            },
        });
        for size in (13_000..GRANT as usize).step_by(100) {
            let begin = owner.begin(&TxnOptions::default()).expect("it is admitted");
            let id = begun(rt, &begin);
            let send = |text: &str| {
                let task = owner.submit_text_in(id, text, &[], TaskOptions::default());
                answer(rt, &task.expect("it is sent"))
            };
            let wide = format!("insert a {{ v: 1 }}\n(\"{}\")", "x".repeat(size));
            let left = match send(&wide) {
                Answer::Ended { rows, cut: false } => {
                    assert_eq!(1, rows.len(), "{size}");
                    fit += 1;
                    1
                }
                got => {
                    assert_eq!(Answer::Failed(want.clone()), got, "{size}");
                    refused += 1;
                    0
                }
            };
            let rows = vec![format!("{:?}", Value::Int(left))];
            let read = Answer::Ended { rows, cut: false };
            assert_eq!(read, send("count(x for x in a)"), "{size}");
            answer(rt, &owner.rollback(id).expect("it is admitted"));
        }
        db.close().expect("the database closes");
        (fit, refused)
    });
    assert_reached("answers that fit", fit, 5);
    assert_reached("answers that did not", refused, 5);
}

/// Contract: the admission queue's byte bound holds for texts waiting for their turn on a
/// transaction, each counted until it is checked. The bound is 2 MiB, of which one session alone
/// may hold half, and each text's parameter 256 KiB, so the fourth, which holds more than its
/// parameter, is refused.
#[test]
fn texts_waiting_for_their_turn_count_against_the_admission_bound() {
    let _largest = LARGEST_CALL.hold(LARGEST);
    once(5301, |rt| {
        let rt = &rt;
        let db = open(rt, FILE, &Log::new([APP]), &options(1)).expect("the database opens");
        let owner = db.role_authority().session("owner").expect("a session");
        let id = begun(
            rt,
            &owner.begin(&TxnOptions::default()).expect("it is admitted"),
        );
        let text = Value::Text("x".repeat(256 << 10).into());
        let params = [("p", Ty::Base(Base::Text), text)];
        let send = || owner.submit_text_in(id, "p != \"\"", &params, TaskOptions::default());
        let first = (owner.submit_text_in(id, "1", &[], TaskOptions::default()))
            .expect("the first text is sent");
        let waiting: Vec<_> = (0..3).map(|n| send().map_err(|e| (n, e))).collect();
        rt.yield_now();
        sleep(rt, Duration::from_millis(5));
        assert_eq!(Some(overloaded()), send().err());
        let one = |v| Answer::Ended {
            rows: vec![format!("{v:?}")],
            cut: false,
        };
        assert_eq!(one(Value::Int(1)), answer(rt, &first));
        for task in waiting {
            let task = task.expect("three texts fit the share");
            assert_eq!(one(Value::bool(true)), answer(rt, &task));
        }
        let last = send().expect("the texts checked count no more");
        assert_eq!(one(Value::bool(true)), answer(rt, &last));
        db.close().expect("the database closes");
    });
}

/// The largest call the databases of the tests that fill the queue admit, half its byte bound.
const LARGEST: usize = 1 << 20;

/// How the transaction that the held texts wait for ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Commit,
    Numbered,
    Rollback,
}

fn overloaded() -> Error {
    Error::Retry {
        reason: RetryReason::Overloaded {
            retry_after: Duration::ZERO,
        },
    }
}

/// Send texts of transaction `id` through `by`, no other session's call in the admission queue,
/// until it refuses the smallest: at half its 1024 calls, or before at the bytes of the
/// largest call when `by_bytes`. Returns them.
fn filled(by: &RoleSession<SimRuntime>, id: TxnId, by_bytes: bool) -> Vec<Task<SimRuntime>> {
    let send = |bytes: usize| match bytes {
        0 => by.submit_text_in(id, "True", &[], TaskOptions::default()),
        _ => {
            let text = Value::Text("x".repeat(bytes).into());
            let params = [("p", Ty::Base(Base::Text), text)];
            by.submit_text_in(id, "p == p", &params, TaskOptions::default())
        }
    };
    let mut texts = Vec::new();
    let sizes = (0..=17).rev().map(|bit| 1 << bit).filter(|_| by_bytes);
    for bytes in sizes.chain([0]) {
        let full = loop {
            match send(bytes) {
                Ok(task) => texts.push(task),
                Err(e) => break e,
            }
        };
        assert_eq!(
            overloaded(),
            full,
            "{bytes} bytes past {} texts",
            texts.len()
        );
    }
    assert_eq!(by_bytes, texts.len() < 512, "{} texts", texts.len());
    texts
}

/// Send a Commit and a Rollback of transaction `id` through `by`, whose texts hold it and fill the
/// queue, then more of each. Returns the first two.
fn ended_once(by: &RoleSession<SimRuntime>, id: TxnId) -> [Task<SimRuntime>; 2] {
    let first = [by.commit(id, None, None), by.rollback(id)]
        .map(|task| task.expect("a transaction's first Commit and Rollback pass the bounds"));
    for _ in 0..3 {
        for further in [by.commit(id, None, None), by.rollback(id)] {
            assert_eq!(Some(overloaded()), further.err());
        }
    }
    first
}

/// Fill a session's share of the queue with texts of a transaction that waits for a writer's, by
/// bytes when `by_bytes`, end the writer's by `end` and check each answer.
fn ending(rt: &SimRuntime, end: End, by_bytes: bool) {
    let db = open(rt, FILE, &Log::new([APP]), &options(1)).expect("the database opens");
    results(&db, "set setting TransactionLimit = { limit: None }");
    results(&db, "insert a { id: a.key(1), v: 0 }");
    let [writer, waiter] = [(); 2].map(|()| {
        let session = db.role_authority().session("owner");
        session.expect("a session")
    });
    let [held, waits] = [&writer, &waiter].map(|s| {
        let begin = s.begin(&TxnOptions::default());
        begun(rt, &begin.expect("it is admitted"))
    });
    let bump = |s: &RoleSession<SimRuntime>, id| {
        let text = Item::Bump(1, 7).text();
        (s.submit_text_in(id, &text, &[], TaskOptions::default())).expect("it is sent")
    };
    let done = Answer::Ended {
        rows: Vec::new(),
        cut: false,
    };
    assert_eq!(done, answer(rt, &bump(&writer, held)));
    let blocked = bump(&waiter, waits);
    sleep(rt, Duration::from_millis(5));
    let texts = filled(&waiter, waits, by_bytes);

    let busy = rejected(RejectReason::TransactionBusy);
    let others = [writer.commit(waits, None, None), writer.rollback(waits)];
    assert_eq!([Some(busy.clone()), Some(busy)], others.map(Result::err));
    let own = ended_once(&waiter, waits);

    let number = RequestId::new([7; 16], 1).expect("a client id is not all zeros");
    let ended = match end {
        End::Commit => writer.commit(held, None, None),
        End::Numbered => writer.commit(held, None, Some(number)),
        End::Rollback => writer.rollback(held),
    };
    let ended = ended.expect("the end the queue waits for passes its bounds");
    assert_eq!(done, answer(rt, &ended));

    let unknown = Answer::Failed(rejected(RejectReason::UnknownTransaction));
    let (first, text, last) = if end == End::Rollback {
        let read = Answer::Ended {
            rows: vec![format!("{:?}", Value::bool(true))],
            cut: false,
        };
        (done.clone(), read, [done, unknown])
    } else {
        let conflict = Error::Retry {
            reason: RetryReason::Serialization {
                txn: waits,
                on: ConflictOn::Relation("app::a.Item".to_owned()),
            },
        };
        (Answer::Failed(conflict), unknown.clone(), [unknown, done])
    };
    assert_eq!(first, answer(rt, &blocked));
    for task in &texts {
        assert_eq!(text, answer(rt, task));
    }
    assert_eq!(last, own.map(|task| answer(rt, &task)));
    db.close().expect("the database closes");
}

/// Contract: a transaction's Commit and Rollback are admitted while texts that wait for it fill
/// their session's share of the admission queue, by count or by bytes, as are those a transaction's
/// own texts are held before; one of each for each transaction, a further one refused as any call
/// is, and one of a transaction another connection uses refused as busy.
#[test]
fn a_commit_and_a_rollback_pass_the_queue_that_waits_for_them_once_each() {
    for (n, (end, by_bytes, always)) in [
        (End::Commit, false, true),
        (End::Numbered, true, true),
        (End::Rollback, true, true),
        (End::Commit, true, false),
        (End::Numbered, false, false),
        (End::Rollback, false, false),
    ]
    .into_iter()
    .enumerate()
    {
        if always || every_case() {
            let _largest = LARGEST_CALL.hold(LARGEST);
            eprintln!("{end:?}, the queue full by bytes: {by_bytes}");
            once(5310 + n as u64, |rt| ending(&rt, end, by_bytes));
        }
    }
}

/// Contract: while the texts of one session wait behind its busy transaction until its share of
/// the admission queue refuses it, by count or by bytes, another session's calls are admitted and
/// answered. By count, a queue of 1024 calls that holds 512 of the first session takes 256 of the
/// second's.
#[test]
fn one_sessions_texts_behind_its_transaction_leave_room_for_anothers() {
    let _largest = LARGEST_CALL.hold(LARGEST);
    for by_bytes in [false, true] {
        once(5330 + u64::from(by_bytes), |rt| {
            let rt = &rt;
            let db = open(rt, FILE, &Log::new([APP]), &options(1)).expect("the database opens");
            let [filler, other] = [(); 2].map(|()| {
                let session = db.role_authority().session("owner");
                session.expect("a session")
            });
            let [filled_txn, txn] = [&filler, &other].map(|s| {
                let begin = s.begin(&TxnOptions::default());
                begun(rt, &begin.expect("it is admitted"))
            });
            let text = |s: &RoleSession<SimRuntime>, id| {
                s.submit_text_in(id, "True", &[], TaskOptions::default())
            };
            // Each holds its transaction until it is drained.
            let [busy, first] = [(&filler, filled_txn), (&other, txn)]
                .map(|(s, id)| text(s, id).expect("a transaction's first text is sent"));
            sleep(rt, Duration::from_millis(5));
            let texts = filled(&filler, filled_txn, by_bytes);

            let count = if by_bytes { 20 } else { 256 };
            let waiting: Vec<_> = (0..count)
                .map(|n| text(&other, txn).unwrap_or_else(|e| panic!("text {n}: {e:?}")))
                .collect();
            if !by_bytes {
                assert_eq!(Some(overloaded()), text(&other, txn).err());
            }
            let yes = Answer::Ended {
                rows: vec![format!("{:?}", Value::bool(true))],
                cut: false,
            };
            for task in std::iter::once(&first).chain(&waiting) {
                assert_eq!(yes, answer(rt, task));
            }
            assert_eq!(Some(overloaded()), text(&filler, filled_txn).err());
            assert_eq!(yes, answer(rt, &busy));
            drop(texts);
            db.close().expect("the database closes");
        });
    }
}

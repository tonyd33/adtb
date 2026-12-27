//! Contract: a call asked to stop at a step of its work that decides how it ends has one ending. A
//! call whose statements cannot be taken back ends its transaction and answers that failure, and
//! one whose commit is logged answers the outcome of the commit, and one that has ended keeps its
//! rows. A request its submit refuses leaves the row and the transaction its refusal says.

use std::task::Waker;
use std::time::Duration;

use adtb::runtime::{IoError, OpKind, Threads};
use adtb::testing::{Plant, Step};
use adtb::{
    CallOptions, Database, Error, FatalReason, Log, Observation, RejectReason, RequestId,
    RoleSession, Task, TaskOptions, TxnOptions, Value,
};
use adtb_sim::{Action, Config, Match, Plan, Sim, SimRuntime};
use adtb_simkit::api::{query, results};
use adtb_simkit::open::{FILE, opened, options};
use adtb_simkit::steps::Stop;
use adtb_store::storage::Damage;
use adtb_testkit::common::sleep;
use adtb_testkit::process::{once, run};

use super::model::{Answer, IDLE, storage};
use super::search::{CALLED, CLERK, Conn, grant, meets_the_stop, served};
use super::{APP, answer, answered, begun, rejected};

/// How a call's owner asks it to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    Cancel,
    Idle,
    Terminate,
}

const ASKS: [Ask; 3] = [Ask::Cancel, Ask::Idle, Ask::Terminate];

impl Ask {
    fn of(self, db: &Database<SimRuntime>, by: &RoleSession<SimRuntime>, task: &Task<SimRuntime>) {
        match self {
            Ask::Cancel => task.cancel(),
            Ask::Idle => task.expire_idle(IDLE),
            Ask::Terminate => {
                let key = by.id();
                results(db, &format!("terminate session sys::sessions.key({key})"));
            }
        }
    }
}

fn stood(db: &Database<SimRuntime>, of: &str) -> usize {
    query(db, &format!("count({of})"))[0]
        .parse()
        .expect("a count")
}

/// Returns the outcome of each `Call` row of the audit of `role`.
fn outcomes(db: &Database<SimRuntime>, role: &str) -> Vec<String> {
    let text = format!(
        "from c in catalog::audit.Call where c.role == \"{role}\" select {{ s: c.seq, o: c.outcome }}"
    );
    let outcome = |row: &String| {
        let (_, outcome) = row.split_once(", o: ").expect("a row holds its outcome");
        outcome.strip_suffix(" }").expect("a record").to_owned()
    };
    query(db, &text).iter().map(outcome).collect()
}

/// A call asked to stop once it has inserted a row, whose page then cannot be read to take the row
/// back, answers that failure and ends its transaction: no later request commits the row.
#[test]
fn a_call_that_cannot_be_taken_back_ends_its_transaction() {
    for (n, ask) in ASKS.into_iter().enumerate() {
        once(5340 + n as u64, |rt| {
            let rt = &rt;
            let db = opened(rt, FILE, &Log::new([APP]), &options(2));
            let by = db.role_authority().session("owner").expect("a session");
            let other = db.role_authority().session("owner").expect("a session");
            let begin = by.begin(&TxnOptions::default()).expect("it is admitted");
            let id = begun(rt, &begin);
            let inserts = |s| matches!(s, Step::WriteInserted);
            let stop = Stop::set(rt, &db, (None, inserts), 1);
            let task = by.submit_text_in(id, "insert a { v: 1 }", &[], TaskOptions::default());
            let task = task.expect("it is sent");
            stop.stopped(rt, &mut || None::<()>).expect("it inserts");
            ask.of(&db, &by, &task);
            let heap = db.testing().heap("app::a", "Item").expect("the heap");
            let pages = db.testing().pages(heap).expect("its pages");
            for page in &pages {
                let refused = Plant::Refuse {
                    page: *page,
                    damage: Damage::Unreadable,
                };
                db.testing().plant(refused).expect("planted");
            }
            stop.release(rt);
            let got = answer(rt, &task);
            let Answer::Failed(failed) = &got else {
                panic!("{ask:?}: {got:?}")
            };
            assert!(storage(failed), "{ask:?}: {got:?}");
            let recorded = format!("Failed {{ error: {} }}", failed.value());
            assert_eq!(vec![recorded], outcomes(&db, "owner"), "{ask:?}");
            drop(task);
            let later = other.submit_text_in(id, "1", &[], TaskOptions::default());
            assert_eq!(Some(failed.clone()), later.err(), "{ask:?}");
            let commit = other.commit(id, None, None);
            assert_eq!(Some(failed.clone()), commit.err(), "{ask:?}");
            db.close().expect("the database closes");
            let db = opened(rt, FILE, &Log::new([APP]), &options(2));
            assert_eq!(0, stood(&db, "x for x in a"), "{ask:?}");
            db.close().expect("the database closes");
        });
    }
}

/// What the database does once the commit of a call asked to stop is logged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Then {
    Runs,
    Closes,
    /// Every write of its log fails.
    Fails,
}

/// A numbered write asked to stop once its commit is logged answers End, or the failure of the log
/// when the commit is not durable: never that it was stopped, which says it wrote nothing.
#[test]
fn a_call_whose_commit_is_logged_answers_its_outcome() {
    for (n, ask) in ASKS.into_iter().enumerate() {
        for (m, then) in [Then::Runs, Then::Closes, Then::Fails]
            .into_iter()
            .enumerate()
        {
            let what = format!("{ask:?}, then {then:?}");
            let seed = 5350 + (n * 3 + m) as u64;
            let mut sim = Sim::new(seed, Config::default());
            let got = run(&mut sim, |rt| logged(&rt, ask, then, &what));
            match (then, &got) {
                (Then::Fails, Answer::Failed(e)) => assert!(storage(e), "{what}: {got:?}"),
                (Then::Runs | Then::Closes, Answer::Ended { rows, cut }) => {
                    assert!(rows.is_empty() && !cut, "{what}: {got:?}");
                }
                // The session's end is a commit, whose flush makes the call's durable.
                (Then::Fails, Answer::Ended { cut: false, .. }) if ask == Ask::Terminate => {}
                _ => panic!("{what}: {got:?}"),
            }
            let mut sim = Sim::with_files(seed, Config::default(), sim.files());
            run(&mut sim, |rt| {
                let db = opened(&rt, FILE, &Log::new([APP]), &options(2));
                let rows = stood(&db, "x for x in a");
                assert_eq!(rows, stood(&db, "r for r in catalog::requests"), "{what}");
                let succeeded = vec!["Succeeded".to_owned(); rows];
                assert_eq!(succeeded, outcomes(&db, "owner"), "{what}");
                let stands = rows == 1 || matches!(got, Answer::Failed(_));
                assert!(stands, "{what}: {rows} rows after {got:?}");
                db.close().expect("the database closes");
            });
        }
    }
}

/// Returns the answer of a numbered write asked to stop by `ask` once its commit is logged, the
/// database then doing `then`.
fn logged(rt: &SimRuntime, ask: Ask, then: Then, what: &str) -> Answer {
    let db = opened(rt, FILE, &Log::new([APP]), &options(2));
    let by = db.role_authority().session("owner").expect("a session");
    let opts = TaskOptions {
        request: Some(RequestId::new([9; 16], 1).expect("a client id is not all zeros")),
        ..TaskOptions::default()
    };
    let stop = Stop::set(rt, &db, (None, |s| matches!(s, Step::Logged)), 1);
    let task = by.submit_text("insert a { v: 1 }", &[], opts);
    let task = task.expect("it is sent");
    stop.stopped(rt, &mut || None::<()>).expect("it commits");
    ask.of(&db, &by, &task);
    if then == Then::Fails {
        rt.plan(Plan::new().rule(
            Match::kinds([OpKind::Write, OpKind::Sync]).containing("-log/"),
            Action::Fail(IoError::Failed),
        ));
    }
    stop.release(rt);
    if then == Then::Closes {
        db.close().expect("the database closes");
        return answer(rt, &task);
    }
    let (got, at) = answered(rt, &task);
    let ended = matches!(got, Answer::Ended { .. });
    assert_eq!(ended, at.is_some(), "{what}: {got:?}");
    match then {
        Then::Fails => meets_the_stop(|| drop(db.close())),
        Then::Runs | Then::Closes => db.close().expect("the database closes"),
    }
    got
}

/// A call that replays a committed request has ended once its rows are formed: a cancel that comes
/// while they wait to be sent leaves them, their End and the call's audit row.
#[test]
fn a_replay_of_a_committed_request_keeps_its_rows_from_a_cancel() {
    once(5370, |rt| {
        let rt = &rt;
        let db = opened(rt, FILE, &Log::new([APP]), &options(2));
        let by = db.role_authority().session("owner").expect("a session");
        let send = || {
            let opts = TaskOptions {
                request: Some(RequestId::new([9; 16], 1).expect("a client id is not all zeros")),
                ..TaskOptions::default()
            };
            let text = "insert a { v: 1 }\nfrom x in a select x.v";
            by.submit_text(text, &[], opts).expect("it is sent")
        };
        let first = answered(rt, &send());
        let task = send();
        while !matches!(task.observe(Waker::noop()), Observation::Layout(_)) {
            rt.yield_now();
        }
        task.cancel();
        assert_eq!(first, answered(rt, &task));
        let rows = vec![format!("{:?}", Value::Int(1))];
        assert_eq!(Answer::Ended { rows, cut: false }, first.0);
        drop(task);
        assert_eq!(vec!["Succeeded"; 2], outcomes(&db, "owner"));
        db.close().expect("the database closes");
    });
}

/// The principal of each row of the constructor `event` of the audit of `role`.
fn principals(db: &Database<SimRuntime>, event: &str, role: &str) -> Vec<String> {
    let text = format!(
        "from c in catalog::audit.{event} where c.role == \"{role}\" select {{ s: c.seq, p: c.principal }}"
    );
    let principal = |row: &String| {
        let (_, principal) = row.split_once(", p: ").expect("a row holds its principal");
        principal.strip_suffix(" }").expect("a record").to_owned()
    };
    query(db, &text).iter().map(principal).collect()
}

/// A transaction the engine ended keeps its Rollback while the refused Commit of another is sent
/// over and over, and while another role's clients leave as many refused as the registry keeps.
#[test]
fn a_commit_refused_again_and_again_takes_no_other_transaction_away() {
    once(5380, |rt| {
        let rt = &rt;
        let db = served(rt);
        grant(&db);
        let limit = "set setting IdleLimit = { limit: Some { value: 1s } }";
        results(&db, limit);
        let conn = |role| db.role_authority().session(role).expect("a session");
        let [own, other] = ["owner", CLERK].map(conn);
        let begin = |by: &RoleSession<SimRuntime>| {
            begun(
                rt,
                &by.begin(&TxnOptions::default()).expect("it is admitted"),
            )
        };
        let [kept, resent] = [(); 2].map(|()| begin(&own));
        let others: Vec<_> = (0..=KEPT).map(|_| begin(&other)).collect();
        sleep(rt, Duration::from_secs(3));
        let expired = rejected(RejectReason::TransactionExpired {
            limit: Duration::from_secs(1),
            idle: true,
        });
        let commit = |by: &RoleSession<SimRuntime>, id| by.commit(id, None, None).err();
        assert_eq!(Some(expired.clone()), commit(&own, kept));
        for _ in 0..=KEPT {
            assert_eq!(Some(expired.clone()), commit(&own, resent));
        }
        for id in &others {
            assert_eq!(Some(expired.clone()), commit(&other, *id));
        }
        let unknown = rejected(RejectReason::UnknownTransaction);
        assert_eq!(Some(unknown), other.rollback(others[0]).err());
        for (by, id) in [(&own, kept), (&own, resent), (&other, others[1])] {
            let task = by.rollback(id).expect("it is admitted");
            let (rows, cut) = (Vec::new(), false);
            assert_eq!(Answer::Ended { rows, cut }, answer(rt, &task));
        }
        db.close().expect("the database closes");
    });
}

/// The refused transactions of one role the registry keeps.
const KEPT: usize = 1024;

/// Each call of a transaction and its commit are audited for the principal the Begin asserted, a
/// call refused at its submit too, whatever refuses it, and as denied when its role may not make it, whatever its arguments.
#[test]
fn a_call_of_a_transaction_is_audited_for_its_principal_and_as_denied_when_it_is() {
    once(5381, |rt| {
        let rt = &rt;
        let db = served(rt);
        grant(&db);
        let schema = db.schema();
        let anonymous = (schema.ty(schema.principal).ctor_index("Anonymous")).expect("a principal");
        let anonymous = Value::tag(anonymous);
        results(&db, "set setting IdleLimit = { limit: Some { value: 1s } }");
        let own = Conn::new(&db, "owner");
        let [first, id] = [(); 2].map(|()| {
            let begin = own.binding.begin(&TxnOptions {
                assert: Some(anonymous.clone()),
                ..TxnOptions::default()
            });
            begun(rt, &begin.expect("it is admitted"))
        });
        let asserts = || TaskOptions {
            call: CallOptions {
                assert: Some(anonymous.clone()),
                ..CallOptions::default()
            },
            ..TaskOptions::default()
        };
        let text = |opts| own.binding.submit_text_in(id, "1", &[], opts).err();
        let registered = |opts| {
            own.binding
                .submit_in(id, 1, vec![Value::Int(1)], opts)
                .err()
        };
        let stated = rejected(RejectReason::Invalid {
            detail: "a call in an interactive transaction states no an assertion".to_owned(),
        });
        assert_eq!(Some(stated.clone()), text(asserts()));
        assert_eq!(Some(stated), registered(asserts()));
        let write =
            (own.binding).submit_text_in(first, "insert b { v: 1 }", &[], TaskOptions::default());
        let commit = own.binding.commit(first, None, None);
        for task in [write, commit] {
            let (rows, cut) = (Vec::new(), false);
            assert_eq!(
                Answer::Ended { rows, cut },
                answer(rt, &task.expect("it is sent"))
            );
        }
        let named = |n| vec!["\"Anonymous\"".to_owned(); n];
        assert_eq!(named(3), principals(&db, "Call", "owner"));
        assert_eq!(named(1), principals(&db, "Commit", "owner"));
        sleep(rt, Duration::from_secs(3));
        let expired = rejected(RejectReason::TransactionExpired {
            limit: Duration::from_secs(1),
            idle: true,
        });
        assert_eq!(Some(expired.clone()), text(TaskOptions::default()));
        assert_eq!(Some(expired), registered(TaskOptions::default()));
        assert_eq!(named(5), principals(&db, "Call", "owner"));

        let clerk = Conn::new(&db, CLERK);
        let id = begun(
            rt,
            &(clerk.binding.begin(&TxnOptions::default())).expect("it is admitted"),
        );
        let call = |args| (clerk.binding.submit_in(id, 1, args, TaskOptions::default())).err();
        let malformed = Error::Fatal {
            reason: FatalReason::Malformed {
                detail: "`v` takes 1 arguments, not 0".to_owned(),
            },
        };
        assert_eq!(Some(malformed), call(Vec::new()));
        assert_eq!(Vec::<String>::new(), principals(&db, "Call", CLERK));
        let authority = db.role_authority();
        (authority.revoke(&own.session, &format!("revoke {CALLED} from {CLERK}")))
            .expect("the call grant");
        let denied = rejected(RejectReason::Denied {
            detail: "role `clerk` may not make this call".to_owned(),
        });
        assert_eq!(Some(denied.clone()), call(Vec::new()));
        assert_eq!(Some(denied), call(vec![Value::Int(1)]));
        let service = format!("\"Service {{ name: \\\"{CLERK}\\\" }}\"");
        assert_eq!(vec![service; 2], principals(&db, "Denied", CLERK));
        assert_eq!(Vec::<String>::new(), principals(&db, "Call", CLERK));
        db.close().expect("the database closes");
    });
}

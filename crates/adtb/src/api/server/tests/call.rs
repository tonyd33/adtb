use std::sync::Arc;
use std::task::Waker;

use adtb_sys::os::{Backend, OsRuntime};

use crate::api::server::call::Submission;
use crate::exec::{Caller, Priority, Resumable, Step};

use adtb_sim::SimRuntime;

use super::super::super::admitted::{Admitted, Authority, Queued};
use super::super::super::text::Prepared;
use super::super::super::{
    AdHocTransaction, CallOptions, CreateOptions, Database, Error, FatalReason, Log, OpenOptions,
    TxnCallOptions, TxnOptions,
};
use super::super::call::{Call, Work};
use super::super::ending::{Owed, Request, Serving, Shared};
use super::super::gate::Readmission;
use super::super::result::Completion;
use super::super::task::{Observation, TaskOptions};
use crate::exec::Stopped;
use crate::test_world::open;
use crate::testing::Plant;
use adtb_store::storage::Damage;

const APP: &str = "module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
";

#[test]
fn a_call_dropped_holding_its_read_leaves_nothing_of_its_transaction() {
    let scratch = adtb_testkit::scratch::Scratch::new("call-drop-fixtures", "call-drop");
    let rt = OsRuntime::new(scratch.path(), Backend::Pool { threads: 1 });
    let options = OpenOptions {
        create: Some(CreateOptions::default()),
        workers: Some(1),
        pool_bytes: Some(4 * 1024 * 1024),
        ..OpenOptions::default()
    };
    let db = Database::open_in(rt, "drop.adt", &Log::new([APP]), &options).expect("open");
    let e = db.tested();
    let caller = e.principal(None).expect("principal");
    let items = Prepared::parsed("from u in users select u").expect("parses");
    let p = Prepared::of_items(&e.over(&e.compiled), &e.explained(), &items, &[], caller)
        .expect("checks");
    let shared = Shared::new(e.rt.clone(), false);
    let submission = Submission {
        admitted: admitted(e, p),
        work: Work::Text,
    };
    let mut call = Serving(Call::new(
        &db.engine,
        Owed::new(&db.engine, shared, None, None, None),
        submission,
        Readmission::Standing,
        None,
        TaskOptions::default(),
        None,
    ));
    assert_eq!(
        Step::Wait,
        call.run(Waker::noop()),
        "the output waits for room"
    );
    let held = |e: &super::super::super::Engine<OsRuntime>| (e.db.tracked(), e.db.readers_held());
    assert_eq!((1, 1), held(e), "the call holds its read");
    let unwinds = move || {
        let _call = call;
        std::panic::resume_unwind(Box::new("unwinds"));
    };
    let raised = std::panic::catch_unwind(std::panic::AssertUnwindSafe(unwinds))
        .expect_err("the thread unwinds");
    assert_eq!(Some(&"unwinds"), raised.downcast_ref());
    assert_eq!((0, 0), held(e), "serializer, readers");
    assert_eq!(
        1,
        e.db.take_ends_by_drop(),
        "the call's transaction ended by drop"
    );
    db.close().unwrap();
}

const RENAME: &str = r#"update u in users where u.name == "a" set User { u with name: "b" }"#;

/// What a write call left: its completion and how many more abort records went unrecorded.
type Left = (Option<Completion>, usize);

/// What a test does to a write call waiting on another transaction.
struct Waiting<'a> {
    call: Box<Serving<Call<SimRuntime>>>,
    shared: Arc<Shared<SimRuntime>>,
    other: AdHocTransaction<'a, SimRuntime>,
    /// Refuse the status page of the call's id as unreadable.
    plant: &'a dyn Fn(),
    /// How an abort record fails on that page.
    failed: Error,
}

/// Run a write call of `RENAME`, then `fail "no"` as a second statement, until it waits on
/// another transaction renaming the same user, then run `then`. Returns what the call left and
/// how an abort record fails on the page `then` may refuse.
fn waiting_write(then: impl FnOnce(Waiting<'_>)) -> (Left, Error) {
    let mut sim = adtb_sim::Sim::new(6, adtb_sim::Config::default());
    adtb_testkit::process::run(&mut sim, |rt| {
        let db = open::opened(
            &rt,
            crate::test_world::NAME,
            &Log::new([APP]),
            &open::options(2),
        );
        db.query_text(
            r#"insert users { name: "a" }"#,
            &[],
            &CallOptions::default(),
        )
        .expect("the insert");
        let mut other = db.begin(&TxnOptions::default()).expect("a transaction");
        other
            .query_text(RENAME, &[], &TxnCallOptions::default())
            .expect("the other rename");
        let e = db.tested();
        let caller = e.principal(None).expect("principal");
        let text = format!("{RENAME}\nfail \"no\"");
        let items = Prepared::parsed(&text).expect("parses");
        let p = Prepared::of_items(&e.over(&e.compiled), &e.explained(), &items, &[], caller)
            .expect("checks");
        let shared = Shared::new(e.rt.clone(), false);
        let submission = Submission {
            admitted: admitted(e, p),
            work: Work::Text,
        };
        let call = Serving(Call::new(
            &db.engine,
            Owed::new(&db.engine, shared.clone(), None, None, None),
            submission,
            Readmission::Standing,
            None,
            TaskOptions::default(),
            None,
        ));
        let mut call = Box::new(call);
        let waits = call.run(Waker::noop());
        assert_eq!(Step::Wait, waits, "the call waits on the other");
        let pages = db
            .testing()
            .transactions()
            .commit_log()
            .status_pages()
            .clone();
        let page = *pages.values().next_back().expect("a status page");
        let plant = || {
            let refused = Plant::Refuse {
                page,
                damage: Damage::Unreadable,
            };
            db.testing().plant(refused).expect("planted");
        };
        let unreadable = format!("page {} is unreadable", page.get());
        let failed = Error::Fatal {
            reason: FatalReason::Storage {
                detail: unreadable.clone(),
            },
        };
        let unrecorded = e.db.txns().unrecorded_aborts();
        then(Waiting {
            call,
            shared: shared.clone(),
            other,
            plant: &plant,
            failed: failed.clone(),
        });
        let settled = answered(&shared);
        let counted = e.db.txns().unrecorded_aborts() - unrecorded;
        let unwritten = crate::test_world::api::windows_unwritten(&unreadable);
        assert_eq!(Err(unwritten), db.close(), "the close");
        ((settled, counted), failed)
    })
}

#[test]
fn a_write_call_stopped_while_its_abort_record_fails_settles_the_records_failure() {
    let (left, failed) = waiting_write(|mut w| {
        w.shared.state.lock(&w.shared.rt).request = Some(Request::Cancel);
        w.other.rollback().expect("the other rolls back");
        (w.plant)();
        assert_eq!(Step::Done, w.call.run(Waker::noop()), "the call fails");
    });
    assert_eq!((Some(Completion::Failed(failed)), 1), left);
}

#[test]
fn a_write_call_released_while_its_abort_record_fails_settles_the_records_failure() {
    let (left, failed) = waiting_write(|w| {
        (w.plant)();
        w.call.stop(Stopped::Cancelled);
        assert_eq!(
            Err(w.failed),
            w.other.rollback(),
            "the other's abort record fails"
        );
    });
    assert_eq!((Some(Completion::Failed(failed)), 1), left);
}

/// Returns the failure `shared` holds as its call's answer.
fn answered(shared: &Shared<SimRuntime>) -> Option<Completion> {
    let seen = shared.state.lock(&shared.rt).observed();
    match seen {
        Some(Observation::Done(c)) => Some(c),
        _ => None,
    }
}

fn admitted<R: crate::runtime::Runtime>(
    e: &super::super::super::Engine<R>,
    p: Prepared,
) -> Admitted {
    let queued = Queued::new(Caller::Process, Priority::AdHoc, None, None, 0);
    e.enter()
        .expect("it is open")
        .admit_program(p, &queued, Authority::Owner)
        .expect("it is admitted")
}

/// Run a write call of `RENAME` whose commit fails on its unreadable status page, its owner
/// asking it to stop as the commit records its end. Returns what the call left and how its abort
/// record fails.
fn stopped_while_committing() -> (Left, Error) {
    let mut sim = adtb_sim::Sim::new(6, adtb_sim::Config::default());
    adtb_testkit::process::run(&mut sim, |rt| {
        let db = open::opened(
            &rt,
            crate::test_world::NAME,
            &Log::new([APP]),
            &open::options(2),
        );
        db.query_text(
            r#"insert users { name: "a" }"#,
            &[],
            &CallOptions::default(),
        )
        .expect("the insert");
        let e = db.tested();
        let caller = e.principal(None).expect("principal");
        let items = Prepared::parsed(RENAME).expect("parses");
        let p = Prepared::of_items(&e.over(&e.compiled), &e.explained(), &items, &[], caller)
            .expect("checks");
        let shared = Shared::new(e.rt.clone(), false);
        let submission = Submission {
            admitted: admitted(e, p),
            work: Work::Text,
        };
        let mut call = Serving(Call::new(
            &db.engine,
            Owed::new(&db.engine, shared.clone(), None, None, None),
            submission,
            Readmission::Standing,
            None,
            TaskOptions::default(),
            None,
        ));
        let pages = db
            .testing()
            .transactions()
            .commit_log()
            .status_pages()
            .clone();
        let page = *pages.values().next_back().expect("a status page");
        let (requested, pager) = (shared.clone(), db.tested_pager().clone());
        db.testing().on_step(move |step| {
            if step == crate::testing::Step::Recording {
                requested.state.lock(&requested.rt).request = Some(Request::Cancel);
                pager.plant_damage(page, Damage::Unreadable);
            }
        });
        let unreadable = format!("page {} is unreadable", page.get());
        let failed = Error::Fatal {
            reason: FatalReason::Storage {
                detail: unreadable.clone(),
            },
        };
        let unrecorded = e.db.txns().unrecorded_aborts();
        assert_eq!(Step::Done, call.run(Waker::noop()), "the call fails");
        let counted = e.db.txns().unrecorded_aborts() - unrecorded;
        drop(call);
        let settled = answered(&shared);
        db.testing().on_step(|_| {});
        let unwritten = crate::test_world::api::windows_unwritten(&unreadable);
        assert_eq!(Err(unwritten), db.close(), "the close");
        ((settled, counted), failed)
    })
}

#[test]
fn a_write_call_stopped_while_its_commit_and_abort_record_fail_settles_the_records_failure() {
    let (left, failed) = stopped_while_committing();
    assert_eq!((Some(Completion::Failed(failed)), 1), left);
}

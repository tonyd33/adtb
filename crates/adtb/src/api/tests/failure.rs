//! A call that fails returns its own failure once the abort that ends its transaction is
//! recorded, and the abort record's failure when it is not.

use std::collections::BTreeSet;
use std::time::Duration;

use adtb_sim::{Config, Sim};
use adtb_testkit::process::run;

use crate::runtime::{Runtime as _, Threads as _};
use crate::test_world as harness;
use crate::test_world::open::{self, options};
use crate::testing::Plant;
use crate::{CallOptions, Error, FatalReason, Log, RejectReason, TxnCallOptions, TxnOptions};
use crate::{mvcc, write};
use adtb_store::storage::{Damage, Pid, Quarantine};

const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
";

const RENAME: &str = r#"update u in users where u.name == "a" set User { u with name: "b" }"#;

const FAILING: &str = r#"(insert users { name: "a" }, fail "no")"#;

/// Run `FAILING` on a fresh database after `before`, then close it. Returns how the call ended, how
/// many more abort records went unrecorded and how the close ended.
fn failing_write(
    seed: u64,
    before: impl FnOnce(&crate::Database<adtb_sim::SimRuntime>),
) -> (Result<(), Error>, usize, Result<(), Error>) {
    let mut sim = Sim::new(seed, Config::default());
    let options = crate::OpenOptions {
        testing: crate::testing::Knobs::without_background_vacuum(),
        ..options(2)
    };
    run(&mut sim, |rt| {
        let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &options);
        before(&db);
        let unrecorded = db.tested().db.txns().unrecorded_aborts();
        let got = db
            .query_text(FAILING, &[], &CallOptions::default())
            .map(drop);
        let counted = db.tested().db.txns().unrecorded_aborts() - unrecorded;
        (got, counted, db.close())
    })
}

#[test]
fn a_failing_write_whose_abort_record_fails_returns_the_records_failure_and_counts_it() {
    let mut status = None;
    let got = failing_write(4, |db| {
        let pages = db.testing().commit_log().status().clone();
        let page = *pages.values().next_back().expect("a status page");
        db.testing()
            .plant(Plant::Refuse {
                page,
                damage: Damage::Unreadable,
            })
            .expect("planted");
        status = Some(page);
    });
    let unreadable = format!("page {} is unreadable", status.expect("a status page").0);
    let failed = Error::Fatal {
        reason: FatalReason::Storage {
            detail: unreadable.clone(),
        },
    };
    let closed = Err(harness::api::windows_unwritten(&unreadable));
    assert_eq!((Err(failed), 1, closed), got);
}

#[test]
fn a_transaction_ended_by_a_failure_its_abort_cannot_record_answers_later_calls_with_it() {
    let mut sim = Sim::new(7, Config::default());
    run(&mut sim, |rt| {
        let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &options(2));
        let opts = TxnCallOptions::default();
        db.query_text(
            r#"insert users { name: "a" }"#,
            &[],
            &CallOptions::default(),
        )
        .expect("a row");
        let mut txn = db.begin(&TxnOptions::default()).expect("a transaction");
        let pages = db.testing().commit_log().status().clone();
        let page = *pages.values().next_back().expect("a status page");
        let refused = Plant::Refuse {
            page,
            damage: Damage::Unreadable,
        };
        db.testing().plant(refused).expect("planted");
        let unreadable = format!("page {} is unreadable", page.0);
        let cause = Error::Fatal {
            reason: FatalReason::Storage {
                detail: unreadable.clone(),
            },
        };
        let unrecorded = db.tested().db.txns().unrecorded_aborts();
        let failing = txn.query_text(RENAME, &[], &opts).map(drop);
        assert_eq!(Err(cause.clone()), failing, "the failing call");
        assert_eq!(1, db.tested().db.txns().unrecorded_aborts() - unrecorded);
        let later = txn.query_text("1", &[], &opts).map(drop);
        assert_eq!(Err(cause.clone()), later, "a later call");
        assert_eq!(Err(cause), txn.commit(None).map(drop), "the commit");
        let closed = Err(harness::api::windows_unwritten(&unreadable));
        assert_eq!(closed, db.close(), "the close");
    });
}

/// Returns bundle `name` pinned at [`APP`], leased for an hour.
fn leased(name: &str) -> crate::Registration {
    let file = adtb_lang::parse::parse_migration(APP, adtb_lang::parse::Options::default())
        .value
        .expect("the migration parses");
    let source = adtb_lang::evolve::Source::default()
        .migrate(&file, APP)
        .expect("the migration applies");
    let hash = crate::catalog::version_hash(&source).expect("the log resolves");
    let hash: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    crate::Registration::bundle(format!(
        "bundle {name} pins 1 ({hash}) edition \"2026-10\" lease 1h\nquery hello () -> Text = \"hi\"\n"
    ))
    .expect("the bundle parses")
}

#[test]
fn damage_met_writing_a_lapsed_lease_fails_as_storage_and_marks_nothing() {
    let mut sim = Sim::new(17, Config::default());
    run(&mut sim, |rt| {
        let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &options(2));
        let opts = CallOptions::default();
        db.query_text("set setting LeaseGrace = { grace: 60s }", &[], &opts)
            .expect("the grace is set");
        let owner = db.role_authority().session("owner").expect("the owner");
        db.role_authority()
            .register(&owner, &leased("s-1.0"))
            .expect("registered");
        adtb_testkit::common::sleep(&rt, &mut rt.io(), Duration::from_secs(7200));
        let rows = crate::testing::Object::CatalogRows;
        let pages = db.testing().pages(rows).expect("the rows heap's pages");
        for &page in &pages {
            let refused = Plant::Refuse {
                page,
                damage: Damage::Checksum,
            };
            db.testing().plant(refused).expect("planted");
        }
        let unrecorded = db.tested().db.txns().unrecorded_aborts();
        let got = db
            .query_text("set setting LeaseGrace = { grace: 100h }", &[], &opts)
            .map(drop);
        let storage = |pid: Pid| {
            Err(Error::Fatal {
                reason: FatalReason::Storage {
                    detail: format!("page {} fails its checksum", pid.0),
                },
            })
        };
        assert!(
            pages.iter().any(|&p| storage(p) == got),
            "{got:?} names no page of {pages:?}"
        );
        assert_eq!(BTreeSet::new(), db.testing().probe().marks());
        assert_eq!(0, db.tested().db.txns().unrecorded_aborts() - unrecorded);
        crate::test_world::api::close_meeting_one_of(db, &pages);
    });
}

#[test]
fn a_deployment_row_that_does_not_decode_fails_a_dump_as_storage() {
    let mut sim = Sim::new(18, Config::default());
    run(&mut sim, |rt| {
        let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &options(2));
        let bad = crate::key::Value::Sum {
            ctor: 13,
            fields: vec![
                crate::key::Value::I64(1),
                crate::key::Value::I64(1),
                crate::key::Value::I64(7),
                crate::key::Value::Text("t".to_owned()),
            ],
        };
        db.testing()
            .plant(Plant::Insert {
                heap: crate::testing::Object::CatalogRows,
                rows: vec![vec![bad]],
            })
            .expect("planted");
        let got = db
            .query_text("dump to \"d\"", &[], &CallOptions::default())
            .map(drop);
        let storage = Error::Fatal {
            reason: FatalReason::Storage {
                detail: "registration origin 7".to_owned(),
            },
        };
        assert_eq!(Err(storage), got);
        assert_eq!(BTreeSet::new(), db.testing().probe().marks());
        assert_eq!(
            Err(crate::test_world::api::windows_unwritten(
                "registration origin 7"
            )),
            db.close(),
            "the close's write of the open window meets the row"
        );
    });
}

#[test]
fn a_call_meeting_a_closed_pager_is_rejected_as_closed() {
    let mut sim = Sim::new(19, Config::default());
    run(&mut sim, |rt| {
        let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &options(2));
        db.tested().pager.close();
        let got = db
            .query_text(
                r#"insert users { name: "a" }"#,
                &[],
                &CallOptions::default(),
            )
            .map(drop);
        assert_eq!(
            Err(Error::Rejected {
                reason: RejectReason::Closed
            }),
            got
        );
        *db.tested().open.write(&rt) = false;
    });
}

#[test]
fn a_closed_pager_is_rejected_as_closed_once_the_database_is_marked() {
    let mut sim = Sim::new(20, Config::default());
    run(&mut sim, |rt| {
        let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &options(2));
        db.testing()
            .plant(Plant::Mark(Quarantine::Database))
            .expect("the database is marked");
        let schema = crate::catalog::engine_schema();
        let reply = |e| {
            let mapped = db.tested().db.mapping().fail(write::Error::Transactions(e));
            Error::of_write(&db.tested().db, &schema, super::super::TxnId(7), mapped)
        };
        assert_eq!(
            Error::Rejected {
                reason: RejectReason::Closed
            },
            reply(mvcc::Error::Closed)
        );
        assert_eq!(
            Error::Fatal {
                reason: FatalReason::Quarantined {
                    what: "the database".into()
                }
            },
            reply(mvcc::Error::Exhausted)
        );
        db.close().expect("the database closes");
    });
}

const HELD: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
add type Count = { id: Key counts, n: I64 }
add relation counts : Count key id generate sequence
";

const BUMP: &str = "update c in counts set { c with n: c.n + 1 }";

/// What a call that met damage on the users heap left: its reply, a later call's in the same
/// transaction, the commit's, and whether the users heap is marked.
#[derive(Debug, PartialEq)]
struct Undone {
    reply: Result<(), Error>,
    later: Result<(), Error>,
    commit: Result<(), Error>,
    marked: bool,
}

/// Run one call of an interactive transaction: an insert into `users`, then `BUMP`, which waits
/// on another transaction, then `last`. While `BUMP` waits, every page of the users heap is
/// refused as failing its checksum and the other transaction rolls back, so `last` fails and
/// the take back of the insert meets the damage.
fn undo_meets_damage(seed: u64, last: &str) -> Undone {
    let mut sim = Sim::new(seed, Config::default());
    run(&mut sim, |rt| {
        let db = open::opened(&rt, harness::NAME, &Log::new([HELD]), &options(2));
        let opts = TxnCallOptions::default();
        db.query_text("insert counts { n: 0 }", &[], &CallOptions::default())
            .expect("a count");
        let holder = {
            let (rt, db) = (rt.clone(), db.clone());
            rt.clone().spawn("holder", move || {
                let mut holder = db.begin(&TxnOptions::default()).expect("a transaction");
                holder
                    .query_text(BUMP, &[], &TxnCallOptions::default())
                    .expect("the holder's bump");
                adtb_testkit::common::sleep(&rt, &mut rt.io(), Duration::from_secs(2));
                let users = db.testing().heap("app::users", "User").expect("the heap");
                let held: Vec<_> = db
                    .testing()
                    .versions(users, None)
                    .expect("its versions")
                    .into_iter()
                    .map(|v| (v.row.last().cloned(), v.header.writers.deleter()))
                    .collect();
                assert_eq!(
                    vec![(Some(crate::key::Value::Text("x".to_owned())), None)],
                    held,
                    "the call's insert is in place, not yet taken back"
                );
                for page in db.testing().pages(users).expect("its pages") {
                    let refused = Plant::Refuse {
                        page,
                        damage: Damage::Checksum,
                    };
                    db.testing().plant(refused).expect("planted");
                }
                holder.rollback().expect("the holder rolls back");
            })
        };
        adtb_testkit::common::sleep(&rt, &mut rt.io(), Duration::from_secs(1));
        let mut txn = db.begin(&TxnOptions::default()).expect("a transaction");
        let call = format!("insert users {{ name: \"x\" }}\n{BUMP}\n{last}");
        let reply = txn.query_text(&call, &[], &opts).map(drop);
        rt.join(holder);
        let later = txn.query_text("1", &[], &opts).map(drop);
        let commit = txn.commit(None).map(drop);
        let users = db.testing().heap("app::users", "User").expect("the heap");
        let mark = db.testing().own_mark(users).expect("its mark");
        let marked = db.testing().probe().marked(mark);
        db.close().expect("the database closes");
        Undone {
            reply,
            later,
            commit,
            marked,
        }
    })
}

/// Returns what a call ended by damage on the users heap leaves, met by its take back.
fn ended_by_damage() -> Undone {
    let quarantined = Err(Error::Fatal {
        reason: FatalReason::Quarantined {
            what: "app::users.User".into(),
        },
    });
    Undone {
        reply: quarantined.clone(),
        later: quarantined.clone(),
        commit: quarantined,
        marked: true,
    }
}

#[test]
fn a_statement_whose_take_back_meets_damage_ends_its_transaction() {
    assert_eq!(ended_by_damage(), undo_meets_damage(21, r#"fail "no""#));
}

#[test]
fn a_rollback_whose_abort_record_fails_returns_the_records_failure_open_or_expired() {
    let rolled_back = |expired: bool| {
        let mut sim = Sim::new(9, Config::default());
        run(&mut sim, |rt| {
            let db = open::opened(&rt, harness::NAME, &Log::new([APP]), &options(2));
            db.query_text(
                r#"insert users { name: "a" }"#,
                &[],
                &CallOptions::default(),
            )
            .expect("a row");
            let mut txn = db.begin(&TxnOptions::default()).expect("a transaction");
            txn.query_text(RENAME, &[], &TxnCallOptions::default())
                .expect("the rename");
            let pages = db.testing().commit_log().status().clone();
            let page = *pages.values().next_back().expect("a status page");
            let refused = Plant::Refuse {
                page,
                damage: Damage::Unreadable,
            };
            db.testing().plant(refused).expect("planted");
            if expired {
                adtb_testkit::common::sleep(&rt, &mut rt.io(), Duration::from_secs(5));
            }
            (txn.rollback(), db.close(), page.0)
        })
    };
    for expired in [false, true] {
        let (got, closed, page) = rolled_back(expired);
        let unreadable = format!("page {page} is unreadable");
        let record = Error::Fatal {
            reason: FatalReason::Storage {
                detail: unreadable.clone(),
            },
        };
        let unwritten = Err(harness::api::windows_unwritten(&unreadable));
        assert_eq!(
            (Err(record), unwritten),
            (got, closed),
            "expired: {expired}"
        );
    }
}

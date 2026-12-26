//! What a call answers whose failure meets damage or a closed pager.

use std::collections::BTreeSet;
use std::time::Duration;

use adtb_sim::{Config, Sim};
use adtb_testkit::process::run;

use crate::test_world as harness;
use crate::test_world::open::{self, options};
use crate::testing::Plant;
use crate::{CallOptions, Error, FatalReason, Log, RejectReason};
use crate::{mvcc, write};
use adtb_store::storage::{Damage, Pid, Quarantine};

const APP: &str = r"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence
";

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
        adtb_testkit::common::sleep(&rt, Duration::from_secs(7200));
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
                    detail: format!("page {} fails its checksum", pid.get()),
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
            Error::of_write(
                &db.tested().db,
                &schema,
                super::super::TxnId::from_raw(7),
                mapped,
            )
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

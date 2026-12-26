//! A statement that fails under an interactive transaction and meets damage as its writes are taken
//! back.

use std::time::Duration;

use adtb_sim::{Config, Sim};
use adtb_testkit::process::run;

use adtb::runtime::Threads as _;
use adtb::testing::Plant;
use adtb::{CallOptions, Error, FatalReason, Log, TxnCallOptions, TxnOptions};
use adtb_simkit::open::{self, options};
use adtb_store::storage::Damage;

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
        let db = open::opened(
            &rt,
            adtb_store::test_world::NAME,
            &Log::new([HELD]),
            &options(2),
        );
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
                adtb_testkit::common::sleep(&rt, Duration::from_secs(2));
                let users = db.testing().heap("app::users", "User").expect("the heap");
                let held: Vec<_> = db
                    .testing()
                    .versions(users, None)
                    .expect("its versions")
                    .into_iter()
                    .map(|v| (v.row.last().cloned(), v.header.writers.deleter()))
                    .collect();
                assert_eq!(
                    vec![(Some(adtb::key::Value::Text("x".to_owned())), None)],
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
        adtb_testkit::common::sleep(&rt, Duration::from_secs(1));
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

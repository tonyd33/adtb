//! Contract: `explain analyze` of a write tells a role without `monitor` nothing of the values and
//! rows it may not read: its whole answer is the same whatever they are. A role holding `monitor`
//! sees how many rows the change set deletes and inserts.

use adtb::{CallOptions, Capability, Database, Log, TaskOptions, Value};
use adtb_sim::SimRuntime;
use adtb_simkit::open::{self, options};
use adtb_testkit::process::once;

use crate::server_binding::finish;

const SCHEMA: &str = "module app
add module app
add type Account = { id: I64, pin: I64 }
add relation accounts : Account key id
add type Card = { id: I64, account: Key accounts on delete cascade }
add relation cards : Card key id index (account)
";
const GRANTS: &str = "module app
grant read accounts (id), update accounts (pin), delete accounts to plain
grant read accounts (id), update accounts (pin), delete accounts to monitor
";

/// The rows a change set deletes from and inserts into each constructor relation.
type Counts = &'static [(&'static str, i64, i64)];

/// Each write with the count of rows deleted and inserted that its change set holds in the first
/// and in the second of the worlds `worlds` opens.
const WRITES: [(&str, [Counts; 2]); 3] = [
    (
        "update a in accounts where a.id == 1 set Account { a with pin: 11 }",
        [&[], &[("accounts.Account", 1, 1)]],
    ),
    (
        "delete a in accounts where a.id == 1",
        [
            &[("accounts.Account", 1, 0)],
            &[("accounts.Account", 1, 0), ("cards.Card", 2, 0)],
        ],
    ),
    (
        "update a in accounts set Account { a with pin: 22 }",
        [&[("accounts.Account", 1, 1)], &[]],
    ),
];

/// Returns a database for each of two states that differ only in pins and cards.
fn worlds(rt: &SimRuntime) -> [Database<SimRuntime>; 2] {
    let rows = [
        "insert accounts { id: 1, pin: 11 }",
        "insert accounts { id: 1, pin: 22 }\n\
         insert cards { id: 1, account: accounts.key(1) }\n\
         insert cards { id: 2, account: accounts.key(1) }",
    ];
    ["first.adt", "second.adt"].map(|name| {
        let at = |log: &[&str]| {
            let log = Log::new(log.iter().copied());
            open::open(rt, name, &log, &options(2)).expect("the database opens")
        };
        let db = at(&[SCHEMA]);
        for role in ["plain", "monitor"] {
            db.role_authority().create_role(role).expect("the role");
        }
        db.close().expect("it closes");
        let db = at(&[SCHEMA, GRANTS]);
        let authority = db.role_authority();
        let grant = |role, capability| {
            let granted = authority.grant_capability(role, capability, false);
            granted.expect("the grant");
        };
        grant("plain", Capability::Adhoc);
        grant("monitor", Capability::Adhoc);
        grant("monitor", Capability::Monitor);
        let rows = rows[usize::from(name == "second.adt")];
        db.query_text(rows, &[], &CallOptions::default())
            .expect("the rows");
        db
    })
}

fn analyzed(rt: &SimRuntime, db: &Database<SimRuntime>, role: &str, write: &str) -> Vec<String> {
    let session = db.role_authority().session(role).expect("a session");
    let text = format!("explain analyze {write}");
    let task = session.submit_text(&text, &[], TaskOptions::default());
    let (rows, _) = finish(rt, &task.expect("it is admitted")).expect("it runs");
    rows
}

#[test]
fn explain_analyze_of_a_write_answers_a_role_without_monitor_alike_whatever_is_hidden() {
    once(5700, |rt| {
        let worlds = worlds(&rt);
        for (write, changes) in WRITES {
            let plain = [0, 1].map(|at| analyzed(&rt, &worlds[at], "plain", write));
            assert_eq!(plain[0], plain[1], "{write}");
            let withheld = format!("{:?}", Value::tag(0));
            let prefix = format!("Record([{withheld}, {withheld}, ");
            assert!(plain[0][0].starts_with(&prefix), "{write}: {plain:?}");
            for (db, change) in worlds.iter().zip(changes) {
                let sizes = change.iter().map(|(relation, deleted, inserted)| {
                    Value::record(vec![
                        Value::Int(*deleted),
                        Value::Int(*inserted),
                        Value::text(relation),
                    ])
                });
                let seen = analyzed(&rt, db, "monitor", write);
                let sizes = format!("Record([{:?}, ", Value::set(sizes.collect()));
                assert!(seen[0].starts_with(&sizes), "{write}: {seen:?}");
            }
        }
    });
}

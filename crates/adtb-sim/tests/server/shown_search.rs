//! What a role is shown of rows it may not read: databases that differ only in those give it the
//! same answers.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use adtb::key::Value as Stored;
use adtb::testing::Plant;
use adtb::{
    CallOptions, Capability, Database, Error, Login, Pins, RejectReason, TaskOptions, Value,
};
use adtb_lang::types::{Base, Ty};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_simkit::api::query;
use adtb_simkit::open::options;
use adtb_testkit::common::sleep;
use adtb_testkit::process::run;
use adtb_testkit::scratch::Scratch;

use super::server_adhoc::{adhoc_at, send, session};
use super::server_binding::bundle;
use super::server_files::finish;

const SCHEMA: &str = r#"module shop
add module shop
add type Short = new Text where scalar_len(self) < 4
add type Item { id: I64, tag: Text, low: Short } = Open { body: Text } | Shut { name: Text }
add relation items : Item key id
add unique (tag) in items
add type Link = { id: I64, to: Key items, note: Text }
add relation links : Link key id
add check tagged on items (tag != "none")
add constraint joined = from l in links, i in items where l.to == key i and i.tag == "bad" select l.note
"#;

/// The fields whose value differs between databases, each as the grant that reads it.
const HIDDEN: [&str; 3] = [
    ", read items.Open (body)",
    ", read items.Shut (name)",
    ", read links",
];

/// A statement violating a constraint of each kind, by the kind's name, and the fields of
/// `HIDDEN` its whole report shows. With no text, a call of a bundle the role owns. `verify` finds
/// a row stored past a check, and comes last: it marks the indexes that lack the row.
const VIOLATING: [(&str, &str, u8); 8] = [
    (
        "key",
        r#"insert items.Open { id: 1, tag: "t", low: Short("l"), body: "b" }"#,
        0,
    ),
    (
        "unique",
        r#"insert items.Open { id: 9, tag: "two", low: Short("l"), body: "b" }"#,
        0b010,
    ),
    ("reference", "delete i in items where i.id == 1", 0b100),
    (
        "constraint",
        r#"update i in items where i.id == 1 set match i | Open o -> Open { o with tag: "bad" } | Shut s -> Shut { s with tag: "bad" }"#,
        0b100,
    ),
    (
        "check",
        r#"update i in items where i.id == 3 set match i | Open o -> Open { o with tag: "none" } | Shut s -> Shut { s with tag: "none" }"#,
        0b001,
    ),
    (
        "domain",
        r#"insert items.Open { id: 9, tag: "t", low: Short("long"), body: "b" }"#,
        0,
    ),
    ("bundle", "", 0b010),
    ("witness", "verify", 0b001),
];

/// Run `body` on the database whose field `i` of `HIDDEN` has its other value when bit `i` of
/// `secrets` is set, with a role `rN` for each subset N of `HIDDEN` it reads.
fn with<T>(secrets: u8, body: impl FnOnce(&SimRuntime, &Database<SimRuntime>) -> T) -> T {
    let mut sim = Sim::new(827, Config::default());
    run(&mut sim, |rt| {
        let db = adhoc_at(&rt, &options(2), &[SCHEMA]);
        let mut grants = "module shop\n".to_owned();
        for role in 0..8u8 {
            let (name, authority) = (format!("r{role}"), db.role_authority());
            (authority.create_role(&name))
                .and_then(|()| authority.grant_capability(&name, Capability::Adhoc, false))
                .and_then(|()| authority.grant_capability(&name, Capability::Maintain, false))
                .expect("a role");
            let read: String = (0..3)
                .filter(|i| role >> i & 1 == 1)
                .map(|i| HIDDEN[i])
                .collect();
            grants += &format!(
                "grant insert items, delete items, update items (tag), \
                 read items (id, tag, low){read} to {name} with grant option\n"
            );
        }
        db.close().expect("close");
        let db = adhoc_at(&rt, &options(2), &[SCHEMA, &grants]);
        let hidden = [("b", 0), ("n", 1), ("l", 2)].map(|(name, i)| {
            let value = ["left", "over"][usize::from(secrets >> i & 1)];
            (name, Ty::Base(Base::Text), Value::text(value))
        });
        db.query_text(
            r#"insert items.Open { id: 1, tag: "one", low: Short("a"), body: b }
insert items.Shut { id: 2, tag: "two", low: Short("b"), name: n }
insert items.Open { id: 3, tag: "three", low: Short("c"), body: b }
insert links { id: 1, to: items.key(1), note: l }"#,
            &hidden,
            &CallOptions::default(),
        )
        .expect("the rows");
        body(&rt, &db)
    })
}

/// Returns the answer to role `r0`'s call of a bundle `r{owner}` owns, which violates a unique.
fn called(rt: &SimRuntime, db: &Database<SimRuntime>, owner: u8) -> Result<Vec<String>, Error> {
    let name = format!("b{owner}-1.0");
    let text = r#"import shop
txn put () -> I64 =
  transact
    insert items.Open { id: 9, tag: "two", low: Short("l"), body: "b" }
    return 1
"#;
    let authority = db.role_authority();
    let registrant = session(db, &format!("r{owner}"));
    authority.register(&registrant, &bundle(&name, &[SCHEMA], text))?;
    authority.grant(&session(db, "owner"), &format!("grant call {name} to r0"))?;
    let binding = authority.bind(&session(db, "r0"), &name, &Pins::default())?;
    finish(rt, &binding.submit(1, Vec::new(), TaskOptions::default())?)
}

/// Contract: a violation shows a role no value of a row it may not read, and shows one that it
/// may. A call of a bundle is shown what its owner may read. `verify` is refused to a role that may
/// not read the witness it finds.
#[test]
fn a_violation_of_any_kind_answers_alike_over_rows_its_role_may_not_read() {
    let mut answers: BTreeMap<(&str, u8, u8), BTreeSet<String>> = BTreeMap::new();
    for secrets in 0..8u8 {
        with(secrets, |rt, db| {
            let heap = (db.testing().heap("shop::items", "Open")).expect("the heap");
            let body = ["left", "over"][usize::from(secrets & 1)];
            let text = ["none", "x", body].map(|text| Stored::Text(text.into()));
            let rows = vec![[Stored::I64(8)].into_iter().chain(text).collect()];
            (db.testing().plant(Plant::Insert { heap, rows })).expect("a row past the check");
            for (kind, text, _) in VIOLATING {
                // The bundle breaks the same unique as the text, and the witness is a row of bodies.
                let apart = match kind {
                    "bundle" => matches!(secrets, 0 | 2 | 7),
                    "witness" => secrets < 2,
                    _ => true,
                };
                if !apart {
                    continue;
                }
                for role in 0..8u8 {
                    let got = match text {
                        "" => called(rt, db, role),
                        text => send(rt, db, &format!("r{role}"), text),
                    };
                    let shown = match &got {
                        Err(Error::Rejected { reason }) => match reason {
                            RejectReason::Violated { .. } | RejectReason::KeyViolation { .. } => {
                                kind != "witness"
                            }
                            RejectReason::Denied { .. } => kind == "witness" && role & 3 != 3,
                            _ => false,
                        },
                        _ => kind == "witness" && role & 3 == 3,
                    };
                    assert!(shown, "{kind} as r{role}: {got:?}");
                    let seen = answers.entry((kind, role, secrets & role)).or_default();
                    seen.insert(format!("{got:?}"));
                }
            }
        });
    }
    for (at, seen) in &answers {
        assert_eq!(1, seen.len(), "{at:?}: {seen:?}");
    }
    for (kind, _, shows) in VIOLATING {
        let whole: BTreeSet<_> = (0..8)
            .filter_map(|secrets| answers.get(&(kind, 7, secrets)))
            .collect();
        assert_eq!(1 << shows.count_ones(), whole.len(), "{kind}: {whole:?}");
    }
}

/// Each event of `catalog::audit`, and each of its columns but the header's.
const EVENTS: [(&str, &str); 10] = [
    ("Login", "source listener outcome"),
    ("Grant", "statement"),
    ("Register", "bundle version"),
    ("Retire", "bundle"),
    ("SchemaOp", "version"),
    ("Call", "origin args outcome reason"),
    ("Denied", "origin"),
    ("Commit", "position origin changes"),
    ("Truncate", "through digest reached"),
    ("Export", "digest"),
];

/// Write a row of each event to the audit of `db`.
fn audited(rt: &SimRuntime, db: &Database<SimRuntime>) -> Result<(), Error> {
    drop((send(rt, db, "r0", "links"), called(rt, db, 7)));
    let authority = db.role_authority();
    authority.login(&Login {
        role: "r0",
        source: "scram",
        listener: "tls",
        failed: None,
    })?;
    query(db, "retire bundle b7-1.0");
    sleep(rt, Duration::from_millis(1100));
    query(db, "ledger digest");
    let dir = Scratch::new("shown", "audit");
    (1..100).find_map(|n| {
        let text = format!("archive audit through {n} to {:?}", dir.join("old"));
        db.query_text(&text, &[], &CallOptions::default()).ok()
    });
    authority.grant(&session(db, "owner"), "grant read catalog::audit to r0")
}

/// Contract: a role that reads the audit and not every row reads nothing in any event's row
/// that depends on the rows of user relations, and is refused each column that does.
#[test]
fn every_kind_of_audit_row_answers_alike_over_rows_its_reader_may_not_read() {
    let [one, other] = [0, 7].map(|secrets| {
        with(secrets, |rt, db| {
            audited(rt, db).expect("each event");
            let mut read = BTreeMap::new();
            for (event, columns) in EVENTS {
                let rows = query(db, &format!("catalog::audit.{event}"));
                assert!(!rows.is_empty(), "no row of {event}");
                for column in "seq at role principal".split(' ').chain(columns.split(' ')) {
                    let text = format!("from a in catalog::audit.{event} select a.{column}");
                    let got = match send(rt, db, "r0", &text) {
                        Err(Error::Rejected {
                            reason: RejectReason::Denied { .. },
                        }) => None,
                        got => Some(got.expect("it reads")),
                    };
                    read.insert(format!("{event}.{column}"), got);
                }
            }
            read
        })
    });
    assert_eq!(one, other);
    let withheld: Vec<_> = (one.iter().filter(|(_, got)| got.is_none()))
        .map(|(at, _)| at.as_str())
        .collect();
    let held = "Call.args Call.outcome Commit.changes Export.digest Truncate.digest";
    assert_eq!(held, withheld.join(" "));
}

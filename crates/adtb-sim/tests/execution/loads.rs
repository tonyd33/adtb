//! Bulk append in process over the simulator: Arrow batches pushed to the appenders of a load,
//! checked against the row types of their constructor relations, and inserted as one change set
//! at commit, all or nothing, a crash included.

use adtb_simkit::api;
use adtb_simkit::open;
use adtb_testkit::process::{once, run};

use std::sync::Arc;

use adtb::batch::BatchBuilder;
use adtb::key::Value as Stored;
use adtb::{
    ArrowSchema, CallOptions, CancelToken, Database, Error, Field, Load, LoadOptions, Log,
    RecordBatch, RejectReason,
};
use adtb_sim::{Config, Sim, SimRuntime};

use adtb_simkit::open::options;
use api::query;

const SHOP: &str = r#"module shop
add module shop
add type Customer = { id: Key customers, name: Text }
add relation customers : Customer key id generate sequence
add type Payment { id: Key payments, customer: Key customers }
  = Card { last4: Text }
  | Invoice { due: Text }
add relation payments : Payment
  key id generate sequence
  index (customer)
add type Note = { id: Key notes, body: Text, tag: Text }
add relation notes : Note key id generate sequence
  default tag = "none"
add type Stamp = { id: Key stamps, at: ZonedDateTime, day: Date }
add relation stamps : Stamp key id generate sequence
add constraint paid =
  from c in customers
  where not exists p in payments where p.customer == key c
  select c
"#;

fn log() -> Log {
    Log::new([SHOP])
}

fn reason(e: &Error) -> &RejectReason {
    match e {
        Error::Rejected { reason } => reason,
        other => panic!("not a rejection: {other:?}"),
    }
}

fn text(t: &str) -> Stored {
    Stored::Text(t.into())
}

/// Returns a batch of `rows` over the fields of `full` named in `names`, in that order.
fn batch(full: &ArrowSchema, names: &[&str], rows: &[Vec<Stored>]) -> RecordBatch {
    let fields: Vec<Field> = names
        .iter()
        .map(|n| {
            full.fields
                .iter()
                .find(|f| f.name == *n)
                .unwrap_or_else(|| panic!("the row has field {n}"))
                .clone()
        })
        .collect();
    let schema = Arc::new(ArrowSchema { fields });
    let mut b = BatchBuilder::new(schema.batch_schema());
    for r in rows {
        b.push_row(r).expect("a test row fits a batch");
    }
    RecordBatch::new(schema, b.finish()).expect("the batch is of its schema")
}

/// Push `rows` of the fields `names` to the appender of `target` in `load`.
fn push(
    load: &mut Load<'_, SimRuntime>,
    target: &str,
    names: &[&str],
    rows: &[Vec<Stored>],
) -> Result<(), Error> {
    let mut a = load.appender(target).expect("the appender");
    let b = batch(a.schema(), names, rows);
    a.push(&b)
}

/// Stage a customer of key `k` named `name` paying by card, and commit nothing yet.
fn customer(load: &mut Load<'_, SimRuntime>, k: i64, name: &str) {
    push(
        load,
        "customers",
        &["id", "name"],
        &[vec![Stored::I64(k), text(name)]],
    )
    .expect("a customer");
    push(
        load,
        "payments.Card",
        &["customer", "last4"],
        &[vec![Stored::I64(k), text("4242")]],
    )
    .expect("a card");
}

#[test]
fn an_appender_offers_the_row_type_of_its_constructor_relation() {
    once(0, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &options(4));
        let mut load = db.load(&LoadOptions::default()).expect("a load");
        let card = load.appender("payments.Card").expect("payments.Card");
        let names: Vec<&str> = card
            .schema()
            .fields
            .iter()
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(vec!["id", "customer", "last4"], names);
        let notes = load
            .appender("shop::notes")
            .expect("a qualified record relation");
        assert_eq!(3, notes.schema().fields.len());
        for (unknown, detail) in [
            ("payments", "`payments` names no constructor relation"),
            (
                "payments.Cash",
                "`payments.Cash` names no constructor relation",
            ),
            ("nothing", "`nothing` names no constructor relation"),
            (
                "nothing.Card",
                "`nothing.Card` names no constructor relation",
            ),
        ] {
            let invalid = Error::Rejected {
                reason: RejectReason::Invalid {
                    detail: detail.to_owned(),
                },
            };
            adtb_testkit::refused_as(load.appender(unknown).map(drop), &invalid, detail);
        }
    });
}

#[test]
fn a_load_into_one_relation_commits_every_row_and_fills_generated_keys_and_defaults() {
    once(1, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &options(4));
        let mut load = db.load(&LoadOptions::default()).expect("a load");
        let rows: Vec<Vec<Stored>> = (0..50).map(|i| vec![text(&format!("n{i:02}"))]).collect();
        push(&mut load, "notes", &["body"], &rows).expect("the notes push");
        push(&mut load, "notes", &["body"], &[vec![text("late")]]).expect("a second batch");
        let report = load.commit().expect("the load commits");
        assert_eq!(51, report.rows);
        assert_eq!(vec!["51"], query(&db, "count(n for n in notes)"));
        assert_eq!(
            vec![r#""none""#],
            query(&db, "from n in notes select n.tag"),
            "the default fills the field the batches leave out"
        );
        assert_eq!(
            vec!["51"],
            query(&db, "count(k for k in (from n in notes select key n))"),
            "each row draws a key of its own"
        );
    });
}

#[test]
fn equal_rows_of_a_load_are_each_inserted() {
    once(2, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &options(4));
        let mut load = db.load(&LoadOptions::default()).expect("a load");
        let same = vec![text("same")];
        push(&mut load, "notes", &["body"], &[same.clone(), same.clone()]).expect("the push");
        push(&mut load, "notes", &["body"], &[same]).expect("the push of a later batch");
        assert_eq!(3, load.commit().expect("commit").rows);
        assert_eq!(vec!["3"], query(&db, "count(n for n in notes)"));
    });
}

#[test]
fn a_load_into_several_relations_is_one_change_set_checked_at_commit() {
    once(3, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &options(4));
        let mut load = db.load(&LoadOptions::default()).expect("a load");
        customer(&mut load, 1, "ann");
        customer(&mut load, 2, "bob");
        let report = load.commit().expect("each customer lands with its payment");
        assert_eq!(4, report.rows);
        assert_eq!(
            vec![r#""ann""#, r#""bob""#],
            query(&db, "from c in customers select c.name")
        );
        assert_eq!(vec!["2"], query(&db, "count(p for p in payments.Card)"));
    });
}

#[test]
fn a_load_breaking_a_constraint_aborts_with_the_violation_and_inserts_nothing() {
    once(4, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &options(4));
        let mut load = db.load(&LoadOptions::default()).expect("a load");
        customer(&mut load, 1, "ann");
        push(
            &mut load,
            "customers",
            &["id", "name"],
            &[vec![Stored::I64(2), text("cy")]],
        )
        .expect("a customer without a payment");
        let err = load.commit().expect_err("cy has no payment");
        match reason(&err) {
            RejectReason::Violated { constraint, .. } => assert_eq!("shop::paid", constraint),
            other => panic!("{other:?}"),
        }
        assert!(query(&db, "from c in customers select c.name").is_empty());
        assert!(query(&db, "from p in payments select key p").is_empty());
    });
}

#[test]
fn two_staged_rows_with_one_key_fail_with_a_key_violation_at_commit() {
    once(5, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &options(4));
        let mut load = db.load(&LoadOptions::default()).expect("a load");
        push(
            &mut load,
            "notes",
            &["id", "body", "tag"],
            &[
                vec![Stored::I64(7), text("a"), text("x")],
                vec![Stored::I64(7), text("b"), text("x")],
            ],
        )
        .expect("rows land in staging unconstrained");
        adtb_testkit::refused_as(
            load.commit(),
            &Error::Rejected {
                reason: RejectReason::KeyViolation {
                    relation: "shop::notes".to_owned(),
                    key: "notes.key(7)".to_owned(),
                },
            },
            "`shop::notes` would hold two rows with key `notes.key(7)`",
        );
        assert!(query(&db, "from n in notes select n.body").is_empty());
    });
}

#[test]
fn a_load_across_a_rename_that_reorders_a_key_inserts_by_the_new_names_and_names_a_shared_key() {
    const PARTS: &str = "module shop\nadd type Part = { t: Text, b: Text, m: I64 }\n\
                         add relation parts : Part key (t, b, m)\n";
    const RENAME: &str = "module shop\nrename field Part.b to z\n";
    once(5, |rt| {
        let log = Log::new([SHOP, PARTS, RENAME]);
        let db = Database::open_in(rt, "app.adt", &log, &options(4)).expect("it opens");
        let row = |t: &str, z: &str, m: i64| vec![text(t), text(z), Stored::I64(m)];
        let mut load = db.load(&LoadOptions::default()).expect("a load");
        push(&mut load, "parts", &["t", "z", "m"], &[row("t1", "z1", 1)]).expect("a part");
        load.commit().expect("the load commits");
        let mut load = db.load(&LoadOptions::default()).expect("a load");
        let shared = [row("t2", "z2", 2), row("t2", "z2", 2)];
        push(&mut load, "parts", &["t", "z", "m"], &shared).expect("rows land in staging");
        let err = load.commit().expect_err("one key twice");
        assert_eq!(
            &RejectReason::KeyViolation {
                relation: "shop::parts".into(),
                key: "parts.key(t: \"t2\", z: \"z2\", m: 2)".into()
            },
            reason(&err)
        );
        let parts = query(&db, "from p in parts select p");
        assert_eq!(vec!["Part { t: \"t1\", z: \"z1\", m: 1 }"], parts);
    });
}

#[test]
fn two_identical_staged_rows_with_one_key_fail_with_a_key_violation_at_commit() {
    once(5, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &options(4));
        let mut load = db.load(&LoadOptions::default()).expect("a load");
        let row = vec![Stored::I64(7), text("a"), text("x")];
        push(
            &mut load,
            "notes",
            &["id", "body", "tag"],
            &[row.clone(), row],
        )
        .expect("rows land in staging unconstrained");
        let err = load.commit().expect_err("one key twice");
        assert_eq!(
            &RejectReason::KeyViolation {
                relation: "shop::notes".into(),
                key: "notes.key(7)".into()
            },
            reason(&err)
        );
        assert!(query(&db, "from n in notes select n.body").is_empty());
    });
}

#[test]
fn a_row_equal_to_another_once_its_default_is_filled_still_violates_the_key() {
    once(5, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &options(4));
        let mut load = db.load(&LoadOptions::default()).expect("a load");
        push(
            &mut load,
            "notes",
            &["id", "body", "tag"],
            &[vec![Stored::I64(7), text("a"), text("none")]],
        )
        .expect("a row with its tag");
        push(
            &mut load,
            "notes",
            &["id", "body"],
            &[vec![Stored::I64(7), text("a")]],
        )
        .expect("a row with the default tag");
        adtb_testkit::refused_as(
            load.commit(),
            &Error::Rejected {
                reason: RejectReason::KeyViolation {
                    relation: "shop::notes".to_owned(),
                    key: "notes.key(7)".to_owned(),
                },
            },
            "`shop::notes` would hold two rows with key `notes.key(7)`",
        );
        assert!(query(&db, "from n in notes select n.body").is_empty());
    });
}

#[test]
fn a_batch_of_another_schema_is_refused_at_push_and_stages_nothing() {
    once(6, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &options(4));
        let mut load = db.load(&LoadOptions::default()).expect("a load");
        let full = load.appender("notes").expect("notes").schema().clone();
        let wrong_type = Arc::new(ArrowSchema {
            fields: vec![Field {
                name: "body".into(),
                ty: full.fields[0].ty.clone(),
            }],
        });
        let mut b = BatchBuilder::new(wrong_type.batch_schema());
        b.push_row(&[Stored::I64(1)])
            .expect("a test row fits a batch");
        let wrong_type = RecordBatch::new(wrong_type, b.finish()).expect("a batch");
        let refused = [
            (
                batch(&full, &["tag"], &[vec![text("x")]]),
                "a batch of fields (tag) is not of the row type of shop::notes",
            ),
            (
                batch(&full, &["tag", "body"], &[vec![text("x"), text("y")]]),
                "a batch of fields (tag, body) is not of the row type of shop::notes",
            ),
            (
                wrong_type,
                "a batch of fields (body) is not of the row type of shop::notes",
            ),
        ];
        for (b, detail) in &refused {
            let mismatch = Error::Rejected {
                reason: RejectReason::SchemaMismatch {
                    detail: (*detail).to_owned(),
                },
            };
            adtb_testkit::refused_as(
                load.appender("notes").expect("notes").push(b),
                &mismatch,
                &format!("schema mismatch: {detail}"),
            );
        }
        assert_eq!(0, load.commit().expect("an empty load commits").rows);
        assert!(query(&db, "from n in notes select n.body").is_empty());
    });
}

#[test]
fn a_value_outside_its_types_domain_is_refused_at_push_and_its_bounds_load() {
    once(10, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &options(4));
        let mut load = db.load(&LoadOptions::default()).expect("a load");
        let zoned = |zone: &str| Stored::ZonedDateTime {
            local: 0,
            zone: zone.into(),
        };
        let outside = [
            (zoned("Nowhere/Zone"), Stored::Date(0), "at"),
            (zoned("UTC"), Stored::Date(-106_751_993), "day"),
            (zoned("UTC"), Stored::Date(106_751_992), "day"),
        ];
        for (at, day, field) in outside {
            let got = push(&mut load, "stamps", &["at", "day"], &[vec![at, day]]);
            let detail = format!(
                "row 0 of field {field} holds a value outside its type's domain in a batch for shop::stamps"
            );
            assert_eq!(
                Err(Error::Rejected {
                    reason: RejectReason::SchemaMismatch { detail }
                }),
                got
            );
        }
        let inside = [
            vec![zoned("UTC"), Stored::Date(-106_751_992)],
            vec![zoned("Europe/Lisbon"), Stored::Date(106_751_991)],
        ];
        push(&mut load, "stamps", &["at", "day"], &inside).expect("the bounds load");
        assert_eq!(2, load.commit().expect("commit").rows);
        let mut days = query(&db, "from s in stamps select s.day");
        days.sort();
        assert_eq!(vec!["+294247-01-10", "-290308-12-21"], days);
    });
}

#[test]
fn a_load_dropped_without_commit_discards_its_staging() {
    once(7, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &options(4));
        let mut load = db.load(&LoadOptions::default()).expect("a load");
        push(&mut load, "notes", &["body"], &[vec![text("gone")]]).expect("the push");
        drop(load);
        assert!(query(&db, "from n in notes select n.body").is_empty());
    });
}

#[test]
fn a_key_committed_after_the_load_opened_fails_it_with_a_serialization_failure() {
    once(8, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &options(4));
        let mut load = db.load(&LoadOptions::default()).expect("a load");
        push(
            &mut load,
            "notes",
            &["id", "body", "tag"],
            &[vec![Stored::I64(9), text("load"), text("x")]],
        )
        .expect("the push");
        db.query_text(
            r#"insert notes { id: notes.key(9), body: "other", tag: "y" }"#,
            &[],
            &CallOptions::default(),
        )
        .expect("another writer commits the key first");
        let err = load.commit().expect_err("the key collides");
        assert!(err.is_serialization(), "{err:?}");
        assert_eq!(
            vec![r#""other""#],
            query(&db, "from n in notes select n.body")
        );
    });
}

#[test]
fn loaded_text_is_normalized_to_nfc() {
    once(9, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &options(4));
        let mut load = db.load(&LoadOptions::default()).expect("a load");
        push(&mut load, "notes", &["body"], &[vec![text("cafe\u{301}")]]).expect("the push");
        load.commit().expect("commit");
        assert_eq!(
            vec!["1"],
            query(&db, "count(n for n in notes where n.body == \"caf\u{e9}\")")
        );
    });
}

#[test]
fn a_cancelled_load_inserts_nothing() {
    once(10, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &options(4));
        let tok = CancelToken::new();
        let mut load = db
            .load(&LoadOptions {
                cancel: Some(tok.clone()),
                ..LoadOptions::default()
            })
            .expect("a load");
        push(&mut load, "notes", &["body"], &[vec![text("a")]]).expect("the push");
        tok.cancel();
        let err = load.commit().expect_err("the load is cancelled");
        assert_eq!(&RejectReason::Cancelled, reason(&err));
        assert!(query(&db, "from n in notes select n.body").is_empty());
    });
}

/// Returns the customers and cards of the file `files` holds, reopened.
fn counts_after_restart(
    seed: u64,
    files: std::collections::BTreeMap<String, Vec<u8>>,
) -> (usize, usize) {
    let mut sim = Sim::with_files(seed, Config::default(), files);
    run(&mut sim, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &options(4));
        let customers = query(&db, "from c in customers select key c").len();
        let cards = query(&db, "from p in payments.Card select key p").len();
        (customers, cards)
    })
}

#[test]
fn a_crash_during_a_loads_commit_reopens_to_all_of_it_or_none() {
    let seed = 11;
    let mut sim = Sim::new(seed, Config::default());
    sim.record();
    run(&mut sim, |rt| {
        drop(open::opened(&rt, open::FILE, &log(), &options(4)));
    });
    let start = sim.recording().len();
    run(&mut sim, |rt| {
        let db = open::opened(&rt, open::FILE, &log(), &options(4));
        let mut load = db.load(&LoadOptions::default()).expect("a load");
        for k in 1..=40 {
            customer(&mut load, k, &format!("c{k}"));
        }
        load.commit().expect("the load commits");
    });
    let recording = sim.recording();
    let n = recording.len();
    let mut seen = Vec::new();
    for at in (start..=n).step_by((n - start).div_ceil(16).max(1)) {
        let files = recording.images(at, 1, seed + at as u64).swap_remove(0);
        let got = counts_after_restart(seed + at as u64, files);
        assert!(got == (0, 0) || got == (40, 40), "at event {at}: {got:?}");
        seen.push(got);
    }
    let files = recording.images(n, 1, seed).swap_remove(0);
    assert_eq!(
        (40, 40),
        counts_after_restart(seed, files),
        "the acknowledged load survives"
    );
    assert!(
        seen.windows(2).all(|w| w[0] <= w[1]),
        "a later event reopens to less: {seen:?}"
    );
}

//! A crash in a migration that splits or reverts: an open with the same log ends with the migration
//! applied and every row carried over.

use adtb_simkit::api;
use adtb_simkit::open;
use adtb_testkit::process::run;

use adtb::{CallOptions, Database, Log};
use adtb_sim::{Config, Sim, SimRuntime};

use adtb_simkit::open::options;
use api::query;

const SHOP: &str = r"module shop
add module shop
add type Customer = { id: Key customers, name: Text }
add relation customers : Customer key id generate sequence
add type Payment { id: Key payments, customer: Key customers }
  = Card { last4: Text }
  | Invoice { due: Text }
add relation payments : Payment
  key id generate sequence
  index (customer)
";

fn write(db: &Database<SimRuntime>, text: &str) {
    db.query_text(text, &[], &CallOptions::default())
        .unwrap_or_else(|e| panic!("`{text}` fails: {e:?}"));
}

const CUSTOMERS: &str = r#"transact
  let c = insert customers { name: "ann" }
  insert payments.Card { customer: key c, last4: "4242" }
  insert customers { name: "bob" }"#;

#[test]
fn a_crash_at_every_flush_of_a_split_reopens_to_the_split_with_every_row_routed() {
    let seed = 50;
    let split = r"module shop
split constructor Payment.Card into Visa { digits: Text } | Other { digits: Text }
  by match
    | Card { last4 } -> Visa { digits: last4 }
";
    let mut sim = Sim::new(seed, Config::default());
    sim.record();
    let mut start = 0;
    run(&mut sim, |rt| {
        let db = open::opened(&rt, open::FILE, &Log::new([SHOP]), &options(4));
        write(&db, CUSTOMERS);
        db.close().expect("the database closes");
        start = rt.recorded();
        let db = open::opened(&rt, open::FILE, &Log::new([SHOP, split]), &options(4));
        db.close().expect("the database closes");
    });
    let recording = sim.recording();
    let flushes: Vec<usize> = recording
        .flushes()
        .into_iter()
        .filter(|&f| f >= start)
        .collect();
    assert!(flushes.len() > 2, "{} flushes", flushes.len());
    for at in flushes {
        let files = recording.images(at, 1, seed + at as u64).swap_remove(0);
        let mut sim = Sim::with_files(seed + at as u64, Config::default(), files);
        run(&mut sim, |rt| {
            let db = open::opened(&rt, open::FILE, &Log::new([SHOP, split]), &options(4));
            assert_eq!(
                vec![r#""4242""#],
                query(&db, "from p in payments.Visa select p.digits"),
                "after a crash at event {at}"
            );
            assert_eq!(
                2,
                query(&db, "from c in customers select c.name").len(),
                "after a crash at event {at}"
            );
        });
    }
}

#[test]
fn a_crash_at_every_flush_of_a_revert_with_a_fill_reopens_to_the_revert_with_its_fill() {
    let seed = 69;
    let drop_field = "module shop\ndrop field Payment.Card.last4\n";
    let revert = "module shop\nrevert 0002\n  fill Payment.Card.last4 = \"0000\"\n";
    let mut sim = Sim::new(seed, Config::default());
    sim.record();
    let mut start = 0;
    run(&mut sim, |rt| {
        let db = open::opened(&rt, open::FILE, &Log::new([SHOP]), &options(4));
        write(&db, CUSTOMERS);
        db.close().expect("the database closes");
        let db = open::opened(&rt, open::FILE, &Log::new([SHOP, drop_field]), &options(4));
        db.close().expect("the database closes");
        start = rt.recorded();
        let db = open::opened(
            &rt,
            open::FILE,
            &Log::new([SHOP, drop_field, revert]),
            &options(4),
        );
        db.close().expect("the database closes");
    });
    let recording = sim.recording();
    let flushes: Vec<usize> = recording
        .flushes()
        .into_iter()
        .filter(|&f| f >= start)
        .collect();
    assert!(flushes.len() > 2, "{} flushes", flushes.len());
    for at in flushes {
        let files = recording.images(at, 1, seed + at as u64).swap_remove(0);
        let mut sim = Sim::with_files(seed + at as u64, Config::default(), files);
        run(&mut sim, |rt| {
            let db = open::opened(
                &rt,
                open::FILE,
                &Log::new([SHOP, drop_field, revert]),
                &options(4),
            );
            assert_eq!(
                vec![r#""0000""#],
                query(&db, "from p in payments.Card select p.last4"),
                "after a crash at event {at}"
            );
        });
    }
}

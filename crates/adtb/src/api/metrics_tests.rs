use std::collections::BTreeSet;
use std::time::UNIX_EPOCH;

use adtb_sys::os::{Backend, OsRuntime};
use adtb_testkit::scratch::Scratch;

use crate::exec::Val;

use super::super::{CallOptions, CreateOptions, Database, Log, OpenOptions};

const SHOP: &str = r"module shop
add module shop
add type Payment { id: Key payments }
  = Card { last4: Text }
  | Invoice { due: Text }
add relation payments : Payment key id generate sequence
";

const STATS: &str = "from s in sys::ctor_stats, r in catalog::relations, c in catalog::constructors \
    where s.relation == key r and s.ctor == key c \
    select { a: r.module ++ \"::\" ++ r.name, b: c.name, c: s.live_rows, d: s.dead_versions, \
             e: s.serialization_failures, f: s.quarantined, g: s.last_vacuum }";

fn run(db: &Database<OsRuntime>, text: &str) -> Vec<Val> {
    let mut results = db
        .query_text(text, &[], &CallOptions::default())
        .expect("the text runs");
    results.pop().map_or_else(Vec::new, |last| {
        last.collect::<Result<_, _>>().expect("every row reads")
    })
}

/// Returns each constructor relation `db.metrics()` counts, as `STATS` selects its row.
fn metrics(db: &Database<OsRuntime>) -> BTreeSet<Val> {
    (db.metrics().ctors().iter())
        .map(|c| {
            let micros = |t: std::time::SystemTime| {
                let since = t
                    .duration_since(UNIX_EPOCH)
                    .expect("a vacuum after the epoch");
                Val::Instant(i64::try_from(since.as_micros()).expect("an instant in range"))
            };
            Val::Record(
                vec![
                    Val::text(c.relation()),
                    Val::text(c.ctor()),
                    Val::Int(i64::try_from(c.live_rows()).expect("a count in range")),
                    Val::Int(i64::try_from(c.dead_versions()).expect("a count in range")),
                    Val::Int(i64::try_from(c.serialization_failures()).expect("a count in range")),
                    Val::bool(c.quarantined()),
                    c.last_vacuum()
                        .map_or_else(Val::none, |t| Val::some(micros(t))),
                ]
                .into(),
            )
        })
        .collect()
}

/// `Database::metrics` reports, read with no write or vacuum in progress, the rows of `sys::ctor_stats`
/// of every constructor relation, and the live rows the writes left.
#[test]
fn metrics_agree_with_ctor_stats_read_while_no_vacuum_runs() {
    let scratch = Scratch::new("metrics", "agree");
    let rt = OsRuntime::new(scratch.path(), Backend::Pool { threads: 1 });
    let options = OpenOptions {
        create: Some(CreateOptions::default()),
        workers: Some(1),
        pool_bytes: Some(4 * 1024 * 1024),
        ..OpenOptions::default()
    };
    let db = Database::open_in(rt, "m.adt", &Log::new([SHOP]), &options).expect("the file opens");
    run(&db, "insert payments.Card { last4: \"1234\" }");
    run(&db, "insert payments.Card { last4: \"5678\" }");
    run(&db, "insert payments.Invoice { due: \"May\" }");
    run(&db, "delete p in payments.Card where p.last4 == \"1234\"");
    run(&db, "vacuum payments");
    run(&db, "insert payments.Invoice { due: \"June\" }");
    run(&db, "delete p in payments.Invoice where p.due == \"May\"");
    // A background vacuum of a catalog relation changes its row between two reads.
    let (stats, metrics) = (0..20)
        .find_map(|_| {
            let before = metrics(&db);
            let stats: BTreeSet<Val> = run(&db, STATS).into_iter().collect();
            (metrics(&db) == before).then_some((stats, before))
        })
        .expect("no vacuum runs between two metrics reads in 20 tries");
    assert_eq!(stats, metrics);
    let payments: Vec<(String, u64, bool)> = (db.metrics().ctors().iter())
        .filter(|c| c.relation() == "shop::payments")
        .map(|c| {
            (
                c.ctor().to_owned(),
                c.live_rows(),
                c.last_vacuum().is_some(),
            )
        })
        .collect();
    assert_eq!(
        vec![
            ("Card".to_owned(), 1, true),
            ("Invoice".to_owned(), 1, true)
        ],
        payments
    );
    db.close().expect("the database closes");
}

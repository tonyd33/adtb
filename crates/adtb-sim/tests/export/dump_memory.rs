//! A dump, a restore and an online compaction on a real file hold memory bounded by their call's
//! grant, not by the rows of the database: each at n rows and at 2n holds no more than at a
//! handful of rows plus the stated bound, and little more at 2n than at n, while the dumped rows
//! at n pass twice that bound.

use adtb::{
    ArchiveTarget, CallOptions, CreateOptions, Log, OpenOptions, QueryMemory, RestorePoint,
};
use adtb_testkit::scratch::Scratch;

const APP: &str = "module app
add module app
add type Item = { id: I64, body: Text }
add relation items : Item key id
";

/// The memory grant of each call of a dump or restore under test.
const GRANT: u64 = 256 << 10;

/// The rows of the smaller database; the larger holds twice as many.
const N: usize = 1 << 14;

/// The rows of the database every measure is taken against.
const FEW: usize = 4;

/// The bytes a dump or restore may hold past what it holds over [`FEW`] rows: its grant, the
/// buffers of a spill merge of 64 runs and of one spill write, read and written in chunks of
/// 8 KiB, the buffers of two open entries of 2 × 64 KiB and a region each, and one record batch
/// of at most 64 KiB of weight in its rows, its columns and its bytes.
const BOUND: usize =
    GRANT as usize + (64 + 2) * 2 * 8192 + 2 * (2 * (64 << 10) + 4096) + 3 * (64 << 10);

fn options(grant: Option<u64>) -> OpenOptions {
    OpenOptions {
        create: Some(CreateOptions::default()),
        workers: Some(2),
        query_memory: QueryMemory::default()
            .with_budget(Some(256 << 20))
            .with_per_query(grant),
        ..OpenOptions::default()
    }
}

fn run(db: &adtb::Database, text: &str) {
    db.query_text(text, &[], &CallOptions::default())
        .unwrap_or_else(|e| panic!("`{text}` fails: {e:?}"));
}

/// A dump of a database of `rows` rows: the heap it held at most, the bytes of its `data/`
/// entries, and its directory, which holds the database at `app.adt` and the dump at `d`.
struct Dumped {
    held: usize,
    data: u64,
    dir: Scratch,
}

fn dumped(rows: usize) -> Dumped {
    let dir = Scratch::new("dump_memory", &format!("rows-{rows}"));
    let path = dir.join("app.adt");
    let log = Log::new([APP]);
    let body = "x".repeat(160);
    {
        let db = adtb::open(&path, &log, &options(None)).expect("create");
        run(&db, &format!(r#"insert items {{ id: 0, body: "{body}" }}"#));
        let mut n = 1;
        while n < rows {
            let step = n.min(rows - n);
            run(
                &db,
                &format!(
                    "insert items from (from i in items where i.id < {step} select {{ id: i.id + {n}, body: i.body }})"
                ),
            );
            n += step;
        }
        db.close().expect("close");
    }
    let db = adtb::open(&path, &log, &options(Some(GRANT))).expect("reopen");
    let target = dir.join("d");
    adtb_heap_cap::take_peak();
    let before = adtb_heap_cap::live();
    run(&db, &format!("dump to \"{}\"", target.display()));
    let held = adtb_heap_cap::take_peak().saturating_sub(before);
    db.close().expect("close");
    let data = std::fs::read_dir(target.join("data"))
        .expect("the dump's data")
        .map(|e| e.expect("an entry").metadata().expect("its size").len())
        .sum();
    Dumped { held, data, dir }
}

/// Returns the rows `text` reads in `db`, each printed.
fn printed(db: &adtb::Database, text: &str) -> Vec<String> {
    db.query_text(text, &[], &CallOptions::default())
        .unwrap_or_else(|e| panic!("`{text}` fails: {e:?}"))
        .remove(0)
        .map(|r| format!("{:?}", r.expect("a row")))
        .collect()
}

/// Assert that the database at `path` holds `rows` items.
#[track_caller]
fn assert_holds(path: &std::path::Path, rows: usize) {
    let db = adtb::open(path, &Log::new([APP]), &options(None)).expect("the copy opens");
    let counted = printed(&db, "count(i for i in items)");
    assert_eq!(
        vec![format!("Int({rows})")],
        counted,
        "the copy holds every row"
    );
    db.close().expect("close");
}

/// Returns the heap `f` held at most past what was live before it.
fn peak(f: impl FnOnce()) -> usize {
    adtb_heap_cap::take_peak();
    let before = adtb_heap_cap::live();
    f();
    adtb_heap_cap::take_peak().saturating_sub(before)
}

/// Returns the heap a restore of `d`'s dump held at most, once the copy holds its `rows` rows.
fn restored(d: &Dumped, rows: usize) -> usize {
    let archive = ArchiveTarget::path(d.dir.join("d")).expect("the dump's path");
    let copy = d.dir.join("copy.adt");
    let held = peak(|| {
        adtb::restore(&archive, &copy, RestorePoint::Latest, options(Some(GRANT)))
            .expect("the restore");
    });
    assert_holds(&copy, rows);
    held
}

/// Returns the heap an online compaction of `d`'s database held at most, from its command to
/// the end of its job, once the database holds its `rows` rows.
fn compacted_online(d: &Dumped, rows: usize) -> usize {
    let path = d.dir.join("app.adt");
    let db = adtb::open(&path, &Log::new([APP]), &options(Some(GRANT))).expect("reopen");
    let into = d.dir.join("online.adt");
    let jobs = "count(j for j in sys::jobs)";
    let held = peak(|| {
        run(&db, &format!("compact into \"{}\"", into.display()));
        let ended = (0..12_000).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            printed(&db, jobs) == ["Int(0)"]
        });
        assert!(ended, "the compaction ends within 240 s");
    });
    let findings = printed(&db, "count(f for f in sys::verify_findings)");
    assert_eq!(
        vec!["Int(0)".to_owned()],
        findings,
        "the compaction records no failure"
    );
    db.close().expect("close");
    assert_holds(&path, rows);
    held
}

/// Assert the heap `what` held over n rows and over 2n, with the bytes their rows dump to, past
/// `few` held over [`FEW`] rows: at most [`BOUND`] each, the dumped rows at n more than twice the
/// bound, and from n to 2n a growth under a quarter of the bytes n rows dump to.
#[track_caller]
fn assert_bounded(what: &str, few: usize, [(n, data_n), (n2, data_2n)]: [(usize, u64); 2]) {
    assert!(
        data_n > 2 * BOUND as u64 && data_2n > data_n,
        "{what}: the dumped rows ({data_n} and {data_2n} bytes) pass twice the bound {BOUND}"
    );
    for (rows, held) in [(N, n), (2 * N, n2)] {
        assert!(
            held <= few + BOUND,
            "{what} of {rows} rows holds {held} bytes, past {few} over {FEW} rows and {BOUND}"
        );
    }
    let growth = n2.saturating_sub(n) as u64;
    assert!(
        growth < data_n / 4,
        "{what} holds {growth} bytes more at {} rows than at {N}, past a quarter of {data_n}",
        2 * N
    );
}

#[test]
fn a_dump_holds_the_same_bound_at_n_and_2n_rows() {
    let few = dumped(FEW).held;
    let at = [N, 2 * N].map(|rows| {
        let d = dumped(rows);
        (d.held, d.data)
    });
    assert_bounded("a dump", few, at);
}

#[test]
fn a_restore_holds_the_same_bound_at_n_and_2n_rows() {
    let few = restored(&dumped(FEW), FEW);
    let at = [N, 2 * N].map(|rows| {
        let d = dumped(rows);
        (restored(&d, rows), d.data)
    });
    assert_bounded("a restore", few, at);
}

#[test]
fn an_online_compaction_holds_the_same_bound_at_n_and_2n_rows() {
    let few = compacted_online(&dumped(FEW), FEW);
    let at = [N, 2 * N].map(|rows| {
        let d = dumped(rows);
        (compacted_online(&d, rows), d.data)
    });
    assert_bounded("an online compaction", few, at);
}

//! A dump, a restore and an online compaction on a real file hold memory bounded by their call's
//! grant, not by the rows of the database: each at n rows and at 2n holds no more than at a
//! handful of rows plus the stated bound, and little more at 2n than at n, while the dumped rows
//! at n pass twice that bound. A dump is measured with the open of the database before it, whose
//! log holds the writes of every row, and a restore with an open of its copy.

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

/// Returns the log position of the last commit of `db`.
fn written(db: &adtb::Database) -> u64 {
    printed(db, "from c in sys::commit_times select c.position.lsn")
        .iter()
        .map(|r| r[4..r.len() - 1].parse().expect(r))
        .max()
        .expect("a commit")
}

/// A dump of a database of `rows` rows: the heap its open and it held at most, the bytes of its
/// `data/` entries, and its directory, which holds the database at `app.adt` and the dump at `d`.
struct Dumped {
    held: usize,
    data: u64,
    dir: Scratch,
}

fn dumped(rows: usize) -> Dumped {
    let dir = Scratch::new("dump_memory", &format!("rows-{rows}"));
    let path = dir.join("app.adt");
    let log = Log::new([APP]);
    let db = adtb::open(&path, &log, &options(None)).expect("create");
    printed(&db, "set setting RetentionWindow = { length: 1h }");
    printed(
        &db,
        &format!(r#"insert items {{ id: 0, body: "{}" }}"#, "x".repeat(160)),
    );
    let mut n = 1;
    while n < rows {
        let step = n.min(rows - n);
        let before = written(&db);
        printed(
            &db,
            &format!(
                "insert items from (from i in items where i.id < {step} select {{ id: i.id + {n}, body: i.body }})"
            ),
        );
        n += step;
        assert!(
            step < N / 2 || written(&db) - before > BOUND as u64,
            "an insert of {step} rows logs past {BOUND} bytes, past the 256 KiB a call's page changes leave unforced"
        );
    }
    db.close().expect("close");
    let target = dir.join("d");
    let held = peak(|| {
        let db = adtb::open(&path, &log, &options(Some(GRANT))).expect("reopen");
        printed(&db, &format!("dump to \"{}\"", target.display()));
        db.close().expect("close");
    });
    let data = std::fs::read_dir(target.join("data"))
        .expect("the dump's data")
        .map(|e| e.expect("an entry").metadata().expect("its size").len())
        .sum();
    Dumped { held, data, dir }
}

/// Returns the rows `text` reads in `db`, each printed.
fn printed(db: &adtb::Database, text: &str) -> Vec<String> {
    db.query_text(text, &[], &CallOptions::default())
        .expect(text)
        .items
        .into_iter()
        .flatten()
        .map(|r| format!("{:?}", r.expect("a row")))
        .collect()
}

/// Assert that the database at `path` holds `rows` items.
#[track_caller]
fn assert_holds(path: &std::path::Path, rows: usize) {
    let db = adtb::open(path, &Log::new([APP]), &options(None)).expect("the copy opens");
    assert_eq!(
        [format!("Int({rows})")],
        printed(&db, "count(i for i in items)")[..],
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

/// Returns the heap a restore of `d`'s dump and an open of the copy held at most, once the copy
/// holds its `rows` rows.
fn restored(d: &Dumped, rows: usize) -> usize {
    let copy = d.dir.join("copy.adt");
    let held = peak(|| {
        adtb::restore(
            &ArchiveTarget::path(d.dir.join("d")).expect("the dump's path"),
            &copy,
            RestorePoint::Latest,
            options(Some(GRANT)),
        )
        .expect("the restore");
        adtb::open(&copy, &Log::new([APP]), &options(None))
            .expect("the copy opens")
            .close()
            .expect("close");
    });
    assert_holds(&copy, rows);
    held
}

/// Returns the heap an online compaction of `d`'s database held at most, from its command to
/// the end of its job, once the database holds its `rows` rows.
fn compacted_online(d: &Dumped, rows: usize) -> usize {
    let path = d.dir.join("app.adt");
    let db = adtb::open(&path, &Log::new([APP]), &options(Some(GRANT))).expect("reopen");
    let held = peak(|| {
        printed(
            &db,
            &format!("compact into \"{}\"", d.dir.join("online.adt").display()),
        );
        assert!(
            (0..12_000).any(|_| {
                std::thread::sleep(std::time::Duration::from_millis(20));
                printed(&db, "count(j for j in sys::jobs)") == ["Int(0)"]
            }),
            "the compaction ends within 240 s"
        );
    });
    assert_eq!(
        ["Int(0)"],
        printed(&db, "count(f for f in sys::verify_findings)")[..],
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
fn a_dump_and_the_open_before_it_hold_the_same_bound_at_n_and_2n_rows() {
    let few = dumped(FEW).held;
    let at = [N, 2 * N].map(|rows| {
        let d = dumped(rows);
        (d.held, d.data)
    });
    assert_bounded("a dump", few, at);
}

#[test]
fn a_restore_and_an_open_of_its_copy_hold_the_same_bound_at_n_and_2n_rows() {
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

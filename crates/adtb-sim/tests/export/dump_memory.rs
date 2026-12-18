//! A dump and a restore on a real file hold memory bounded by their call's grant, not by the
//! rows of the database: each at n rows and at 2n holds no more than at a handful of rows plus
//! the stated bound, while the dumped rows at n are several times that bound.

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

/// Returns the heap a restore of `d`'s dump held at most, once the copy holds its `rows` rows.
fn restored(d: &Dumped, rows: usize) -> usize {
    let archive = ArchiveTarget::path(d.dir.join("d")).expect("the dump's path");
    let copy = d.dir.join("copy.adt");
    adtb_heap_cap::take_peak();
    let before = adtb_heap_cap::live();
    adtb::restore(&archive, &copy, RestorePoint::Latest, options(Some(GRANT)))
        .expect("the restore");
    let held = adtb_heap_cap::take_peak().saturating_sub(before);
    let db = adtb::open(&copy, &Log::new([APP]), &options(None)).expect("the copy opens");
    let counted = db
        .query_text("count(i for i in items)", &[], &CallOptions::default())
        .expect("the count")
        .remove(0)
        .map(|r| format!("{:?}", r.expect("a row")))
        .collect::<Vec<_>>();
    assert_eq!(
        vec![format!("Int({rows})")],
        counted,
        "the copy holds every row"
    );
    held
}

#[test]
fn a_dump_holds_the_same_bound_at_n_and_2n_rows() {
    let few = dumped(FEW);
    for rows in [N, 2 * N] {
        let at = dumped(rows);
        assert!(
            at.data > 2 * BOUND as u64,
            "the dumped rows at {rows} ({} bytes) are several times the bound {BOUND}",
            at.data
        );
        assert!(
            at.held <= few.held + BOUND,
            "a dump of {rows} rows holds {} bytes, past {} over {FEW} rows and the bound {BOUND}",
            at.held,
            few.held
        );
    }
}

#[test]
#[ignore = "restore validates whole relations in memory until bounded validate lands, B8b"]
fn a_restore_holds_the_same_bound_at_n_and_2n_rows() {
    let few = restored(&dumped(FEW), FEW);
    for rows in [N, 2 * N] {
        let d = dumped(rows);
        assert!(
            d.data > 2 * BOUND as u64,
            "the dumped rows at {rows} ({} bytes) are several times the bound {BOUND}",
            d.data
        );
        let held = restored(&d, rows);
        assert!(
            held <= few + BOUND,
            "a restore of {rows} rows holds {held} bytes, past {few} over {FEW} rows and the bound {BOUND}"
        );
    }
}

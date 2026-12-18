//! A database on a real file under the host's runtime, with no simulator.

use std::path::{Path, PathBuf};

use adtb_testkit::scratch::Scratch;

use crate::catalog::Catalog;
use crate::verify;
use adtb_lang::schema::ValueDef;
use adtb_store::storage::{OpenError, Options, Pager};
use adtb_sys::os::{Backend, OsRuntime};

const SCHEMA: &str = r"module shop
add module shop
add type Customer = { id: Key customers, name: Text }
add relation customers : Customer key id generate sequence
add type Payment { id: Key payments, customer: Key customers }
  = Card { last4: Text }
  | Invoice { due: Text }
add relation payments : Payment key id generate uuidv7
";

fn options() -> Options {
    Options {
        page_size: 4096,
        log_block: 4096,
        segment_size: 256 * 1024,
        pool_frames: 64,
        atomic_page_writes: false,
        ..Options::new("shop.adt")
    }
}

fn scratch(name: &str) -> Scratch {
    Scratch::new("real_file", name)
}

fn runtime(dir: &Path) -> OsRuntime {
    OsRuntime::new(dir, Backend::Pool { threads: 4 })
}

/// Returns the files under `dir` this process holds open.
fn fds_under(dir: &Path) -> Vec<PathBuf> {
    let dir = dir.canonicalize().expect("the directory");
    std::fs::read_dir("/proc/self/fd")
        .expect("the process's descriptors")
        .filter_map(|e| std::fs::read_link(e.expect("a descriptor").path()).ok())
        .filter(|p| p.starts_with(&dir))
        .collect()
}

fn has_relation(catalog: &Catalog, module: &str, name: &str) -> bool {
    let schema = catalog.schema();
    let m = schema.module_named(module).expect("the module");
    matches!(
        schema.module(m).values.get(name),
        Some(ValueDef::Relation(_))
    )
}

fn migrated_database_opens_again(dir: &Path, runtime: fn(&Path) -> OsRuntime) {
    let dir = dir.to_path_buf();
    {
        let rt = runtime(&dir);
        let pager = Pager::create(rt.clone(), &options()).expect("create");
        let (mut catalog, txns) = Catalog::create(rt, &pager).expect("the catalog");
        catalog
            .migrate(&pager, &txns, SCHEMA)
            .expect("the migration applies");
    }
    assert!(dir.join("shop.adt").is_file());
    let segments = std::fs::read_dir(dir.join("shop.adt-log"))
        .expect("the log directory")
        .count();
    assert!(segments > 0, "the log has a segment");

    let rt = runtime(&dir);
    let (pager, _) = Pager::open(rt.clone(), &options()).expect("reopen");
    let (catalog, txns) = Catalog::open(rt, &pager).expect("the catalog opens");
    assert_eq!(1, catalog.source().version());
    assert!(has_relation(&catalog, "shop", "customers"));
    assert!(has_relation(&catalog, "shop", "payments"));
    let report = verify::verify(&pager, &catalog.structures().inventory(Some(&txns)));
    assert!(report.is_clean() && report.complete, "{report:#?}");
}

#[test]
fn a_migrated_database_reopens_from_its_files() {
    migrated_database_opens_again(scratch("reopen").path(), runtime);
}

#[test]
fn a_failed_open_or_create_holds_no_file_open() {
    let held = scratch("failed-open");
    let dir = held.path();
    let rt = runtime(dir);
    std::fs::write(dir.join("shop.adt"), b"").expect("an empty file");
    assert!(matches!(
        Pager::open(rt.clone(), &options()),
        Err(OpenError::NoHeader)
    ));
    assert_eq!(Vec::<PathBuf>::new(), fds_under(dir));
    std::fs::write(dir.join("shop.adt"), [1; 4096]).expect("a nonempty file");
    assert!(matches!(
        Pager::create(rt, &options()),
        Err(OpenError::Exists)
    ));
    assert_eq!(Vec::<PathBuf>::new(), fds_under(dir));
}

use adtb_sys::os::{Backend, OsRuntime};
use adtb_testkit::scratch::Scratch;

use crate::catalog::Catalog;
use crate::key::Value;
use crate::test_world::grants::deploy_fields;
use adtb_store::storage::{self, PageKind, Pager};

use super::super::{CreateOptions, Database, Log, OpenError, OpenOptions};

#[test]
fn a_migration_row_with_a_short_hash_refuses_the_open_of_a_file_with_no_scrub_cursor() {
    let scratch = Scratch::new("maintenance", "migrations");
    let rt = OsRuntime::new(scratch.path(), Backend::Pool { threads: 1 });
    let options = OpenOptions {
        create: Some(CreateOptions::default()),
        workers: Some(1),
        pool_bytes: Some(4 * 1024 * 1024),
        ..OpenOptions::default()
    };
    let pager = Pager::create(
        rt.clone(),
        &crate::api::Sized::of(&options, adtb_sys::os::host)
            .unwrap()
            .storage("m.adt")
            .unwrap(),
    )
    .unwrap();
    let (catalog, txns, _) = Catalog::open(rt, &pager).unwrap();
    deploy_fields(
        &catalog,
        &pager,
        &txns,
        "migrations",
        "Migration",
        vec![
            ("version", Value::I64(1)),
            ("hash", Value::Bytes(vec![7; 31])),
            ("text", Value::Text("create relation t".into())),
            ("applied", Value::Instant(41)),
        ],
    );
    drop(catalog);
    drop(txns);
    pager.close();
    drop(pager);
    let rt = OsRuntime::new(scratch.path(), Backend::Pool { threads: 1 });
    let detail = match Database::open_in(rt, "m.adt", &Log::default(), &options) {
        Err(OpenError::Corrupt { detail }) => detail,
        Err(other) => panic!("the open refuses as damage, not {other:?}"),
        Ok(_) => panic!("the open refuses"),
    };
    assert_eq!(
        "a row of catalog::migrations.Migration holds a hash of 31 bytes, not 32",
        detail
    );
}

/// A file whose catalog records any catalog format before this build's is refused at open naming
/// that format.
#[test]
fn a_file_of_each_older_catalog_format_is_refused_at_open_naming_its_format() {
    let scratch = Scratch::new("maintenance", "format");
    let options = OpenOptions {
        create: Some(CreateOptions::default()),
        workers: Some(1),
        pool_bytes: Some(4 * 1024 * 1024),
        ..OpenOptions::default()
    };
    let older = 1..storage::FILE_FORMAT;
    assert!(
        !older.is_empty(),
        "a format precedes {}",
        storage::FILE_FORMAT
    );
    for format in older {
        let file = format!("f{format}.adt");
        let rt = OsRuntime::new(scratch.path(), Backend::Pool { threads: 1 });
        let pager = Pager::create(
            rt.clone(),
            &crate::api::Sized::of(&options, adtb_sys::os::host)
                .unwrap()
                .storage(&file)
                .unwrap(),
        )
        .unwrap();
        let (catalog, txns, _) = Catalog::open(rt, &pager).unwrap();
        let root = pager.catalog_root();
        let edit = storage::header_edit(format, PageKind::Catalog, 0, 0);
        pager
            .update(&[root], |p| {
                p[0][storage::FIRST_EDITABLE..storage::HEADER_LEN].copy_from_slice(&edit);
            })
            .unwrap();
        drop(catalog);
        drop(txns);
        pager.close();
        drop(pager);
        let rt = OsRuntime::new(scratch.path(), Backend::Pool { threads: 1 });
        let got = Database::open_in(rt, &file, &Log::default(), &options)
            .map(|db| db.close().expect("the open file closes"));
        assert_eq!(
            Some(format!("{:?}", OpenError::FormatTooOld { format })),
            got.err().map(|e| format!("{e:?}")),
            "format {format}"
        );
    }
}

/// A file whose header records a format other than this build's is refused at open: as too new
/// naming the newer format when either recorded format is newer, else as too old naming the
/// lower. A file of this build's format opens.
#[test]
fn a_file_of_another_file_format_is_refused_at_open_naming_it() {
    let scratch = Scratch::new("maintenance", "file-format");
    let rt = || OsRuntime::new(scratch.path(), Backend::Pool { threads: 1 });
    let options = OpenOptions {
        create: Some(CreateOptions::default()),
        workers: Some(1),
        pool_bytes: Some(4 * 1024 * 1024),
        ..OpenOptions::default()
    };
    let db = Database::open_in(rt(), "f.adt", &Log::default(), &options).unwrap();
    db.close().unwrap();
    let path = scratch.path().join("f.adt");
    let created = std::fs::read(&path).unwrap();
    let f = storage::FILE_FORMAT;
    let too_new = |n: u16| OpenError::FormatTooNew {
        written_by: format!("format {n}"),
    };
    let cases = [
        (
            (f - 1, f - 1),
            Some(OpenError::FormatTooOld { format: f - 1 }),
        ),
        ((1, 1), Some(OpenError::FormatTooOld { format: 1 })),
        ((f - 1, f), Some(OpenError::FormatTooOld { format: f - 1 })),
        ((f + 1, f + 1), Some(too_new(f + 1))),
        ((f, f + 1), Some(too_new(f + 1))),
        ((f + 1, f - 1), Some(too_new(f + 1))),
        ((f, f), None),
    ];
    for ((lowest, highest), refused) in cases {
        let mut file = created.clone();
        storage::set_formats(&mut file, super::super::PAGE_SIZE as usize, lowest, highest);
        std::fs::write(&path, &file).unwrap();
        let opened = Database::open_in(rt(), "f.adt", &Log::default(), &options);
        let got = opened.map(|db| db.close().expect("the open file closes"));
        assert_eq!(
            refused.map(|e| format!("{e:?}")),
            got.err().map(|e| format!("{e:?}")),
            "formats {lowest} to {highest}"
        );
    }
}

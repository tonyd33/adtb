//! A pager on a real file under the host's runtime, with no simulator.

use std::path::PathBuf;

use adtb_sys::os::{Backend, OsRuntime};
use adtb_testkit::scratch::Scratch;

use crate::storage::{OpenError, Options, Pager};
use crate::test_world::fds_under;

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

#[test]
fn a_failed_open_or_create_holds_no_file_open() {
    let held = Scratch::new("real_file", "failed-open");
    let dir = held.path();
    let rt = OsRuntime::new(dir, Backend::Pool { threads: 4 });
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

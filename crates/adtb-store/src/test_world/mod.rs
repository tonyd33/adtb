//! Hold the page size, file name and options of pager tests, and the component world they build.

#[cfg(test)]
pub use adtb_testkit::process::finished;

use crate::runtime::Runtime;
use crate::storage::{BackupError, BackupRun, Envelope, Manifest, OpenError, Options, Pager, Pid};
use crate::testing::held_by_nothing;

pub const PAGE: usize = 4096;
pub const NAME: &str = "app.adt";

/// Returns the options of a small database file named [`NAME`] with `pool_frames` frames.
pub fn options(pool_frames: usize) -> Options {
    Options {
        page_size: PAGE as u32,
        log_block: 512,
        segment_size: 256 * 1024,
        pool_frames,
        ..Options::new(NAME)
    }
}

/// Open the pager of the file `options` name, recovering it from its log.
pub fn reopen<R: Runtime>(rt: &R, options: &Options) -> Result<Pager<R>, OpenError> {
    Pager::open(rt.clone(), options).map(|(pager, _)| pager)
}

/// Returns the envelope of a backup taken outside a database.
pub fn envelope() -> Envelope {
    Envelope {
        release: "test".into(),
        edition: "2026-10".into(),
        schema_version: 1,
        schema_hash: "00".into(),
        catalog_version: 1,
    }
}

/// Back `pager` up to `target`, calling `visit` with each page as it is first read.
pub fn backup_with<R: Runtime>(
    pager: &Pager<R>,
    target: &str,
    visit: &mut dyn FnMut(Pid, &mut [u8]) -> bool,
) -> Result<Manifest, BackupError> {
    pager.backup(
        &mut BackupRun {
            target,
            envelope: envelope(),
            visit,
            name: &|q| format!("{q:?}"),
        },
        &held_by_nothing,
    )
}

//! Hold the page size, file name and options of pager tests, and the component world they build.

#[cfg(not(test))]
mod instances;

#[cfg(test)]
pub use adtb_testkit::process::finished;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use adtb_sim::{Config, Sim};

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

/// Returns the first LSN of each segment in `log_dir`, in order.
pub fn segments(files: &BTreeMap<String, Vec<u8>>, log_dir: &str) -> Vec<u64> {
    let names = files
        .keys()
        .filter_map(|p| p.strip_prefix(&format!("{log_dir}/")));
    names
        .filter_map(|n| u64::from_str_radix(n, 16).ok())
        .collect()
}

/// Returns a simulation whose device holds the archive's root `dest`.
pub fn rooted(seed: u64, dest: &str) -> Sim {
    let root = BTreeMap::from([(format!("{dest}/keep"), Vec::new())]);
    Sim::with_files(seed, Config::default(), root)
}

/// Returns the files under `dir` this process holds open.
pub fn fds_under(dir: &Path) -> Vec<PathBuf> {
    let dir = dir.canonicalize().expect("the directory");
    std::fs::read_dir("/proc/self/fd")
        .expect("the process's descriptors")
        .filter_map(|e| std::fs::read_link(e.expect("a descriptor").path()).ok())
        .filter(|p| p.starts_with(&dir))
        .collect()
}

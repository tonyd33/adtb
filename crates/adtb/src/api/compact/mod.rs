//! Offline compaction: the rows and catalog of a closed database copied into a new file.

mod online;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use online::{CAUGHT_WHILE_WAITING, OUTPACED};

use crate::runtime::Runtime;
use adtb_store::storage::{self, BackupError};
use adtb_sys::fatal::contain;
use std::panic::AssertUnwindSafe;

use super::backup::refused;
use super::entered::Enters;
use super::statements::Refusal;
use super::{Database, Error, Log, OpenError, OpenOptions, entry};

/// Why a compaction did not finish.
#[derive(Debug)]
pub enum CompactError {
    /// The database to compact did not open.
    Open(OpenError),
    Run(Error),
}

impl std::fmt::Display for CompactError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompactError::Open(e) => e.fmt(f),
            CompactError::Run(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for CompactError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CompactError::Open(e) => std::error::Error::source(e),
            CompactError::Run(e) => std::error::Error::source(e),
        }
    }
}

/// Write every row of the database file `file` of runtime `rt`, with its catalog, constructor
/// ids, key generators and schema version, into the new database file `into`, holding `file` open
/// until `into` is published.
///
/// Fail with `Invalid` when `into` names an entry or its log directory holds one, before `file`
/// opens.
///
/// Postconditions:
/// - `file` holds the database it held, whatever the outcome.
/// - `into` names nothing, or a whole database with its log directory. A crash may leave files
///   under private names beside it.
pub fn compact_in<R: Runtime>(
    rt: R,
    file: &str,
    into: &str,
    options: &OpenOptions,
) -> Result<(), CompactError> {
    stated(|| {
        refuse_taken(&rt, into, options).map_err(CompactError::Run)?;
        let source = Database::open_in(rt.clone(), file, &Log::default(), &existing(options))
            .map_err(CompactError::Open)?;
        compacted(source, &rt, into, options)
    })
}

/// Write the database file `file` into the new file `into` as [`compact_in`] does, `file` held
/// as by one process. A relative `file` and `into` resolve against the working directory.
///
/// Fail with `Invalid` when `into` names an entry or lies on another file system than `file`.
#[cfg(target_os = "linux")]
pub fn compact(
    file: impl AsRef<std::path::Path>,
    into: impl AsRef<std::path::Path>,
    options: &OpenOptions,
) -> Result<(), CompactError> {
    let (file, into) = (file.as_ref(), into.as_ref());
    stated(|| {
        let run = |e: Error| CompactError::Run(e);
        let io = |e: std::io::Error| run(Error::invalid(format!("{}: {e}", into.display())));
        match std::fs::symlink_metadata(into) {
            Ok(_) => return Err(run(taken(&into.display().to_string()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(e)),
        }
        let source = Database::open(file, &Log::default(), &existing(options))
            .map_err(CompactError::Open)?;
        if device(file).map_err(io)? != device(nearest(into).map_err(io)?).map_err(io)? {
            return Err(run(Error::invalid(format!(
                "the compaction target `{}` is on another file system than the database",
                into.display()
            ))));
        }
        let (rt, into) = super::backup::host_runtime(into, options).map_err(run)?;
        refuse_taken(&rt, &into, options).map_err(run)?;
        compacted(source, &rt, &into, options)
    })
}

/// Returns what `body` returns, or the fatal I/O failure that stopped the file it writes.
///
/// Precondition: no call reads that file, or the caller stops with it.
pub(super) fn settled<T>(body: impl FnOnce() -> T) -> Result<T, Error> {
    contain(AssertUnwindSafe(body)).map_err(|failure| Error::stopped(&failure))
}

/// Returns the device of the file system holding `path`.
#[cfg(target_os = "linux")]
pub(super) fn device(path: &std::path::Path) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map(|m| m.dev())
}

/// Returns the nearest of `path`'s ancestors that exists, the working directory for a relative
/// path with none.
#[cfg(target_os = "linux")]
pub(super) fn nearest(path: &std::path::Path) -> std::io::Result<&std::path::Path> {
    let mut at = path.parent();
    while let Some(dir) = at {
        if dir.as_os_str().is_empty() {
            return Ok(std::path::Path::new("."));
        }
        match std::fs::metadata(dir) {
            Ok(_) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => at = dir.parent(),
            Err(e) => return Err(e),
        }
    }
    Ok(std::path::Path::new("."))
}

/// Returns `options` without a create, so an absent file fails to open.
fn existing(options: &OpenOptions) -> OpenOptions {
    OpenOptions {
        create: None,
        ..options.clone()
    }
}

pub(super) fn taken(path: &str) -> Error {
    Error::invalid(format!("the compaction target `{path}` exists"))
}

/// Fail with `Invalid` when `into` names an entry of runtime `rt`, or its log directory holds
/// one.
pub(super) fn refuse_taken<R: Runtime>(
    rt: &R,
    into: &str,
    options: &OpenOptions,
) -> Result<(), Error> {
    let log_dir = options.restore_storage(into)?.log_dir();
    storage::refuse_taken(rt, into, &log_dir).map_err(|e| match e {
        BackupError::Exists(path) => taken(&path),
        other => refused(other),
    })
}

/// Returns what `body`, a compaction of a closed file, returns, or the fatal I/O failure that
/// stopped either database.
fn stated(body: impl FnOnce() -> Result<(), CompactError>) -> Result<(), CompactError> {
    entry(|_| settled(body)).unwrap_or_else(|e| Err(CompactError::Run(e)))
}

/// Copy the open database `source` at one snapshot into the new file `into` of runtime `rt`,
/// then close `source`. Returns the copy's failure before the close's.
fn compacted<S: Runtime, R: Runtime>(
    source: Database<S>,
    rt: &R,
    into: &str,
    options: &OpenOptions,
) -> Result<(), CompactError> {
    let written = copied(&source, |copy| {
        super::dump::restore_copy(rt, copy, into, options).map(drop)
    });
    let closed = source.close();
    written.and(closed).map_err(CompactError::Run)
}

/// Returns what `build` returns given the copy of `source` at one snapshot a compaction writes,
/// with its `security` entry.
fn copied<R: Runtime, T>(
    source: &Database<R>,
    build: impl FnOnce(super::dump::Copy<'_, '_, R>) -> Result<T, Error>,
) -> Result<T, Error> {
    let e = source.engine.call()?;
    let id = e.txn_id();
    let tx = e.begin_read(id)?;
    snapshot_copy(&e, id, tx, build)
}

/// Returns what `build` returns given the copy of the engine `e` holds open at the snapshot of
/// `tx`, the read-only transaction `id`, as [`copied`] does, ending `tx` once `build` returns.
pub(super) fn snapshot_copy<R: Runtime, T>(
    e: &super::Entered<'_, R>,
    id: super::TxnId,
    tx: crate::write::Txn,
    build: impl FnOnce(super::dump::Copy<'_, '_, R>) -> Result<T, Error>,
) -> Result<T, Error> {
    let built = e.copy(id, &tx).map_err(Refusal::into_error).and_then(build);
    match built {
        Ok(t) => {
            e.db.commit(tx, crate::write::Recorded::Compaction)
                .map(|_| t)
                .map_err(|w| e.write_error(id, w))
        }
        Err(failed) => Err(crate::write::either(e.db.abandon(
            tx,
            || failed,
            |w| e.write_error(id, w),
        ))),
    }
}

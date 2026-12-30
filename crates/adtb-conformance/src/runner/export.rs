//! The place of each case's trace under the directory a parity run exports to. A trace is written
//! aside and put in its place, named by the case, once the case passed, so a trace in place is
//! whole and of the last run.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The directory of traces not yet in place, under the directory of the traces.
const ASIDE: &str = ".partial";

/// The directory that holds a file for each case left out of the wire, and so with no trace.
const LEFT: &str = ".left";

/// Record that `case` has no trace under `dir`, as it did not run over the wire.
pub(super) fn left(dir: &Path, case: &str) -> Result<(), String> {
    let at = dir.join(LEFT).join(case);
    let made = at.parent().map_or(Ok(()), fs::create_dir_all);
    (made.and_then(|()| fs::write(&at, ""))).map_err(|e| format!("{}: {e}", at.display()))
}

/// Returns whether the run that wrote the traces under `dir` left out `case`.
#[cfg(feature = "scripts")]
pub(crate) fn is_left(dir: &Path, case: &str) -> bool {
    dir.join(LEFT).join(case).is_file()
}

/// Returns the directory a case's trace is written under before it is put in place under `dir`.
pub(super) fn aside(dir: &Path) -> PathBuf {
    dir.join(ASIDE)
}

/// Remove what an earlier run left of the trace of `case`, in place under `dir` or aside.
pub(super) fn cleared(dir: &Path, case: &str) -> Result<(), String> {
    for at in [dir.join(case), aside(dir).join(case)] {
        match fs::remove_dir_all(&at) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(format!("{}: {e}", at.display()));
            }
            _ => {}
        }
    }
    let left = dir.join(LEFT).join(case);
    match fs::remove_file(&left) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(format!("{}: {e}", left.display())),
        _ => Ok(()),
    }
}

/// Put the trace of `case`, written aside, in its place under `dir`.
pub(super) fn placed(dir: &Path, case: &str) -> Result<(), String> {
    let place = dir.join(case);
    if let Some(parent) = place.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    fs::rename(aside(dir).join(case), &place).map_err(|e| format!("{}: {e}", place.display()))
}

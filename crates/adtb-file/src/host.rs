//! What a read of files asks of its caller, what fails one, and where a path of the host leads.

use std::io;
use std::path::{Component, Path, PathBuf};

use adtb_sys::runtime::{Completion, Op};

/// What a read runs its I/O through and takes its memory from.
pub trait Host {
    type Error: From<Error>;

    /// The most bytes one read takes, a whole number of the device's blocks.
    const BLOCK: usize = 256 << 10;

    /// Run `op` to completion. Fail, running none but a `Close`, when the read is to stop.
    fn run(&mut self, op: Op) -> Result<Completion, Self::Error>;

    /// Take `bytes` of memory, before they are used.
    fn take(&mut self, bytes: usize) -> Result<(), Self::Error>;

    /// Give back `bytes` of the memory taken.
    fn give(&mut self, bytes: usize);
}

/// Why a file was not read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The path, or a file it names, as the path names it, resolves outside the file roots.
    Outside(String),
    Unreadable {
        source: String,
        detail: String,
    },
    /// The file of this path changed while it was read.
    Changed(String),
    /// The format has no reader yet.
    NotYet(&'static str),
}

impl Error {
    pub(crate) fn unreadable(source: &str, detail: String) -> Error {
        Error::Unreadable {
            source: source.to_owned(),
            detail,
        }
    }
}

/// Returns `path` with `.`, `..` and every symlink of its existing prefix resolved, and whatever
/// does not exist kept as written. Fail when `path` is relative and the working directory cannot
/// be read.
pub(crate) fn resolved(path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        return Ok(canonical(path));
    }
    let dir = std::env::current_dir().map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("the working directory cannot be read: {e}"),
        )
    })?;
    Ok(canonical(&dir.join(path)))
}

/// Returns the absolute `path` with `.`, `..` and every symlink of its existing prefix resolved,
/// and whatever does not exist kept as written.
pub(crate) fn canonical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Prefix(_) | Component::RootDir => out.push(part),
            Component::Normal(name) => {
                out.push(name);
                if let Ok(real) = std::fs::canonicalize(&out) {
                    out = real;
                }
            }
        }
    }
    out
}

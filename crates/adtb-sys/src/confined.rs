//! Paths confined to the roots a configuration names, each opened beneath its root held open with
//! no symbolic link below it followed. Off Linux every confined op fails.

use std::fmt;
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

#[cfg(target_os = "linux")]
use crate::os::beneath as at;

/// A directory held open, each path of its ops resolved beneath it with no symbolic link
/// followed.
#[derive(Debug)]
pub struct Root(File);

/// Why an op beneath a [`Root`] failed.
#[derive(Debug)]
pub enum RootError {
    /// The path is absolute, ends in `.` or `..`, leaves the root or passes a symbolic link.
    Outside,
    Io(io::Error),
}

impl Root {
    fn run<T>(&self, op: impl FnOnce(&File) -> io::Result<T>) -> Result<T, RootError> {
        op(&self.0).map_err(|e| {
            if at::is_outside(&e) {
                RootError::Outside
            } else {
                RootError::Io(e)
            }
        })
    }

    /// Returns the file `path` names opened to read.
    pub fn read_only(&self, path: &str) -> Result<File, RootError> {
        self.run(|root| at::read_only(root, path))
    }

    /// Returns the path from the root of each entry of the directory `dir`.
    pub fn list(&self, dir: &str) -> Result<Vec<String>, RootError> {
        self.run(|root| at::list(root, dir))
    }

    /// Write `bytes` to a new file at `path`, which appears whole or not at all, leaving nothing
    /// else behind. Fail with `Io` when an entry of any kind has the name, a dangling symbolic
    /// link included.
    pub fn write_new(&self, path: &str, bytes: &[u8]) -> Result<(), RootError> {
        self.run(|root| at::write_new(root, path, bytes))
    }
}

/// The roots a configuration names, each resolved against a base directory made absolute where
/// they are built, and held open from its first use.
#[derive(Clone, Debug)]
pub struct Roots {
    base: Result<PathBuf, Unresolved>,
    held: Arc<[Held]>,
}

impl Default for Roots {
    fn default() -> Roots {
        Roots {
            base: Ok(PathBuf::new()),
            held: Arc::new([]),
        }
    }
}

/// The working directory a relative base resolves against could not be read.
#[derive(Clone, Debug)]
pub struct Unresolved(Arc<io::Error>);

impl fmt::Display for Unresolved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the working directory cannot be read: {}", self.0)
    }
}

#[derive(Debug)]
struct Held {
    configured: PathBuf,
    root: OnceLock<Root>,
}

/// A path below one of [`Roots`].
#[derive(Debug)]
pub struct Below<'r> {
    base: &'r Path,
    held: &'r Held,
    below: String,
}

impl Roots {
    /// Returns the roots `roots`, each relative one resolved against `base`, itself resolved
    /// against the working directory when relative.
    pub fn new(base: &Path, roots: Vec<PathBuf>) -> Roots {
        let base = if base.is_absolute() {
            Ok(base.to_owned())
        } else {
            std::env::current_dir()
                .map(|dir| dir.join(base))
                .map_err(|e| Unresolved(Arc::new(e)))
        };
        let held = roots
            .into_iter()
            .map(|configured| Held {
                configured,
                root: OnceLock::new(),
            })
            .collect();
        Roots { base, held }
    }

    /// Returns each root as configured.
    pub fn configured(&self) -> impl Iterator<Item = &Path> {
        self.held.iter().map(|h| h.configured.as_path())
    }

    /// Returns the absolute directory a relative root or path resolves against, `None` when
    /// there are no roots.
    pub fn base(&self) -> Result<Option<&Path>, Unresolved> {
        if self.held.is_empty() {
            return Ok(None);
        }
        self.base.as_deref().map(Some).map_err(Unresolved::clone)
    }

    /// Returns where `path`, resolved against the base with `..` taken as written, lies below
    /// the deepest root it lies in, `None` when it lies in none or there are no roots.
    pub fn deepest(&self, path: &str) -> Result<Option<Below<'_>>, Unresolved> {
        let Some(base) = self.base()? else {
            return Ok(None);
        };
        let at = lexical(&base.join(path));
        Ok(self
            .held
            .iter()
            .filter_map(|held| {
                let root = lexical(&base.join(&held.configured));
                let below = at.strip_prefix(root).ok()?.to_str()?.to_owned();
                Some(Below { base, held, below })
            })
            .min_by_key(|b| b.below.len()))
    }
}

impl<'r> Below<'r> {
    /// Returns the root as configured.
    pub fn configured(&self) -> &'r Path {
        &self.held.configured
    }

    /// Returns the components of the path below the root, joined by `/`.
    pub fn below(&self) -> &str {
        &self.below
    }

    /// Returns the root held open, opened at its first use with a symbolic link in its own path
    /// followed.
    pub fn root(&self) -> io::Result<&'r Root> {
        if let Some(root) = self.held.root.get() {
            return Ok(root);
        }
        let opened = Root(at::held(&self.base.join(&self.held.configured))?);
        Ok(self.held.root.get_or_init(|| opened))
    }
}

/// Returns the absolute `path` with `.` and `..` taken as written, no symlink resolved.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => out.push(part),
        }
    }
    out
}

#[cfg(not(target_os = "linux"))]
mod at {
    use std::fs::File;
    use std::io;
    use std::path::Path;

    fn unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "a path confined to a root is opened only on Linux",
        )
    }

    pub(super) fn is_outside(_: &io::Error) -> bool {
        false
    }

    pub(super) fn held(_: &Path) -> io::Result<File> {
        Err(unsupported())
    }

    pub(super) fn read_only(_: &File, _: &str) -> io::Result<File> {
        Err(unsupported())
    }

    pub(super) fn list(_: &File, _: &str) -> io::Result<Vec<String>> {
        Err(unsupported())
    }

    pub(super) fn write_new(_: &File, _: &str, _: &[u8]) -> io::Result<()> {
        Err(unsupported())
    }
}

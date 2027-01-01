//! Paths confined to the roots a configuration names, each opened beneath its root held open with
//! no symbolic link below it followed. Off Linux every confined op fails.

use std::fmt;
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

#[cfg(target_os = "linux")]
use crate::os as at;
use crate::runtime::{Op, RootId};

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

/// What a failed write left undone.
#[derive(Debug, PartialEq, Eq)]
pub enum Undone<E, F = RootError> {
    /// The file was not written whole, and the commit did not run.
    Write(F),
    /// The commit failed.
    Commit(E),
}

/// Why a write placed after its commit placed no file.
#[derive(Debug, PartialEq, Eq)]
pub enum After<E, F = RootError> {
    /// Nothing is left behind.
    Undone(Undone<E, F>),
    /// The written file could not be removed and stays at `staged`, a path from the root.
    Left {
        undone: Undone<E, F>,
        staged: String,
    },
    /// The commit succeeded, and the written file could not be renamed into place; it stays at
    /// `staged`, a path from the root.
    Unplaced { error: F, staged: String },
}

impl<E, F> After<E, F> {
    /// Returns it with each write failure `error` in place of its own and each `staged` path
    /// `place` returns of it.
    pub fn map<G>(self, error: impl Fn(F) -> G, place: impl Fn(String) -> String) -> After<E, G> {
        let undone = |u| match u {
            Undone::Write(e) => Undone::Write(error(e)),
            Undone::Commit(e) => Undone::Commit(e),
        };
        match self {
            After::Undone(u) => After::Undone(undone(u)),
            After::Left { undone: u, staged } => After::Left {
                undone: undone(u),
                staged: place(staged),
            },
            After::Unplaced { error: e, staged } => After::Unplaced {
                error: error(e),
                staged: place(staged),
            },
        }
    }
}

fn confined(e: io::Error) -> RootError {
    if at::is_outside(&e) {
        RootError::Outside
    } else {
        RootError::Io(e)
    }
}

impl Root {
    /// Returns the directory `path` held open, a symbolic link in its path followed.
    pub fn held(path: &Path) -> io::Result<Root> {
        at::held(path).map(Root)
    }

    /// Write `blocks` to a new file at `path`, which appears whole or not at all. Fail with `Io`
    /// when an entry of any kind has the name, a dangling symbolic link included, and with the
    /// failure of a block.
    pub fn write_new(
        &self,
        path: &str,
        blocks: impl IntoIterator<Item = io::Result<impl AsRef<[u8]>>>,
    ) -> Result<(), RootError> {
        let staged = at::stage(&self.0, path, blocks).map_err(|(e, _)| confined(e))?;
        at::place(&staged).map_err(|e| confined(at::remove(&staged).err().unwrap_or(e)))
    }

    /// Write `bytes` to a new file beside `path`, run `commit` once the file is written whole,
    /// and once it succeeds rename the file to `path`. Fail when an entry of any kind has the
    /// name `path`, a dangling symbolic link included, before the write or at the rename.
    ///
    /// Postconditions:
    /// - Nothing is left at `path` or beside it unless `commit` succeeds, but a file that cannot
    ///   be removed after a failure, which [`After::Left`] names.
    /// - When `commit` succeeded and the rename fails, the file stays beside `path`, and
    ///   [`After::Unplaced`] names it.
    pub fn write_new_after<E>(
        &self,
        path: &str,
        bytes: &[u8],
        commit: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), After<E>> {
        let staged = match at::stage(&self.0, path, [Ok(bytes)]) {
            Ok(staged) => staged,
            Err((e, None)) => return Err(After::Undone(Undone::Write(confined(e)))),
            Err((e, Some(staged))) => {
                return Err(After::Left {
                    undone: Undone::Write(confined(e)),
                    staged: staged.at,
                });
            }
        };
        if let Err(e) = commit() {
            return Err(match at::remove(&staged) {
                Ok(()) => After::Undone(Undone::Commit(e)),
                Err(_) => After::Left {
                    undone: Undone::Commit(e),
                    staged: staged.at,
                },
            });
        }
        at::place(&staged).map_err(|e| After::Unplaced {
            error: confined(e),
            staged: staged.at,
        })
    }
}

/// The roots a configuration names, each resolved against a base directory made absolute where
/// they are built, and held open from its first use.
#[derive(Clone, Debug)]
pub struct Roots {
    base: Result<PathBuf, Unresolved>,
    held: Arc<[Held]>,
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
    /// The root as the runtime's ops take it.
    handle: OnceLock<RootId>,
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
                handle: OnceLock::new(),
            })
            .collect();
        Roots { base, held }
    }

    /// Returns each root as configured.
    pub fn configured(&self) -> impl Iterator<Item = &Path> {
        self.held.iter().map(|h| h.configured.as_path())
    }

    /// Returns the absolute directory a relative root or path resolves against.
    pub fn base(&self) -> Result<&Path, Unresolved> {
        self.base.as_deref().map_err(Unresolved::clone)
    }

    /// Returns where `path`, resolved against the base with `..` taken as written, lies below
    /// the deepest root it lies in, `None` when it lies in none or there are no roots.
    pub fn deepest(&self, path: &str) -> Result<Option<Below<'_>>, Unresolved> {
        if self.held.is_empty() {
            return Ok(None);
        }
        let base = self.base()?;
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

    fn at(&self) -> PathBuf {
        self.base.join(&self.held.configured)
    }

    /// Returns the components of the path below the root, joined by `/`.
    pub fn below(&self) -> &str {
        &self.below
    }

    /// Returns the root the runtime holds open, `Err` the op that opens it until [`Below::hold`]
    /// gets what that op opened.
    pub fn handle(&self) -> Result<RootId, Op> {
        (self.held.handle.get().copied()).ok_or_else(|| Op::OpenRoot {
            path: self.at().to_string_lossy().into_owned(),
        })
    }

    /// Hold `opened` from now on, unless a root is held. Returns the one held.
    pub fn hold(&self, opened: RootId) -> RootId {
        *self.held.handle.get_or_init(|| opened)
    }

    /// Returns the root held open, opened at its first use with a symbolic link in its own path
    /// followed.
    pub fn root(&self) -> io::Result<&'r Root> {
        if let Some(root) = self.held.root.get() {
            return Ok(root);
        }
        let opened = Root(at::held(&self.at())?);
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

    /// No file is staged off Linux.
    #[derive(Debug)]
    pub(super) struct Staged {
        pub(super) at: String,
        never: std::convert::Infallible,
    }

    pub(super) fn stage(
        _: &File,
        _: &str,
        _: impl IntoIterator<Item = io::Result<impl AsRef<[u8]>>>,
    ) -> Result<Staged, (io::Error, Option<Staged>)> {
        Err((unsupported(), None))
    }

    pub(super) fn place(staged: &Staged) -> io::Result<()> {
        match staged.never {}
    }

    pub(super) fn remove(staged: &Staged) -> io::Result<()> {
        match staged.never {}
    }
}

//! The files of the host: which of them a path names, how one is opened, and how one is written.

use std::io;
use std::path::{Path, PathBuf};

use adtb_lang::kernel::is_pattern;
use adtb_sys::confined::{After, Root, RootError, Roots, Undone, Unresolved};
use adtb_sys::fatal::IoError;
use adtb_sys::runtime::{Done, FileId, Op, OpenFor};

use crate::host::{Error, Host, canonical, resolved};

/// The files of the file system, a relative path resolved against a directory.
#[derive(Clone, Debug)]
pub struct Disk {
    root: PathBuf,
    roots: Roots,
    exports: Roots,
}

/// Why nothing was written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The path resolves outside the roots.
    Outside(String),
    Unwritable(String),
}

/// A file of a scan, open.
#[derive(Debug)]
pub(crate) struct Open {
    pub(crate) file: FileId,
    pub(crate) len: u64,
    /// The name the path gives it.
    pub(crate) name: String,
}

impl Default for Disk {
    fn default() -> Disk {
        Disk::confined("", Vec::new(), Vec::new())
    }
}

impl Disk {
    /// Returns the disk whose confined reads stay in `roots` and confined writes in `exports`,
    /// each relative one resolved against `root`, which resolves against the working directory
    /// read here when it is relative.
    pub fn confined(root: impl Into<PathBuf>, roots: Vec<PathBuf>, exports: Vec<PathBuf>) -> Disk {
        let root = root.into();
        Disk {
            roots: Roots::new(&root, roots),
            exports: Roots::new(&root, exports),
            root,
        }
    }

    /// Returns the deepest export root `path`, resolved against `root` with `..` taken as
    /// written, lies strictly beneath, as configured, and the components of `path` below it,
    /// joined by `/`.
    pub fn export_root(&self, path: &str) -> Result<Option<(&Path, String)>, Unresolved> {
        let Some(below) = self.exports.deepest(path)? else {
            return Ok(None);
        };
        let (root, below) = (below.configured(), below.below().to_owned());
        Ok((!below.is_empty()).then_some((root, below)))
    }

    /// Returns whether a name beside `path`, resolved against `root`, lies in the export roots.
    pub fn exports_beside(&self, path: &str) -> Result<bool, Unresolved> {
        if self.exports.configured().next().is_none() {
            return Ok(false);
        }
        let base = self.exports.base()?;
        let at = canonical(&base.join(path));
        Ok(at.parent().is_some_and(|dir| {
            self.exports
                .configured()
                .any(|r| dir.starts_with(canonical(&base.join(r))))
        }))
    }

    /// Run `write` on the directory held open that a new file at `path`, resolved against `root`,
    /// is written beneath, its path from there and the directory's own. When `confined`, refuse
    /// with `Outside` a path that, `..` taken as written, lies in no export root, or that passes a
    /// symbolic link below the root it lies in; the file is created beneath that root held open,
    /// so no name changed meanwhile moves the write outside the root.
    fn beneath<T>(
        &self,
        path: &str,
        confined: bool,
        write: impl FnOnce(&Root, &str, &Path) -> T,
    ) -> Result<T, Refused> {
        let unwritable = |e: io::Error| refused(path, RootError::Io(e));
        if !confined {
            let at = resolved(&self.root.join(path)).map_err(unwritable)?;
            let (Some(dir), Some(name)) = (at.parent(), at.file_name()) else {
                return Err(Refused::Unwritable(format!("{path} names no file")));
            };
            let root = Root::held(dir).map_err(unwritable)?;
            return Ok(write(&root, &name.to_string_lossy(), dir));
        }
        let below = (self.exports.deepest(path))
            .map_err(|e| Refused::Unwritable(format!("{path}: {e}")))?
            .filter(|below| !below.below().is_empty())
            .ok_or_else(|| Refused::Outside(path.to_owned()))?;
        let dir = self.root.join(below.configured());
        Ok(write(
            below.root().map_err(unwritable)?,
            below.below(),
            &dir,
        ))
    }

    /// Write `blocks` to a new file at `path` as [`Disk::write_after`] does, with no commit.
    /// Nothing is left behind when a block or the write fails.
    pub fn write(
        &self,
        path: &str,
        blocks: impl IntoIterator<Item = io::Result<impl AsRef<[u8]>>>,
        confined: bool,
    ) -> Result<(), Refused> {
        self.beneath(path, confined, |root, below, _| {
            root.write_new(below, blocks)
        })?
        .map_err(|e| refused(path, e))
    }

    /// Write `bytes` to a new file beside `path`, resolved against `root`, run `commit`, and once
    /// it succeeds rename the file to `path`. Refuse a path that exists, even as a dangling
    /// symlink, with `Unwritable`, and when `confined` one outside the export roots with `Outside`.
    ///
    /// Postconditions:
    /// - `commit` runs only once the file is written whole, and only when nothing had the name
    ///   `path` before the write.
    /// - Nothing is left at `path` or beside it unless `commit` succeeds, but a file that cannot
    ///   be removed after a failure, which [`After::Left`] names.
    /// - When `commit` succeeded and the rename fails, the file stays beside `path`, and
    ///   [`After::Unplaced`] names it.
    pub fn write_after<E>(
        &self,
        path: &str,
        bytes: &[u8],
        confined: bool,
        commit: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), After<E, Refused>> {
        self.beneath(path, confined, |root, below, dir| {
            let placed = root.write_new_after(below, bytes, commit);
            placed.map_err(|a| a.map(|e| refused(path, e), |s| dir.join(s).display().to_string()))
        })
        .unwrap_or_else(|r| Err(After::Undone(Undone::Write(r))))
    }

    /// Run the op `op` makes of where `path` stands, beneath the file root it lies in, `..` taken
    /// as written, when `confined`. Refuse the read of `whole` with `Outside` when it lies in none
    /// or passes a symbolic link below it.
    fn reach<H: Host>(
        &self,
        host: &mut H,
        path: &str,
        whole: &str,
        confined: bool,
        op: impl FnOnce(String) -> Op,
    ) -> Result<Result<Done, IoError>, H::Error> {
        let text = |path: PathBuf| path.to_string_lossy().into_owned();
        let outside = || Error::Outside(whole.to_owned());
        let unresolved = |e: Unresolved| Error::unreadable(whole, format!("{path}: {e}"));
        if !confined {
            let at = self.roots.base().map_err(unresolved)?.join(path);
            return Ok(host.run(op(text(at.components().collect())))?.result);
        }
        let below = (self.roots.deepest(path).map_err(unresolved)?).ok_or_else(outside)?;
        let root = match below.handle() {
            Ok(root) => root,
            Err(open) => match host.run(open)?.result {
                Ok(Done::Root(opened)) => {
                    let root = below.hold(opened);
                    if root != opened {
                        host.run(Op::Close { file: opened.0 })?;
                    }
                    root
                }
                Ok(other) => unreachable!("an open of a root completed as {other:?}"),
                Err(e) => {
                    let why = format!("{}: {}", below.configured().display(), e.text());
                    return Err(Error::unreadable(whole, why).into());
                }
            },
        };
        let op = Box::new(op(below.below().to_owned()));
        match host.run(Op::Beneath { root, op })?.result {
            Err(IoError::Outside) => Err(outside().into()),
            done => Ok(done),
        }
    }

    /// Returns each name `path` may name a file by, in order.
    pub(crate) fn names<H: Host>(
        &self,
        host: &mut H,
        path: &str,
        confined: bool,
    ) -> Result<Vec<String>, H::Error> {
        if !is_pattern(path) {
            return Ok(vec![path.to_owned()]);
        }
        let mut found = candidates::<H::Error>(path, &mut |dir| {
            let listed = self.reach(host, dir, path, confined, |dir| Op::List { dir })?;
            match listed {
                Ok(Done::Listed(entries)) => {
                    let name = |e: &String| e.rsplit('/').next().unwrap_or(e).to_owned();
                    Ok(entries.iter().map(name).collect())
                }
                Ok(other) => unreachable!("a listing completed as {other:?}"),
                Err(IoError::NotFound | IoError::NotADirectory) => Ok(Vec::new()),
                Err(e) => Err(Error::unreadable(path, format!("{dir}: {}", e.text())).into()),
            }
        })?;
        found.sort();
        Ok(found)
    }

    /// Returns the file `name`, one of those `path` names, open, `None` when `path` is a pattern
    /// and the name is no file's or a directory's.
    pub(crate) fn open<H: Host>(
        &self,
        host: &mut H,
        name: String,
        path: &str,
        confined: bool,
    ) -> Result<Option<Open>, H::Error> {
        let how = OpenFor::Foreign;
        let opened = self.reach(host, &name, &name, confined, |path| Op::Open { path, how })?;
        let why = match opened {
            Ok(Done::Opened { file, len }) => return Ok(Some(Open { file, len, name })),
            Ok(other) => unreachable!("an open completed as {other:?}"),
            Err(IoError::NotFound | IoError::NotADirectory) if is_pattern(path) => return Ok(None),
            Err(why) => why,
        };
        if is_pattern(path) && why == IoError::Irregular {
            let listed = self.reach(host, &name, &name, confined, |dir| Op::List { dir })?;
            if listed != Err(IoError::NotADirectory) {
                return Ok(None);
            }
        }
        Err(Error::unreadable(&name, format!("{name}: {}", why.text())).into())
    }
}

fn refused(path: &str, e: RootError) -> Refused {
    match e {
        RootError::Outside => Refused::Outside(path.to_owned()),
        RootError::Io(e) => Refused::Unwritable(format!("{path}: {e}")),
    }
}

/// Returns each name `path` can name, by the name `path` gives it, listing with `list` the names
/// in each directory a pattern matches in, none for one that is no directory.
fn candidates<E>(
    path: &str,
    list: &mut dyn FnMut(&str) -> Result<Vec<String>, E>,
) -> Result<Vec<String>, E> {
    let mut found = vec![String::new()];
    for (i, part) in path.split('/').enumerate() {
        let mut next = Vec::new();
        for shown in found {
            let join = |name: &str| match i {
                0 => name.to_string(),
                _ => format!("{shown}/{name}"),
            };
            if !is_pattern(part) {
                next.push(join(part));
                continue;
            }
            let dir = match i {
                0 => ".",
                _ if shown.is_empty() => "/",
                _ => &shown,
            };
            let names = list(dir)?;
            let matched = (names.iter()).filter(|n| matches(part.as_bytes(), n.as_bytes()));
            next.extend(matched.map(|n| join(n)));
        }
        found = next;
    }
    Ok(found)
}

/// Returns whether `name` matches `pattern`, where `*` matches any run of bytes and `?` one.
fn matches(pattern: &[u8], name: &[u8]) -> bool {
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        match pattern.get(p) {
            Some(b'*') => {
                star = Some((p, n));
                p += 1;
            }
            Some(&c) if c == b'?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match star {
                Some((sp, sn)) => {
                    star = Some((sp, sn + 1));
                    p = sp + 1;
                    n = sn + 1;
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == b'*')
}

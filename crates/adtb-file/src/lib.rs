//! File scans: the rows of CSV and NDJSON files, read at a declared row type.

#![forbid(unsafe_code)]

#[cfg(test)]
extern crate adtb_heap_cap as _;

mod csv;
mod flat;
mod host;
mod json;

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};

use adtb_lang::kernel::{FileFormat, is_pattern};
use adtb_lang::schema::Committed;
use adtb_lang::textual::Textual;
use adtb_lang::types::Ty;
pub use adtb_sys::confined::Unresolved;
pub use adtb_sys::confined::{After, Undone};
use adtb_sys::confined::{Root, RootError, Roots};
pub use csv::Writer;
use csv::{Cells, Header, Row};
pub use flat::Flat;

/// The files a file scan reads.
pub trait Files: std::fmt::Debug + Send + Sync {
    /// Returns the files `path` names, each by its name with its contents, in name order. A
    /// component of `path` holding `*` or `?` matches every name it matches in its directory.
    fn read(&self, path: &str) -> Result<Vec<(String, Vec<u8>)>, String>;
}

/// The files of the file system, a relative path resolved against `root`.
#[derive(Clone, Debug, Default)]
pub struct Disk {
    root: PathBuf,
    roots: Roots,
    exports: Roots,
}

/// Why a confined read returned no files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The path, or a file it names, as the path names it, resolves outside the roots.
    Outside(String),
    Unreadable(String),
}

impl Disk {
    pub fn new(root: impl Into<PathBuf>) -> Disk {
        Disk {
            root: root.into(),
            roots: Roots::default(),
            exports: Roots::default(),
        }
    }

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
        let Some(base) = self.exports.base()? else {
            return Ok(false);
        };
        let at = host::canonical(&base.join(path));
        Ok(at.parent().is_some_and(|dir| {
            self.exports
                .configured()
                .any(|r| dir.starts_with(host::canonical(&base.join(r))))
        }))
    }

    /// Write `bytes` to a new file at `path`, resolved against `root`, which appears whole or not
    /// at all, leaving nothing else behind. Refuse a path that exists, even as a dangling symlink,
    /// with `Unreadable`. When `confined`, refuse with `Outside` a path that, `..` taken as
    /// written, lies in no export root, or that passes a symbolic link below the root it lies
    /// in; the file is created beneath that root held open, so no name changed meanwhile moves
    /// the write outside the root.
    pub fn write(&self, path: &str, bytes: &[u8], confined: bool) -> Result<(), Refused> {
        let unwritable = |e: std::io::Error| Refused::Unreadable(format!("{path}: {e}"));
        if !confined {
            let at = host::resolved(&self.root.join(path)).map_err(unwritable)?;
            return host::write(&at, bytes).map_err(unwritable);
        }
        let outside = || Refused::Outside(path.to_string());
        let below = self
            .exports
            .deepest(path)
            .map_err(|e| unresolved(path, &e))?
            .ok_or_else(outside)?;
        if below.below().is_empty() {
            return Err(outside());
        }
        let root = below.root().map_err(unwritable)?;
        root.write_new(below.below(), bytes).map_err(|e| match e {
            RootError::Outside => outside(),
            RootError::Io(e) => unwritable(e),
        })
    }

    /// Write `bytes` to a new file beside `path` as [`Disk::write`] would write `path`, run
    /// `commit`, and once it succeeds rename the file to `path`.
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
        let refused = |e: RootError| match e {
            RootError::Outside => Refused::Outside(path.to_string()),
            RootError::Io(e) => Refused::Unreadable(format!("{path}: {e}")),
        };
        let unwritten = |r: Refused| After::Undone(Undone::Write(r));
        let owned;
        let (root, below, dir): (&Root, String, PathBuf) = if confined {
            let outside = || unwritten(Refused::Outside(path.to_string()));
            let below = (self.exports.deepest(path))
                .map_err(|e| unwritten(unresolved(path, &e)))?
                .ok_or_else(outside)?;
            if below.below().is_empty() {
                return Err(outside());
            }
            let root = below
                .root()
                .map_err(|e| unwritten(refused(RootError::Io(e))))?;
            let dir = self.root.join(below.configured());
            (root, below.below().to_owned(), dir)
        } else {
            let io = |e| unwritten(refused(RootError::Io(e)));
            let at = host::resolved(&self.root.join(path)).map_err(io)?;
            let (Some(dir), Some(name)) = (at.parent(), at.file_name()) else {
                return Err(unwritten(Refused::Unreadable(format!(
                    "{path} names no file"
                ))));
            };
            owned = Root::held(dir).map_err(io)?;
            (&owned, name.to_string_lossy().into_owned(), dir.to_owned())
        };
        let placed = root.write_new_after(&below, bytes, commit);
        placed.map_err(|a| a.map(refused, |s| dir.join(s).display().to_string()))
    }

    /// Returns the files `path` names as [`Files::read`] does, each opened beneath the file root
    /// it lies in, `..` taken as written.
    ///
    /// Postconditions:
    /// - A path in no file root, or passing a symbolic link below the deepest root it lies in,
    ///   refuses the whole read with `Outside`, as does a directory a pattern lists outside the
    ///   roots and a symbolic link a pattern matches. With no roots, every path does.
    /// - A directory a pattern matches is no file of the read.
    pub fn read_confined(&self, path: &str) -> Result<Vec<(String, Vec<u8>)>, Refused> {
        let literal = !is_pattern(path);
        let mut found = if literal {
            vec![path.to_string()]
        } else {
            candidates(path, &mut |dir| self.file_root(dir, path)?.list(dir))?
        };
        found.sort();
        let mut out = Vec::new();
        for name in found {
            if let Some(bytes) = self.file_root(&name, &name)?.read(&name, literal)? {
                out.push((name, bytes));
            }
        }
        Ok(out)
    }

    /// Returns the deepest file root `path` lies in, held open, refusing the read of `whole`
    /// with `Outside` when it lies in none.
    fn file_root(&self, path: &str, whole: &str) -> Result<Beneath<'_>, Refused> {
        let below = self
            .roots
            .deepest(path)
            .map_err(|e| unresolved(path, &e))?
            .ok_or_else(|| Refused::Outside(whole.to_string()))?;
        let root = below
            .root()
            .map_err(|e| Refused::Unreadable(format!("{path}: {e}")))?;
        Ok(Beneath {
            root,
            below: below.below().to_owned(),
            whole: whole.to_string(),
        })
    }
}

fn unresolved(path: &str, e: &Unresolved) -> Refused {
    Refused::Unreadable(format!("{path}: {e}"))
}

/// A path below a root held open, and the path of the read it serves.
struct Beneath<'d> {
    root: &'d Root,
    below: String,
    whole: String,
}

impl Beneath<'_> {
    fn refused(&self, name: &str, e: RootError) -> Refused {
        match e {
            RootError::Outside => Refused::Outside(self.whole.clone()),
            RootError::Io(e) => Refused::Unreadable(format!("{name}: {e}")),
        }
    }

    /// Returns the name of each entry of the directory, `None` when there is none.
    fn list(&self, shown: &str) -> Listed<Refused> {
        match self.root.list(&self.below) {
            Ok(listed) => Ok(Some(
                listed
                    .into_iter()
                    .map(|e| e.rsplit('/').next().unwrap_or(&e).to_owned())
                    .collect(),
            )),
            Err(RootError::Io(e))
                if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                Ok(None)
            }
            Err(e) => Err(self.refused(shown, e)),
        }
    }

    /// Returns the bytes of the file `name`, `None` when a pattern named it and it is no file.
    fn read(&self, name: &str, literal: bool) -> Result<Option<Vec<u8>>, Refused> {
        let mut file = match self.root.read_only(&self.below) {
            Ok(file) => file,
            Err(RootError::Io(e))
                if !literal
                    && matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(self.refused(name, e)),
        };
        let unreadable = |e: std::io::Error| self.refused(name, RootError::Io(e));
        if !literal && !file.metadata().map_err(unreadable)?.is_file() {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(unreadable)?;
        Ok(Some(bytes))
    }
}

/// Files held in memory, by name.
#[derive(Clone, Debug, Default)]
pub struct InMemory {
    files: BTreeMap<String, Vec<u8>>,
}

impl InMemory {
    /// Add the file `name` holding `contents`, replacing one of that name.
    pub fn put(&mut self, name: &str, contents: impl Into<Vec<u8>>) {
        self.files.insert(name.to_string(), contents.into());
    }
}

impl Files for InMemory {
    fn read(&self, path: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
        if !is_pattern(path) {
            return match self.files.get(path) {
                Some(bytes) => Ok(vec![(path.to_string(), bytes.clone())]),
                None => Err(format!("{path}: no such file")),
            };
        }
        let parts: Vec<&str> = path.split('/').collect();
        Ok(self
            .files
            .iter()
            .filter(|(name, _)| {
                let names: Vec<&str> = name.split('/').collect();
                names.len() == parts.len()
                    && parts
                        .iter()
                        .zip(&names)
                        .all(|(p, n)| matches(p.as_bytes(), n.as_bytes()))
            })
            .map(|(name, bytes)| (name.clone(), bytes.clone()))
            .collect())
    }
}

/// The names in a directory, `None` when it does not list.
type Listed<E> = Result<Option<Vec<String>>, E>;

/// Returns each name `path` can name, by the name `path` gives it, listing with `list` the names
/// in each directory a pattern matches in, `None` for one that does not list.
fn candidates<E>(path: &str, list: &mut dyn FnMut(&str) -> Listed<E>) -> Result<Vec<String>, E> {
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
            let Some(names) = list(dir)? else {
                continue;
            };
            let matched = names
                .iter()
                .filter(|n| matches(part.as_bytes(), n.as_bytes()));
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

/// One record of a file: the file, its number from 1 among that file's records, its text as the
/// file holds it, and its row or why it does not convert.
#[derive(Clone, Debug)]
pub struct Record<V> {
    pub source: String,
    pub line: i64,
    pub raw: String,
    pub row: Result<V, String>,
}

/// A record as the file holds it, and its row or why it does not convert.
type Found<V> = (String, Result<V, String>);

/// Why a file scan read no records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The file `source` does not read as UTF-8 text in its format.
    Unreadable { source: String, detail: String },
    /// A row of the type has no form in a file, as this says.
    Formless(String),
    /// The format has no reader yet.
    NotYet(&'static str),
}

/// Returns the records of the files `path` names, in `format`, read at `row`.
pub fn records<V: Textual>(
    schema: &Committed,
    files: &dyn Files,
    format: FileFormat,
    path: &str,
    row: &Ty,
) -> Result<Vec<Record<V>>, Error> {
    let flat = Flat::of(schema, format, row).map_err(Error::Formless)?;
    let found = files.read(path).map_err(|detail| Error::Unreadable {
        source: path.to_string(),
        detail,
    })?;
    records_in(&flat, format, found)
}

/// Returns the records of `found`, each file by its name with its contents, in `format`, read by
/// `flat`, each file's records numbered from 1.
pub fn records_in<V: Textual>(
    flat: &Flat,
    format: FileFormat,
    found: Vec<(String, Vec<u8>)>,
) -> Result<Vec<Record<V>>, Error> {
    let mut out = Vec::new();
    for (source, bytes) in found {
        let unreadable = |detail: String| Error::Unreadable {
            source: source.clone(),
            detail,
        };
        let text = String::from_utf8(bytes)
            .map_err(|e| unreadable(format!("the file is not UTF-8: {e}")))?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let found = match format {
            FileFormat::Csv => csv_records(text, flat).map_err(unreadable)?,
            FileFormat::Ndjson => (text.lines().filter(|l| !l.trim().is_empty()))
                .map(|l| (l.to_owned(), json::row(l, &flat.root)))
                .collect(),
            FileFormat::Parquet => return Err(Error::NotYet("a Parquet file scan")),
            FileFormat::Arrow => return Err(Error::NotYet("an Arrow IPC file scan")),
        };
        for (line, (raw, row)) in (1..).zip(found) {
            out.push(Record {
                source: source.clone(),
                line,
                raw,
                row,
            });
        }
    }
    Ok(out)
}

/// Returns each record of `text` after its header, as the file holds it, with its row or why it
/// does not convert. Fail when the text is not CSV.
fn csv_records<V: Textual>(text: &str, flat: &Flat) -> Result<Vec<Found<V>>, String> {
    let (mut out, mut header, mut at) = (Vec::new(), None, 0);
    while at < text.len() {
        let mut cells = Cells::default();
        let rest = &text[at..];
        let end = match cells.end(rest.as_bytes()) {
            Some(end) => end,
            None => {
                cells.close();
                rest.len()
            }
        };
        if let Some(from) = cells.unclosed() {
            return Err(format!("byte {}: a quoted cell is not closed", at + from));
        }
        if let Some((from, why)) = cells.fault {
            return Err(format!("byte {}: {why}", at + from));
        }
        let record = &rest[..end];
        at += end
            + if rest[end..].starts_with("\r\n") {
                2
            } else {
                1
            };
        match &header {
            None if record.is_empty() => {}
            None => header = Some(Header::of(flat, record, &cells.cells)?),
            Some(h) if record.is_empty() && !h.empty_is_none(flat) => {}
            Some(header) => {
                let row = Row {
                    flat,
                    header,
                    record,
                    cells: &cells.cells,
                };
                out.push((record.to_owned(), row.value()));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
#[path = "tests/beneath.rs"]
mod beneath_tests;

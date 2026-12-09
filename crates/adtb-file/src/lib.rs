//! File scans: the rows of CSV and NDJSON files, read at a declared row type.

mod csv;
mod json;

use std::collections::BTreeMap;
use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::io::Write as _;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use adtb_lang::kernel::FileFormat;
use adtb_lang::schema::{Committed, TypeDefKind, prelude};
use adtb_lang::textual::{Textual, key_field_ty, key_names};
use adtb_lang::types::{Base, CtorSet, RelId, Ty};
use unicode_normalization::UnicodeNormalization;

/// The files a file scan reads.
pub trait Files: Send + Sync {
    /// Returns the files `path` names, each by its name with its contents, in name order. A
    /// component of `path` holding `*` or `?` matches every name it matches in its directory.
    fn read(&self, path: &str) -> Result<Vec<(String, Vec<u8>)>, String>;
}

/// The files of the file system, a relative path resolved against `root`.
#[derive(Clone, Debug, Default)]
pub struct Disk {
    root: PathBuf,
    roots: Vec<PathBuf>,
    exports: Vec<PathBuf>,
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
            roots: Vec::new(),
            exports: Vec::new(),
        }
    }

    /// Returns the disk whose confined reads stay in `roots`, each relative one resolved against
    /// `root`.
    #[must_use]
    pub fn within(mut self, roots: Vec<PathBuf>) -> Disk {
        self.roots = roots;
        self
    }

    /// Returns the disk whose confined writes stay in `roots`, each relative one resolved against
    /// `root`.
    #[must_use]
    pub fn exporting(mut self, roots: Vec<PathBuf>) -> Disk {
        self.exports = roots;
        self
    }

    /// Returns whether `path`, resolved against `root`, lies in the export roots.
    pub fn exports_to(&self, path: &str) -> bool {
        let at = resolved(&self.root.join(path));
        self.exports
            .iter()
            .any(|r| at.starts_with(resolved(&self.root.join(r))))
    }

    /// Returns the export root `path`, resolved against `root` with `..` taken as written, lies
    /// strictly beneath, as configured, and the components of `path` below it, joined by `/`.
    pub fn export_root(&self, path: &str) -> Option<(&Path, String)> {
        let at = lexical(&self.root.join(path));
        self.exports.iter().find_map(|r| {
            let below = at.strip_prefix(lexical(&self.root.join(r))).ok()?;
            let below = below.to_str()?.to_owned();
            (!below.is_empty()).then_some((r.as_path(), below))
        })
    }

    /// Returns whether a name beside `path`, resolved against `root`, lies in the export roots.
    pub fn exports_beside(&self, path: &str) -> bool {
        let at = resolved(&self.root.join(path));
        at.parent().is_some_and(|dir| {
            self.exports
                .iter()
                .any(|r| dir.starts_with(resolved(&self.root.join(r))))
        })
    }

    /// Write `bytes` to a new file at `path`, resolved against `root`, which appears whole or not
    /// at all, leaving nothing else behind. Refuse a path that exists, even as a dangling symlink,
    /// with `Unreadable`. When `confined`, refuse with `Outside` a path that, `..` taken as
    /// written, lies in no export root, or that passes a symbolic link below the root it lies
    /// in; the file is created from that root held open, each directory below it opened from the
    /// one above, so no name changed meanwhile moves the write outside the root.
    pub fn write(&self, path: &str, bytes: &[u8], confined: bool) -> Result<(), Refused> {
        let unwritable = |e: std::io::Error| Refused::Unreadable(format!("{path}: {e}"));
        if confined {
            let outside = || Refused::Outside(path.to_string());
            let (root, below) = self.export_root(path).ok_or_else(outside)?;
            let parts: Vec<&OsStr> = below.split('/').map(OsStr::new).collect();
            return write_beneath(&self.root.join(root), &parts, bytes).map_err(|e| match e {
                Unwritten::Linked => outside(),
                Unwritten::Io(e) => unwritable(e),
            });
        }
        let at = resolved(&self.root.join(path));
        let (partial, mut file) = unique_beside(&at).map_err(unwritable)?;
        let placed = file
            .write_all(bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| fs::hard_link(&partial, &at));
        fs::remove_file(&partial).map_err(unwritable)?;
        placed.map_err(unwritable)
    }

    /// Returns the files `path` names as [`Files::read`] does, once `..` and symlinks resolve.
    ///
    /// Postconditions:
    /// - A file resolving outside the roots, a missing one included, and a directory a pattern
    ///   would list outside them, refuse the whole read with `Outside`. With no roots, every path
    ///   does.
    /// - A directory outside the roots that a pattern matches is no file of the read.
    pub fn read_confined(&self, path: &str) -> Result<Vec<(String, Vec<u8>)>, Refused> {
        let roots: Vec<PathBuf> = self
            .roots
            .iter()
            .map(|r| resolved(&self.root.join(r)))
            .collect();
        let inside = |at: &Path| roots.iter().any(|r| at.starts_with(r));
        let named = candidates(&self.root, path, &mut |dir| {
            if inside(&resolved(dir)) {
                Ok(())
            } else {
                Err(Refused::Outside(path.to_string()))
            }
        })?;
        let literal = !path.split('/').any(is_pattern);
        let mut found = Vec::new();
        for (name, at) in named {
            let at = resolved(&at);
            if inside(&at) {
                if literal || at.is_file() {
                    found.push((name, at));
                }
            } else if literal || !at.is_dir() {
                return Err(Refused::Outside(name));
            }
        }
        found.sort();
        found
            .into_iter()
            .map(|(name, at)| {
                fs::read(&at)
                    .map(|bytes| (name.clone(), bytes))
                    .map_err(|e| Refused::Unreadable(format!("{name}: {e}")))
            })
            .collect()
    }
}

/// Returns a file new to the directory of `at`, under a name no other caller holds, and its path.
fn unique_beside(at: &Path) -> std::io::Result<(PathBuf, fs::File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let stem = at.file_name().unwrap_or_default().to_string_lossy();
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = at.with_file_name(format!(".{stem}.{}.{n}.partial", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

/// Returns `path` made absolute with `.` and `..` taken as written, no symlink resolved.
fn lexical(path: &Path) -> PathBuf {
    let mut out = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().unwrap_or_default()
    };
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

/// Returns `path` with `.`, `..` and every symlink of its existing prefix resolved, and whatever
/// does not exist kept as written.
fn resolved(path: &Path) -> PathBuf {
    let mut out = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().unwrap_or_default()
    };
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Prefix(_) | Component::RootDir => out.push(part),
            Component::Normal(name) => {
                out.push(name);
                if let Ok(real) = fs::canonicalize(&out) {
                    out = real;
                }
            }
        }
    }
    out
}

impl Files for Disk {
    fn read(&self, path: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
        expand(&self.root, path)?
            .into_iter()
            .map(|(name, at)| {
                fs::read(&at)
                    .map(|bytes| (name.clone(), bytes))
                    .map_err(|e| format!("{name}: {e}"))
            })
            .collect()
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

fn is_pattern(component: &str) -> bool {
    component.contains(['*', '?'])
}

/// Returns each file `path` names under `root`, by the name `path` gives it, in name order.
fn expand(root: &Path, path: &str) -> Result<Vec<(String, PathBuf)>, String> {
    if !path.split('/').any(is_pattern) {
        return Ok(vec![(path.to_string(), root.join(path))]);
    }
    let mut found = candidates::<String>(root, path, &mut |_| Ok(()))?;
    found.retain(|(_, at)| at.is_file());
    found.sort();
    Ok(found)
}

/// Returns each path `path` can name under `root`, by the name `path` gives it, passing each
/// directory to `listing` before a pattern lists it.
fn candidates<E>(
    root: &Path,
    path: &str,
    listing: &mut dyn FnMut(&Path) -> Result<(), E>,
) -> Result<Vec<(String, PathBuf)>, E> {
    if !path.split('/').any(is_pattern) {
        return Ok(vec![(path.to_string(), root.join(path))]);
    }
    let base = if path.starts_with('/') {
        PathBuf::from("/")
    } else {
        root.to_path_buf()
    };
    let mut found: Vec<(String, PathBuf)> = vec![(String::new(), base)];
    let parts: Vec<&str> = path.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        let join = |name: &str, shown: &str| match (i, shown) {
            (0, _) => name.to_string(),
            _ => format!("{shown}/{name}"),
        };
        let mut next = Vec::new();
        for (shown, at) in found {
            if !is_pattern(part) {
                next.push((join(part, &shown), at.join(part)));
                continue;
            }
            listing(&at)?;
            let Ok(entries) = fs::read_dir(&at) else {
                continue;
            };
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if matches(part.as_bytes(), name.as_bytes()) {
                    next.push((join(&name, &shown), at.join(&name)));
                }
            }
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

/// A record as the file holds it, and its row or why it does not convert.
type Found<V> = (String, Result<V, String>);

/// One record of a file: the file, its number from 1 in the order the scan reads, its text as
/// the file holds it, and its row or why it does not convert.
#[derive(Clone, Debug)]
pub struct Record<V> {
    pub source: String,
    pub line: i64,
    pub raw: String,
    pub row: Result<V, String>,
}

/// Why a file scan read no records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The file `source` does not read as UTF-8 text in its format.
    Unreadable { source: String, detail: String },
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
    let found = files.read(path).map_err(|detail| Error::Unreadable {
        source: path.to_string(),
        detail,
    })?;
    records_in(schema, format, found, row)
}

/// Returns the records of `found`, each file by its name with its contents, in `format`, read at
/// `row`, numbered from 1 across the files in their order.
pub fn records_in<V: Textual>(
    schema: &Committed,
    format: FileFormat,
    found: Vec<(String, Vec<u8>)>,
    row: &Ty,
) -> Result<Vec<Record<V>>, Error> {
    let unreadable = |source: &str, detail: String| Error::Unreadable {
        source: source.to_string(),
        detail,
    };
    let read = match format {
        FileFormat::Csv => csv::records::<V>,
        FileFormat::Ndjson => json::records::<V>,
        FileFormat::Parquet => return Err(Error::NotYet("a Parquet file scan")),
        FileFormat::Arrow => return Err(Error::NotYet("an Arrow IPC file scan")),
    };
    let mut out = Vec::new();
    for (source, bytes) in found {
        let text = String::from_utf8(bytes)
            .map_err(|e| unreadable(&source, format!("the file is not UTF-8: {e}")))?;
        let found = read(schema, &text, row).map_err(|e| unreadable(&source, e))?;
        for (raw, row) in found {
            out.push(Record {
                source: source.clone(),
                line: out.len() as i64 + 1,
                raw,
                row,
            });
        }
    }
    Ok(out)
}

/// How a value of a type is read from a flat format.
enum Shape {
    /// A scalar, read from its textual syntax.
    Scalar,
    Bool,
    Text,
    Option(Ty),
    /// A sum whose constructors have no fields, read from a constructor name; the constructors
    /// the type allows when it restricts them.
    Names(Vec<String>, Option<CtorSet>),
    Key(RelId),
    Newtype(Ty),
    /// A record's fields, and whether it is a declared record rather than an anonymous one.
    Record(Vec<(String, Ty)>, bool),
    Sum(Sum),
    /// A type with no flat form.
    Other,
}

struct Sum {
    header: Vec<(String, Ty)>,
    ctors: Vec<(String, Vec<(String, Ty)>)>,
    allowed: Option<CtorSet>,
}

impl Sum {
    /// Returns the index of the constructor `name`, which the type must allow.
    fn ctor(&self, name: &str) -> Result<u32, String> {
        let i = named(self.ctors.iter().map(|(n, _)| n), name)
            .ok_or_else(|| format!("`{name}` is not a constructor of the type"))?;
        allowed(i, name, self.allowed.as_ref())
    }
}

/// Returns the position of the constructor of `names` named `name`, never one named `""`.
fn named<'n>(names: impl IntoIterator<Item = &'n String>, name: &str) -> Option<u32> {
    (0u32..)
        .zip(names)
        .find(|(_, n)| !n.is_empty() && *n == name)
        .map(|(i, _)| i)
}

fn allowed(i: u32, name: &str, set: Option<&CtorSet>) -> Result<u32, String> {
    match set {
        Some(s) if !s.contains(&i) => {
            Err(format!("constructor `{name}` is not one the type allows"))
        }
        _ => Ok(i),
    }
}

fn shape(schema: &Committed, ty: &Ty) -> Shape {
    match ty {
        Ty::Base(Base::Text) => Shape::Text,
        Ty::Base(_) | Ty::Unit => Shape::Scalar,
        Ty::Key { rel, .. } => Shape::Key(schema.declared(*rel)),
        Ty::Record(fs) => Shape::Record(fs.to_vec(), false),
        Ty::Tag(inner) => {
            let names = match inner.as_ref() {
                Ty::Data { def, .. } => schema
                    .ty(*def)
                    .ctors()
                    .iter()
                    .map(|c| c.name.clone())
                    .collect(),
                Ty::Sum { ctors, .. } => ctors.iter().map(|(n, _)| n.clone()).collect(),
                _ => return Shape::Other,
            };
            Shape::Names(names, None)
        }
        Ty::Sum { ctors, sel } => sum_shape(
            Vec::new(),
            ctors
                .iter()
                .map(|(c, fs)| (c.clone(), fs.to_vec()))
                .collect(),
            sel.clone(),
        ),
        Ty::Data { def, args, ctors } => {
            let d = schema.ty(*def);
            let p = schema.prelude();
            match &d.kind {
                TypeDefKind::Newtype { .. } if *def == p.uuid() => Shape::Scalar,
                TypeDefKind::Newtype { base, .. } => Shape::Newtype(base.subst(args)),
                TypeDefKind::Sum { .. } if *def == p.span() => Shape::Scalar,
                TypeDefKind::Sum { .. } if *def == p.bool() => Shape::Bool,
                TypeDefKind::Sum { .. } if *def == p.option() => Shape::Option(args[0].clone()),
                TypeDefKind::Sum {
                    header,
                    ctors: all,
                    record,
                } => {
                    let fields = |fs: &[adtb_lang::schema::FieldDef]| -> Vec<(String, Ty)> {
                        fs.iter()
                            .map(|f| (f.name.clone(), f.ty.subst(args)))
                            .collect()
                    };
                    if *record {
                        let mut fs = fields(header);
                        fs.extend(fields(&all[0].fields));
                        return Shape::Record(fs, true);
                    }
                    sum_shape(
                        fields(header),
                        all.iter()
                            .map(|c| (c.name.clone(), fields(&c.fields)))
                            .collect(),
                        ctors.clone(),
                    )
                }
            }
        }
        _ => Shape::Other,
    }
}

fn sum_shape(
    header: Vec<(String, Ty)>,
    ctors: Vec<(String, Vec<(String, Ty)>)>,
    allowed: Option<CtorSet>,
) -> Shape {
    if header.is_empty() && ctors.iter().all(|(_, fs)| fs.is_empty()) {
        return Shape::Names(ctors.into_iter().map(|(n, _)| n).collect(), allowed);
    }
    Shape::Sum(Sum {
        header,
        ctors,
        allowed,
    })
}

/// Returns the type of the value of a key of `rel`: its one key field's, or the record of its
/// key fields.
fn key_value_ty(schema: &Committed, rel: RelId) -> Ty {
    let r = schema.relation(rel);
    match r.key.as_slice() {
        [f] => key_field_ty(schema, rel, f),
        _ => Ty::Record(
            key_names(schema, rel)
                .into_iter()
                .map(|f| {
                    let ty = key_field_ty(schema, rel, &f);
                    (f, ty)
                })
                .collect(),
        ),
    }
}

/// Returns the value of a record or constructor from its fields in declaration order.
fn record<V: Textual>(fields: Vec<(String, V)>, declared: bool) -> V {
    let (names, values): (Vec<String>, Vec<V>) = fields.into_iter().unzip();
    let fields = names.iter().map(String::as_str).zip(values).collect();
    if declared {
        V::of_ctor(0, fields)
    } else {
        V::of_record(fields)
    }
}

/// Returns the value of constructor `c` from its fields, header fields first, in declaration
/// order.
fn ctor<V: Textual>(c: u32, fields: Vec<(String, V)>) -> V {
    let (names, values): (Vec<String>, Vec<V>) = fields.into_iter().unzip();
    V::of_ctor(c, names.iter().map(String::as_str).zip(values).collect())
}

fn text<V: Textual>(t: &str) -> V {
    let t: String = t.nfc().collect();
    V::of_scalar(adtb_lang::textual::Scalar::Text(&t), Base::Text)
}

fn none<V: Textual>() -> V {
    V::of_ctor(prelude::ctor::NONE, Vec::new())
}

fn some<V: Textual>(v: V) -> V {
    V::of_ctor(prelude::ctor::SOME, vec![("value", v)])
}

/// Returns `text` read in the textual syntax at `ty`.
fn parse<V: Textual>(schema: &Committed, text: &str, ty: &Ty) -> Result<V, String> {
    adtb_lang::textual::parse(text, &adtb_lang::textual::Form::of(schema, ty))
        .map_err(|e| e.to_string())
}

/// Why a write beneath a directory did not happen.
#[derive(Debug)]
enum Unwritten {
    /// A component below the directory is a symbolic link.
    Linked,
    Io(std::io::Error),
}

impl From<std::io::Error> for Unwritten {
    fn from(e: std::io::Error) -> Unwritten {
        Unwritten::Io(e)
    }
}

/// Write `bytes` to a new file at `parts` beneath the directory `root`, which appears whole or
/// not at all, leaving nothing else behind. Each directory of `parts` is opened from the one
/// above it, held open, so a name changed after it was opened changes nothing written.
///
/// Errors:
/// - `Linked` when a directory of `parts` is a symbolic link.
/// - `Io` when `root` or a directory of `parts` does not open, or the last part exists, as a
///   symbolic link included.
///
/// Preconditions: `parts` holds at least one part, none of them `.` or `..`.
fn write_beneath(root: &Path, parts: &[&OsStr], bytes: &[u8]) -> Result<(), Unwritten> {
    let (name, dirs) = parts.split_last().expect("a path names a file");
    let mut dir = open(None, root.as_os_str(), libc::O_DIRECTORY)?;
    for part in dirs {
        dir = open(Some(&dir), part, libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .map_err(|e| linked(&dir, part, e))?;
    }
    let partial = partial_name(name);
    let file = open(
        Some(&dir),
        &partial,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
    )?;
    let mut file = fs::File::from(file);
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    let placed = written.and_then(|()| link(&dir, &partial, name));
    let removed = unlink(&dir, &partial);
    placed?;
    removed?;
    Ok(())
}

/// Returns a name for the partial file of `name`, unique across processes and calls.
fn partial_name(name: &OsStr) -> OsString {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut out = OsString::from(".");
    out.push(name);
    out.push(format!(".{}.{n}.partial", std::process::id()));
    out
}

/// Returns `Linked` when the entry `name` of `dir` is a symbolic link, else `e`.
fn linked(dir: &OwnedFd, name: &OsStr, e: std::io::Error) -> Unwritten {
    let Ok(c) = CString::new(name.as_bytes()) else {
        return Unwritten::Io(e);
    };
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `dir` is an open descriptor, `c` a NUL-terminated name and `st` room for a stat.
    let got = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            c.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if got != 0 {
        return Unwritten::Io(e);
    }
    // SAFETY: a successful fstatat filled `st`.
    let mode = unsafe { st.assume_init() }.st_mode;
    if mode & libc::S_IFMT == libc::S_IFLNK {
        Unwritten::Linked
    } else {
        Unwritten::Io(e)
    }
}

fn c_name(name: &OsStr) -> std::io::Result<CString> {
    CString::new(name.as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
}

/// Returns `name` opened with `flags`, from `dir`, or from the working directory when `None`.
fn open(dir: Option<&OwnedFd>, name: &OsStr, flags: libc::c_int) -> std::io::Result<OwnedFd> {
    let c = c_name(name)?;
    let at = dir.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd);
    // SAFETY: `at` is an open descriptor or `AT_FDCWD`, and `c` a NUL-terminated name.
    let fd = unsafe { libc::openat(at, c.as_ptr(), flags | libc::O_CLOEXEC, 0o644) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a successful openat returns a new descriptor no one else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Link the file `from` of `dir` under the new name `to` of `dir`.
fn link(dir: &OwnedFd, from: &OsStr, to: &OsStr) -> std::io::Result<()> {
    let (from, to) = (c_name(from)?, c_name(to)?);
    let fd = dir.as_raw_fd();
    // SAFETY: `fd` is an open descriptor and both names are NUL-terminated.
    let got = unsafe { libc::linkat(fd, from.as_ptr(), fd, to.as_ptr(), 0) };
    if got != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Remove the file `name` of `dir`.
fn unlink(dir: &OwnedFd, name: &OsStr) -> std::io::Result<()> {
    let c = c_name(name)?;
    // SAFETY: `dir` is an open descriptor and `c` a NUL-terminated name.
    let got = unsafe { libc::unlinkat(dir.as_raw_fd(), c.as_ptr(), 0) };
    if got != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
#[path = "beneath_tests.rs"]
mod beneath_tests;

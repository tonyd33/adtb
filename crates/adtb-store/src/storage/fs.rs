//! File operations of a backup, a dump and their readers, naming the file each failure is about.

use std::sync::Arc;

use crate::runtime::{AlignedBuf, Done, FileId, IoError, Op, OpenFor, RootId, Runtime};

use super::PageError;
use super::backup::{BackupError, PARTIAL};
use super::compaction::{Header, read_header};
use super::create::parent;
use super::driver::{Driver, Failed};
use super::header::REGION;

pub(super) type Io<T> = Result<T, BackupError>;

pub(super) fn io_error(what: impl Into<String>) -> impl FnOnce(IoError) -> BackupError {
    let what = what.into();
    move |error| BackupError::Io { what, error }
}

pub(super) fn failed(what: &str) -> impl FnOnce(Failed) -> BackupError {
    let refused = io_error(what);
    move |f| refused(f.cause())
}

/// An open file with the name a failure on it states.
#[derive(Clone)]
pub(super) struct Opened {
    id: FileId,
    name: Arc<str>,
}

impl Opened {
    pub(super) fn id(&self) -> FileId {
        self.id
    }

    /// Returns the file with `name` stated by a failure on it from now on.
    pub(super) fn named(self, name: &str) -> Opened {
        Opened {
            name: name.into(),
            ..self
        }
    }
}

/// File operations that report a failure to their caller and name the file.
pub(super) struct Fs<R: Runtime> {
    drv: Driver<R>,
    /// The directory held open each path resolves from, the database directory when `None`.
    root: Option<RootId>,
}

impl<R: Runtime> Drop for Fs<R> {
    fn drop(&mut self) {
        if let Some(root) = self.root.take() {
            self.drv.attempt(Op::Close { file: root.0 }).ok();
        }
    }
}

impl<R: Runtime> Fs<R> {
    pub(super) fn new(rt: R) -> Fs<R> {
        Fs {
            drv: Driver::alone(rt),
            root: None,
        }
    }

    /// Returns file operations whose paths resolve from the directory `root`, made when absent
    /// and held open from now on, with no path leaving it and no symbolic link followed; from the
    /// database directory when `None`.
    pub(super) fn under(rt: R, root: Option<&str>) -> Io<Fs<R>> {
        let mut fs = Fs::new(rt);
        if let Some(path) = root {
            fs.make_dirs(path, || io_error(path)(IoError::NotADirectory))?;
            let op = Op::OpenRoot {
                path: path.to_owned(),
            };
            match fs.drv.attempt(op).map_err(failed(path))? {
                Done::Root(root) => fs.root = Some(root),
                other => unreachable!("a root opened as {other:?}"),
            }
        }
        Ok(fs)
    }

    /// Returns the root each path resolves from, none for the database directory.
    pub(super) fn root(&self) -> Option<RootId> {
        self.root
    }

    /// Returns a driver over a new I/O queue, for reads of files these operations opened.
    pub(super) fn fork(&self) -> Driver<R> {
        self.drv.fork()
    }

    /// Returns what the header copies of the open file `file` hold, and close it.
    pub(super) fn header_closing(&mut self, file: Opened) -> Result<Header, PageError> {
        let read = read_header(&mut self.drv, file.id);
        self.drv.close(file.id);
        read
    }
}

impl<R: Runtime> Fs<R> {
    /// Run `op`, its paths resolved from the root when there is one.
    pub(super) fn attempt(&mut self, op: Op) -> Result<Done, Failed> {
        let path_op = matches!(
            op,
            Op::Open { .. }
                | Op::CreateNew { .. }
                | Op::SyncDir { .. }
                | Op::List { .. }
                | Op::Remove { .. }
                | Op::RemoveDir { .. }
                | Op::Rename { .. }
                | Op::CreateDir { .. }
        );
        match self.root() {
            Some(root) if path_op => self.drv.attempt(Op::Beneath {
                root,
                op: Box::new(op),
            }),
            _ => self.drv.attempt(op),
        }
    }

    /// Returns the file at `path` that `op` opens and its length.
    fn opened(&mut self, path: &str, op: Op) -> Result<(Opened, u64), Failed> {
        match self.attempt(op)? {
            Done::Opened { file, len } => {
                let name = path.into();
                Ok((Opened { id: file, name }, len))
            }
            other => unreachable!("an open completed as {other:?}"),
        }
    }

    /// Returns the file at `path` opened, creating it when `create` and absent.
    pub(super) fn open_file(&mut self, path: &str, create: bool) -> Result<(Opened, u64), Failed> {
        let how = OpenFor::writing(create);
        let named = path.to_owned();
        self.opened(path, Op::Open { path: named, how })
    }

    fn create_new(&mut self, path: &str) -> Result<(Opened, u64), Failed> {
        let named = path.to_owned();
        self.opened(path, Op::CreateNew { path: named })
    }

    pub(super) fn open(&mut self, path: &str, create: bool) -> Io<(Opened, u64)> {
        self.open_file(path, create).map_err(failed(path))
    }

    pub(super) fn create(&mut self, path: &str) -> Io<Opened> {
        let (file, _) = self.create_new(path).map_err(failed(path))?;
        Ok(file)
    }

    /// Returns a private name beside `name`.
    pub(super) fn aside_name(&self, name: &str) -> String {
        format!("{name}{PARTIAL}{:016x}", self.drv.rt().next_u64())
    }

    /// Create a new private directory beside `name` and return its path.
    pub(super) fn aside_dir(&mut self, name: &str) -> Io<String> {
        loop {
            let dir = self.aside_name(name);
            let op = Op::CreateDir { dir: dir.clone() };
            match self.attempt(op).map_err(Failed::cause) {
                Ok(Done::Created) => return Ok(dir),
                Ok(_) | Err(IoError::Exists) => {}
                Err(e) => return Err(io_error(dir)(e)),
            }
        }
    }

    /// Create a new private file beside `name` and return its path and the file.
    pub(super) fn aside_file(&mut self, name: &str) -> Io<(String, Opened)> {
        loop {
            let path = self.aside_name(name);
            match self.create_new(&path).map_err(Failed::cause) {
                Ok((file, _)) => return Ok((path, file)),
                Err(IoError::Exists) => {}
                Err(e) => return Err(io_error(path)(e)),
            }
        }
    }

    /// Rename `from` to `to`. A taken name answers `taken`.
    pub(super) fn rename(
        &mut self,
        from: &str,
        to: &str,
        taken: impl FnOnce() -> BackupError,
    ) -> Io<()> {
        let op = Op::Rename {
            from: from.to_owned(),
            to: to.to_owned(),
            replace: false,
        };
        match self.attempt(op).map_err(Failed::cause) {
            Ok(_) => Ok(()),
            Err(IoError::Exists | IoError::NotADirectory) => Err(taken()),
            Err(e) => Err(io_error(to)(e)),
        }
    }

    /// Force `aside`'s name, rename it to `to`, and force that.
    pub(super) fn publish(
        &mut self,
        aside: &str,
        to: &str,
        taken: impl FnOnce() -> BackupError,
    ) -> Io<()> {
        self.sync_dir(parent(to))?;
        self.rename(aside, to, taken)?;
        self.sync_dir(parent(to))
    }

    /// Remove the private file or directory `path` and all under it, going on past a failed
    /// removal, and force its name's removal. Returns the first failure.
    pub(super) fn discard(&mut self, path: &str) -> Io<()> {
        let removed = self.remove_tree(path);
        removed.and(self.sync_dir(parent(path)))
    }

    fn remove_tree(&mut self, path: &str) -> Io<()> {
        let entries = match self.list(path) {
            Ok(entries) => entries,
            Err(BackupError::Io {
                error: IoError::NotADirectory,
                ..
            }) => return self.remove(path),
            Err(e) => return Err(e),
        };
        let mut out = Ok(());
        for entry in entries {
            out = out.and(self.remove_tree(&entry));
        }
        out.and(self.remove_dir(path))
    }

    /// Run `body` and close `file`, whatever `body` answers.
    pub(super) fn closing<T>(
        &mut self,
        file: &Opened,
        body: impl FnOnce(&mut Self) -> Io<T>,
    ) -> Io<T> {
        let out = body(self);
        let closed = self.close(file);
        let out = out?;
        closed?;
        Ok(out)
    }

    pub(super) fn run(&mut self, what: &str, op: Op) -> Io<Done> {
        self.attempt(op).map_err(failed(what))
    }

    pub(super) fn write(&mut self, file: &Opened, offset: u64, bytes: &[u8]) -> Io<()> {
        let buf = AlignedBuf::from_slice(bytes);
        let op = Op::Write {
            file: file.id,
            offset,
            buf,
        };
        self.run(&file.name, op).map(|_| ())
    }

    pub(super) fn sync(&mut self, file: &Opened) -> Io<()> {
        self.run(&file.name, Op::Sync { file: file.id }).map(|_| ())
    }

    /// Give `file` the length `len`, reserving its space.
    pub(super) fn allocate(&mut self, file: &Opened, len: u64) -> Io<()> {
        let op = Op::Allocate { file: file.id, len };
        self.run(&file.name, op).map(|_| ())
    }

    pub(super) fn sync_dir(&mut self, dir: &str) -> Io<()> {
        let dir = dir.to_owned();
        self.run(&dir.clone(), Op::SyncDir { dir }).map(|_| ())
    }

    pub(super) fn list(&mut self, dir: &str) -> Io<Vec<String>> {
        let op = Op::List {
            dir: dir.to_owned(),
        };
        match self.attempt(op).map_err(Failed::cause) {
            Ok(Done::Listed(paths)) => Ok(paths),
            Ok(other) => unreachable!("list completed as {other:?}"),
            Err(IoError::NotFound) => Ok(Vec::new()),
            Err(error) => Err(BackupError::Io {
                what: dir.to_owned(),
                error,
            }),
        }
    }

    /// Create `dir` and every absent directory above it, and force the name of each one made. An
    /// entry of another kind on the way answers `taken`.
    /// Make `dir` and each directory above it that is absent. Returns the ones it made, outermost
    /// first.
    pub(super) fn make_dirs(
        &mut self,
        dir: &str,
        taken: impl Fn() -> BackupError,
    ) -> Io<Vec<String>> {
        let mut made = Vec::new();
        let mut at = String::new();
        for (i, name) in dir.split('/').enumerate() {
            if i > 0 {
                at.push('/');
            }
            at.push_str(name);
            if name.is_empty() || name == "." || name == ".." {
                continue;
            }
            let created = self.attempt(Op::CreateDir { dir: at.clone() });
            match created.map_err(Failed::cause) {
                Ok(Done::Created) => {
                    made.push(at.clone());
                    self.sync_dir(parent(&at))?;
                }
                Ok(_) => {}
                Err(IoError::Exists | IoError::NotADirectory) => return Err(taken()),
                Err(e) => return Err(io_error(at)(e)),
            }
        }
        Ok(made)
    }

    pub(super) fn remove(&mut self, path: &str) -> Io<()> {
        let op = Op::Remove {
            path: path.to_owned(),
        };
        match self.attempt(op).map_err(Failed::cause) {
            Ok(_) | Err(IoError::NotFound) => Ok(()),
            Err(error) => Err(BackupError::Io {
                what: path.to_owned(),
                error,
            }),
        }
    }

    pub(super) fn remove_dir(&mut self, path: &str) -> Io<()> {
        let op = Op::RemoveDir {
            path: path.to_owned(),
        };
        match self.attempt(op).map_err(Failed::cause) {
            Ok(_) | Err(IoError::NotFound) => Ok(()),
            Err(error) => Err(BackupError::Io {
                what: path.to_owned(),
                error,
            }),
        }
    }

    pub(super) fn close(&mut self, file: &Opened) -> Io<()> {
        self.run(&file.name, Op::Close { file: file.id })
            .map(|_| ())
    }

    /// Returns `len` bytes of `file` at `at`. A file that ends before them fails the read.
    pub(super) fn read(&mut self, file: &Opened, at: u64, len: usize) -> Io<AlignedBuf> {
        match (self.drv.read(file.id, at, len)).map_err(failed(&file.name))? {
            (bytes, held) if held == len => Ok(bytes),
            _ => Err(io_error(&*file.name)(IoError::Failed)),
        }
    }

    /// Write `text` to the open file `file` at `path`, zero to a multiple of [`REGION`], force it and close
    /// it, and force its name.
    pub(super) fn write_text(&mut self, path: &str, file: &Opened, text: &str) -> Io<()> {
        let mut bytes = text.as_bytes().to_vec();
        bytes.resize(bytes.len().next_multiple_of(REGION), 0);
        self.closing(file, |fs| {
            fs.write(file, 0, &bytes)?;
            fs.sync(file)
        })?;
        self.sync_dir(parent(path))
    }

    /// Returns the text of `path` up to its first zero byte, `None` when the file is absent.
    pub(super) fn read_text(&mut self, path: &str) -> Io<Option<String>> {
        let (file, len) = match self.open_file(path, false).map_err(Failed::cause) {
            Ok(opened) => opened,
            Err(IoError::NotFound | IoError::NotADirectory) => return Ok(None),
            Err(e) => return Err(io_error(path)(e)),
        };
        let whole = usize::try_from(len)
            .unwrap_or(0)
            .max(1)
            .next_multiple_of(REGION);
        let read = |fs: &mut Self| fs.drv.read(file.id, 0, whole).map_err(failed(path));
        let (bytes, _) = self.closing(&file, read)?;
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        Ok(Some(String::from_utf8_lossy(&bytes[..end]).into_owned()))
    }
}

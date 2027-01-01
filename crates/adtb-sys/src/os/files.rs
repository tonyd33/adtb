use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use super::faults::{After, Damage, Injector, Lasting, Loss};
use crate::runtime::Faults;
use crate::runtime::{AlignedBuf, Done, FileId, IoError, Op, OpenFor, read_goes_on};

/// The files one process has open, under its database directory.
#[derive(Debug)]
pub(crate) struct Files {
    root: PathBuf,
    open: RwLock<Vec<Option<Arc<File>>>>,
    faults: Option<Mutex<Injector>>,
}

/// How an op ended.
#[derive(Debug)]
pub(crate) struct Outcome {
    /// The buffer it took, if any.
    pub(crate) buf: Option<AlignedBuf>,
    pub(crate) result: Result<Done, IoError>,
}

impl Outcome {
    /// Returns the outcome `result` of an op that took no buffer.
    pub(crate) fn bare(result: Result<Done, IoError>) -> Outcome {
        Outcome { buf: None, result }
    }

    pub(crate) fn failed(why: IoError) -> Outcome {
        Outcome::bare(Err(why))
    }
}

pub(crate) fn error(e: &io::Error) -> IoError {
    match e.kind() {
        ErrorKind::NotFound => IoError::NotFound,
        ErrorKind::AlreadyExists => IoError::Exists,
        ErrorKind::NotADirectory => IoError::NotADirectory,
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => IoError::Full,
        _ => IoError::Failed,
    }
}

fn done<T>(r: io::Result<T>, d: impl FnOnce(T) -> Done) -> Result<Done, IoError> {
    r.map(d).map_err(|e| error(&e))
}

/// Fill `buf` from `offset`, stopping at the end of the file. Returns the bytes read.
pub(crate) fn fill(file: &impl FileExt, offset: u64, buf: &mut AlignedBuf) -> io::Result<usize> {
    let mut held = 0;
    loop {
        let rest = &mut buf[held..];
        match file.read_at(rest, offset + held as u64) {
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
            Ok(n) if read_goes_on(n, rest.len()) => held += n,
            Ok(n) => return Ok(held + n),
        }
    }
}

/// Returns the bytes `file` holds from `offset`, `len` of them or fewer where the file ends,
/// reading whole blocks of [`AlignedBuf::ALIGN`] whatever `offset` and `len` are.
///
/// Precondition: `len` is not zero.
pub(crate) fn held(file: &File, offset: u64, len: usize) -> io::Result<Vec<u8>> {
    let align = AlignedBuf::ALIGN;
    let skip = (offset % align as u64) as usize;
    let mut blocks = AlignedBuf::zeroed((skip + len).next_multiple_of(align));
    let n = fill(file, offset - skip as u64, &mut blocks)?;
    Ok(blocks[..n.min(skip + len)]
        .get(skip..)
        .unwrap_or_default()
        .to_vec())
}

/// Write `buf` at `offset`.
///
/// Precondition: `offset` and the length of `buf` are whole blocks of the device when `file` is
/// open for direct I/O.
pub(crate) fn put(file: &File, offset: u64, buf: &AlignedBuf) -> io::Result<()> {
    file.write_all_at(buf, offset)
}

impl Files {
    pub(crate) fn new(root: PathBuf, faults: Option<Faults>) -> Files {
        Files {
            root,
            open: RwLock::new(Vec::new()),
            faults: faults.map(|f| Mutex::new(Injector::new(f))),
        }
    }

    pub(crate) fn path(&self, relative: &str) -> PathBuf {
        if relative.is_empty() {
            self.root.clone()
        } else {
            self.root.join(relative)
        }
    }

    pub(crate) fn file(&self, id: FileId) -> Arc<File> {
        let open = self.open.read().unwrap_or_else(PoisonError::into_inner);
        open.get(id.get() as usize)
            .and_then(Option::clone)
            .unwrap_or_else(|| panic!("{id:?} is not open in this process"))
    }

    /// Run `op` to completion on the calling thread, with the faults injected if there are any.
    ///
    /// Panics:
    /// - `op` is a `Timer`, which no file operation completes.
    pub(crate) fn run(&self, op: Op) -> Outcome {
        match &self.faults {
            Some(f) => f
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .run(self, op),
            None => self.perform(op),
        }
    }

    /// Returns `op` as the device is to run it and what follows its completion, or its outcome
    /// when a fault completes it without the device.
    pub(crate) fn admit(&self, op: Op) -> Result<(Op, Option<After>), Outcome> {
        if self.faults.is_none() {
            return Ok((op, None));
        }
        let (op, after) = self.injector().admit(self, op)?;
        Ok((op, Some(after)))
    }

    /// Returns the outcome of an op [`Files::admit`] passed to the device, given what the device
    /// answered.
    pub(crate) fn complete(&self, after: Option<After>, out: Outcome) -> Outcome {
        match after {
            Some(after) => self.injector().complete(self, after, out),
            None => out,
        }
    }

    /// Panics:
    /// - The files inject no faults.
    pub(crate) fn injector(&self) -> MutexGuard<'_, Injector> {
        self.faults
            .as_ref()
            .expect("the runtime was made with faults")
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Stop the device as a power loss would. Returns the unforced writes it dropped and tore.
    pub(crate) fn crash(&self) -> Loss {
        self.injector().crash(self)
    }

    pub(crate) fn set_faults(&self, faults: Faults) {
        self.injector().set(faults);
    }

    pub(crate) fn damage(&self) -> Vec<Damage> {
        self.injector().damage()
    }

    pub(crate) fn lasting(&self) -> Vec<Lasting> {
        self.injector().lasting(self)
    }

    pub(crate) fn spare(&self, prefixes: Vec<String>) {
        self.injector().spare(prefixes);
    }

    /// Returns the files under the same root, as the device leaves them after a power cycle: none
    /// open, no faults injected, the damage these files' faults left kept and reported. Every op
    /// these files admit from now on completes with `Failed`.
    pub(crate) fn restarted(&self) -> Files {
        Files {
            root: self.root.clone(),
            open: RwLock::new(Vec::new()),
            faults: Some(Mutex::new(self.injector().restart())),
        }
    }

    /// Run `op` to completion on the calling thread.
    pub(crate) fn perform(&self, op: Op) -> Outcome {
        match op {
            Op::Open { path, how } => Outcome::bare(self.open(&path, how)),
            Op::CreateNew { path } => Outcome::bare(self.create_new(&path)),
            Op::Read { file, offset, buf } => self.read(file, offset, buf),
            Op::Write { file, offset, buf } => {
                let r = put(&self.file(file), offset, &buf);
                Outcome {
                    buf: Some(buf),
                    result: done(r, |()| Done::Written),
                }
            }
            Op::Size { file } => {
                Outcome::bare(done(self.file(file).metadata(), |m| Done::Size(m.len())))
            }
            Op::Allocate { file, len } => {
                Outcome::bare(done(allocate(&self.file(file), len), |()| Done::Allocated))
            }
            Op::Sync { file } => {
                Outcome::bare(done(self.file(file).sync_data(), |()| Done::Synced))
            }
            Op::SyncDir { dir } => {
                Outcome::bare(done(sync_dir(&self.path(&dir)), |()| Done::Synced))
            }
            Op::List { dir } => Outcome::bare(done(self.list(&dir), Done::Listed)),
            Op::Remove { path } => {
                Outcome::bare(done(fs::remove_file(self.path(&path)), |()| Done::Removed))
            }
            Op::RemoveDir { path } => {
                Outcome::bare(done(fs::remove_dir(self.path(&path)), |()| Done::Removed))
            }
            Op::Rename { from, to, replace } => Outcome::bare(
                rename(&self.path(&from), &self.path(&to), replace).map(|()| Done::Renamed),
            ),
            Op::CreateDir { dir } => {
                Outcome::bare(create_dir(&self.path(&dir)).map_err(|e| error(&e)))
            }
            Op::Close { file } => {
                let mut open = self.open.write().unwrap_or_else(PoisonError::into_inner);
                let slot = open.get_mut(file.get() as usize).and_then(Option::take);
                assert!(slot.is_some(), "{file:?} is not open in this process");
                Outcome::bare(Ok(Done::Closed))
            }
            Op::Timer { .. } => unreachable!("a timer is not a file operation"),
            op @ (Op::Listen { .. }
            | Op::Accept { .. }
            | Op::Connect { .. }
            | Op::Recv { .. }
            | Op::Send { .. }
            | Op::Shutdown { .. }
            | Op::CloseSocket { .. }
            | Op::Cancel { .. }
            | Op::UserName { .. }) => unreachable!("{:?} is not a file operation", op.kind()),
            Op::OpenRoot { path } => Outcome::bare(self.open_root(&path)),
            Op::Beneath { root, op } => super::beneath::perform(self, &self.file(root), *op),
        }
    }

    fn open_root(&self, path: &str) -> Result<Done, IoError> {
        let root = super::beneath::open_root(&self.path(path)).map_err(|e| error(&e))?;
        let root = File::from(root);
        Ok(Done::Opened {
            file: self.insert(root),
            len: 0,
        })
    }

    fn open(&self, path: &str, how: OpenFor) -> Result<Done, IoError> {
        let mut options = OpenOptions::new();
        if how == OpenFor::Foreign {
            options.read(true).custom_flags(super::beneath::FOREIGN);
            return self.foreign(options.open(self.path(path)), error);
        }
        options
            .write(how != OpenFor::Reading)
            .create(how == OpenFor::Creating);
        self.opened(path, &mut options)
    }

    fn create_new(&self, path: &str) -> Result<Done, IoError> {
        self.opened(path, OpenOptions::new().write(true).create_new(true))
    }

    fn opened(&self, path: &str, options: &mut OpenOptions) -> Result<Done, IoError> {
        let file = options
            .read(true)
            .custom_flags(libc::O_DIRECT)
            .open(self.path(path))
            .map_err(|e| error(&e))?;
        let len = file.metadata().map_err(|e| error(&e))?.len();
        Ok(Done::Opened {
            file: self.insert(file),
            len,
        })
    }

    /// Complete a `Foreign` open, which `opened` with [`FOREIGN`](super::beneath::FOREIGN), a
    /// failure named by `named`.
    pub(super) fn foreign(
        &self,
        opened: io::Result<File>,
        named: fn(&io::Error) -> IoError,
    ) -> Result<Done, IoError> {
        let file = opened.map_err(|e| match e.raw_os_error() {
            Some(libc::ENXIO) => IoError::Irregular,
            _ => named(&e),
        })?;
        let meta = file.metadata().map_err(|e| error(&e))?;
        // SAFETY: the descriptor belongs to `file`, which outlives the call.
        if !meta.is_file() || unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, 0) } != 0 {
            return Err(IoError::Irregular);
        }
        Ok(Done::Opened {
            file: self.insert(file),
            len: meta.len(),
        })
    }

    /// Returns the id `file` is open under from now on.
    pub(crate) fn insert(&self, file: File) -> FileId {
        let mut open = self.open.write().unwrap_or_else(PoisonError::into_inner);
        let id = FileId::from_raw(
            u32::try_from(open.len()).expect("a process opens fewer than 2^32 files"),
        );
        open.push(Some(Arc::new(file)));
        id
    }

    fn read(&self, file: FileId, offset: u64, mut buf: AlignedBuf) -> Outcome {
        let r = fill(&*self.file(file), offset, &mut buf);
        Outcome {
            buf: Some(buf),
            result: done(r, Done::Read),
        }
    }

    fn list(&self, dir: &str) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(self.path(dir))? {
            let name = entry?.file_name();
            let name = name.to_string_lossy();
            out.push(if dir.is_empty() {
                name.into_owned()
            } else {
                format!("{dir}/{name}")
            });
        }
        Ok(out)
    }
}

fn create_dir(path: &Path) -> io::Result<Done> {
    match fs::create_dir(path) {
        Ok(()) => Ok(Done::Created),
        Err(e) if e.kind() == ErrorKind::AlreadyExists && path.is_dir() => Ok(Done::Present),
        Err(e) => Err(e),
    }
}

fn rename(from: &Path, to: &Path, replace: bool) -> Result<(), IoError> {
    if replace {
        return fs::rename(from, to).map_err(|e| error(&e));
    }
    match rename_no_replace(from, to) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists && from.is_dir() && to.is_dir() => {
            fs::rename(from, to).map_err(|e| match e.kind() {
                ErrorKind::DirectoryNotEmpty => IoError::Exists,
                _ => error(&e),
            })
        }
        r => r.map_err(|e| error(&e)),
    }
}

fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    let c_path = |p: &Path| {
        CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::from(ErrorKind::InvalidInput))
    };
    let (from, to) = (c_path(from)?, c_path(to)?);
    // SAFETY: both paths are NUL-terminated and outlive the call.
    let r = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

pub(crate) fn allocate(file: &File, len: u64) -> io::Result<()> {
    if file.metadata()?.len() >= len {
        return Ok(());
    }
    let end = libc::off_t::try_from(len).map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
    // SAFETY: the descriptor belongs to `file`, which outlives the call.
    let r = unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, end) };
    if r == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EOPNOTSUPP) {
        return file.set_len(len);
    }
    Err(e)
}

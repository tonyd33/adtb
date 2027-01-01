//! Path ops resolved from a directory held open, no symbolic link followed and no path leaving it.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, BufWriter, ErrorKind, Write as _};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};

use super::files::{Files, Outcome, error};
use crate::runtime::{Done, IoError, Op, OpenFor};

/// Returns whether `e` is the failure of a path that leaves its root or passes a symbolic link.
pub(crate) fn is_outside(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ELOOP | libc::EXDEV))
}

/// Returns the directory `path` held open as a root.
pub(crate) fn held(path: &std::path::Path) -> io::Result<File> {
    open_root(path).map(File::from)
}

/// The flags of a `Foreign` open. Without `O_NONBLOCK` one of a pipe waits for a writer.
pub(super) const FOREIGN: libc::c_int = libc::O_NONBLOCK | libc::O_NOCTTY;

/// A file written beside the path it is to be renamed to.
#[derive(Debug)]
pub(crate) struct Staged {
    dir: File,
    partial: CString,
    name: CString,
    /// The file's path from the root.
    pub(crate) at: String,
}

/// Write `blocks` to a new file beside `path` beneath `root`, under a name no other write holds,
/// and sync it. Fail when an entry of any kind has the name `path`.
///
/// Postconditions:
/// - On failure the file is removed, or, when it cannot be, returned beside the failure.
pub(crate) fn stage(
    root: &File,
    path: &str,
    blocks: impl IntoIterator<Item = io::Result<impl AsRef<[u8]>>>,
) -> Result<Staged, (io::Error, Option<Staged>)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let (dir, name) = leaf(root, path).map_err(|e| (e, None))?;
    if kind(&dir, &name).is_some() {
        return Err((io::Error::from_raw_os_error(libc::EEXIST), None));
    }
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let partial = format!(
        ".{}.{}.{n}.partial",
        name.to_string_lossy(),
        std::process::id()
    );
    let at = match path.rsplit_once('/') {
        Some((dir, _)) => format!("{dir}/{partial}"),
        None => partial.clone(),
    };
    let dir = File::from(dir);
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
    let file = File::from(resolve(&dir, &partial, flags).map_err(|e| (e, None))?);
    let staged = Staged {
        partial: c_str(partial.as_bytes()).map_err(|e| (e, None))?,
        dir,
        name,
        at,
    };
    let mut out = BufWriter::new(&file);
    let written = (blocks.into_iter())
        .try_for_each(|block| out.write_all(block?.as_ref()))
        .and_then(|()| out.flush());
    match written.and_then(|()| file.sync_all()) {
        Ok(()) => Ok(staged),
        Err(e) => Err(match remove(&staged) {
            Ok(()) => (e, None),
            Err(_) => (e, Some(staged)),
        }),
    }
}

/// Rename `staged` to the path it was written beside, failing when an entry has that name.
pub(crate) fn place(staged: &Staged) -> io::Result<()> {
    renameat(
        &staged.dir,
        &staged.partial,
        &staged.dir,
        &staged.name,
        libc::RENAME_NOREPLACE,
    )
}

pub(crate) fn remove(staged: &Staged) -> io::Result<()> {
    unlink(&staged.dir, &staged.partial, 0)
}

/// Returns the directory `path` held open as a root.
pub(super) fn open_root(path: &std::path::Path) -> io::Result<OwnedFd> {
    let c = c_str(path.as_os_str().as_encoded_bytes())?;
    let flags = libc::O_DIRECTORY | libc::O_PATH | libc::O_CLOEXEC;
    // SAFETY: `c` is a NUL-terminated path that outlives the call.
    let fd = unsafe { libc::open(c.as_ptr(), flags) };
    owned(fd)
}

/// Run the path op `op` with its paths resolved from `root`.
///
/// Panics:
/// - `op` is not a path op.
pub(super) fn perform(files: &Files, root: &File, op: Op) -> Outcome {
    let result = match op {
        Op::Open {
            path,
            how: OpenFor::Foreign,
        } => files.foreign(resolve(root, &path, FOREIGN).map(File::from), beneath_error),
        Op::Open { path, how } => open_file(files, root, &path, access(how)),
        Op::CreateNew { path } => {
            let flags = libc::O_RDWR | libc::O_CREAT | libc::O_EXCL;
            open_file(files, root, &path, flags)
        }
        Op::SyncDir { dir } => io(resolve(root, &dir, libc::O_RDONLY | libc::O_DIRECTORY)
            .and_then(|fd| File::from(fd).sync_all()))
        .map(|()| Done::Synced),
        Op::List { dir } => io(list(root, &dir)).map(Done::Listed),
        Op::Remove { path } => io(leaf(root, &path).and_then(|(dir, name)| unlink(&dir, &name, 0)))
            .map(|()| Done::Removed),
        Op::RemoveDir { path } => {
            io(leaf(root, &path).and_then(|(dir, name)| unlink(&dir, &name, libc::AT_REMOVEDIR)))
                .map(|()| Done::Removed)
        }
        Op::Rename { from, to, replace } => {
            rename(root, &from, &to, replace).map(|()| Done::Renamed)
        }
        Op::CreateDir { dir } => io(leaf(root, &dir)).and_then(|(at, name)| create_dir(&at, &name)),
        other => panic!("a `Beneath` op runs a path op, not {:?}", other.kind()),
    };
    Outcome { buf: None, result }
}

fn io<T>(r: io::Result<T>) -> Result<T, IoError> {
    r.map_err(|e| beneath_error(&e))
}

/// Returns `e` as a path op beneath a root fails: a symbolic link or a path out of the root is
/// `Outside`.
fn beneath_error(e: &io::Error) -> IoError {
    match e.raw_os_error() {
        Some(libc::ELOOP | libc::EXDEV) => IoError::Outside,
        _ => error(e),
    }
}

fn c_str(bytes: &[u8]) -> io::Result<CString> {
    CString::new(bytes).map_err(|_| io::Error::from(ErrorKind::InvalidInput))
}

fn owned(fd: libc::c_int) -> io::Result<OwnedFd> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful open returns a new descriptor no one else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn check(r: libc::c_int) -> io::Result<()> {
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The kernel's `struct open_how` of `openat2`.
#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

/// Returns the error of a path that leaves its root.
fn outside() -> io::Error {
    io::Error::from_raw_os_error(libc::EXDEV)
}

/// Returns `path` opened from `root` with `flags`, every component resolved beneath it and none
/// a symbolic link.
fn resolve(root: &File, path: &str, flags: libc::c_int) -> io::Result<OwnedFd> {
    if path.starts_with('/') {
        return Err(outside());
    }
    let path = if path.is_empty() { "." } else { path };
    let c = c_str(path.as_bytes())?;
    let how = OpenHow {
        flags: u64::try_from(flags | libc::O_CLOEXEC).expect("open flags are positive"),
        mode: if flags & libc::O_CREAT == 0 { 0 } else { 0o644 },
        resolve: libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS,
    };
    let size = size_of::<OpenHow>();
    // SAFETY: `root` is an open descriptor, `c` a NUL-terminated path and `how` an `open_how` of
    // `size` bytes, each outliving the call.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            c.as_ptr(),
            std::ptr::from_ref(&how),
            size,
        )
    };
    let fd = libc::c_int::try_from(fd).expect("a descriptor or -1");
    owned(fd)
}

/// Returns the directory holding `path`, opened from `root`, and `path`'s last component.
fn leaf(root: &File, path: &str) -> io::Result<(OwnedFd, CString)> {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    if name.is_empty() || name == "." || name == ".." {
        return Err(outside());
    }
    let dir = resolve(root, dir, libc::O_PATH | libc::O_DIRECTORY)?;
    Ok((dir, c_str(name.as_bytes())?))
}

/// Returns the access flags of an open for `how`.
pub(super) fn access(how: OpenFor) -> libc::c_int {
    match how {
        OpenFor::Reading | OpenFor::Foreign => libc::O_RDONLY,
        OpenFor::Writing => libc::O_RDWR,
        OpenFor::Creating => libc::O_RDWR | libc::O_CREAT,
    }
}

fn open_file(files: &Files, root: &File, path: &str, flags: libc::c_int) -> Result<Done, IoError> {
    let fd = io(resolve(root, path, flags | libc::O_DIRECT))?;
    let file = File::from(fd);
    let len = file.metadata().map_err(|e| error(&e))?.len();
    Ok(Done::Opened {
        file: files.insert(file),
        len,
    })
}

fn unlink(dir: &impl AsRawFd, name: &CStr, flags: libc::c_int) -> io::Result<()> {
    // SAFETY: `dir` is an open descriptor and `name` a NUL-terminated name.
    check(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) })
}

/// Returns the file type bits of the entry `name` of `dir`, not following a symbolic link.
fn kind(dir: &OwnedFd, name: &CStr) -> Option<libc::mode_t> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    let flags = libc::AT_SYMLINK_NOFOLLOW;
    // SAFETY: `dir` is an open descriptor, `name` a NUL-terminated name and `st` room for a stat.
    let got = unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), st.as_mut_ptr(), flags) };
    if got != 0 {
        return None;
    }
    // SAFETY: a successful fstatat filled `st`.
    Some(unsafe { st.assume_init() }.st_mode & libc::S_IFMT)
}

fn is_dir(dir: &OwnedFd, name: &CStr) -> bool {
    kind(dir, name) == Some(libc::S_IFDIR)
}

fn create_dir(dir: &OwnedFd, name: &CStr) -> Result<Done, IoError> {
    // SAFETY: `dir` is an open descriptor and `name` a NUL-terminated name.
    let made = check(unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o777) });
    match made {
        Ok(()) => Ok(Done::Created),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => match kind(dir, name) {
            Some(libc::S_IFDIR) => Ok(Done::Present),
            Some(libc::S_IFLNK) => Err(IoError::Outside),
            _ => Err(IoError::Exists),
        },
        Err(e) => Err(beneath_error(&e)),
    }
}

fn renameat(
    from_dir: &impl AsRawFd,
    from: &CStr,
    to_dir: &impl AsRawFd,
    to: &CStr,
    flags: libc::c_uint,
) -> io::Result<()> {
    // SAFETY: both descriptors are open and both names NUL-terminated, outliving the call.
    let r = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from_dir.as_raw_fd(),
            from.as_ptr(),
            to_dir.as_raw_fd(),
            to.as_ptr(),
            flags,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn rename(root: &File, from: &str, to: &str, replace: bool) -> Result<(), IoError> {
    let (from_dir, from) = io(leaf(root, from))?;
    let (to_dir, to) = io(leaf(root, to))?;
    let renamed = |flags| renameat(&from_dir, &from, &to_dir, &to, flags);
    if replace {
        return io(renamed(0));
    }
    match renamed(libc::RENAME_NOREPLACE) {
        Err(e)
            if e.kind() == ErrorKind::AlreadyExists
                && is_dir(&from_dir, &from)
                && is_dir(&to_dir, &to) =>
        {
            renamed(0).map_err(|e| match e.kind() {
                ErrorKind::DirectoryNotEmpty => IoError::Exists,
                _ => beneath_error(&e),
            })
        }
        r => io(r),
    }
}

/// Returns the path from the root of each entry of `dir`.
fn list(root: &File, dir: &str) -> io::Result<Vec<String>> {
    let fd = resolve(root, dir, libc::O_RDONLY | libc::O_DIRECTORY)?;
    let raw = std::os::fd::IntoRawFd::into_raw_fd(fd);
    // SAFETY: `raw` is an open directory descriptor whose ownership passes to the stream.
    let stream = unsafe { libc::fdopendir(raw) };
    if stream.is_null() {
        let e = io::Error::last_os_error();
        // SAFETY: the stream did not take `raw`, which this function still owns.
        drop(unsafe { OwnedFd::from_raw_fd(raw) });
        return Err(e);
    }
    let mut out = Vec::new();
    loop {
        // SAFETY: `stream` is an open directory stream.
        let entry = unsafe { libc::readdir64(stream) };
        if entry.is_null() {
            break;
        }
        // SAFETY: a non-null entry of `readdir64` is valid until the next call on `stream`.
        let name = unsafe { (*entry).d_name.as_ptr() };
        // SAFETY: an entry's name is NUL-terminated and valid until the next call on `stream`.
        let name = unsafe { CStr::from_ptr(name) };
        let name = name.to_string_lossy();
        if name == "." || name == ".." {
            continue;
        }
        out.push(if dir.is_empty() {
            name.into_owned()
        } else {
            format!("{dir}/{name}")
        });
    }
    // SAFETY: `stream` is open and not used again; closing it closes `raw`.
    unsafe { libc::closedir(stream) };
    Ok(out)
}

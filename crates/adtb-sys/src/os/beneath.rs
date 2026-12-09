//! Path ops resolved from a directory held open, no symbolic link followed and no path leaving it.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::files::{Files, Outcome, error};
use crate::runtime::{Done, IoError, Op};

/// Returns the directory `path` held open as a root.
pub(super) fn open_root(path: &std::path::Path) -> Result<OwnedFd, IoError> {
    let c = c_str(path.as_os_str().as_encoded_bytes()).map_err(|e| error(&e))?;
    let flags = libc::O_DIRECTORY | libc::O_PATH | libc::O_CLOEXEC;
    // SAFETY: `c` is a NUL-terminated path that outlives the call.
    let fd = unsafe { libc::open(c.as_ptr(), flags) };
    owned(fd).map_err(|e| error(&e))
}

/// Run the path op `op` with its paths resolved from `root`.
///
/// Panics:
/// - `op` is not a path op.
pub(super) fn perform(files: &Files, root: &File, op: Op) -> Outcome {
    let result = match op {
        Op::Open { path, create } => {
            let flags = if create { libc::O_CREAT } else { 0 };
            open_file(files, root, &path, flags)
        }
        Op::CreateNew { path } => open_file(files, root, &path, libc::O_CREAT | libc::O_EXCL),
        Op::SyncDir { dir } => resolve(root, &dir, libc::O_RDONLY | libc::O_DIRECTORY)
            .and_then(|fd| io(File::from(fd).sync_all()))
            .map(|()| Done::Synced),
        Op::List { dir } => list(root, &dir).map(Done::Listed),
        Op::Remove { path } => leaf(root, &path)
            .and_then(|(dir, name)| unlink(&dir, &name, 0))
            .map(|()| Done::Removed),
        Op::RemoveDir { path } => leaf(root, &path)
            .and_then(|(dir, name)| unlink(&dir, &name, libc::AT_REMOVEDIR))
            .map(|()| Done::Removed),
        Op::Rename { from, to, replace } => {
            rename(root, (&from, &to), replace).map(|()| Done::Renamed)
        }
        Op::CreateDir { dir } => leaf(root, &dir).and_then(|(at, name)| create_dir(&at, &name)),
        other => panic!("a `Beneath` op runs a path op, not {:?}", other.kind()),
    };
    (None, result)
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

/// Returns `path` opened from `root` with `flags`, every component resolved beneath it and none
/// a symbolic link.
fn resolve(root: &File, path: &str, flags: libc::c_int) -> Result<OwnedFd, IoError> {
    if path.starts_with('/') {
        return Err(IoError::Outside);
    }
    let path = if path.is_empty() { "." } else { path };
    let c = io(c_str(path.as_bytes()))?;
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
    io(owned(fd))
}

/// Returns the directory holding `path`, opened from `root`, and `path`'s last component.
fn leaf(root: &File, path: &str) -> Result<(OwnedFd, CString), IoError> {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    if name.is_empty() || name == "." || name == ".." {
        return Err(IoError::Outside);
    }
    let dir = resolve(root, dir, libc::O_PATH | libc::O_DIRECTORY)?;
    Ok((dir, io(c_str(name.as_bytes()))?))
}

fn open_file(files: &Files, root: &File, path: &str, flags: libc::c_int) -> Result<Done, IoError> {
    let fd = resolve(root, path, flags | libc::O_RDWR | libc::O_DIRECT)?;
    let file = File::from(fd);
    let len = file.metadata().map_err(|e| error(&e))?.len();
    Ok(Done::Opened {
        file: files.insert(file),
        len,
    })
}

fn unlink(dir: &OwnedFd, name: &CStr, flags: libc::c_int) -> Result<(), IoError> {
    // SAFETY: `dir` is an open descriptor and `name` a NUL-terminated name.
    io(check(unsafe {
        libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags)
    }))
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
    (from_dir, from): (&OwnedFd, &CStr),
    (to_dir, to): (&OwnedFd, &CStr),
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

fn rename(root: &File, (from, to): (&str, &str), replace: bool) -> Result<(), IoError> {
    let (from_dir, from) = leaf(root, from)?;
    let (to_dir, to) = leaf(root, to)?;
    let (a, b) = ((&from_dir, &*from), (&to_dir, &*to));
    if replace {
        return io(renameat(a, b, 0));
    }
    match renameat(a, b, libc::RENAME_NOREPLACE) {
        Err(e)
            if e.kind() == ErrorKind::AlreadyExists
                && is_dir(&from_dir, &from)
                && is_dir(&to_dir, &to) =>
        {
            renameat(a, b, 0).map_err(|e| match e.kind() {
                ErrorKind::DirectoryNotEmpty => IoError::Exists,
                _ => beneath_error(&e),
            })
        }
        r => io(r),
    }
}

/// Returns the path from the root of each entry of `dir`.
fn list(root: &File, dir: &str) -> Result<Vec<String>, IoError> {
    let fd = resolve(root, dir, libc::O_RDONLY | libc::O_DIRECTORY)?;
    let raw = std::os::fd::IntoRawFd::into_raw_fd(fd);
    // SAFETY: `raw` is an open directory descriptor whose ownership passes to the stream.
    let stream = unsafe { libc::fdopendir(raw) };
    if stream.is_null() {
        let e = io::Error::last_os_error();
        // SAFETY: the stream did not take `raw`, which this function still owns.
        drop(unsafe { OwnedFd::from_raw_fd(raw) });
        return Err(beneath_error(&e));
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

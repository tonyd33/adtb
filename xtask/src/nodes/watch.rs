//! A run of a command that fails when it or a process under it opens a file its node does not
//! declare.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::mpsc;
use std::{mem, ptr, thread};

use crate::step::say;

#[cfg(target_arch = "x86_64")]
const ARCH: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const ARCH: u32 = 0xc000_00b7;

/// The system calls that open a file by its path, each with the place of the path among its
/// arguments and of its flags, when these are an argument.
#[cfg(target_arch = "x86_64")]
const OPENS: [(libc::c_long, usize, Option<usize>); 3] = [
    (libc::SYS_open, 0, Some(1)),
    (libc::SYS_openat, 1, Some(2)),
    (libc::SYS_openat2, 1, None),
];
#[cfg(target_arch = "aarch64")]
const OPENS: [(libc::c_long, usize, Option<usize>); 2] =
    [(libc::SYS_openat, 1, Some(2)), (libc::SYS_openat2, 1, None)];

const RECV: libc::Ioctl = 0xc050_2100;
const SEND: libc::Ioctl = 0xc018_2101;
const ID_VALID: libc::Ioctl = 0x4008_2102;

/// The files of a checkout a node does not declare.
pub(super) struct Undeclared {
    root: PathBuf,
    /// Each path from the root between two NULs.
    paths: Vec<u8>,
}

impl Undeclared {
    /// Returns the list of `files` of the checkout at `root`.
    pub(super) fn text(root: &Path, files: &[&PathBuf]) -> Vec<u8> {
        let mut text = root.as_os_str().as_bytes().to_vec();
        text.push(0);
        for file in files {
            text.extend(file.as_os_str().as_bytes());
            text.push(0);
        }
        text
    }

    /// Returns the files `list` holds as [`Self::text`] writes them.
    pub(super) fn read(list: &Path) -> Result<Self, String> {
        let failed = |e: &dyn std::fmt::Display| format!("reading {}: {e}", list.display());
        let text = std::fs::read(list).map_err(|e| failed(&e))?;
        let end = (text.iter().position(|&byte| byte == 0)).ok_or_else(|| failed(&"no root"))?;
        let root = PathBuf::from(OsStr::from_bytes(&text[..end]));
        if !root.is_absolute() || text.last() != Some(&0) {
            return Err(failed(&"it is no list of files"));
        }
        let paths = text[end..].to_vec();
        Ok(Self { root, paths })
    }

    /// Returns `path` from the root when it is an undeclared file or a directory over one.
    pub(super) fn holds(&self, path: &Path) -> Option<PathBuf> {
        let path = path.strip_prefix(&self.root).ok()?;
        let name = path.as_os_str().as_bytes();
        let held = name.is_empty() && self.paths.len() > 1
            || [0, b'/'].into_iter().any(|end| {
                let sought = [&[0], name, &[end]].concat();
                memmem(&self.paths, &sought)
            });
        held.then(|| path.to_path_buf())
    }
}

fn memmem(text: &[u8], sought: &[u8]) -> bool {
    // SAFETY: each pointer names as many bytes as the length beside it.
    let found = unsafe {
        libc::memmem(
            text.as_ptr().cast(),
            text.len(),
            sought.as_ptr().cast(),
            sought.len(),
        )
    };
    !found.is_null()
}

/// Run `command` in place of this process. Returns only why it did not.
pub(super) fn become_it(command: &[OsString]) -> String {
    let Some((program, args)) = command.split_first() else {
        return "no command to run".to_owned();
    };
    let e = Command::new(program).args(args).exec();
    format!("{} did not start: {e}", program.display())
}

/// Run `command` and return how it exited. Fails, naming each file, when a process of it opened
/// one `undeclared` holds, whether the open succeeded or not.
pub(super) fn run(
    node: &str,
    command: &[OsString],
    undeclared: &Undeclared,
) -> Result<ExitStatus, String> {
    let (program, args) = command.split_first().ok_or("no command to watch")?;
    let mut child = Command::new(program);
    child.args(args);
    let failed = |e: io::Error| format!("watching {}: {e}", program.display());
    let (ends, end) = io::pipe().map_err(failed)?;
    let (sender, listeners) = mpsc::channel();
    let mut opened = BTreeSet::new();
    // The filter holds for the thread that installs it and for what that thread starts, so this
    // one can answer it.
    let status = thread::scope(|s| {
        let runner = s.spawn(move || {
            let listening = listen();
            let ready = listening.is_ok();
            let sent = sender.send(listening);
            let status = (ready && sent.is_ok()).then(|| child.status());
            drop(end);
            status
        });
        let listener = listeners.recv().map_err(|e| format!("watching: {e}"))?;
        let listener = listener.map_err(|e| {
            format!(
                "the kernel refuses to watch {node}: {e}; `cargo xtask check --all` runs it \
                 unwatched and records nothing"
            )
        })?;
        while wait(&listener, &ends).map_err(failed)? {
            answer(&listener, undeclared, &mut opened).map_err(failed)?;
        }
        (runner.join().ok().flatten())
            .ok_or("the watched command was not waited for")?
            .map_err(failed)
    })?;
    if opened.is_empty() {
        return Ok(status);
    }
    for file in &opened {
        say(format_args!(
            "{node} opened {file}, which it does not declare"
        ))?;
    }
    Err(format!(
        "{node} opened {} files it does not declare: add them to its row of \
         xtask/src/nodes/table.rs; the command ended with {status}",
        opened.len()
    ))
}

/// Returns why the kernel refuses to watch a command, `None` when it does not.
pub(super) fn refused() -> Option<String> {
    // The filter stays with the thread, which ends.
    match thread::scope(|s| s.spawn(listen).join()) {
        Ok(Ok(_)) => None,
        Ok(Err(e)) => Some(e.to_string()),
        Err(_) => Some("the probe panicked".to_owned()),
    }
}

/// End this process as `status` ended.
pub(super) fn end_as(status: ExitStatus) -> ! {
    if let Some(signal) = status.signal() {
        // SAFETY: neither call takes a pointer; the signal's default action ends this process.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
        // SAFETY: as above.
        unsafe { libc::raise(signal) };
    }
    std::process::exit(status.code().unwrap_or(1))
}

/// Make each open by path of this thread and of every process it starts wait for the holder of the
/// returned descriptor.
pub(super) fn listen() -> io::Result<OwnedFd> {
    let op = |code: u32, k: u32, jt: usize, jf: usize| libc::sock_filter {
        code: code as u16,
        jt: jt as u8,
        jf: jf as u8,
        k,
    };
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let equal = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let ret = libc::BPF_RET | libc::BPF_K;
    let mut program = vec![
        op(load, mem::offset_of!(libc::seccomp_data, arch) as u32, 0, 0),
        op(equal, ARCH, 0, OPENS.len() + 1),
        op(load, mem::offset_of!(libc::seccomp_data, nr) as u32, 0, 0),
    ];
    for (i, (call, _, _)) in OPENS.iter().enumerate() {
        program.push(op(equal, *call as u32, OPENS.len() - i, 0));
    }
    program.push(op(ret, libc::SECCOMP_RET_ALLOW, 0, 0));
    program.push(op(ret, libc::SECCOMP_RET_USER_NOTIF, 0, 0));
    let filter = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_mut_ptr(),
    };
    // SAFETY: the call takes integers.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let flags =
        libc::SECCOMP_FILTER_FLAG_NEW_LISTENER | libc::SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV;
    // SAFETY: `filter` names `program`, and both live past the call, which copies them.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            flags,
            ptr::from_ref(&filter),
        )
    };
    let fd = i32::try_from(fd).ok().filter(|fd| *fd >= 0);
    let fd = fd.ok_or_else(io::Error::last_os_error)?;
    // SAFETY: the kernel returned `fd` new, and nothing else holds it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Wait for an open to answer, or return false once the writer of `ends` is dropped.
fn wait(listener: &OwnedFd, ends: &io::PipeReader) -> io::Result<bool> {
    let mut polled = [listener.as_raw_fd(), ends.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        // SAFETY: the pointer names as many `pollfd` as the count says.
        if unsafe { libc::poll(polled.as_mut_ptr(), 2, -1) } >= 0 {
            return Ok(polled[0].revents & libc::POLLIN != 0 || polled[1].revents == 0);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// Take one open from `listener`, add what it names to `opened` when `undeclared` holds it, and let
/// it go on. An open whose process is gone is none.
fn answer(
    listener: &OwnedFd,
    undeclared: &Undeclared,
    opened: &mut BTreeSet<String>,
) -> io::Result<()> {
    // SAFETY: seccomp_notif is plain data, valid zeroed, which the call wants.
    let mut open: libc::seccomp_notif = unsafe { mem::zeroed() };
    if ask(listener, RECV, &mut open)?.is_none() {
        return Ok(());
    }
    let named = match path(&open) {
        Ok(path) => path.and_then(|path| {
            let path = path.canonicalize().ok()?;
            Some(undeclared.holds(&path)?.display().to_string())
        }),
        Err(e) => Some(format!("a path that does not read, {e}")),
    };
    // A pid is reused only once its process is gone, and then the open is no longer valid.
    if let Some(named) = named
        && ask(listener, ID_VALID, &mut open.id)?.is_some()
    {
        opened.insert(if named.is_empty() {
            "the root".to_owned()
        } else {
            named
        });
    }
    // SAFETY: seccomp_notif_resp is plain data, valid zeroed.
    let mut go_on: libc::seccomp_notif_resp = unsafe { mem::zeroed() };
    go_on.id = open.id;
    go_on.flags = libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32;
    ask(listener, SEND, &mut go_on)?;
    Ok(())
}

/// Make the call `request` of `listener` on `about`. Returns `None` when the open is gone.
fn ask<T>(listener: &OwnedFd, request: libc::Ioctl, about: &mut T) -> io::Result<Option<()>> {
    loop {
        // SAFETY: each request takes a pointer to the `T` its caller passes, this frame's.
        if unsafe { libc::ioctl(listener.as_raw_fd(), request, ptr::from_mut(about)) } == 0 {
            return Ok(Some(()));
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ENOENT) => return Ok(None),
            Some(libc::EINTR) => {}
            _ => return Err(e),
        }
    }
}

/// Returns the path `open` names as a process outside its own sees it, `None` when it reads nothing.
fn path(open: &libc::seccomp_notif) -> io::Result<Option<PathBuf>> {
    let call = libc::c_long::from(open.data.nr);
    let Some((_, at, flags)) = OPENS.iter().find(|(nr, _, _)| *nr == call) else {
        return Err(io::Error::other(format!("system call {call}")));
    };
    let args = open.data.args;
    if flags.is_some_and(|flags| args[flags] & libc::O_PATH as u64 != 0) {
        return Ok(None);
    }
    let proc = PathBuf::from(format!("/proc/{}", open.pid));
    let mut name = [0; libc::PATH_MAX as usize];
    let Ok(read) = File::open(proc.join("mem"))?.read_at(&mut name, args[*at]) else {
        // The open fails on the same address.
        return Ok(None);
    };
    let Some(end) = name[..read].iter().position(|&byte| byte == 0) else {
        return Ok(None);
    };
    let name = Path::new(OsStr::from_bytes(&name[..end]));
    if let Ok(own) = name.strip_prefix("/proc/self") {
        return Ok(Some(proc.join(own)));
    }
    if name.is_absolute() {
        return Ok(Some(name.to_path_buf()));
    }
    let dir = match args[0] as i32 {
        _ if *at == 0 => "cwd".to_owned(),
        libc::AT_FDCWD => "cwd".to_owned(),
        fd => format!("fd/{fd}"),
    };
    Ok(Some(proc.join(dir).read_link()?.join(name)))
}

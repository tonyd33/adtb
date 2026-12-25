use std::ffi::{CStr, CString};
use std::io;
use std::mem::{self, MaybeUninit};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::ops::Range;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::path::Path;
use std::sync::{Arc, PoisonError, RwLock};

use super::files::Outcome;

#[cfg(test)]
#[path = "tests/sockets.rs"]
mod tests;
use crate::runtime::{Addr, AlignedBuf, Creds, Done, IoError, Peer, Shut, SocketId};

/// The sockets one runtime has open.
///
/// Every socket is opened close-on-exec, and non-blocking unless the backend waits for it in
/// the kernel.
#[derive(Debug)]
pub(crate) struct Sockets {
    open: RwLock<Vec<Option<Arc<Sock>>>>,
    blocking: bool,
}

#[derive(Debug)]
pub(crate) struct Sock {
    fd: OwnedFd,
    tcp: bool,
}

impl Sock {
    pub(crate) fn fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub(crate) fn is_tcp(&self) -> bool {
        self.tcp
    }
}

/// Which readiness a waiting socket op waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dir {
    Read,
    Write,
}

/// A socket op that waits on its socket.
#[derive(Debug)]
pub(crate) enum Job {
    Accept(Arc<Sock>),
    /// A `Connect` the kernel has started, its socket not yet open in the table.
    Connect(Arc<Sock>),
    Recv(Arc<Sock>, AlignedBuf),
    Send(Arc<Sock>, AlignedBuf, Range<usize>),
}

impl Job {
    pub(crate) fn fd(&self) -> RawFd {
        match self {
            Job::Accept(s) | Job::Connect(s) | Job::Recv(s, _) | Job::Send(s, ..) => s.fd(),
        }
    }

    pub(crate) fn dir(&self) -> Dir {
        match self {
            Job::Accept(_) | Job::Recv(..) => Dir::Read,
            Job::Connect(_) | Job::Send(..) => Dir::Write,
        }
    }

    /// Returns the outcome of the job taken by a `Cancel`.
    pub(crate) fn canceled(self) -> Outcome {
        let buf = match self {
            Job::Recv(_, buf) | Job::Send(_, buf, _) => Some(buf),
            Job::Accept(_) | Job::Connect(_) => None,
        };
        Outcome {
            buf,
            result: Err(IoError::Canceled),
        }
    }
}

/// What a socket op's system call left.
#[derive(Debug)]
pub(crate) enum Attempt {
    Done(Outcome),
    /// The op waits for its socket's readiness.
    Wait(Job),
}

fn cvt(r: libc::c_int) -> Result<libc::c_int, i32> {
    if r < 0 { Err(errno()) } else { Ok(r) }
}

fn errno() -> i32 {
    io::Error::last_os_error()
        .raw_os_error()
        .expect("a failed system call sets errno")
}

fn would_block(e: i32) -> bool {
    e == libc::EAGAIN || e == libc::EWOULDBLOCK
}

fn full(e: i32) -> bool {
    matches!(
        e,
        libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM
    )
}

/// Returns the error of a `Recv`, `Send`, `Accept` or `Shutdown` that failed with `e`.
pub(crate) fn stream_error(e: i32) -> IoError {
    match e {
        libc::ECONNRESET
        | libc::EPIPE
        | libc::ETIMEDOUT
        | libc::ECONNABORTED
        | libc::ENOTCONN
        | libc::EHOSTUNREACH
        | libc::ENETUNREACH
        | libc::ENETDOWN
        | libc::EHOSTDOWN => IoError::Reset,
        libc::ECANCELED => IoError::Canceled,
        e if full(e) => IoError::Full,
        _ => IoError::Failed,
    }
}

/// Returns the error of a `Connect` that failed with `e`.
pub(crate) fn connect_error(e: i32) -> IoError {
    match e {
        libc::ECONNREFUSED
        | libc::ENETUNREACH
        | libc::EHOSTUNREACH
        | libc::ETIMEDOUT
        | libc::ECONNRESET
        | libc::EAGAIN => IoError::Refused,
        libc::ENOENT => IoError::NotFound,
        libc::ECANCELED => IoError::Canceled,
        e if full(e) => IoError::Full,
        _ => IoError::Failed,
    }
}

/// A socket address in the form the kernel takes.
pub(crate) struct RawAddr {
    storage: libc::sockaddr_storage,
    len: libc::socklen_t,
    family: libc::c_int,
}

impl RawAddr {
    pub(crate) fn ptr(&self) -> *const libc::sockaddr {
        std::ptr::from_ref(&self.storage).cast()
    }

    pub(crate) fn len(&self) -> libc::socklen_t {
        self.len
    }

    /// Returns `addr` for the kernel, or `None` for a Unix path that is relative, holds a NUL or
    /// does not fit.
    fn of(addr: &Addr) -> Option<RawAddr> {
        // SAFETY: an all-zero sockaddr_storage is a valid value.
        let mut storage: libc::sockaddr_storage = unsafe { mem::zeroed() };
        let (len, family) = match addr {
            Addr::Unix(path) => {
                let bytes = path.as_os_str().as_bytes();
                // SAFETY: sockaddr_storage is larger than and aligned for sockaddr_un.
                let un =
                    unsafe { &mut *std::ptr::from_mut(&mut storage).cast::<libc::sockaddr_un>() };
                if !path.is_absolute() || bytes.contains(&0) || bytes.len() >= un.sun_path.len() {
                    return None;
                }
                un.sun_family = libc::AF_UNIX as libc::sa_family_t;
                for (dst, src) in un.sun_path.iter_mut().zip(bytes) {
                    *dst = *src as libc::c_char;
                }
                (
                    mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1,
                    libc::AF_UNIX,
                )
            }
            Addr::Tcp(SocketAddr::V4(a)) => {
                // SAFETY: sockaddr_storage is larger than and aligned for sockaddr_in.
                let sin =
                    unsafe { &mut *std::ptr::from_mut(&mut storage).cast::<libc::sockaddr_in>() };
                sin.sin_family = libc::AF_INET as libc::sa_family_t;
                sin.sin_port = a.port().to_be();
                sin.sin_addr.s_addr = u32::from(*a.ip()).to_be();
                (size_of::<libc::sockaddr_in>(), libc::AF_INET)
            }
            Addr::Tcp(SocketAddr::V6(a)) => {
                // SAFETY: sockaddr_storage is larger than and aligned for sockaddr_in6.
                let sin6 =
                    unsafe { &mut *std::ptr::from_mut(&mut storage).cast::<libc::sockaddr_in6>() };
                sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
                sin6.sin6_port = a.port().to_be();
                sin6.sin6_addr.s6_addr = a.ip().octets();
                sin6.sin6_flowinfo = a.flowinfo();
                sin6.sin6_scope_id = a.scope_id();
                (size_of::<libc::sockaddr_in6>(), libc::AF_INET6)
            }
        };
        Some(RawAddr {
            storage,
            len: libc::socklen_t::try_from(len).expect("a socket address fits a socklen_t"),
            family,
        })
    }

    fn tcp(&self) -> Option<SocketAddr> {
        match libc::c_int::from(self.storage.ss_family) {
            libc::AF_INET => {
                // SAFETY: the kernel wrote a sockaddr_in for this family.
                let sin =
                    unsafe { &*std::ptr::from_ref(&self.storage).cast::<libc::sockaddr_in>() };
                Some(SocketAddr::V4(SocketAddrV4::new(
                    Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)),
                    u16::from_be(sin.sin_port),
                )))
            }
            libc::AF_INET6 => {
                // SAFETY: the kernel wrote a sockaddr_in6 for this family.
                let sin6 =
                    unsafe { &*std::ptr::from_ref(&self.storage).cast::<libc::sockaddr_in6>() };
                Some(SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::from(sin6.sin6_addr.s6_addr),
                    u16::from_be(sin6.sin6_port),
                    sin6.sin6_flowinfo,
                    sin6.sin6_scope_id,
                )))
            }
            _ => None,
        }
    }
}

/// Returns the address `get` writes for `fd`, `getsockname` or `getpeername`, as TCP.
fn tcp_name(
    fd: RawFd,
    get: unsafe extern "C" fn(
        libc::c_int,
        *mut libc::sockaddr,
        *mut libc::socklen_t,
    ) -> libc::c_int,
) -> Result<SocketAddr, i32> {
    let mut raw = RawAddr {
        // SAFETY: an all-zero sockaddr_storage is a valid value.
        storage: unsafe { mem::zeroed() },
        len: libc::socklen_t::try_from(size_of::<libc::sockaddr_storage>())
            .expect("a sockaddr_storage fits a socklen_t"),
        family: 0,
    };
    // SAFETY: `raw` is a valid, writable address of the length passed.
    cvt(unsafe {
        get(
            fd,
            std::ptr::from_mut(&mut raw.storage).cast(),
            std::ptr::from_mut(&mut raw.len),
        )
    })?;
    raw.tcp().ok_or(libc::EAFNOSUPPORT)
}

fn set_int(
    fd: RawFd,
    level: libc::c_int,
    name: libc::c_int,
    value: libc::c_int,
) -> Result<(), i32> {
    let len = libc::socklen_t::try_from(size_of::<libc::c_int>()).expect("an int's size");
    // SAFETY: `value` is a valid int for the call's duration.
    cvt(unsafe { libc::setsockopt(fd, level, name, std::ptr::from_ref(&value).cast(), len) })
        .map(drop)
}

fn get<T>(fd: RawFd, level: libc::c_int, name: libc::c_int) -> Result<T, i32> {
    let mut value = MaybeUninit::<T>::zeroed();
    let mut len = libc::socklen_t::try_from(size_of::<T>()).expect("an option's size");
    // SAFETY: `value` is a valid, writable buffer of the length passed.
    cvt(unsafe {
        libc::getsockopt(
            fd,
            level,
            name,
            value.as_mut_ptr().cast(),
            std::ptr::from_mut(&mut len),
        )
    })?;
    // SAFETY: every option read here is a plain integer struct, valid when zeroed.
    Ok(unsafe { value.assume_init() })
}

/// Returns the credentials the kernel recorded for the peer of the Unix socket `fd`.
fn creds(fd: RawFd) -> Result<Creds, i32> {
    let cred: libc::ucred = get(fd, libc::SOL_SOCKET, libc::SO_PEERCRED)?;
    Ok(Creds {
        uid: cred.uid,
        gid: cred.gid,
        pid: cred.pid,
    })
}

fn ok(d: Done) -> Attempt {
    Attempt::Done(Outcome::bare(Ok(d)))
}

fn failed(e: IoError) -> Attempt {
    Attempt::Done(Outcome::failed(e))
}

impl Sockets {
    /// Returns an empty table whose sockets are blocking when `blocking` is set.
    pub(crate) fn new(blocking: bool) -> Sockets {
        Sockets {
            open: RwLock::default(),
            blocking,
        }
    }

    /// Panics:
    /// - `id` is not open.
    pub(crate) fn get(&self, id: SocketId) -> Arc<Sock> {
        let open = self.open.read().unwrap_or_else(PoisonError::into_inner);
        open.get(id.get() as usize)
            .and_then(Option::clone)
            .unwrap_or_else(|| panic!("{id:?} is not open in this process"))
    }

    fn insert(&self, sock: Arc<Sock>) -> SocketId {
        let mut open = self.open.write().unwrap_or_else(PoisonError::into_inner);
        let id = SocketId::new(open.len());
        open.push(Some(sock));
        id
    }

    /// Release `id`, closing its descriptor once no op holds it.
    ///
    /// Panics:
    /// - `id` is not open.
    pub(crate) fn close(&self, id: SocketId) -> Done {
        let mut open = self.open.write().unwrap_or_else(PoisonError::into_inner);
        let slot = open.get_mut(id.get() as usize).and_then(Option::take);
        assert!(slot.is_some(), "{id:?} is not open in this process");
        Done::Closed
    }

    /// Returns a new socket of `family`, close-on-exec, its descriptor not yet in the table.
    pub(crate) fn socket(&self, family: libc::c_int) -> Result<Arc<Sock>, i32> {
        let nonblock = if self.blocking {
            0
        } else {
            libc::SOCK_NONBLOCK
        };
        let flags = libc::SOCK_STREAM | libc::SOCK_CLOEXEC | nonblock;
        // SAFETY: socket takes no pointers.
        let fd = cvt(unsafe { libc::socket(family, flags, 0) })?;
        // SAFETY: a successful socket returns a new descriptor no one else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let tcp = family != libc::AF_UNIX;
        if tcp {
            set_int(fd.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_NODELAY, 1)?;
        }
        Ok(Arc::new(Sock { fd, tcp }))
    }

    pub(crate) fn listen(&self, addr: Addr) -> Result<Done, IoError> {
        let raw = RawAddr::of(&addr).ok_or(IoError::Failed)?;
        let listen_error = |e| match e {
            libc::EADDRINUSE => IoError::Exists,
            e if full(e) => IoError::Full,
            _ => IoError::Failed,
        };
        let sock = self.socket(raw.family).map_err(listen_error)?;
        let fd = sock.fd();
        if sock.tcp {
            set_int(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1).map_err(listen_error)?;
        }
        // SAFETY: `raw` is a valid address of the length passed.
        let bind = || cvt(unsafe { libc::bind(fd, raw.ptr(), raw.len()) });
        match (bind(), &addr) {
            (Err(libc::EADDRINUSE), Addr::Unix(path)) if self.stale(path) => {
                std::fs::remove_file(path).map_err(|_| IoError::Exists)?;
                bind().map_err(listen_error)?;
            }
            (r, _) => drop(r.map_err(listen_error)?),
        }
        // SAFETY: listen takes no pointers.
        cvt(unsafe { libc::listen(fd, libc::SOMAXCONN) }).map_err(listen_error)?;
        let addr = match addr {
            Addr::Tcp(_) => Addr::Tcp(tcp_name(fd, libc::getsockname).map_err(listen_error)?),
            unix @ Addr::Unix(_) => unix,
        };
        Ok(Done::Listening {
            socket: self.insert(sock),
            addr,
        })
    }

    /// Returns whether `path` is a socket nobody accepts on.
    fn stale(&self, path: &Path) -> bool {
        let is_socket = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket());
        let Some(raw) = RawAddr::of(&Addr::Unix(path.to_owned())) else {
            return false;
        };
        let probe = || -> Result<(), i32> {
            // SAFETY: socket takes no pointers.
            let fd = cvt(unsafe {
                libc::socket(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                    0,
                )
            })?;
            // SAFETY: a successful socket returns a new descriptor no one else owns.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            // SAFETY: `raw` is a valid address of the length passed.
            cvt(unsafe { libc::connect(fd.as_raw_fd(), raw.ptr(), raw.len()) }).map(drop)
        };
        is_socket && probe() == Err(libc::ECONNREFUSED)
    }

    /// Returns the outcome of a socket op, or the job it waits on.
    ///
    /// Panics:
    /// - `op` is not a socket op this table runs: `Accept`, `Connect`, `Recv`, `Send`,
    ///   `Listen`, `Shutdown`, `CloseSocket` or `UserName`.
    pub(crate) fn start(&self, op: crate::runtime::Op) -> Attempt {
        use crate::runtime::Op;
        match op {
            Op::Listen { addr } => Attempt::Done(Outcome::bare(self.listen(addr))),
            Op::Accept { socket } => self.resume(Job::Accept(self.get(socket))),
            Op::Connect { addr } => self.connect(&addr),
            Op::Recv { socket, buf } => self.resume(Job::Recv(self.get(socket), buf)),
            Op::Send { socket, buf, bytes } => {
                assert!(
                    !bytes.is_empty() && bytes.end <= buf.len(),
                    "a Send names a nonempty range of its buffer"
                );
                self.resume(Job::Send(self.get(socket), buf, bytes))
            }
            Op::Shutdown { socket, how } => {
                Attempt::Done(Outcome::bare(shutdown(&self.get(socket), how)))
            }
            Op::CloseSocket { socket } => ok(self.close(socket)),
            Op::UserName { uid } => Attempt::Done(Outcome::bare(user_name(uid))),
            op => unreachable!("{:?} is not a socket op the table runs", op.kind()),
        }
    }

    /// Returns a new socket to connect to `addr` and the address in the kernel's form.
    pub(crate) fn connecting(&self, addr: &Addr) -> Result<(Arc<Sock>, RawAddr), IoError> {
        let raw = RawAddr::of(addr).ok_or(IoError::Failed)?;
        let sock = self.socket(raw.family).map_err(connect_error)?;
        Ok((sock, raw))
    }

    /// Returns the `Connected` of `sock`, whose connect succeeded, opening it.
    pub(crate) fn connected(&self, sock: Arc<Sock>) -> Done {
        Done::Connected {
            socket: self.insert(sock),
        }
    }

    fn connect(&self, addr: &Addr) -> Attempt {
        let (sock, raw) = match self.connecting(addr) {
            Ok(opened) => opened,
            Err(e) => return failed(e),
        };
        // SAFETY: `raw` is a valid address of the length passed.
        match cvt(unsafe { libc::connect(sock.fd(), raw.ptr(), raw.len()) }) {
            Ok(_) => ok(self.connected(sock)),
            Err(libc::EINPROGRESS) => Attempt::Wait(Job::Connect(sock)),
            Err(e) => failed(connect_error(e)),
        }
    }

    /// Returns the outcome of `job` attempted once more, or `job` if it still waits.
    pub(crate) fn resume(&self, job: Job) -> Attempt {
        match job {
            Job::Accept(sock) => self.accept(sock),
            Job::Connect(sock) => {
                match get::<libc::c_int>(sock.fd(), libc::SOL_SOCKET, libc::SO_ERROR) {
                    Ok(0) => ok(self.connected(sock)),
                    Ok(e) | Err(e) => failed(connect_error(e)),
                }
            }
            Job::Recv(sock, mut buf) => {
                // SAFETY: `buf` is a valid, writable buffer of the length passed.
                let n = unsafe { libc::recv(sock.fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
                match transferred(n) {
                    Ok(n) => Attempt::Done(Outcome {
                        buf: Some(buf),
                        result: Ok(Done::Received(n)),
                    }),
                    Err(e) if would_block(e) || e == libc::EINTR => {
                        Attempt::Wait(Job::Recv(sock, buf))
                    }
                    Err(e) => Attempt::Done(Outcome {
                        buf: Some(buf),
                        result: Err(stream_error(e)),
                    }),
                }
            }
            Job::Send(sock, buf, bytes) => {
                let part = &buf[bytes.clone()];
                // SAFETY: `part` is a valid buffer of the length passed.
                let n = unsafe {
                    libc::send(
                        sock.fd(),
                        part.as_ptr().cast(),
                        part.len(),
                        libc::MSG_NOSIGNAL,
                    )
                };
                match transferred(n) {
                    Ok(n) => Attempt::Done(Outcome {
                        buf: Some(buf),
                        result: Ok(Done::Sent(n)),
                    }),
                    Err(e) if would_block(e) || e == libc::EINTR => {
                        Attempt::Wait(Job::Send(sock, buf, bytes))
                    }
                    Err(e) => Attempt::Done(Outcome {
                        buf: Some(buf),
                        result: Err(stream_error(e)),
                    }),
                }
            }
        }
    }

    fn accept(&self, sock: Arc<Sock>) -> Attempt {
        let nonblock = if self.blocking {
            0
        } else {
            libc::SOCK_NONBLOCK
        };
        loop {
            // SAFETY: accept4 with null address pointers writes no address.
            let r = unsafe {
                libc::accept4(
                    sock.fd(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_CLOEXEC | nonblock,
                )
            };
            match cvt(r) {
                Ok(fd) => {
                    // SAFETY: a successful accept4 returns a new descriptor no one else owns.
                    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
                    return Attempt::Done(Outcome::bare(self.accepted(fd, sock.tcp)));
                }
                Err(libc::EINTR | libc::ECONNABORTED) => {}
                Err(e) if would_block(e) => return Attempt::Wait(Job::Accept(sock)),
                Err(e) => return failed(stream_error(e)),
            }
        }
    }

    /// Returns the `Accepted` of the connected socket `fd` a listener accepted, opening it.
    pub(crate) fn accepted(&self, fd: OwnedFd, tcp: bool) -> Result<Done, IoError> {
        let raw = fd.as_raw_fd();
        let peer = if tcp {
            set_int(raw, libc::IPPROTO_TCP, libc::TCP_NODELAY, 1).map_err(stream_error)?;
            Peer::Tcp(tcp_name(raw, libc::getpeername).map_err(stream_error)?)
        } else {
            Peer::Unix(creds(raw).map_err(stream_error)?)
        };
        Ok(Done::Accepted {
            socket: self.insert(Arc::new(Sock { fd, tcp })),
            peer,
        })
    }
}

fn transferred(n: isize) -> Result<usize, i32> {
    usize::try_from(n).map_err(|_| errno())
}

pub(crate) fn shut(how: Shut) -> libc::c_int {
    match how {
        Shut::Send => libc::SHUT_WR,
        Shut::Both => libc::SHUT_RDWR,
    }
}

/// Returns the outcome of a `Shutdown` whose system call returned `e`, or succeeded.
pub(crate) fn shutdown_result(r: Result<(), i32>) -> Result<Done, IoError> {
    match r {
        Ok(()) | Err(libc::ENOTCONN) => Ok(Done::Shut),
        Err(e) => Err(stream_error(e)),
    }
}

fn shutdown(sock: &Sock, how: Shut) -> Result<Done, IoError> {
    // SAFETY: shutdown takes no pointers.
    shutdown_result(cvt(unsafe { libc::shutdown(sock.fd(), shut(how)) }).map(drop))
}

/// Returns the name of the host's user `uid`.
pub(crate) fn user_name(uid: u32) -> Result<Done, IoError> {
    let mut buf = vec![0u8; 1024];
    loop {
        let mut pwd = MaybeUninit::<libc::passwd>::zeroed();
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `pwd` and `buf` are valid, writable buffers of the lengths passed.
        let r = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                std::ptr::from_mut(&mut found),
            )
        };
        match r {
            0 if found.is_null() => return Err(IoError::NotFound),
            0 => {
                // SAFETY: a successful getpwuid_r that found the user filled `pwd`.
                let pwd = unsafe { pwd.assume_init() };
                // SAFETY: the name is a NUL-terminated string in `buf`, which outlives this read.
                let name = unsafe { CStr::from_ptr(pwd.pw_name) };
                let name = CString::from(name)
                    .into_string()
                    .map_err(|_| IoError::Failed)?;
                return Ok(Done::UserName(name));
            }
            libc::ERANGE if buf.len() < 1 << 20 => buf.resize(buf.len() * 2, 0),
            libc::EINTR => {}
            libc::ENOENT | libc::ESRCH => return Err(IoError::NotFound),
            e if full(e) => return Err(IoError::Full),
            _ => return Err(IoError::Failed),
        }
    }
}

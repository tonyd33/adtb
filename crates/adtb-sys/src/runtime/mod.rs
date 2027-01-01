//! Define the runtime interfaces: I/O, clock, threads and entropy.

use std::ops::{Add, Range};
use std::time::{Duration, SystemTime};

mod faults;
mod ids;
mod socket;

pub use crate::buf::AlignedBuf;
pub use crate::fatal::{FATAL_IO, FatalIo, IoError};
pub use faults::{
    AllocateFate, BadGeometry, Draw, Faults, ForceFate, Geometry, Landing, ReadFate, WriteFate,
    decide_allocate, decide_force, decide_moved, decide_read, decide_unforced, decide_write,
};
pub use ids::{FileId, RootId, SocketId, ThreadId};
pub use socket::{Addr, Creds, Peer, Shut};

#[cfg(test)]
mod tests;

/// Returns whether a read that moved `n` of the `asked` bytes may find more after them: a direct
/// read moves none at the end of the file, and part of a block only where the file ends in it.
pub fn read_goes_on(n: usize, asked: usize) -> bool {
    const LEAST_BLOCK: usize = 512;
    n > 0 && n < asked && n.is_multiple_of(LEAST_BLOCK)
}

/// A point on a process's monotonic clock, in nanoseconds from an origin the runtime picks.
///
/// An `Instant` is meaningful only within the process that read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Instant(u64);

impl Instant {
    pub const fn from_nanos(nanos: u64) -> Self {
        Instant(nanos)
    }

    pub const fn as_nanos(self) -> u64 {
        self.0
    }

    /// Returns the time from `earlier` to `self`, or zero if `earlier` is later.
    pub fn saturating_since(self, earlier: Instant) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }
}

impl Add<Duration> for Instant {
    type Output = Instant;

    /// Returns the instant `d` later, or the farthest instant, which no clock reaches, when that
    /// lies past it.
    fn add(self, d: Duration) -> Instant {
        let nanos = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        Instant(self.0.saturating_add(nanos))
    }
}

/// A length of time given from outside the engine, in whole microseconds: from 0 to
/// [`Length::MOST`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Length(i64);

impl Length {
    pub const ZERO: Length = Length(0);
    /// 100 years of 365.25 days.
    pub const MOST: Length = Length(36_525 * 24 * 3600 * 1_000_000);

    /// Returns `micros` microseconds, `None` when they are below 0 or past [`Length::MOST`].
    pub fn of(micros: i64) -> Option<Length> {
        (0..=Length::MOST.0)
            .contains(&micros)
            .then_some(Length(micros))
    }

    /// Returns `n` milliseconds.
    pub fn millis(n: u32) -> Length {
        Length(i64::from(n) * 1000)
    }

    pub const fn micros(self) -> i64 {
        self.0
    }

    /// Returns the time it ends when it starts at `at`, both in microseconds from one origin.
    pub fn after(self, at: i64) -> i64 {
        at.saturating_add(self.0)
    }
}

impl From<Length> for Duration {
    fn from(l: Length) -> Duration {
        Duration::from_micros(l.0.unsigned_abs())
    }
}

pub trait Clock {
    /// Returns the monotonic time. Successive calls within one process never go backwards.
    fn now(&self) -> Instant;

    /// Returns the wall-clock time, which may jump in either direction.
    fn wall(&self) -> SystemTime;
}

/// How a thread waits for a lock of [`crate::lock`] another thread holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockWait {
    /// In the host, using no processor.
    Block,
    /// Through [`Threads::yield_waiting`] between tries, on a scheduler that switches threads
    /// only at its own calls.
    Yield,
}

pub trait Threads {
    /// Start a thread running `body`.
    ///
    /// A panic in any thread crashes the process, except a fatal I/O failure on a thread whose
    /// body `adtb_sys::fatal::serving` marked, which ends only that thread.
    fn spawn<F>(&self, name: &str, body: F) -> ThreadId
    where
        F: FnOnce() + Send + 'static;

    /// Start a thread that a process may end without.
    ///
    /// A simulator ends a run once only daemons are left and they are idle, and its timers neither
    /// keep a run alive nor stand in the way of reporting a deadlock.
    fn spawn_daemon<F>(&self, name: &str, body: F) -> ThreadId
    where
        F: FnOnce() + Send + 'static,
    {
        self.spawn(name, body)
    }

    /// Returns the calling thread's id.
    fn current(&self) -> ThreadId;

    /// Block until the calling thread's wake token is set, then clear it.
    ///
    /// May return spuriously; callers recheck their condition in a loop.
    fn park(&self);

    /// Set `thread`'s wake token, unblocking it if it is parked.
    fn unpark(&self, thread: ThreadId);

    /// Offer the processor to another thread.
    fn yield_now(&self);

    /// Returns how a thread waits for a lock another thread holds.
    fn lock_wait(&self) -> LockWait;

    /// Offer the processor to another thread while waiting for a lock another thread holds.
    fn yield_waiting(&self) {
        self.yield_now();
    }

    /// Block until `thread` has returned.
    fn join(&self, thread: ThreadId);
}

pub trait Entropy {
    fn next_u64(&self) -> u64;

    fn fill(&self, bytes: &mut [u8]) {
        for chunk in bytes.chunks_mut(8) {
            let word = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&word[..chunk.len()]);
        }
    }
}

/// The name of one submitted op, unique within its queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ticket(u64);

impl Ticket {
    /// The ticket of an op refused before it was submitted.
    pub const NONE: Ticket = Ticket(u64::MAX);

    /// Returns the ticket numbered `n`. Only a backend calls it, for an op submitted to it.
    pub const fn new(n: u64) -> Ticket {
        Ticket(n)
    }
}

/// What an [`Op::Open`] opens a file for: reads alone, which needs no permission to write the
/// file, reads and writes, or those with the file created empty when it is absent.
///
/// `Foreign` is for reads alone of a file the engine did not make, on any file system and at any
/// offset. It waits for no writer of a pipe, and fails with `Irregular` when the path names no
/// regular file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenFor {
    Reading,
    Writing,
    Creating,
    Foreign,
}

impl OpenFor {
    /// Returns an open for reads and writes, creating an absent file when `create`.
    pub fn writing(create: bool) -> OpenFor {
        if create {
            OpenFor::Creating
        } else {
            OpenFor::Writing
        }
    }
}

/// A request to the I/O backend.
///
/// Paths are relative to the database directory and separated by `/`.
/// Offsets and lengths of `Read` and `Write` are multiples of the device's logical block size.
#[derive(Debug)]
pub enum Op {
    /// Open the file at `path` for what `how` says. A `Write` to a file opened to read alone, and
    /// an `Allocate` that would extend it, fail with `Failed`, changing nothing.
    Open {
        path: String,
        how: OpenFor,
    },
    /// Create and open the empty file `path`, failing with `Exists` when an entry of any kind has
    /// that name, a dangling symbolic link included.
    CreateNew {
        path: String,
    },
    /// Read up to `buf.len()` bytes at `offset`. A device may move fewer before the end of the
    /// file: go on while [`read_goes_on`] says so.
    Read {
        file: FileId,
        offset: u64,
        buf: AlignedBuf,
    },
    /// Write all of `buf` at `offset`, extending the file if needed.
    Write {
        file: FileId,
        offset: u64,
        buf: AlignedBuf,
    },
    /// Returns the file's length, counting every write and allocation completed before this op
    /// was submitted.
    Size {
        file: FileId,
    },
    /// Extend the file to at least `len` bytes, the new bytes zero.
    Allocate {
        file: FileId,
        len: u64,
    },
    /// Force to the device every write to `file` completed before this op was submitted.
    Sync {
        file: FileId,
    },
    /// Force to the device every creation and removal of a file or directory in `dir` completed
    /// before this op was submitted.
    SyncDir {
        dir: String,
    },
    /// List the paths of the entries of any kind in `dir`, in no particular order.
    List {
        dir: String,
    },
    Remove {
        path: String,
    },
    /// Remove the empty directory `path`.
    RemoveDir {
        path: String,
    },
    /// Move the file or directory `from` to the name `to` in the same directory, atomically. Fail
    /// with `Exists` when `to` is taken, unless `from` and `to` are directories and `to` is empty,
    /// or `replace` is set and `from` and `to` are files. `SyncDir` of that directory forces it.
    Rename {
        from: String,
        to: String,
        replace: bool,
    },
    /// Create the directory `dir` if it is absent; its parent must exist. Completes as `Created`
    /// when this op made it and `Present` when it was a directory already, and fails with `Exists`
    /// when an entry of another kind has that name, a dangling symbolic link included.
    CreateDir {
        dir: String,
    },
    /// Release `file`. No op on it may be in flight, and its id is never used again.
    Close {
        file: FileId,
    },
    /// Complete once the clock has reached `at`.
    Timer {
        at: Instant,
    },
    /// Hold the directory `path` open as a root that `Beneath` resolves paths from, completing as
    /// `Root`. `Close` releases it; no other op on a file takes it.
    OpenRoot {
        path: String,
    },
    /// Run the path op `op` with each of its paths, `""` naming the root itself, resolved from
    /// `root` as held, whatever names change after it was opened. A path that is absolute, names
    /// `.` or `..`, or passes a symbolic link, its last component included, fails with `Outside`.
    /// `List` names each entry by its path from `root`.
    ///
    /// Preconditions: `op` is `Open`, `CreateNew`, `SyncDir`, `List`, `Remove`, `RemoveDir`,
    /// `Rename` or `CreateDir`.
    Beneath {
        root: RootId,
        op: Box<Op>,
    },
    /// Listen at `addr`, completing as `Listening` with the address bound. Fail with `Exists`
    /// when the address is taken; a Unix path that is a socket nobody accepts on is replaced.
    Listen {
        addr: Addr,
    },
    /// Accept a connection on the listening `socket`, completing as `Accepted`.
    Accept {
        socket: SocketId,
    },
    /// Connect to `addr`, completing as `Connected`. Fail with `Refused` when nothing accepts at
    /// the address, and with `NotFound` when a Unix path is absent.
    Connect {
        addr: Addr,
    },
    /// Receive into `buf`, completing as `Received` with at least one byte, or zero at the end
    /// of the peer's stream.
    Recv {
        socket: SocketId,
        buf: AlignedBuf,
    },
    /// Send `buf[bytes]`, completing as `Sent` with at least one byte.
    ///
    /// Preconditions: `bytes` is a nonempty range within `buf`.
    Send {
        socket: SocketId,
        buf: AlignedBuf,
        bytes: Range<usize>,
    },
    /// Shut the sides of the connected `socket` that `how` names.
    Shutdown {
        socket: SocketId,
        how: Shut,
    },
    /// Release `socket`. No op on it may be in flight, and its id is never used again.
    CloseSocket {
        socket: SocketId,
    },
    /// Complete the socket op `target`, submitted on the same queue and not yet polled, with
    /// `Canceled` unless it completed first, then complete as `Settled`.
    Cancel {
        target: Ticket,
    },
    /// Returns the name of the host's user `uid`, failing with `NotFound` when it has none.
    UserName {
        uid: u32,
    },
}

/// The kind of an [`Op`], without its arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OpKind {
    Open,
    CreateNew,
    Read,
    Write,
    Size,
    Allocate,
    Sync,
    SyncDir,
    List,
    Remove,
    RemoveDir,
    Rename,
    CreateDir,
    Close,
    Timer,
    OpenRoot,
    Listen,
    Accept,
    Connect,
    Recv,
    Send,
    Shutdown,
    CloseSocket,
    Cancel,
    UserName,
}

impl OpKind {
    /// Returns whether ops of this kind belong to the network: the socket ops and `UserName`.
    /// No fault of [`Faults`] strikes them.
    pub fn is_net(self) -> bool {
        matches!(
            self,
            OpKind::Listen
                | OpKind::Accept
                | OpKind::Connect
                | OpKind::Recv
                | OpKind::Send
                | OpKind::Shutdown
                | OpKind::CloseSocket
                | OpKind::Cancel
                | OpKind::UserName
        )
    }
}

impl Op {
    pub fn kind(&self) -> OpKind {
        match self {
            Op::Open { .. } => OpKind::Open,
            Op::CreateNew { .. } => OpKind::CreateNew,
            Op::Read { .. } => OpKind::Read,
            Op::Write { .. } => OpKind::Write,
            Op::Size { .. } => OpKind::Size,
            Op::Allocate { .. } => OpKind::Allocate,
            Op::Sync { .. } => OpKind::Sync,
            Op::SyncDir { .. } => OpKind::SyncDir,
            Op::List { .. } => OpKind::List,
            Op::Remove { .. } => OpKind::Remove,
            Op::RemoveDir { .. } => OpKind::RemoveDir,
            Op::Rename { .. } => OpKind::Rename,
            Op::CreateDir { .. } => OpKind::CreateDir,
            Op::Close { .. } => OpKind::Close,
            Op::Timer { .. } => OpKind::Timer,
            Op::OpenRoot { .. } => OpKind::OpenRoot,
            Op::Beneath { op, .. } => op.kind(),
            Op::Listen { .. } => OpKind::Listen,
            Op::Accept { .. } => OpKind::Accept,
            Op::Connect { .. } => OpKind::Connect,
            Op::Recv { .. } => OpKind::Recv,
            Op::Send { .. } => OpKind::Send,
            Op::Shutdown { .. } => OpKind::Shutdown,
            Op::CloseSocket { .. } => OpKind::CloseSocket,
            Op::Cancel { .. } => OpKind::Cancel,
            Op::UserName { .. } => OpKind::UserName,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Done {
    Opened { file: FileId, len: u64 },
    Root(RootId),
    Read(usize),
    Written,
    Size(u64),
    Allocated,
    Synced,
    Listed(Vec<String>),
    Removed,
    Renamed,
    Created,
    Present,
    Closed,
    Fired,
    Listening { socket: SocketId, addr: Addr },
    Accepted { socket: SocketId, peer: Peer },
    Connected { socket: SocketId },
    Received(usize),
    Sent(usize),
    Shut,
    Settled,
    UserName(String),
}

#[derive(Debug)]
pub struct Completion {
    pub ticket: Ticket,
    /// The buffer of a `Read`, `Write`, `Recv` or `Send`, returned to the caller.
    pub buf: Option<AlignedBuf>,
    pub result: Result<Done, IoError>,
}

/// One submission and completion queue.
///
/// Postconditions:
///
/// - Every submitted op completes exactly once, in any order relative to other ops.
/// - The completion of an op unparks the thread that submitted it.
/// - A buffer handed over in an op is owned by the backend until its completion is polled.
pub trait Io: Send {
    fn submit(&mut self, op: Op) -> Ticket;

    /// Returns a completed op without blocking, if one is ready.
    fn poll(&mut self) -> Option<Completion>;

    /// Returns whether a completed op is ready to poll, without blocking or yielding.
    fn ready(&self) -> bool;
}

/// The physical memory and the cores of the machine a process runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostSize {
    memory: u64,
    cores: usize,
}

impl HostSize {
    /// Returns a host of `memory` bytes and `cores` cores, at least one.
    pub const fn new(memory: u64, cores: usize) -> HostSize {
        let cores = if cores == 0 { 1 } else { cores };
        HostSize { memory, cores }
    }

    /// Returns the bytes of physical memory.
    pub fn memory(self) -> u64 {
        self.memory
    }

    pub fn cores(self) -> usize {
        self.cores
    }
}

/// What of the host's size a runtime could not read, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostUnread {
    what: &'static str,
    why: String,
}

impl HostUnread {
    /// Returns the failure to read `what` of the host, for `why`.
    pub fn new(what: &'static str, why: impl Into<String>) -> HostUnread {
        HostUnread {
            what,
            why: why.into(),
        }
    }
}

impl std::fmt::Display for HostUnread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the host's {} could not be read: {}",
            self.what, self.why
        )
    }
}

impl std::error::Error for HostUnread {}

pub trait Runtime: Clock + Threads + Entropy + Clone + Send + Sync + 'static {
    type Io: Io;

    /// Returns a new, empty I/O queue.
    fn io(&self) -> Self::Io;

    /// Returns the size of the host, or what of it could not be read.
    fn host(&self) -> Result<HostSize, HostUnread>;
}

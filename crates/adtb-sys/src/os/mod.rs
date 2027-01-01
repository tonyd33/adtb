//! The runtime over the host: its clocks, threads, entropy and files.

mod beneath;
mod faults;
mod files;
mod pool;
mod queue;
mod ready;
mod signals;
mod sockets;
mod timer;
mod uring;
mod uring_net;

#[cfg(test)]
#[path = "tests/locks.rs"]
mod lock_tests;
#[cfg(test)]
mod tests;

use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap};
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockWriteGuard};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, SystemTime};

pub(crate) use self::beneath::{held, is_outside, list, place, read_only, remove, stage};
pub use self::faults::{Damage, DamageKind, Lasting, Loss, LostWrite};
use self::files::Files;
use self::pool::Pool;
use self::queue::{QueueId, Ring, Waiter};
pub use self::signals::Stops;
use self::timer::Timers;
pub use self::uring::Unavailable;
use self::uring::Uring;
pub use crate::runtime::Faults;
use crate::runtime::{
    Clock, Completion, Entropy, HostSize, HostUnread, Instant, Io, LockWait, Op, Runtime, ThreadId,
    Threads, Ticket,
};

/// Returns how many descriptors the process may have open, the most there are when the host
/// states no limit.
pub fn descriptors() -> usize {
    // SAFETY: the call takes no pointer.
    let most = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    usize::try_from(most).unwrap_or(usize::MAX)
}

/// How an [`OsRuntime`] performs I/O.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// A pool of this many threads, each running one blocking system call at a time.
    Pool { threads: usize },
    /// One io_uring of this many submission entries, on Linux 5.15 or later.
    Uring { entries: u32 },
}

/// The runtime over the host's clocks, threads, entropy and the files under one directory.
///
/// Every file is opened for direct I/O. Dropping the last handle and the last I/O queue returns
/// once every op already submitted has completed and the backend's threads have stopped.
#[derive(Clone)]
pub struct OsRuntime {
    threads: Arc<Registry>,
    backend: Arc<Shared>,
}

crate::debug_name!(OsRuntime);

#[derive(Debug)]
struct Shared {
    files: Arc<Files>,
    kind: Backend,
    engine: Engine,
    timers: Arc<Timers>,
}

#[derive(Debug)]
enum Engine {
    Pool(Arc<Pool>),
    Uring(Arc<Uring>),
}

impl Drop for Shared {
    fn drop(&mut self) {
        match &self.engine {
            Engine::Pool(pool) => pool.stop(),
            Engine::Uring(ring) => ring.stop(),
        }
        self.timers.stop();
    }
}

impl OsRuntime {
    /// Returns a runtime whose paths are relative to the directory `root`.
    ///
    /// Panic if `backend` asks for no threads or no entries, or if the host refuses io_uring.
    pub fn new(root: impl Into<PathBuf>, backend: Backend) -> OsRuntime {
        OsRuntime::try_new(root, backend).unwrap_or_else(|e| panic!("{e}"))
    }

    /// Returns a runtime whose paths are relative to the directory `root`, or why the host
    /// refused its backend.
    ///
    /// Only a [`Backend::Uring`] is refused. Panics if `backend` asks for no threads or no
    /// entries.
    pub fn try_new(root: impl Into<PathBuf>, backend: Backend) -> Result<OsRuntime, Unavailable> {
        OsRuntime::start(Files::new(root.into(), None), backend)
    }

    /// Returns a runtime whose paths are relative to the directory `root`, on one io_uring of
    /// `entries` submission entries where [`OsRuntime::try_new`] admits it, else on a pool of
    /// `threads` threads.
    ///
    /// Panic if `entries` is zero, or if the host refuses io_uring and `threads` is zero.
    pub fn on_host(root: impl Into<PathBuf>, entries: u32, threads: usize) -> OsRuntime {
        let root = root.into();
        OsRuntime::try_new(root.clone(), Backend::Uring { entries })
            .unwrap_or_else(|_| OsRuntime::new(root, Backend::Pool { threads }))
    }

    /// Returns a runtime whose paths are relative to the directory `root`, injecting `faults`
    /// into every op on its files.
    ///
    /// Panic if `backend` asks for no threads or no entries, if the host refuses io_uring, if the
    /// sector is not a multiple of [`AlignedBuf::ALIGN`](crate::runtime::AlignedBuf::ALIGN), or
    /// if the atomic unit is not a whole number of sectors.
    pub fn with_faults(root: impl Into<PathBuf>, backend: Backend, faults: Faults) -> OsRuntime {
        OsRuntime::start(Files::new(root.into(), Some(faults)), backend)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    fn start(files: Files, backend: Backend) -> Result<OsRuntime, Unavailable> {
        let files = Arc::new(files);
        let engine = match backend {
            Backend::Pool { threads } => {
                Engine::Pool(Pool::start(Arc::clone(&files), threads, true))
            }
            Backend::Uring { entries } => Engine::Uring(Uring::start(Arc::clone(&files), entries)?),
        };
        Ok(OsRuntime {
            threads: Arc::default(),
            backend: Arc::new(Shared {
                engine,
                kind: backend,
                files,
                timers: Timers::start(),
            }),
        })
    }

    /// Stop the files as a power loss would.
    ///
    /// Postconditions:
    ///
    /// - With `lose_unsynced`, any subset of the writes no completed `Sync` covers is on the
    ///   device, each whole or, with `torn_p`, in any subset of its atomic units; any prefix of
    ///   the creations and removals no completed `SyncDir` covers is.
    /// - Every op admitted after it completes with `Failed`. An op the device runs across it
    ///   completes with `Failed`: a write may land, whole or in part, after the crash, and a
    ///   directory op the device finished before the crash may survive it.
    /// - Returns the unforced writes it dropped and tore.
    ///
    /// Panics:
    /// - The runtime was not made by [`OsRuntime::with_faults`].
    pub fn crash(&self) -> Loss {
        self.backend.files.crash()
    }

    /// Returns each write the faults lost, in admission order.
    ///
    /// Panics:
    /// - The runtime was not made by [`OsRuntime::with_faults`].
    pub fn lost_writes(&self) -> Vec<LostWrite> {
        self.backend.files.injector().lost_writes()
    }

    /// Returns each fault that damaged the device, in the order caused: a sector a read made
    /// unreadable, a stored bit a read flipped, a write that landed at another offset.
    ///
    /// Panics:
    /// - The runtime was not made by [`OsRuntime::with_faults`] or [`OsRuntime::restarted`].
    pub fn damage(&self) -> Vec<Damage> {
        self.backend.files.damage()
    }

    /// Returns each of [`OsRuntime::damage`] that the device still holds, with the bytes that
    /// hold it: a sector still unreadable, or the byte a flipped bit left, or each sector's worth
    /// of bytes a misdirected write left at its target or at the offset it missed, that still
    /// hold what the fault left.
    ///
    /// Panics:
    /// - The runtime was not made by [`OsRuntime::with_faults`] or [`OsRuntime::restarted`].
    /// - A damaged file is there and the device fails to open or read it.
    pub fn lasting(&self) -> Vec<Lasting> {
        self.backend.files.lasting()
    }

    /// Damage no file whose path starts with one of `prefixes` from now on, nor any spared
    /// before: reads and writes of it draw no latent sector, flipped bit or misdirected write.
    /// Every other fault still applies.
    ///
    /// Panics:
    /// - The runtime was not made by [`OsRuntime::with_faults`].
    pub fn spare(&self, prefixes: &[&str]) {
        self.backend
            .files
            .spare(prefixes.iter().map(|p| (*p).to_owned()).collect());
    }

    /// Returns a runtime over the same directory on the same backend, as the device is after a
    /// power cycle: it injects no faults, keeps the sectors this runtime left unreadable and
    /// reports this runtime's damage as its own.
    ///
    /// Postconditions:
    ///
    /// - Every op this runtime admits from now on completes with `Failed`. An op its device runs
    ///   across the call may still land.
    ///
    /// Panics:
    /// - The runtime was not made by [`OsRuntime::with_faults`] or [`OsRuntime::restarted`].
    pub fn restarted(&self) -> OsRuntime {
        OsRuntime::start(self.backend.files.restarted(), self.backend.kind)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Inject `faults` from now on, keeping what earlier faults left.
    ///
    /// Panic unless the runtime was made by [`OsRuntime::with_faults`], or if `faults` changes
    /// the sector or the atomic unit.
    pub fn set_faults(&self, faults: Faults) {
        self.backend.files.set_faults(faults);
    }
}

#[cfg(test)]
impl Shared {
    fn sockets(&self) -> &sockets::Sockets {
        match &self.engine {
            Engine::Pool(pool) => pool.sockets(),
            Engine::Uring(ring) => ring.sockets(),
        }
    }
}

fn clock(id: libc::clockid_t) -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec for the call's duration.
    let r = unsafe { libc::clock_gettime(id, &raw mut ts) };
    assert_eq!(0, r, "the host refused to read clock {id}");
    let secs = u64::try_from(ts.tv_sec).expect("the clock reads after its origin");
    let nanos = u32::try_from(ts.tv_nsec).expect("a timespec's nanoseconds fit a u32");
    Duration::new(secs, nanos)
}

/// Returns the host's monotonic time, from its boot.
fn monotonic() -> Instant {
    let d = clock(libc::CLOCK_MONOTONIC);
    Instant::from_nanos(u64::try_from(d.as_nanos()).expect("instant overflows u64 nanoseconds"))
}

impl Clock for OsRuntime {
    fn now(&self) -> Instant {
        monotonic()
    }

    fn wall(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + clock(libc::CLOCK_REALTIME)
    }
}

impl Entropy for OsRuntime {
    fn next_u64(&self) -> u64 {
        let mut word = [0; 8];
        self.fill(&mut word);
        u64::from_le_bytes(word)
    }

    fn fill(&self, bytes: &mut [u8]) {
        let mut at = 0;
        while at < bytes.len() {
            let rest = &mut bytes[at..];
            // SAFETY: `rest` is a valid, writable buffer of `rest.len()` bytes.
            let n = unsafe { libc::getrandom(rest.as_mut_ptr().cast(), rest.len(), 0) };
            match usize::try_from(n) {
                Ok(n) => at += n,
                Err(_) => {
                    let e = std::io::Error::last_os_error();
                    assert_eq!(
                        Some(libc::EINTR),
                        e.raw_os_error(),
                        "the host refused entropy: {e}"
                    );
                }
            }
        }
    }
}

/// Run `body` as engine code, aborting the process if it panics, unless the panic ends only the
/// thread as [`crate::fatal::ends_only_thread`] says.
fn abort_on_panic(body: impl FnOnce()) {
    let _inside = crate::panics::inside();
    if panic::catch_unwind(AssertUnwindSafe(body))
        .is_err_and(|p| !crate::fatal::ends_only_thread(&*p))
    {
        std::process::abort();
    }
}

/// Run `body` on a new host thread named `name`, aborting the process if it panics as
/// [`abort_on_panic`] says, the panic hook installed first.
fn host_thread(name: String, body: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
    crate::panics::install();
    #[expect(
        clippy::disallowed_methods,
        reason = "goes if the real runtime stops taking its threads from std"
    )]
    thread::Builder::new()
        .name(name)
        .spawn(move || abort_on_panic(body))
        .expect("the host refused a thread")
}

static NEXT_THREAD: AtomicU64 = AtomicU64::new(0);

/// Every live thread that has an id, by id.
///
/// A thread's entry is inserted before its id is handed out and removed when it exits.
static LIVE: RwLock<BTreeMap<ThreadId, Thread>> = RwLock::new(BTreeMap::new());

fn live() -> RwLockWriteGuard<'static, BTreeMap<ThreadId, Thread>> {
    LIVE.write().unwrap_or_else(PoisonError::into_inner)
}

/// The calling thread's id, which removes the thread from [`LIVE`] when the thread exits.
struct Current(ThreadId);

impl Drop for Current {
    fn drop(&mut self) {
        live().remove(&self.0);
    }
}

thread_local! {
    static CURRENT: OnceCell<Current> = const { OnceCell::new() };
}

fn fresh_id() -> ThreadId {
    ThreadId::from_raw(NEXT_THREAD.fetch_add(1, Ordering::Relaxed))
}

fn current_id() -> ThreadId {
    CURRENT.with(|c| {
        c.get_or_init(|| {
            let id = fresh_id();
            live().insert(id, thread::current());
            Current(id)
        })
        .0
    })
}

/// The threads a runtime spawned and has not joined, by id.
#[derive(Debug, Default)]
struct Registry(Mutex<HashMap<ThreadId, JoinHandle<()>>>);

impl Registry {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<ThreadId, JoinHandle<()>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Threads for OsRuntime {
    fn spawn<F>(&self, name: &str, body: F) -> ThreadId
    where
        F: FnOnce() + Send + 'static,
    {
        let id = fresh_id();
        // The thread removes its entry under this lock when it exits.
        let mut live = live();
        let handle = host_thread(name.to_owned(), move || {
            CURRENT.with(|c| {
                if c.set(Current(id)).is_err() {
                    panic!("a new host thread has no id yet");
                }
            });
            body();
        });
        live.insert(id, handle.thread().clone());
        drop(live);
        self.threads.lock().insert(id, handle);
        id
    }

    fn current(&self) -> ThreadId {
        current_id()
    }

    fn park(&self) {
        thread::park();
    }

    fn unpark(&self, thread: ThreadId) {
        assert!(
            thread.get() < NEXT_THREAD.load(Ordering::Relaxed),
            "{thread:?} was never handed out"
        );
        // An exited thread has no entry.
        if let Some(t) = LIVE
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&thread)
        {
            t.unpark();
        }
    }

    fn yield_now(&self) {
        thread::yield_now();
    }

    fn lock_wait(&self) -> LockWait {
        LockWait::Block
    }

    fn join(&self, thread: ThreadId) {
        let handle =
            self.threads.lock().remove(&thread).unwrap_or_else(|| {
                panic!("{thread:?} was not spawned by this runtime or is joined")
            });
        handle
            .join()
            .expect("a panicking thread aborts the process before it is joined");
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "permanent: the real backend makes the tickets of the ops submitted to it"
)]
fn ticket(n: u64) -> Ticket {
    Ticket::new(n)
}

/// One I/O queue of an [`OsRuntime`].
#[derive(Debug)]
pub struct OsIo {
    backend: Arc<Shared>,
    ring: Arc<Ring>,
    queue: QueueId,
    next: u64,
}

impl Io for OsIo {
    fn submit(&mut self, op: Op) -> Ticket {
        let ticket = ticket(self.next);
        self.next += 1;
        let waiter = Waiter::new(Arc::clone(&self.ring), self.queue, ticket);
        match op {
            Op::Timer { at } => self.backend.timers.add(at, waiter),
            op => match &self.backend.engine {
                Engine::Pool(pool) => pool.push(op, waiter),
                Engine::Uring(ring) => ring.push(op, waiter),
            },
        }
        ticket
    }

    fn poll(&mut self) -> Option<Completion> {
        self.ring.pop()
    }

    fn ready(&self) -> bool {
        !self.ring.is_empty()
    }
}

impl Runtime for OsRuntime {
    type Io = OsIo;

    fn io(&self) -> OsIo {
        OsIo {
            backend: Arc::clone(&self.backend),
            ring: Arc::default(),
            queue: QueueId::fresh(),
            next: 0,
        }
    }

    fn host(&self) -> Result<HostSize, HostUnread> {
        host()
    }
}

/// Returns the host's physical memory and the cores this process may run on, or what of them
/// the host did not answer.
pub fn host() -> Result<HostSize, HostUnread> {
    let cores = thread::available_parallelism()
        .map_err(|e| HostUnread::new("core count", e.to_string()))?;
    let memory = sysconf(libc::_SC_PHYS_PAGES, "physical page count")?
        .checked_mul(sysconf(libc::_SC_PAGESIZE, "page size")?)
        .ok_or_else(|| HostUnread::new("memory size", "it overflows 64 bits"))?;
    Ok(HostSize::new(memory, cores.get()))
}

/// Returns the host's value of `name`, read as `what`, refusing an answer of none or below one.
fn sysconf(name: libc::c_int, what: &'static str) -> Result<u64, HostUnread> {
    // SAFETY: sysconf reads a configuration value and touches no memory of the caller's.
    let n = unsafe { libc::sysconf(name) };
    u64::try_from(n)
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| HostUnread::new(what, format!("sysconf answered {n}")))
}

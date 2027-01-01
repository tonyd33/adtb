use std::cell::Cell;
use std::io::Write;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::Waker;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoError {
    NotFound,
    /// An entry already has the name.
    Exists,
    /// A component of the path is not a directory.
    NotADirectory,
    /// The device has no space for the op; a `Full` `Write` may have changed any of its blocks.
    Full,
    /// The device refused the op; a failed `Write` may have changed any subset of its atomic units,
    /// each whole.
    Failed,
    /// A path of a `Beneath` op leaves its root: it is absolute, names `.` or `..`, or passes a
    /// symbolic link.
    Outside,
    /// The path of a `Foreign` open names a directory, a device, a pipe or a socket.
    Irregular,
    /// An established connection was reset, broke or timed out.
    Reset,
    /// A `Connect` that nothing accepted: refused, unreachable or timed out.
    Refused,
    /// A `Cancel` took the op.
    Canceled,
}

impl IoError {
    /// Returns what the device answered, for a person.
    pub fn text(self) -> &'static str {
        match self {
            IoError::NotFound => "no such file",
            IoError::Exists => "the name is taken",
            IoError::NotADirectory => "a component of the path is not a directory",
            IoError::Full => "the device is full",
            IoError::Failed | IoError::Reset | IoError::Refused | IoError::Canceled => {
                "the device refused the operation"
            }
            IoError::Irregular => "the path names no regular file",
            IoError::Outside => "the path leaves its root or passes a symbolic link",
        }
    }
}

/// Prefix the diagnostic of a fatal storage I/O failure.
pub const FATAL_IO: &str = "fatal I/O error";

/// Carry the cause of a storage I/O failure that must stop the process.
#[derive(Clone, Debug)]
pub struct FatalIo {
    context: String,
    cause: IoError,
}

impl FatalIo {
    /// Returns the diagnostic context of the failed operation.
    pub fn context(&self) -> &str {
        &self.context
    }

    /// Returns the I/O error that stopped the process.
    pub fn cause(&self) -> IoError {
        self.cause
    }
}

impl std::fmt::Display for FatalIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{FATAL_IO}: {}: {:?}", self.context, self.cause)
    }
}

/// The fatal I/O failure that stopped one database, shared by every clone.
#[derive(Clone, Debug, Default)]
pub struct Stop(Arc<Stopping>);

#[derive(Debug, Default)]
struct Stopping {
    failure: OnceLock<FatalIo>,
    wakers: Mutex<Vec<Waker>>,
}

impl Stopping {
    fn wakers(&self) -> MutexGuard<'_, Vec<Waker>> {
        self.wakers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record `failure` unless one came before, and wake what waits for one. Returns the first.
    fn fail(&self, failure: FatalIo) -> &FatalIo {
        let first = self.failure.get_or_init(|| failure);
        let woken = std::mem::take(&mut *self.wakers());
        woken.into_iter().for_each(Waker::wake);
        first
    }
}

impl Stop {
    /// Returns the failure that stopped the database, `None` while it runs.
    pub fn stopped(&self) -> Option<&FatalIo> {
        self.0.failure.get()
    }

    /// Wake `waker` once a failure stops the database, at once when one has.
    ///
    /// Precondition: its wake takes no lock a thread that meets a failure may hold.
    pub fn on_stop(&self, waker: Waker) {
        self.0.wakers().push(waker);
        if self.stopped().is_some() {
            let woken = std::mem::take(&mut *self.0.wakers());
            woken.into_iter().for_each(Waker::wake);
        }
    }

    /// Raise the failure that stopped the database again, as [`fatal`] raised it, once one has.
    #[track_caller]
    pub fn check(&self) {
        if let Some(failure) = self.stopped() {
            raise(failure.clone());
        }
    }

    /// Returns `Ok` while the database runs. Once a failure has stopped it, raise that failure
    /// again as [`Stop::check`] does, or, while the thread unwinds, return its cause.
    #[track_caller]
    pub fn refuse(&self) -> Result<(), IoError> {
        match self.stopped() {
            None => Ok(()),
            Some(failure) if std::thread::panicking() => Err(failure.cause),
            Some(failure) => raise(failure.clone()),
        }
    }
}

thread_local! {
    static SERVING: Cell<bool> = const { Cell::new(false) };
}

/// Returns `body` marked as the body of a thread the engine spawns: a fatal I/O failure ending
/// it ends only that thread. Any other thread a runtime spawns stands for the program's own.
pub fn serving(body: impl FnOnce() + Send + 'static) -> impl FnOnce() + Send + 'static {
    move || {
        SERVING.with(|s| s.set(true));
        body();
    }
}

/// Returns whether the calling thread runs a body [`serving`] marked.
pub fn serves() -> bool {
    SERVING.with(Cell::get)
}

/// Returns whether `payload`, which ended the calling thread, ends only that thread: a fatal I/O
/// failure on a thread [`serving`] marked.
pub fn ends_only_thread(payload: &(dyn std::any::Any + Send)) -> bool {
    payload.is::<FatalIo>() && SERVING.try_with(Cell::get).unwrap_or(false)
}

/// Run `body`, ending it at a fatal I/O failure it raises. Returns that failure, or what `body`
/// returned. Every other panic unwinds on.
pub fn contain<T>(body: impl FnOnce() -> T + std::panic::UnwindSafe) -> Result<T, FatalIo> {
    std::panic::catch_unwind(body).map_err(|payload| match payload.downcast::<FatalIo>() {
        Ok(failure) => *failure,
        Err(other) => std::panic::resume_unwind(other),
    })
}

/// Raise `failure` again, without the diagnostic [`fatal`] wrote when it was first raised.
pub fn reraise(failure: FatalIo) -> ! {
    std::panic::resume_unwind(Box::new(failure))
}

/// Stop the database of `stop` with the fatal I/O payload after a best-effort diagnostic. Every
/// later [`Stop::check`] raises the first failure that stopped it again.
#[track_caller]
pub fn fatal(stop: &Stop, context: impl Into<String>, cause: IoError) -> ! {
    let failure = FatalIo {
        context: context.into(),
        cause,
    };
    raise(stop.0.fail(failure).clone())
}

/// Stop the database of `stop` as [`fatal`] does, raising the failure only while the thread does
/// not unwind.
#[track_caller]
pub fn fail(stop: &Stop, context: impl Into<String>, cause: IoError) {
    if !std::thread::panicking() {
        fatal(stop, context, cause);
    }
    let failure = FatalIo {
        context: context.into(),
        cause,
    };
    let failure = stop.0.fail(failure);
    drop(writeln!(std::io::stderr().lock(), "{failure}"));
}

#[track_caller]
fn raise(failure: FatalIo) -> ! {
    drop(writeln!(std::io::stderr().lock(), "{failure}"));
    std::panic::panic_any(failure)
}

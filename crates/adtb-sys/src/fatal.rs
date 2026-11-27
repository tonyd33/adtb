use std::io::Write;
use std::sync::{Arc, OnceLock};

use crate::runtime::IoError;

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
pub struct Stop(Arc<OnceLock<FatalIo>>);

impl Stop {
    /// Returns the failure that stopped the database, `None` while it runs.
    pub fn stopped(&self) -> Option<&FatalIo> {
        self.0.get()
    }

    /// Raise the failure that stopped the database again, as [`fatal`] raised it, once one has.
    #[track_caller]
    pub fn check(&self) {
        if let Some(failure) = self.0.get() {
            raise(failure.clone());
        }
    }
}

/// Stop the database of `stop` with the fatal I/O payload after a best-effort diagnostic. Every
/// later [`Stop::check`] raises the first failure that stopped it again.
#[track_caller]
pub fn fatal(stop: &Stop, context: impl Into<String>, cause: IoError) -> ! {
    let failure = FatalIo {
        context: context.into(),
        cause,
    };
    raise(stop.0.get_or_init(|| failure).clone())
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
    let failure = stop.0.get_or_init(|| failure);
    drop(writeln!(std::io::stderr().lock(), "{failure}"));
}

#[track_caller]
fn raise(failure: FatalIo) -> ! {
    drop(writeln!(std::io::stderr().lock(), "{failure}"));
    std::panic::panic_any(failure)
}

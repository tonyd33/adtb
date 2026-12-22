//! Take the signals that ask a process to stop, SIGTERM and SIGINT, by waiting for them.

use std::io;
use std::mem::MaybeUninit;

/// SIGTERM and SIGINT, held pending on every thread until [`Stops::wait`] takes one.
#[derive(Debug)]
pub struct Stops {
    set: libc::sigset_t,
}

impl Stops {
    /// Block SIGTERM and SIGINT on the calling thread. A thread it starts later inherits the
    /// block, so a signal sent to the process stays pending until [`Stops::wait`] takes it.
    ///
    /// Preconditions: the process runs no other thread yet that leaves the signals unblocked.
    pub fn block() -> io::Result<Stops> {
        let mut set = MaybeUninit::<libc::sigset_t>::uninit();
        // SAFETY: `set` is valid for writes of a `sigset_t`.
        if unsafe { libc::sigemptyset(set.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `sigemptyset` initialised `set`.
        let mut set = unsafe { set.assume_init() };
        for signal in [libc::SIGTERM, libc::SIGINT] {
            // SAFETY: `set` is an initialised `sigset_t`.
            if unsafe { libc::sigaddset(&mut set, signal) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        // SAFETY: `set` is an initialised `sigset_t` and the old mask is not asked for.
        let blocked = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
        if blocked != 0 {
            return Err(io::Error::from_raw_os_error(blocked));
        }
        Ok(Stops { set })
    }

    /// Wait until SIGTERM or SIGINT is sent to the process, and take it. Returns its number.
    pub fn wait(&self) -> io::Result<i32> {
        let mut signal = 0;
        // SAFETY: `self.set` is an initialised `sigset_t` and `signal` is valid for writes.
        let waited = unsafe { libc::sigwait(&self.set, &mut signal) };
        if waited != 0 {
            return Err(io::Error::from_raw_os_error(waited));
        }
        Ok(signal)
    }
}

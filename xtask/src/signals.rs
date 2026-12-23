//! SIGINT and SIGTERM held for a thread to take, so the check can stop what it started.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::Command;

/// How long [`taken`] waits for a signal.
const WAIT: libc::timespec = libc::timespec {
    tv_sec: 0,
    tv_nsec: 100_000_000,
};

fn set() -> libc::sigset_t {
    // SAFETY: sigset_t is plain data, valid zeroed, and sigemptyset sets it next.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: each call writes only the set it is given and is async-signal-safe.
    unsafe { libc::sigemptyset(&mut set) };
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: as above.
        unsafe { libc::sigaddset(&mut set, signal) };
    }
    set
}

/// Block SIGINT and SIGTERM in this thread and in each thread it spawns after, so each waits for
/// [`taken`].
pub(crate) fn block() -> Result<(), String> {
    let set = set();
    // SAFETY: the set is this frame's, and the old mask is not asked for.
    let e = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
    if e != 0 {
        return Err(format!(
            "blocking SIGINT and SIGTERM: {}",
            io::Error::from_raw_os_error(e)
        ));
    }
    Ok(())
}

/// Unblock SIGINT and SIGTERM in the process `command` starts.
pub(crate) fn unblocked(command: &mut Command) -> &mut Command {
    let unblock = || {
        let set = set();
        // SAFETY: the set is the hook's, and sigprocmask is async-signal-safe.
        if unsafe { libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    // SAFETY: the hook calls only async-signal-safe functions and allocates nothing.
    unsafe { command.pre_exec(unblock) }
}

/// Returns SIGINT or SIGTERM when one is sent to this process within a tenth of a second, `None`
/// otherwise.
///
/// Precondition: every thread of this process blocks both.
pub(crate) fn taken() -> Option<libc::c_int> {
    let (set, wait) = (set(), WAIT);
    // SAFETY: the set and the timeout are this frame's, and no siginfo is asked for.
    let signal = unsafe { libc::sigtimedwait(&set, std::ptr::null_mut(), &wait) };
    (signal > 0).then_some(signal)
}

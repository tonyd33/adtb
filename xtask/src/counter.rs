//! A count of the instructions a stage and every process under it run in user space, which, unlike
//! CPU time, does not grow on a busier machine.

use std::fs::File;
use std::io::Read;
use std::os::fd::FromRawFd;
use std::sync::Once;

use crate::step::say;

/// A count of instructions that is open, or refused by the kernel.
pub(crate) struct Counter(Option<File>);

impl Counter {
    /// Count from here on the user instructions of this thread and of each thread and process it
    /// then starts, and of those that these start. Where the kernel refuses, count nothing and say
    /// so once.
    pub(crate) fn start() -> Self {
        static REFUSED: Once = Once::new();
        // A `perf_event_attr` of 128 bytes, its other fields zero: PERF_TYPE_HARDWARE and the size.
        let mut attr = [0u64; 16];
        attr[0] = 128 << 32;
        // PERF_COUNT_HW_INSTRUCTIONS.
        attr[1] = 1;
        // PERF_FORMAT_TOTAL_TIME_ENABLED and PERF_FORMAT_TOTAL_TIME_RUNNING.
        attr[4] = 0b11;
        // inherit, exclude_kernel and exclude_hv.
        attr[5] = 1 << 1 | 1 << 5 | 1 << 6;
        // PERF_FLAG_FD_CLOEXEC.
        let flags = 1u64 << 3;
        // SAFETY: `attr` is this frame's and as long as its size field says; the thread is this
        // one, on any CPU and in no group.
        let fd =
            unsafe { libc::syscall(libc::SYS_perf_event_open, attr.as_ptr(), 0, -1, -1, flags) };
        let Some(fd) = i32::try_from(fd).ok().filter(|fd| *fd >= 0) else {
            let why = std::io::Error::last_os_error();
            REFUSED.call_once(|| {
                let said = say(format_args!("xtask: no instructions are counted: {why}"));
                drop(said);
            });
            return Self(None);
        };
        // SAFETY: the kernel returned `fd` new, and nothing else holds it.
        Self(Some(unsafe { File::from_raw_fd(fd) }))
    }

    /// Returns the instructions counted so far, `None` where the kernel refused the count or ran it
    /// only part of the time.
    pub(crate) fn read(&mut self) -> Option<u64> {
        let mut read = [0; 24];
        self.0.as_mut()?.read_exact(&mut read).ok()?;
        let [count, enabled, running] =
            [0, 8, 16].map(|at| u64::from_ne_bytes(std::array::from_fn(|i| read[at + i])));
        (enabled == running).then_some(count)
    }
}

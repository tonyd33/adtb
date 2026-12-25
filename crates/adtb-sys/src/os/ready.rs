use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::pool::Pool;
use super::queue::{Key, Waiter};
use super::sockets::{Dir, Job};

/// The socket ops of a pool admitted and not completed, and the readiness of the sockets those
/// waiting on their socket wait for.
///
/// Invariant: an op waiting on its socket is parked here, named by the interest of its socket's
/// descriptor, and that descriptor is registered with the epoll for the directions of the ops
/// parked on it and no others.
#[derive(Debug)]
pub(crate) struct Ready {
    epoll: OwnedFd,
    wake: OwnedFd,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    ops: HashMap<Key, Entry>,
    fds: HashMap<RawFd, Interest>,
    stop: bool,
}

#[derive(Debug, Default)]
struct Entry {
    parked: Option<(Job, Waiter)>,
    cancel: Option<Waiter>,
}

#[derive(Debug, Default)]
struct Interest {
    read: Option<Key>,
    write: Option<Key>,
}

/// The epoll data that names the wake descriptor; every other names a socket's descriptor.
const WAKE: u64 = u64::MAX;

/// What a `Cancel` found of its target.
pub(crate) enum Found {
    /// The target had completed: the `Cancel` completes now.
    Done(Waiter),
    /// The target was waiting: it completes `Canceled`, then the `Cancel`.
    Withdrawn(Job, Waiter, Waiter),
    /// The target runs: the `Cancel` completes after it.
    Pending,
}

fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

/// A socket op whose `Cancel` was submitted before it parked, with the waiter of each.
#[derive(Debug)]
pub(crate) struct Cancelled {
    pub(crate) job: Job,
    pub(crate) waiter: Waiter,
    pub(crate) cancel: Waiter,
}

impl Ready {
    /// Returns an empty readiness table.
    ///
    /// Panics:
    /// - The host refuses an epoll or an eventfd.
    pub(crate) fn new() -> Ready {
        // SAFETY: epoll_create1 takes no pointers.
        let epoll = cvt(unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) })
            .unwrap_or_else(|e| panic!("the host refused an epoll: {e}"));
        // SAFETY: eventfd takes no pointers.
        let wake = cvt(unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) })
            .unwrap_or_else(|e| panic!("the host refused an eventfd: {e}"));
        // SAFETY: epoll_create1 returned a new descriptor no one else owns.
        let epoll = unsafe { OwnedFd::from_raw_fd(epoll) };
        // SAFETY: eventfd returned a new descriptor no one else owns.
        let wake = unsafe { OwnedFd::from_raw_fd(wake) };
        let mut event = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: WAKE,
        };
        // SAFETY: `event` is valid for the call's duration.
        cvt(unsafe {
            libc::epoll_ctl(
                epoll.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                wake.as_raw_fd(),
                std::ptr::from_mut(&mut event),
            )
        })
        .unwrap_or_else(|e| panic!("the host refused to watch an eventfd: {e}"));
        Ready {
            epoll,
            wake,
            state: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Count the op `key` as admitted until [`Ready::finish`].
    pub(crate) fn admit(&self, key: Key) {
        let fresh = self.lock().ops.insert(key, Entry::default()).is_none();
        assert!(fresh, "a ticket names one op of its queue");
    }

    /// Returns the waiter of the `Cancel` of `key`, forgetting `key`, if one was submitted.
    pub(crate) fn take_canceled(&self, key: Key) -> Option<Waiter> {
        let mut st = self.lock();
        let entry = st.ops.get_mut(&key)?;
        let cancel = entry.cancel.take()?;
        st.ops.remove(&key);
        Some(cancel)
    }

    /// Forget the completed op `key`. Returns the waiter of the `Cancel` that waits on it.
    pub(crate) fn finish(&self, key: Key) -> Option<Waiter> {
        let entry = self.lock().ops.remove(&key);
        entry.expect("a completing socket op was admitted").cancel
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.lock().ops.is_empty()
    }

    /// Park `job` until its socket is ready. Returns it, its waiter and the waiter of its
    /// `Cancel` instead when a `Cancel` was submitted for it.
    ///
    /// Panics:
    /// - Another op of the same direction waits on the socket.
    pub(crate) fn park(&self, job: Job, waiter: Waiter) -> Result<(), Cancelled> {
        let key = waiter.key();
        let mut st = self.lock();
        let st = &mut *st;
        let entry = st.ops.get_mut(&key).expect("a parked op was admitted");
        if let Some(cancel) = entry.cancel.take() {
            st.ops.remove(&key);
            return Err(Cancelled {
                job,
                waiter,
                cancel,
            });
        }
        let fd = job.fd();
        let known = st.fds.contains_key(&fd);
        let interest = st.fds.entry(fd).or_default();
        let slot = match job.dir() {
            Dir::Read => &mut interest.read,
            Dir::Write => &mut interest.write,
        };
        assert!(
            slot.replace(key).is_none(),
            "at most one op of each direction waits on a socket"
        );
        entry.parked = Some((job, waiter));
        self.watch(&mut st.fds, fd, known);
        Ok(())
    }

    /// Returns what a `Cancel` of `key` with `waiter` found.
    pub(crate) fn cancel(&self, key: Key, waiter: Waiter) -> Found {
        let mut st = self.lock();
        let st = &mut *st;
        let Some(entry) = st.ops.get_mut(&key) else {
            return Found::Done(waiter);
        };
        let Some((job, target)) = entry.parked.take() else {
            assert!(entry.cancel.is_none(), "one Cancel names an op");
            entry.cancel = Some(waiter);
            return Found::Pending;
        };
        st.ops.remove(&key);
        let fd = job.fd();
        let interest = st
            .fds
            .get_mut(&fd)
            .expect("a parked op's socket is watched");
        match job.dir() {
            Dir::Read => interest.read = None,
            Dir::Write => interest.write = None,
        }
        self.watch(&mut st.fds, fd, true);
        Found::Withdrawn(job, target, waiter)
    }

    /// Set the epoll's interest in `fd` to the directions its parked ops wait for, forgetting
    /// `fd` when none do. `known` says whether the epoll watches `fd` already.
    fn watch(&self, fds: &mut HashMap<RawFd, Interest>, fd: RawFd, known: bool) {
        let interest = fds.get(&fd).expect("a watched descriptor has an interest");
        let mut events = 0;
        if interest.read.is_some() {
            events |= libc::EPOLLIN | libc::EPOLLRDHUP;
        }
        if interest.write.is_some() {
            events |= libc::EPOLLOUT;
        }
        let op = match (events, known) {
            (0, _) => {
                fds.remove(&fd);
                libc::EPOLL_CTL_DEL
            }
            (_, true) => libc::EPOLL_CTL_MOD,
            (_, false) => libc::EPOLL_CTL_ADD,
        };
        if events == 0 && !known {
            return;
        }
        let mut event = libc::epoll_event {
            events: events as u32,
            u64: u64::try_from(fd).expect("a descriptor is not negative"),
        };
        // SAFETY: `event` is valid for the call's duration.
        cvt(unsafe {
            libc::epoll_ctl(
                self.epoll.as_raw_fd(),
                op,
                fd,
                std::ptr::from_mut(&mut event),
            )
        })
        .unwrap_or_else(|e| panic!("the host refused to watch a socket: {e}"));
    }

    /// Stop [`Ready::run`].
    pub(crate) fn stop(&self) {
        self.lock().stop = true;
        let one = 1u64.to_ne_bytes();
        // SAFETY: `one` is a valid buffer of 8 bytes for the call's duration.
        let n = unsafe { libc::write(self.wake.as_raw_fd(), one.as_ptr().cast(), one.len()) };
        assert_eq!(
            Ok(one.len()),
            usize::try_from(n),
            "the host refused to signal an eventfd"
        );
    }

    /// Return each parked op whose socket is ready to `pool`, until [`Ready::stop`].
    pub(crate) fn run(&self, pool: &Arc<Pool>) {
        // SAFETY: an all-zero epoll_event is a valid value.
        let mut events = [unsafe { std::mem::zeroed::<libc::epoll_event>() }; 64];
        loop {
            // SAFETY: `events` is a valid, writable array of the length passed.
            let n =
                unsafe { libc::epoll_wait(self.epoll.as_raw_fd(), events.as_mut_ptr(), 64, -1) };
            let n = match cvt(n) {
                Ok(n) => usize::try_from(n).expect("a count is not negative"),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => panic!("the host refused to wait on an epoll: {e}"),
            };
            let mut resumed = Vec::new();
            {
                let mut st = self.lock();
                for event in &events[..n] {
                    let (data, flags) = (event.u64, event.events);
                    if data == WAKE {
                        if st.stop {
                            return;
                        }
                        continue;
                    }
                    let fd = RawFd::try_from(data).expect("the data of a socket is its descriptor");
                    self.ready(&mut st, fd, flags, &mut resumed);
                }
            }
            for (job, waiter) in resumed {
                pool.resume(job, waiter);
            }
        }
    }

    /// Take into `resumed` each op parked on `fd` that the epoll's `flags` make ready.
    fn ready(&self, st: &mut State, fd: RawFd, flags: u32, resumed: &mut Vec<(Job, Waiter)>) {
        let Some(interest) = st.fds.get_mut(&fd) else {
            return;
        };
        let hang = flags & (libc::EPOLLERR | libc::EPOLLHUP) as u32 != 0;
        let mut keys = Vec::new();
        if hang || flags & (libc::EPOLLIN | libc::EPOLLRDHUP) as u32 != 0 {
            keys.extend(interest.read.take());
        }
        if hang || flags & libc::EPOLLOUT as u32 != 0 {
            keys.extend(interest.write.take());
        }
        for key in keys {
            let entry = st.ops.get_mut(&key).expect("a watched op was admitted");
            resumed.push(entry.parked.take().expect("a watched op is parked"));
        }
        self.watch(&mut st.fds, fd, true);
    }
}

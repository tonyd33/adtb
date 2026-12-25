use std::collections::HashMap;
use std::ops::Range;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::ptr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use io_uring::{IoUring, opcode, squeue, types};

use super::files::Outcome;
use super::queue::{Key, Waiter};
use super::sockets::{self, RawAddr, Sock, Sockets};
use super::uring::Unavailable;
use crate::runtime::{AlignedBuf, Done, IoError, Op};

/// The io_uring operations the socket ring runs.
pub(super) const NEEDED: [(u8, &str); 6] = [
    (opcode::Accept::CODE, "accept"),
    (opcode::Connect::CODE, "connect"),
    (opcode::Recv::CODE, "recv"),
    (opcode::Send::CODE, "send"),
    (opcode::Shutdown::CODE, "shutdown"),
    (opcode::AsyncCancel::CODE, "async_cancel"),
];

/// Socket operations submitted to an io_uring of their own, whose completions the file ring's
/// reaping thread takes.
///
/// A socket op waiting on its peer is armed in the kernel and holds no thread and no entry of
/// the file ring. The ring keeps every completion the kernel posts, so the ops in flight are not
/// bounded by its entries.
pub(crate) struct NetRing {
    ring: IoUring,
    state: Mutex<State>,
    sockets: Sockets,
}

/// The socket ops in the ring, by the user data of their latest entry.
///
/// Invariant: an op in the ring owns every buffer, address and socket the kernel reads or writes
/// for it until its completion is reaped. User data is never reused, so a `Cancel` names no op
/// but its target.
#[derive(Default)]
struct State {
    ops: HashMap<u64, InRing>,
    by_key: HashMap<Key, u64>,
    next: u64,
}

enum InRing {
    Op(Pending),
    /// The entry of a `Cancel`; the `Cancel` completes after its target does.
    Cancel,
}

struct Pending {
    work: Work,
    waiter: Waiter,
    cancel: Option<Waiter>,
}

enum Work {
    Accept(Arc<Sock>),
    Connect(Arc<Sock>, Box<RawAddr>),
    Recv(Arc<Sock>, AlignedBuf),
    Send(Arc<Sock>, AlignedBuf, Range<usize>),
    Shutdown(Arc<Sock>, libc::c_int),
}

fn len32(len: usize) -> u32 {
    u32::try_from(len).expect("a socket buffer is under 4 GiB")
}

impl Work {
    fn entry(&mut self) -> squeue::Entry {
        let fd = |s: &Sock| types::Fd(s.fd());
        match self {
            Work::Accept(s) => opcode::Accept::new(fd(s), ptr::null_mut(), ptr::null_mut())
                .flags(libc::SOCK_CLOEXEC)
                .build(),
            Work::Connect(s, addr) => opcode::Connect::new(fd(s), addr.ptr(), addr.len()).build(),
            Work::Recv(s, buf) => {
                opcode::Recv::new(fd(s), buf.as_mut_ptr(), len32(buf.len())).build()
            }
            Work::Send(s, buf, bytes) => {
                let part = &buf[bytes.clone()];
                opcode::Send::new(fd(s), part.as_ptr(), len32(part.len()))
                    .flags(libc::MSG_NOSIGNAL)
                    .build()
            }
            Work::Shutdown(s, how) => opcode::Shutdown::new(fd(s), *how).build(),
        }
    }

    fn canceled(self) -> Outcome {
        match self {
            Work::Recv(_, buf) | Work::Send(_, buf, _) => Outcome {
                buf: Some(buf),
                result: Err(IoError::Canceled),
            },
            _ => Outcome::failed(IoError::Canceled),
        }
    }

    /// Returns the outcome of the work given the result `res` of its entry, or the work again
    /// when the kernel asks for a retry.
    fn finish(self, sockets: &Sockets, res: i32) -> Result<Outcome, Work> {
        let errno = (res < 0).then_some(-res);
        if matches!(errno, Some(libc::EINTR | libc::EAGAIN))
            || (matches!(self, Work::Accept(_)) && errno == Some(libc::ECONNABORTED))
        {
            return Err(self);
        }
        let n = usize::try_from(res).unwrap_or(0);
        Ok(match (self, errno) {
            (Work::Accept(_), Some(e)) => Outcome::failed(sockets::stream_error(e)),
            (Work::Accept(s), None) => {
                let fd = RawFd::try_from(res).expect("a descriptor fits a RawFd");
                // SAFETY: a successful accept completion returns a new descriptor no one else
                // owns.
                let fd = unsafe { OwnedFd::from_raw_fd(fd) };
                Outcome::bare(sockets.accepted(fd, s.is_tcp()))
            }
            (Work::Connect(..), Some(e)) => Outcome::failed(sockets::connect_error(e)),
            (Work::Connect(s, _), None) => Outcome::bare(Ok(sockets.connected(s))),
            (Work::Recv(_, buf) | Work::Send(_, buf, _), Some(e)) => Outcome {
                buf: Some(buf),
                result: Err(sockets::stream_error(e)),
            },
            (Work::Recv(_, buf), None) => Outcome {
                buf: Some(buf),
                result: Ok(Done::Received(n)),
            },
            (Work::Send(_, buf, _), None) => Outcome {
                buf: Some(buf),
                result: Ok(Done::Sent(n)),
            },
            (Work::Shutdown(..), e) => {
                Outcome::bare(sockets::shutdown_result(e.map_or(Ok(()), Err)))
            }
        })
    }
}

impl NetRing {
    /// Returns a socket ring of `entries` submission entries whose completions signal `events`.
    pub(crate) fn start(entries: u32, events: RawFd) -> Result<NetRing, Unavailable> {
        let ring = IoUring::new(entries).map_err(Unavailable::Refused)?;
        if !ring.params().is_feature_nodrop() {
            return Err(Unavailable::Missing(
                "a completion queue that drops nothing",
            ));
        }
        ring.submitter()
            .register_eventfd(events)
            .map_err(Unavailable::Refused)?;
        Ok(NetRing {
            ring,
            state: Mutex::default(),
            sockets: Sockets::new(true),
        })
    }

    #[cfg(test)]
    pub(crate) fn sockets(&self) -> &Sockets {
        &self.sockets
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.lock().ops.is_empty()
    }

    /// Start the socket op `op`, completing it through `waiter`.
    ///
    /// Panics:
    /// - `op` is no socket op.
    pub(crate) fn push(&self, op: Op, waiter: Waiter) {
        let s = &self.sockets;
        let work = match op {
            Op::Listen { addr } => return waiter.complete(None, s.listen(addr)),
            Op::CloseSocket { socket } => return waiter.complete(None, Ok(s.close(socket))),
            Op::Cancel { target } => return self.cancel(waiter.sibling(target), waiter),
            Op::Accept { socket } => Work::Accept(s.get(socket)),
            Op::Connect { addr } => match s.connecting(&addr) {
                Ok((sock, raw)) => Work::Connect(sock, Box::new(raw)),
                Err(e) => return waiter.complete(None, Err(e)),
            },
            Op::Recv { socket, buf } => Work::Recv(s.get(socket), buf),
            Op::Send { socket, buf, bytes } => {
                assert!(
                    !bytes.is_empty() && bytes.end <= buf.len(),
                    "a Send names a nonempty range of its buffer"
                );
                Work::Send(s.get(socket), buf, bytes)
            }
            Op::Shutdown { socket, how } => Work::Shutdown(s.get(socket), sockets::shut(how)),
            op => unreachable!("{:?} is not a socket op of the ring", op.kind()),
        };
        let mut st = self.lock();
        self.submit(
            &mut st,
            Pending {
                work,
                waiter,
                cancel: None,
            },
        );
    }

    fn cancel(&self, target: Key, waiter: Waiter) {
        let mut st = self.lock();
        let Some(&id) = st.by_key.get(&target) else {
            drop(st);
            return waiter.complete(None, Ok(Done::Settled));
        };
        let Some(InRing::Op(pending)) = st.ops.get_mut(&id) else {
            unreachable!("an op's key names its entry");
        };
        assert!(pending.cancel.is_none(), "one Cancel names an op");
        pending.cancel = Some(waiter);
        let entry = opcode::AsyncCancel::new(id).build();
        let cid = st.fresh();
        st.ops.insert(cid, InRing::Cancel);
        self.push_entry(&entry.user_data(cid));
    }

    /// Cancel every op in the ring.
    pub(crate) fn cancel_all(&self) {
        let mut st = self.lock();
        let ids: Vec<u64> = st.by_key.values().copied().collect();
        for id in ids {
            let cid = st.fresh();
            st.ops.insert(cid, InRing::Cancel);
            self.push_entry(&opcode::AsyncCancel::new(id).build().user_data(cid));
        }
    }

    fn submit(&self, st: &mut State, mut pending: Pending) {
        let id = st.fresh();
        let entry = pending.work.entry().user_data(id);
        st.by_key.insert(pending.waiter.key(), id);
        st.ops.insert(id, InRing::Op(pending));
        self.push_entry(&entry);
    }

    /// Submit `entry`, its op already held by the state.
    ///
    /// Precondition: the caller holds the state lock, the only path to the submission queue.
    fn push_entry(&self, entry: &squeue::Entry) {
        loop {
            // SAFETY: the state lock, held by the caller, is the only path to the submission
            // queue.
            let mut sq = unsafe { self.ring.submission_shared() };
            // SAFETY: the entry's op, held by the state, owns everything it points to until its
            // completion is reaped.
            if unsafe { sq.push(entry) }.is_ok() {
                break;
            }
            drop(sq);
            self.enter();
        }
        self.enter();
    }

    fn enter(&self) {
        loop {
            match self.ring.submit() {
                Ok(_) => return,
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::EINTR | libc::EAGAIN | libc::EBUSY)
                    ) =>
                {
                    std::thread::yield_now();
                }
                Err(e) => panic!("the kernel refused a submission to the socket ring: {e}"),
            }
        }
    }

    /// Complete each op whose completion the kernel has posted.
    ///
    /// Precondition: the caller is the one reaping thread.
    pub(crate) fn reap(&self) {
        // SAFETY: this thread is the only one that reads the completion queue.
        let done: Vec<(u64, i32)> = unsafe { self.ring.completion_shared() }
            .map(|c| (c.user_data(), c.result()))
            .collect();
        for (id, res) in done {
            self.complete(id, res);
        }
    }

    fn complete(&self, id: u64, res: i32) {
        let mut st = self.lock();
        let InRing::Op(pending) = st
            .ops
            .remove(&id)
            .expect("a completion names an op in the ring")
        else {
            return;
        };
        let Pending {
            work,
            waiter,
            cancel,
        } = pending;
        let out = match work.finish(&self.sockets, res) {
            Err(work) if cancel.is_none() => {
                return self.submit(
                    &mut st,
                    Pending {
                        work,
                        waiter,
                        cancel,
                    },
                );
            }
            Err(work) => work.canceled(),
            Ok(out) => out,
        };
        st.by_key.remove(&waiter.key());
        drop(st);
        waiter.complete(out.buf, out.result);
        if let Some(cancel) = cancel {
            cancel.complete(None, Ok(Done::Settled));
        }
    }
}

impl State {
    fn fresh(&mut self) -> u64 {
        let id = self.next;
        self.next += 1;
        id
    }
}

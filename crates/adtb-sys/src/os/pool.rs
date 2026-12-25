use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;

use super::files::Files;
use super::host_thread;
use super::queue::{Key, Waiter};
use super::ready::{Cancelled, Found, Ready};
use super::sockets::{self, Attempt, Job, Sockets};
use crate::os::files::Outcome;
use crate::runtime::{Done, IoError, Op};

/// Threads that run file operations with blocking system calls, and socket operations with
/// non-blocking ones, handing a socket op that would block to one readiness thread.
#[derive(Debug)]
pub(crate) struct Pool {
    state: Mutex<State>,
    ready: Condvar,
    files: Arc<Files>,
    net: Option<Net>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

#[derive(Debug)]
struct Net {
    sockets: Sockets,
    ready: Ready,
}

#[derive(Debug, Default)]
struct State {
    jobs: VecDeque<(Task, Waiter)>,
    stop: bool,
}

#[derive(Debug)]
enum Task {
    File(Op),
    /// A socket op or `UserName`.
    Net(Op),
    /// A socket op whose socket is ready.
    Resume(Job),
}

impl Pool {
    /// Returns a pool of `threads` threads, started, that runs socket ops when `net` is set and
    /// only file ops and `UserName` otherwise.
    ///
    /// Panics:
    /// - `threads` is zero.
    pub(crate) fn start(files: Arc<Files>, threads: usize, net: bool) -> Arc<Pool> {
        assert!(threads > 0, "an I/O pool has at least one thread");
        let pool = Arc::new(Pool {
            state: Mutex::default(),
            ready: Condvar::new(),
            files,
            net: net.then(|| Net {
                sockets: Sockets::new(false),
                ready: Ready::new(),
            }),
            threads: Mutex::default(),
        });
        let mut handles: Vec<_> = (0..threads)
            .map(|i| {
                let run = Arc::clone(&pool);
                host_thread(format!("adtb-io-{i}"), move || run.work())
            })
            .collect();
        if net {
            let run = Arc::clone(&pool);
            handles.push(host_thread("adtb-io-ready".to_owned(), move || {
                run.net().ready.run(&run);
            }));
        }
        *pool.threads.lock().unwrap_or_else(PoisonError::into_inner) = handles;
        pool
    }

    #[cfg(test)]
    pub(crate) fn sockets(&self) -> &Sockets {
        &self.net().sockets
    }

    fn net(&self) -> &Net {
        self.net
            .as_ref()
            .expect("a socket op reaches only a pool that runs sockets")
    }

    pub(crate) fn push(&self, op: Op, waiter: Waiter) {
        if let Op::Cancel { target } = op {
            return self.cancel(waiter.sibling(target), waiter);
        }
        let task = if op.kind().is_net() {
            if let Some(net) = &self.net {
                net.ready.admit(waiter.key());
            }
            Task::Net(op)
        } else {
            Task::File(op)
        };
        self.enqueue(task, waiter);
    }

    fn enqueue(&self, task: Task, waiter: Waiter) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.jobs.push_back((task, waiter));
        self.ready.notify_one();
    }

    /// Run `job`, whose socket is ready, once more.
    pub(crate) fn resume(&self, job: Job, waiter: Waiter) {
        self.enqueue(Task::Resume(job), waiter);
    }

    fn cancel(&self, target: Key, waiter: Waiter) {
        match self.net().ready.cancel(target, waiter) {
            Found::Done(cancel) => cancel.complete(None, Ok(Done::Settled)),
            Found::Withdrawn(job, target, cancel) => withdraw(job, target, cancel),
            Found::Pending => {}
        }
    }

    /// Stop the threads once every op already pushed has completed, and wait for them.
    ///
    /// Preconditions: the caller is not one of the pool's threads, and no socket op is in
    /// flight.
    pub(crate) fn stop(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stop = true;
        self.ready.notify_all();
        let mut threads =
            std::mem::take(&mut *self.threads.lock().unwrap_or_else(PoisonError::into_inner));
        let readiness = self.net.as_ref().and_then(|_| threads.pop());
        for t in threads {
            t.join().expect("a panicking I/O thread aborts the process");
        }
        if let (Some(net), Some(t)) = (&self.net, readiness) {
            assert!(
                net.ready.is_idle() || std::thread::panicking(),
                "a runtime is dropped with a socket op in flight"
            );
            net.ready.stop();
            t.join().expect("a panicking I/O thread aborts the process");
        }
    }

    fn work(&self) {
        loop {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let (task, waiter) = loop {
                if let Some(job) = st.jobs.pop_front() {
                    break job;
                }
                if st.stop {
                    return;
                }
                st = self.ready.wait(st).unwrap_or_else(PoisonError::into_inner);
            };
            drop(st);
            match task {
                Task::File(op) => {
                    let Outcome { buf, result } = self.files.run(op);
                    waiter.complete(buf, result);
                }
                Task::Net(op) => self.run_net(op, waiter),
                Task::Resume(job) => self.resume_ready(job, waiter),
            }
        }
    }

    fn run_net(&self, op: Op, waiter: Waiter) {
        let Some(net) = &self.net else {
            let Op::UserName { uid } = op else {
                unreachable!("a socket op reaches only a pool that runs sockets");
            };
            return waiter.complete(None, sockets::user_name(uid));
        };
        if let Some(cancel) = net.ready.take_canceled(waiter.key()) {
            let buf = match op {
                Op::Recv { buf, .. } | Op::Send { buf, .. } => Some(buf),
                _ => None,
            };
            waiter.complete(buf, Err(IoError::Canceled));
            return cancel.complete(None, Ok(Done::Settled));
        }
        self.settle(net.sockets.start(op), waiter);
    }

    fn resume_ready(&self, job: Job, waiter: Waiter) {
        let net = self.net();
        if let Some(cancel) = net.ready.take_canceled(waiter.key()) {
            return withdraw(job, waiter, cancel);
        }
        self.settle(net.sockets.resume(job), waiter);
    }

    /// Complete `attempt`, or park its job until its socket is ready.
    fn settle(&self, attempt: Attempt, waiter: Waiter) {
        let net = self.net();
        match attempt {
            Attempt::Done(Outcome { buf, result }) => {
                let cancel = net.ready.finish(waiter.key());
                waiter.complete(buf, result);
                if let Some(cancel) = cancel {
                    cancel.complete(None, Ok(Done::Settled));
                }
            }
            Attempt::Wait(job) => {
                if let Err(Cancelled {
                    job,
                    waiter,
                    cancel,
                }) = net.ready.park(job, waiter)
                {
                    withdraw(job, waiter, cancel);
                }
            }
        }
    }
}

/// Complete `job`'s op as a `Cancel` took it, then the `Cancel`.
fn withdraw(job: Job, waiter: Waiter, cancel: Waiter) {
    let Outcome { buf, result } = job.canceled();
    waiter.complete(buf, result);
    cancel.complete(None, Ok(Done::Settled));
}

//! The threads the engine spawns, and the daemon: a loop on a thread of its own that sleeps
//! until a time, a poke or a stop.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use adtb_sys::fatal::serving;
use adtb_sys::lock::Lock;

use crate::runtime::{Completion, Instant, Io, Op, Runtime, ThreadId, Ticket};

/// Whether a thread works when no call or connection asks it to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Work {
    /// Only for a call or a connection.
    Asked,
    /// Of its own, and nothing it does can change what a call returns.
    Unseen,
    /// Of its own, once what the calls before left makes it due.
    Due,
    /// Of its own, as the clock passes.
    Timed,
}

macro_rules! roles {
    ($($(#[$doc:meta])* $role:ident = $name:literal, daemon: $daemon:literal, latches: $latches:literal, work: $work:ident;)*) => {
        /// A thread the engine spawns beside its workers. Each runs at most once per open
        /// database, a job once per job running.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Role {
            $($(#[$doc])* $role,)*
        }

        impl Role {
            pub const ALL: &[Role] = &[$(Role::$role),*];

            /// Returns the name its thread runs under.
            pub fn name(self) -> &'static str {
                match self {
                    $(Role::$role => $name,)*
                }
            }

            /// Returns whether its thread may latch pages of the pool.
            pub fn latches(self) -> bool {
                match self {
                    $(Role::$role => $latches,)*
                }
            }

            /// Returns when its thread works.
            pub fn work(self) -> Work {
                match self {
                    $(Role::$role => Work::$work,)*
                }
            }

            /// Returns whether a process may end without its thread.
            fn daemon(self) -> bool {
                match self {
                    $(Role::$role => $daemon,)*
                }
            }
        }
    };
}

roles! {
    /// The checkpointer, writing changed pages and taking checkpoints.
    Checkpoint = "checkpoint", daemon: true, latches: true, work: Unseen;
    /// The archiver, copying the log's segments by reading the log's files only.
    Archive = "archive", daemon: true, latches: false, work: Timed;
    /// The scheduler's thread ending calls past their deadline, touching only its queue.
    Deadlines = "call deadlines", daemon: false, latches: false, work: Asked;
    /// The worker of the mend pass and the background scrub.
    Background = "background", daemon: true, latches: true, work: Timed;
    /// The background vacuum.
    Vacuum = "vacuum", daemon: true, latches: true, work: Due;
    /// The thread running the vacuums calls of a server wait for.
    ServedVacuum = "served vacuum", daemon: false, latches: true, work: Asked;
    /// The reaper of transactions past their limits.
    Reaper = "transaction reaper", daemon: true, latches: true, work: Asked;
    /// The closer of each window of query statistics, writing it to the file.
    Windows = "query windows", daemon: true, latches: true, work: Timed;
    /// The ledger's sealer, sealing each block of descriptors.
    Ledger = "ledger", daemon: true, latches: true, work: Timed;
    /// The caller of the program's metrics callback, reading counters in memory. A call the
    /// callback makes runs on the workers.
    Metrics = "metrics", daemon: true, latches: false, work: Unseen;
    /// The sampler of the running calls' waits, in memory only.
    WaitSampler = "wait sampler", daemon: true, latches: false, work: Timed;
    /// A reindex job.
    Reindex = "reindex", daemon: false, latches: true, work: Asked;
    /// A compaction job.
    Compact = "compact", daemon: false, latches: true, work: Asked;
    /// A listener of the server, accepting connections on one socket.
    Listener = "listener", daemon: true, latches: false, work: Asked;
    /// The waker of the server's connections at their deadlines, touching no socket.
    ConnReaper = "connection reaper", daemon: true, latches: false, work: Asked;
}

/// Returns the threads beside the workers that may latch pages at once.
pub fn latching() -> usize {
    Role::ALL.iter().filter(|r| r.latches()).count()
}

/// Start a thread of `role` running `body`, marked as serving the engine.
pub fn spawn<R: Runtime>(rt: &R, role: Role, body: impl FnOnce() + Send + 'static) -> ThreadId {
    if role.daemon() {
        rt.spawn_daemon(role.name(), serving(body))
    } else {
        rt.spawn(role.name(), serving(body))
    }
}

/// Start worker `i` of the scheduler running `body`, marked as serving the engine.
pub fn spawn_worker<R: Runtime>(
    rt: &R,
    i: usize,
    body: impl FnOnce() + Send + 'static,
) -> ThreadId {
    rt.spawn(&format!("morsel worker {i}"), serving(body))
}

#[derive(Default)]
struct Control {
    stopped: bool,
    /// Set while a start spawns the thread outside the lock.
    starting: bool,
    /// While set it runs no step.
    paused: bool,
    /// Set while it runs a step.
    stepping: bool,
    thread: Option<ThreadId>,
}

/// A loop of `role` on a thread of its own, which a stop ends.
pub struct Daemon<R: Runtime> {
    rt: R,
    role: Role,
    control: Lock<Control>,
    poked: Arc<AtomicBool>,
}

impl<R: Runtime> std::fmt::Debug for Daemon<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Daemon")
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

/// The wake of a daemon's thread, for code that holds no daemon.
#[derive(Clone, Debug)]
pub struct Poke {
    thread: ThreadId,
    poked: Arc<AtomicBool>,
}

impl Poke {
    pub fn thread(&self) -> ThreadId {
        self.thread
    }

    /// End the daemon's sleep.
    pub fn poke<R: Runtime>(&self, rt: &R) {
        self.poked.store(true, Ordering::Release);
        rt.unpark(self.thread);
    }
}

/// How long a daemon of [`Daemon::ticking`] waits before it asks again for an interval when it
/// has none.
const IDLE: Duration = Duration::from_secs(1);

impl<R: Runtime> Daemon<R> {
    /// Returns a daemon of `role`, not started.
    pub fn new(rt: R, role: Role) -> Arc<Daemon<R>> {
        Arc::new(Daemon {
            rt,
            role,
            control: Lock::default(),
            poked: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Start `body` on the daemon's thread, unless it has started or been stopped. Returns
    /// whether it started.
    pub fn start(self: &Arc<Self>, body: impl FnOnce(&mut Running<R>) + Send + 'static) -> bool {
        {
            let mut c = self.control.lock(&self.rt);
            if c.stopped || c.starting || c.thread.is_some() {
                return false;
            }
            c.starting = true;
        }
        let t = self.launch(body);
        let mut c = self.control.lock(&self.rt);
        c.thread = Some(t);
        c.starting = false;
        true
    }

    /// Poke the daemon's thread, starting it on `body` if it has not started, unless the daemon
    /// has been stopped.
    pub fn wake(self: &Arc<Self>, body: impl FnOnce(&mut Running<R>) + Send + 'static) {
        let mut c = self.control.lock(&self.rt);
        if c.stopped {
            return;
        }
        match c.thread {
            Some(t) => {
                self.poked.store(true, Ordering::Release);
                self.rt.unpark(t);
            }
            None if c.starting => self.poked.store(true, Ordering::Release),
            None => c.thread = Some(self.launch(body)),
        }
    }

    fn launch(self: &Arc<Self>, body: impl FnOnce(&mut Running<R>) + Send + 'static) -> ThreadId {
        let me = self.clone();
        spawn(&self.rt, self.role, move || {
            let io = me.rt.io();
            body(&mut Running { daemon: me, io });
        })
    }

    /// Returns a daemon of `role`, started, that waits `every()` and then runs `step` with the
    /// time since it last woke or started, until stopped. While `every()` is `None` it runs
    /// nothing and asks again a second later.
    pub fn ticking(
        rt: R,
        role: Role,
        every: impl Fn() -> Option<Duration> + Send + 'static,
        mut step: impl FnMut(Duration) + Send + 'static,
    ) -> Arc<Daemon<R>> {
        let me = Daemon::new(rt, role);
        me.start(move |run| {
            let mut last = run.now();
            loop {
                run.timer(run.now() + every().unwrap_or(IDLE));
                while run.done().is_none() {
                    if run.stopped() {
                        return;
                    }
                    run.park();
                }
                if run.stopped() {
                    return;
                }
                let now = run.now();
                if every().is_some() {
                    run.step(|| step(now.saturating_since(last)));
                }
                last = now;
            }
        });
        me
    }

    /// Returns whether the daemon has been stopped.
    pub fn stopped(&self) -> bool {
        self.control.lock(&self.rt).stopped
    }

    /// Returns the wake of the daemon's thread, once started.
    pub fn poker(&self) -> Option<Poke> {
        let thread = self.control.lock(&self.rt).thread?;
        Some(Poke {
            thread,
            poked: self.poked.clone(),
        })
    }

    /// End the daemon's sleep, once started.
    pub fn poke(&self) {
        if let Some(p) = self.poker() {
            p.poke(&self.rt);
        }
    }

    /// Run no step until [`Daemon::resume`], waiting for the one running to end.
    pub fn pause(&self) {
        self.control.lock(&self.rt).paused = true;
        while self.control.lock(&self.rt).stepping {
            self.rt.yield_waiting();
        }
    }

    pub fn resume(&self) {
        self.control.lock(&self.rt).paused = false;
    }

    /// Mark the daemon stopped, so no later start runs it. Returns its thread, which the caller
    /// unparks and joins.
    pub fn halt(&self) -> Option<ThreadId> {
        let mut c = self.control.lock(&self.rt);
        c.stopped = true;
        while c.starting {
            drop(c);
            self.rt.yield_waiting();
            c = self.control.lock(&self.rt);
        }
        c.thread.take()
    }

    /// Stop the daemon and wait for its thread to return, unless it is the calling thread. No
    /// later start runs it again.
    pub fn stop(&self) {
        Daemon::stop_all(&[self]);
    }

    /// Stop each of `daemons`, then wait for each thread to return, unless it is the calling
    /// thread. No later start runs one again.
    pub fn stop_all(daemons: &[&Daemon<R>]) {
        let threads: Vec<(&Daemon<R>, ThreadId)> = (daemons.iter())
            .filter_map(|d| Some((*d, d.halt()?)))
            .collect();
        for (d, t) in threads {
            d.rt.unpark(t);
            if t != d.rt.current() {
                d.rt.join(t);
            }
        }
    }
}

impl<R: Runtime> std::fmt::Debug for Running<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.daemon.fmt(f)
    }
}

/// A daemon as its own thread sees it.
pub struct Running<R: Runtime> {
    daemon: Arc<Daemon<R>>,
    io: R::Io,
}

impl<R: Runtime> Running<R> {
    pub fn now(&self) -> Instant {
        self.daemon.rt.now()
    }

    pub fn stopped(&self) -> bool {
        self.daemon.stopped()
    }

    /// Returns whether the daemon was poked since it last asked, clearing it.
    pub fn poked(&self) -> bool {
        self.daemon.poked.swap(false, Ordering::AcqRel)
    }

    /// Submit a timer that wakes the thread at `at`.
    pub fn timer(&mut self, at: Instant) -> Ticket {
        self.io.submit(Op::Timer { at })
    }

    /// Submit `op` on the thread's queue.
    pub fn submit(&mut self, op: Op) -> Ticket {
        self.io.submit(op)
    }

    /// Returns an op that has completed, taking it.
    pub fn completed(&mut self) -> Option<Completion> {
        self.io.poll()
    }

    /// Returns a timer that has completed, taking it.
    pub fn done(&mut self) -> Option<Ticket> {
        self.io.poll().map(|d| d.ticket)
    }

    /// Take every completed timer.
    pub fn poll(&mut self) {
        while self.done().is_some() {}
    }

    /// Park the thread until a poke, a stop, a timer or any other wake.
    pub fn park(&self) {
        self.daemon.rt.park();
    }

    /// Sleep until `until`, a poke or a stop.
    pub fn sleep(&mut self, until: Instant) {
        self.timer(until);
        loop {
            self.poll();
            if self.stopped() || self.poked() || self.now() >= until {
                return;
            }
            self.park();
        }
    }

    /// Park once, with a timer at `until`, until any wake of the thread or a stop.
    pub fn nap(&mut self, until: Instant) {
        self.timer(until);
        if !self.stopped() {
            self.park();
        }
        self.poked();
        self.poll();
    }

    /// Run `step` unless the daemon is paused, marking it running.
    pub fn step(&self, step: impl FnOnce()) {
        let d = &self.daemon;
        {
            let mut c = d.control.lock(&d.rt);
            c.stepping = !c.paused;
            if !c.stepping {
                return;
            }
        }
        step();
        d.control.lock(&d.rt).stepping = false;
    }
}

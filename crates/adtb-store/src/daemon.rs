//! The threads the engine spawns, and the daemon: a loop on a thread of its own that sleeps
//! until a time, a poke or a stop.

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use adtb_sys::fatal::serving;
use adtb_sys::lock::{Changes, Lock, LockGuard};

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
    ($($(#[$doc:meta])* $role:ident = $name:literal, daemon: $daemon:literal, latches: $latches:literal, changes: $changes:literal, work: $work:ident;)*) => {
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

            /// Returns whether its thread may change what a check of the whole file reads.
            pub fn changes_the_file(self) -> bool {
                match self {
                    $(Role::$role => $changes,)*
                }
            }

            /// Returns when its thread works.
            pub fn work(self) -> Work {
                match self {
                    $(Role::$role => Work::$work,)*
                }
            }

            /// Returns whether a process may end without its thread.
            pub fn daemon(self) -> bool {
                match self {
                    $(Role::$role => $daemon,)*
                }
            }
        }
    };
}

roles! {
    /// The checkpointer, writing changed pages and taking checkpoints. It allocates only pages of
    /// the pager's own, which a check of the whole file leaves out.
    Checkpoint = "checkpoint", daemon: true, latches: true, changes: false, work: Unseen;
    /// The archiver, copying the log's segments by reading the log's files only.
    Archive = "archive", daemon: true, latches: false, changes: false, work: Timed;
    /// The scheduler's thread ending calls past their deadline, touching only its queue.
    Deadlines = "call deadlines", daemon: false, latches: false, changes: false, work: Asked;
    /// The worker of the mend pass and the background scrub.
    Background = "background", daemon: true, latches: true, changes: true, work: Timed;
    /// The background vacuum.
    Vacuum = "vacuum", daemon: true, latches: true, changes: true, work: Due;
    /// The thread running the vacuums calls of a server wait for.
    ServedVacuum = "served vacuum", daemon: false, latches: true, changes: true, work: Asked;
    /// The reaper of transactions past their limits.
    Reaper = "transaction reaper", daemon: true, latches: true, changes: true, work: Asked;
    /// The closer of each window of query statistics, writing it to the file, and the purge of the
    /// expired records of requests.
    Windows = "query windows", daemon: true, latches: true, changes: true, work: Timed;
    /// The ledger's sealer, sealing each block of descriptors.
    Ledger = "ledger", daemon: true, latches: true, changes: true, work: Timed;
    /// The caller of the program's metrics callback, reading counters in memory. A call the
    /// callback makes runs on the workers.
    Metrics = "metrics", daemon: true, latches: false, changes: false, work: Unseen;
    /// The sampler of the running calls' waits, in memory only.
    WaitSampler = "wait sampler", daemon: true, latches: false, changes: false, work: Timed;
    /// A reindex job.
    Reindex = "reindex", daemon: false, latches: true, changes: true, work: Asked;
    /// A compaction job.
    Compact = "compact", daemon: false, latches: true, changes: true, work: Asked;
    /// The close of a database whose last handle dropped where it may not wait for the close.
    Close = "close", daemon: false, latches: true, changes: true, work: Asked;
    /// A listener of the server, accepting connections on one socket.
    Listener = "listener", daemon: true, latches: false, changes: false, work: Asked;
    /// The waker of the server's connections at their deadlines, touching no socket.
    ConnReaper = "connection reaper", daemon: true, latches: false, changes: false, work: Asked;
}

/// Returns the threads beside the workers that may latch pages at once. That of [`Role::Close`]
/// latches in place of the program's that dropped the handle.
pub fn latching() -> usize {
    let own = |r: &&Role| r.latches() && **r != Role::Close;
    Role::ALL.iter().filter(own).count()
}

/// Start a thread of `role`, a job a call asked for, running `body`, marked as serving the engine.
/// No [`Standstill`] holds it off.
///
/// Precondition: `role` is no daemon, or this panics.
pub fn spawn_job<R: Runtime>(rt: &R, role: Role, body: impl FnOnce() + Send + 'static) -> ThreadId {
    assert!(!role.daemon(), "a job is asked for by a call: {role:?}");
    spawn(rt, role, body)
}

fn spawn<R: Runtime>(rt: &R, role: Role, body: impl FnOnce() + Send + 'static) -> ThreadId {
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

/// The hold on every daemon of an open database that may change its file.
#[derive(Default, Debug)]
pub struct Standstill(Lock<Standing>);

#[derive(Debug, Default)]
struct Standing {
    holds: usize,
    /// The daemons running, neither waiting in [`Running::park`] nor held off.
    running: usize,
    /// The threads to wake once `running` or `holds` falls to zero, a daemon's with its role.
    waiting: Vec<(ThreadId, Option<Role>)>,
}

/// The guard that keeps every daemon that may change the file waiting until it drops.
pub struct Still<'s, R: Runtime> {
    standstill: &'s Standstill,
    rt: &'s R,
}

adtb_sys::debug_name!([R: Runtime] Still<'_, R>);

impl<R: Runtime> Still<'_, R> {
    /// Returns the role of each daemon that has woken since the hold began and waits for its end.
    pub fn held_off(&self) -> Vec<Role> {
        let s = self.standstill.0.lock(self.rt);
        s.waiting.iter().filter_map(|&(_, role)| role).collect()
    }
}

impl Standstill {
    /// Wait for each daemon that may change the file to reach its next [`Running::park`] or
    /// [`Running::give_way`], and hold them all there until the guard drops.
    ///
    /// Precondition: the calling thread is no such daemon and no worker, and holds nothing such a
    /// daemon waits for outside [`Running::park`].
    pub fn hold<'s, R: Runtime>(&'s self, rt: &'s R) -> Still<'s, R> {
        self.0.lock(rt).holds += 1;
        let still = Still {
            standstill: self,
            rt,
        };
        drop(self.wait(rt, None, |s| s.running == 0));
        still
    }

    /// Wait until `ready` holds, as the daemon of `role` when given. Returns the state it holds
    /// of.
    fn wait<R: Runtime>(
        &self,
        rt: &R,
        role: Option<Role>,
        ready: impl Fn(&Standing) -> bool,
    ) -> LockGuard<'_, Standing> {
        loop {
            let mut s = self.0.lock(rt);
            if ready(&s) {
                return s;
            }
            let me = rt.current();
            if !s.waiting.contains(&(me, role)) {
                s.waiting.push((me, role));
            }
            drop(s);
            rt.park();
        }
    }

    fn enter<R: Runtime>(&self, rt: &R, role: Role) {
        self.wait(rt, Some(role), |s| s.holds == 0).running += 1;
    }

    fn leave<R: Runtime>(&self, rt: &R) {
        let mut s = self.0.lock(rt);
        s.running -= 1;
        let woken = if s.running == 0 {
            std::mem::take(&mut s.waiting)
        } else {
            Vec::new()
        };
        drop(s);
        woken.into_iter().for_each(|(t, _)| rt.unpark(t));
    }
}

impl<R: Runtime> Drop for Still<'_, R> {
    fn drop(&mut self) {
        let mut s = self.standstill.0.lock(self.rt);
        s.holds -= 1;
        let woken = std::mem::take(&mut s.waiting);
        drop(s);
        woken.into_iter().for_each(|(t, _)| self.rt.unpark(t));
    }
}

#[derive(Default)]
struct Control {
    stopped: bool,
    /// Set while a start spawns the thread outside the lock.
    starting: bool,
    /// The pauses in force. It starts no step while there is one.
    pauses: usize,
    /// The thread running a step, while one runs.
    stepping: Option<ThreadId>,
    /// The thread, from its start until a stop has joined it.
    thread: Option<ThreadId>,
    /// Set while a stop joins the thread, which only one may.
    joining: bool,
}

/// A loop of `role` on a thread of its own, which a stop ends.
pub struct Daemon<R: Runtime> {
    rt: R,
    role: Role,
    /// What holds the daemon off, when its role may change the file.
    standstill: Option<Arc<Standstill>>,
    control: Lock<Control>,
    /// Announced once `starting` or `joining` falls.
    settled: Changes,
    poked: Arc<AtomicBool>,
}

/// The hold that keeps a daemon from starting a step until it drops.
pub struct Paused<'d, R: Runtime>(&'d Daemon<R>);

adtb_sys::debug_name!([R: Runtime] Paused<'_, R>);

impl<R: Runtime> Drop for Paused<'_, R> {
    fn drop(&mut self) {
        self.0.control.lock(&self.0.rt).pauses -= 1;
    }
}

/// The step a daemon runs, which ends as it drops.
struct Stepping<'d, R: Runtime>(&'d Daemon<R>);

impl<R: Runtime> Drop for Stepping<'_, R> {
    fn drop(&mut self) {
        self.0.control.lock(&self.0.rt).stepping = None;
    }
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
    ///
    /// Precondition: `role` never changes the file, or this panics.
    pub fn new(rt: R, role: Role) -> Arc<Daemon<R>> {
        assert!(
            !role.changes_the_file(),
            "a daemon that may change the file takes its standstill: {role:?}"
        );
        Daemon::of(rt, role, None)
    }

    /// Returns a daemon of `role`, not started, that may change the file `standstill` is of and
    /// that a [`Still`] of it holds off.
    pub fn changing(rt: R, role: Role, standstill: &Arc<Standstill>) -> Arc<Daemon<R>> {
        Daemon::of(rt, role, Some(standstill.clone()))
    }

    fn of(rt: R, role: Role, standstill: Option<Arc<Standstill>>) -> Arc<Daemon<R>> {
        Arc::new(Daemon {
            rt,
            role,
            standstill,
            control: Lock::default(),
            settled: Changes::default(),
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
        drop(c);
        self.settled.announce(&self.rt);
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
            let mut run = Running {
                daemon: me,
                io,
                entered: Cell::new(false),
            };
            run.enter();
            body(&mut run);
        })
    }

    /// Returns this daemon started to wait `every()` and then run `step` with the time since it
    /// last woke or started, until stopped, the first step at once when `every()` is zero. While `every()` is `None` it runs nothing and asks
    /// again a second later.
    pub fn ticking(
        self: Arc<Self>,
        every: impl Fn() -> Option<Duration> + Send + 'static,
        mut step: impl FnMut(Duration) + Send + 'static,
    ) -> Arc<Daemon<R>> {
        self.start(move |run| {
            let mut last = run.now();
            let mut waits = every() != Some(Duration::ZERO);
            loop {
                if waits {
                    run.timer(run.now() + every().unwrap_or(IDLE));
                }
                while waits && run.done().is_none() {
                    if run.stopped() {
                        return;
                    }
                    run.park();
                }
                waits = true;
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
        self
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

    /// Start no step until the returned hold drops, and wait for the one running to end, unless
    /// the calling thread is in it, looking again each time `wait` returns. Fail as `wait` fails.
    ///
    /// Postcondition: while the hold lives no thread but the calling one is in a step. A step the
    /// calling thread is in goes on once the caller returns to it.
    pub fn pause<E>(&self, mut wait: impl FnMut() -> Result<(), E>) -> Result<Paused<'_, R>, E> {
        self.control.lock(&self.rt).pauses += 1;
        let paused = Paused(self);
        let me = self.rt.current();
        while (self.control.lock(&self.rt).stepping).is_some_and(|t| t != me) {
            wait()?;
        }
        Ok(paused)
    }

    /// Returns whether the calling thread is in a step of this daemon, which a stop on any other
    /// thread waits for.
    pub fn in_step(&self) -> bool {
        self.control.lock(&self.rt).stepping == Some(self.rt.current())
    }

    /// Wait until `ready` holds. Returns the state it holds of.
    fn once(&self, ready: impl Fn(&Control) -> bool) -> LockGuard<'_, Control> {
        self.settled.wait(&self.rt, || {
            let c = self.control.lock(&self.rt);
            ready(&c).then_some(c)
        })
    }

    /// Stop the daemon and wait for its thread to end, whichever stop came first. No later start
    /// runs it again.
    ///
    /// Postcondition: the thread has ended, unless it is the calling thread.
    pub fn stop(&self) {
        Daemon::stop_all(&[self]);
    }

    /// Stop each of `daemons` as [`Daemon::stop`] does, waiting for no thread before each is
    /// marked stopped.
    pub fn stop_all(daemons: &[&Daemon<R>]) {
        for d in daemons {
            d.control.lock(&d.rt).stopped = true;
            drop(d.once(|c| !c.starting));
        }
        daemons.iter().for_each(|d| d.join());
    }

    /// Wake the thread of the daemon, marked stopped, and wait for it to end, unless it is the
    /// calling thread.
    fn join(&self) {
        let me = self.rt.current();
        let mut c = self.once(|c| !c.joining || c.thread == Some(me));
        let Some(t) = c.thread else {
            return;
        };
        c.joining |= t != me;
        drop(c);
        self.rt.unpark(t);
        if t == me {
            return;
        }
        self.rt.join(t);
        let mut c = self.control.lock(&self.rt);
        c.thread = None;
        c.joining = false;
        drop(c);
        self.settled.announce(&self.rt);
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
    /// Whether the daemon counts as running in its standstill.
    entered: Cell<bool>,
}

impl<R: Runtime> Drop for Running<R> {
    fn drop(&mut self) {
        self.leave();
    }
}

impl<R: Runtime> Running<R> {
    /// Count as running once nothing holds the daemon off.
    fn enter(&self) {
        if let Some(s) = &self.daemon.standstill {
            s.enter(&self.daemon.rt, self.daemon.role);
            self.entered.set(true);
        }
    }

    fn leave(&self) {
        if let Some(s) = &self.daemon.standstill
            && self.entered.replace(false)
        {
            s.leave(&self.daemon.rt);
        }
    }

    pub fn now(&self) -> Instant {
        self.daemon.rt.now()
    }

    pub fn stopped(&self) -> bool {
        self.daemon.stopped()
    }

    /// Returns the wake of the daemon's thread.
    pub fn poker(&self) -> Poke {
        Poke {
            thread: self.daemon.rt.current(),
            poked: self.daemon.poked.clone(),
        }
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

    /// Park the thread until a poke, a stop, a timer or any other wake, and then for as long as
    /// a [`Still`] holds the daemon off.
    pub fn park(&self) {
        self.leave();
        self.daemon.rt.park();
        self.enter();
    }

    /// Wait for as long as a [`Still`] holds the daemon off, and not at all when none does.
    ///
    /// Precondition: the caller holds nothing the holder of a [`Still`] waits for.
    pub fn give_way(&self) {
        self.leave();
        self.enter();
    }

    /// Sleep until a poke or a stop.
    pub fn rest(&mut self) {
        self.rest_until(None);
    }

    /// Sleep until `until`, a poke or a stop.
    pub fn sleep(&mut self, until: Instant) {
        self.timer(until);
        self.rest_until(Some(until));
    }

    fn rest_until(&mut self, until: Option<Instant>) {
        loop {
            self.poll();
            if self.stopped() || self.poked() || until.is_some_and(|at| self.now() >= at) {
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
            if c.pauses > 0 {
                return;
            }
            c.stepping = Some(d.rt.current());
        }
        let _stepping = Stepping(d);
        step();
    }
}

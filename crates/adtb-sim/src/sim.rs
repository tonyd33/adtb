//! Schedule simulated threads and I/O deterministically from a seed.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

use adtb_sys::lock::{HeldRank, Place, Rank};
use adtb_sys::pages;
use adtb_sys::panics;
use adtb_sys::runtime::{
    AlignedBuf, Clock, Completion, Done, Entropy, Faults, FileId, HostSize, HostUnread, Instant,
    Io, IoError, LockWait, Op, OpenFor, RootId, Runtime, ThreadId, Threads, Ticket,
};

use crate::Trace;
use crate::disk::{Ctx, Disk, InFlight, Ino, Recording, check_geometry, from_root};
use crate::net::{Net, Queues, Ran};
use crate::plan::{Count, Injected, Match, Numbered, OpLog, Plan, Planner, Timing, injection};
use crate::rng::Rng;

const WALL_ORIGIN: Duration = Duration::from_secs(1_767_225_600);

/// What a crash of a run takes away.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Crash {
    /// The process and what the device had not forced.
    #[default]
    Power,
    /// The process alone: every completed write and name change stays, visible and unforced.
    Process,
}

#[derive(Clone, Debug)]
pub struct Config {
    /// The device's faults and geometry. Its geometry's `sector` is the device's logical block
    /// size, to which every read and write is aligned, and it stays fixed for the simulation.
    pub faults: Faults,
    /// Complete ops after random delays, and so out of submission order.
    pub delay_completions: bool,
    /// The range of completion delays when `delay_completions` is set.
    pub latency: (Duration, Duration),
    /// The most simulated time one scheduling step takes.
    pub jitter: Duration,
    /// The chance that a thread offers the processor to another at each switch point it passes
    /// in page memory.
    pub switch_rate: f64,
    /// The wall clock's reading at simulated time zero.
    pub wall_origin: SystemTime,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            faults: Faults::none(512),
            delay_completions: true,
            latency: (Duration::from_micros(1), Duration::from_micros(500)),
            jitter: Duration::from_micros(1),
            switch_rate: 0.0,
            wall_origin: SystemTime::UNIX_EPOCH + WALL_ORIGIN,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Finished,
    Crashed,
}

struct Halt;

enum Phase {
    Idle,
    Running,
    Finished,
    Crashed,
    Panicked(Box<dyn Any + Send>),
    Deadlocked(String),
    Held(String),
    InFlight(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Runnable,
    Parked,
    Joining(usize),
    Done,
}

struct SimThread {
    name: String,
    daemon: bool,
    status: Status,
    /// Set while the thread last yielded waiting for a lock, until it next enters the runtime.
    waiting: bool,
    token: bool,
    turn: Arc<Condvar>,
}

pub(crate) struct Event {
    ring: usize,
    pub(crate) ticket: u64,
    pub(crate) submitter: usize,
    pub(crate) op: Op,
    upto: u64,
    pub(crate) injected: Option<Injected>,
    logged: Vec<(OpLog, usize)>,
}

#[expect(
    clippy::disallowed_methods,
    reason = "permanent: the simulator makes the tickets of the ops submitted to it"
)]
pub(crate) fn ticket(n: u64) -> Ticket {
    Ticket::new(n)
}

struct State {
    config: Config,
    sched: Rng,
    faults: Rng,
    entropy: Rng,
    switches: Rng,
    now: u64,
    disk: Disk,
    trace: Trace,
    crash_at: Option<u64>,
    crash: Crash,
    process: u64,
    phase: Phase,
    threads: Vec<SimThread>,
    current: usize,
    events: BTreeMap<(u64, u64), Event>,
    held: Vec<Event>,
    rings: Vec<VecDeque<Completion>>,
    handles: Vec<Option<(Ino, String)>>,
    /// The files opened to read alone, by the id their open took.
    reading: BTreeSet<FileId>,
    /// The path of each root held open, by the id its open took among the handles.
    roots: BTreeMap<FileId, String>,
    /// The paths that are symbolic links on the host they were copied from.
    links: BTreeSet<String>,
    next_ticket: u64,
    /// The switches in a row that gave the processor to a daemon while no other thread could run
    /// and no event but a daemon's was pending.
    daemons_alone: u64,
    host: Result<HostSize, HostUnread>,
    net: Net,
}

/// The host a simulation reports until a run states another.
const HOST: HostSize = HostSize::new(1 << 30, 8);

/// The most switches in a row a run gives to daemons alone, every other thread blocked with no
/// event of its own pending, before it ends: finished when every other thread has returned, else
/// deadlocked.
const DAEMONS_ALONE: u64 = 1 << 20;

/// A host lock of the simulator and its rank. The calls the engine makes into its runtime take
/// it, so it ranks above every lock of the engine.
struct Ranked<T> {
    lock: Mutex<T>,
    rank: Rank,
}

/// The simulator's ranks, lowest first.
#[derive(Clone, Copy)]
enum Order {
    Plan,
    State,
    Os,
    Panic,
}

impl<T> Ranked<T> {
    const fn new(order: Order, value: T) -> Ranked<T> {
        let name = match order {
            Order::Plan => "the simulator's plan lock",
            Order::State => "the simulator's state lock",
            Order::Os => "the simulator's thread list lock",
            Order::Panic => "the simulator's panic lock",
        };
        Ranked {
            lock: Mutex::new(value),
            rank: Rank::new(Place::Runtime, order as u16, name),
        }
    }
}

struct Shared {
    state: Ranked<State>,
    plan: Ranked<Planner>,
    turn: Condvar,
    os: Ranked<Vec<JoinHandle<()>>>,
    /// A stand-in for the payload of the first panic raised in engine code since the run began,
    /// set at the panic before anything unwinds. The process crashes at the next step any thread
    /// takes. Never held across a panic.
    panic: Ranked<Option<Box<dyn Any + Send>>>,
    /// Set once `panic` holds a payload, so a step reads it without the lock.
    panicked: AtomicBool,
}

impl Shared {
    /// Returns the stand-in payload kept for a panic in engine code, keeping none.
    fn settle_panic(&self) -> Option<Box<dyn Any + Send>> {
        let mut panic = lock(&self.panic);
        self.panicked.store(false, Ordering::Release);
        panic.take()
    }
}

type Held<'a, T> = adtb_sys::lock::Guard<MutexGuard<'a, T>, HeldRank>;
type Guard<'a> = Held<'a, State>;

fn lock<T>(m: &Ranked<T>) -> Held<'_, T> {
    let here = m.rank.check();
    let guard = (m.lock.lock()).unwrap_or_else(std::sync::PoisonError::into_inner);
    Held::new(guard, m.rank.hold_in(here, 0, false))
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).expect("duration overflows u64 nanoseconds")
}

/// A deterministic simulation of one machine: its clock, randomness, threads and storage.
///
/// The storage outlives each run; a run after a crash restarts the process over what the crash left.
pub struct Sim {
    shared: Arc<Shared>,
}

impl Drop for Sim {
    /// Drop the plan's rules and actions, whose `Run` and `Tear` closures may hold clones of the
    /// runtime that keep its shared state alive.
    fn drop(&mut self) {
        let planned = lock(&self.shared.plan).forget();
        drop(planned);
    }
}

impl std::fmt::Debug for Sim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sim")
            .field("now", &self.now())
            .finish_non_exhaustive()
    }
}

impl Sim {
    /// Returns a simulation whose device holds `files`, every byte forced.
    pub fn with_files(seed: u64, config: Config, files: BTreeMap<String, Vec<u8>>) -> Self {
        let sim = Sim::new(seed, config);
        lock(&sim.shared.state).disk = Disk::from_files(files);
        sim
    }

    /// Record every write, name change and force from now on, taking everything before as forced.
    ///
    /// Preconditions:
    /// - No crash happens while recording: `images` panics if it replays a lost write.
    pub fn record(&mut self) {
        lock(&self.shared.state).disk.record();
    }

    pub fn recording(&self) -> Recording {
        lock(&self.shared.state)
            .disk
            .recording()
            .cloned()
            .unwrap_or_default()
    }

    pub fn new(seed: u64, config: Config) -> Self {
        check_geometry(&config.faults);
        let mut root = Rng::new(seed);
        let state = State {
            config,
            sched: root.split(),
            faults: root.split(),
            entropy: root.split(),
            switches: root.split(),
            now: 0,
            disk: Disk::default(),
            trace: Trace(None),
            crash_at: None,
            crash: Crash::Power,
            process: 0,
            phase: Phase::Idle,
            threads: Vec::new(),
            current: 0,
            events: BTreeMap::new(),
            held: Vec::new(),
            rings: Vec::new(),
            handles: Vec::new(),
            reading: BTreeSet::new(),
            roots: BTreeMap::new(),
            links: BTreeSet::new(),
            next_ticket: 0,
            daemons_alone: 0,
            host: Ok(HOST),
            net: Net::new(root.split()),
        };
        Sim {
            shared: Arc::new(Shared {
                state: Ranked::new(Order::State, state),
                plan: Ranked::new(Order::Plan, Planner::default()),
                turn: Condvar::new(),
                os: Ranked::new(Order::Os, Vec::new()),
                panic: Ranked::new(Order::Panic, None),
                panicked: AtomicBool::new(false),
            }),
        }
    }

    pub fn now(&self) -> Instant {
        Instant::from_nanos(lock(&self.shared.state).now)
    }

    /// Returns every line the runs so far wrote: schedule decisions, ops, completions and faults.
    ///
    /// # Panics
    ///
    /// The simulation was not made to keep them by [`Sim::with_trace`].
    pub fn trace(&self) -> String {
        let trace = lock(&self.shared.state).trace.0.clone();
        trace.expect("the simulation keeps its trace")
    }

    /// Keep each line the runs write from now on, for [`Sim::trace`].
    #[must_use]
    pub fn with_trace(self) -> Self {
        lock(&self.shared.state).trace = Trace(Some(String::new()));
        self
    }

    /// Returns the contents of every file as a reader would see it now.
    pub fn files(&self) -> BTreeMap<String, Vec<u8>> {
        lock(&self.shared.state).disk.files()
    }

    /// Returns each file whose path `keep` holds, as [`Sim::files`] does.
    pub fn files_where(&self, keep: &dyn Fn(&str) -> bool) -> BTreeMap<String, Vec<u8>> {
        lock(&self.shared.state).disk.files_where(keep)
    }

    /// Returns every directory as a reader would see it now.
    pub fn dirs(&self) -> BTreeSet<String> {
        lock(&self.shared.state).disk.dirs()
    }

    /// Change the faults the device injects from now on.
    ///
    /// Panic if `faults` changes the device's sector or atomic unit.
    pub fn set_faults(&mut self, faults: Faults) {
        lock(&self.shared.state).set_faults(faults);
    }

    /// Crash the next run once the clock reaches `at`.
    pub fn crash_at(&mut self, at: Instant) {
        lock(&self.shared.state).crash_at = Some(at.as_nanos());
    }

    /// Make each crash of a later run take `crash` away, a panic's crash included.
    pub fn set_crash(&mut self, crash: Crash) {
        lock(&self.shared.state).crash = crash;
    }

    /// Act on the ops of the next run as `plan` states, in place of the plan before. The rules end
    /// with that run; the numbered actions last until taken or disarmed.
    pub fn plan(&mut self, plan: Plan) {
        lock(&self.shared.plan).plan(plan);
    }

    /// Act as [`Sim::plan`] does, and panic at any later plan of this simulation, naming `owner`.
    pub fn own_plan(&mut self, owner: &'static str, plan: Plan) {
        lock(&self.shared.plan).own(owner, plan);
    }

    /// Returns the ops numbered so far, in this run and earlier ones.
    pub fn numbered(&self) -> Numbered {
        lock(&self.shared.plan).numbered()
    }

    /// Returns a count of the ops `ops` matches submitted from now on, in this run and later ones.
    pub fn counted(&mut self, ops: Match) -> Count {
        lock(&self.shared.plan).counted(ops)
    }

    /// Returns a log of the ops `ops` matches submitted from now on, in this run and later ones.
    pub fn logged(&mut self, ops: Match) -> OpLog {
        lock(&self.shared.plan).logged(ops)
    }

    /// Run `body` as the first thread of a new process, until every thread but the idle daemons has
    /// returned, or every thread but the daemons has returned and only daemons took the last
    /// [`DAEMONS_ALONE`] switches, or the process crashes. A daemon's timer left pending at the end
    /// does not move the clock.
    ///
    /// Panics:
    /// - A thread panics, with its payload.
    /// - A live thread that is no daemon is blocked and only a daemon's timer can still fire, or
    ///   only daemons took the last [`DAEMONS_ALONE`] switches.
    /// - Its threads return with an op held, whether or not a crash is scheduled.
    // Keep inline: box `body` in the caller's codegen unit.
    #[inline]
    pub fn run<F: FnOnce(SimRuntime)>(&mut self, body: F) -> Outcome {
        self.run_boxed(Box::new(body))
    }

    fn run_boxed(&mut self, body: Box<dyn FnOnce(SimRuntime) + '_>) -> Outcome {
        let process = {
            let mut st = lock(&self.shared.state);
            st.process += 1;
            st.phase = Phase::Running;
            st.threads = vec![SimThread {
                name: "main".into(),
                daemon: false,
                status: Status::Runnable,
                waiting: false,
                token: false,
                turn: Arc::new(Condvar::new()),
            }];
            st.current = 0;
            st.daemons_alone = 0;
            st.rings.clear();
            st.handles.clear();
            st.reading.clear();
            st.roots.clear();
            let process = st.process;
            st.net.end_process(process);
            self.shared.settle_panic();
            let (now, process) = (st.now, st.process);
            trace!(st.trace, "t={now} process {process} starts");
            process
        };
        let rt = SimRuntime {
            shared: self.shared.clone(),
            process,
        };
        let result = {
            let _ending = panics::end_with(crash_at_panic(&self.shared));
            panic::catch_unwind(AssertUnwindSafe(|| {
                let _switches = rt.switch_points();
                body(rt.clone());
            }))
        };
        settle(&self.shared, 0, result);
        {
            let st = lock(&self.shared.state);
            let running = |st: &mut State| matches!(st.phase, Phase::Running);
            drop(st.waited(|st| {
                (self.shared.turn.wait_while(st, running))
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            }));
        }
        lock(&self.shared.plan).end_run();
        let handles = std::mem::take(&mut *lock(&self.shared.os));
        for h in handles {
            if let Err(payload) = h.join() {
                panic::resume_unwind(payload);
            }
        }
        let mut st = lock(&self.shared.state);
        st.crash_at = None;
        match std::mem::replace(&mut st.phase, Phase::Idle) {
            Phase::Finished => Outcome::Finished,
            Phase::Crashed => Outcome::Crashed,
            Phase::Panicked(payload) => {
                drop(st);
                panic::resume_unwind(payload)
            }
            Phase::Deadlocked(why) => {
                drop(st);
                panic!("deadlock: {why}")
            }
            Phase::Held(ops) => {
                drop(st);
                panic!("the run ends with an op held: {ops}")
            }
            Phase::InFlight(ops) => {
                drop(st);
                panic!("the run ends with a socket op in flight: {ops}")
            }
            Phase::Idle | Phase::Running => unreachable!(),
        }
    }
}

/// Returns what a panic in engine code on a thread of the process `shared` runs does: keep a
/// stand-in for its payload, so the process crashes at the next step any thread takes.
fn crash_at_panic(shared: &Arc<Shared>) -> panics::End {
    let shared = Arc::downgrade(shared);
    Box::new(move |info| {
        if let Some(shared) = shared.upgrade() {
            lock(&shared.panic).get_or_insert_with(|| panics::payload_of(info));
            shared.panicked.store(true, Ordering::Release);
        }
    })
}

/// Crash the process at a panic raised in engine code, with its payload, if one was raised.
/// Returns whether one was.
fn crashed_at_panic(shared: &Shared, st: &mut State) -> bool {
    if !shared.panicked.load(Ordering::Acquire) {
        return false;
    }
    let Some(payload) = shared.settle_panic() else {
        return false;
    };
    st.crash();
    st.phase = Phase::Panicked(payload);
    wake_all(shared, st);
    true
}

fn settle(shared: &Shared, me: usize, result: thread::Result<()>) {
    let mut st = lock(&shared.state);
    if !matches!(st.phase, Phase::Running) {
        return;
    }
    match result {
        Err(payload) if !payload.is::<Halt>() => {
            shared.settle_panic();
            st.crash();
            st.phase = Phase::Panicked(payload);
            wake_all(shared, &st);
        }
        _ if crashed_at_panic(shared, &mut st) => {}
        Ok(()) => {
            st.threads[me].status = Status::Done;
            for t in &mut st.threads {
                if t.status == Status::Joining(me) {
                    t.status = Status::Runnable;
                }
            }
            drop(switch(shared, st, me));
        }
        Err(_) => {}
    }
}

/// Wake every thread and the waiting run, after the process has left `Phase::Running`.
fn wake_all(shared: &Shared, st: &State) {
    for t in &st.threads {
        t.turn.notify_all();
    }
    shared.turn.notify_all();
}

/// Pass the processor from the current thread `me` to the next, and wait for it to come back.
///
/// Returns `Err(Halt)` when the process has crashed or stopped meanwhile, having released the lock.
fn switch<'a>(shared: &'a Shared, mut st: Guard<'a>, me: usize) -> Result<Guard<'a>, Halt> {
    let jitter = nanos(st.config.jitter);
    let step = st.sched.between(0, jitter);
    let target = st.now + step;
    if !st.advance(target) {
        wake_all(shared, &st);
        return Err(Halt);
    }
    let next = loop {
        let runnable = st.runnable().count();
        let alone_too_long = runnable > 0 && st.daemons_too_long();
        if runnable > 0 && !alone_too_long {
            let i = st.sched.below(runnable as u64) as usize;
            break (st.runnable().nth(i)).expect("the count is of these threads");
        }
        if !alone_too_long
            && st.events.values().any(|e| !st.is_daemon_timer(e))
            && let Some((&(due, _), _)) = st.events.first_key_value()
        {
            if !st.advance(due) {
                wake_all(shared, &st);
                return Err(Halt);
            }
            continue;
        }
        let ended = st
            .threads
            .iter()
            .all(|t| t.daemon || t.status == Status::Done);
        if !ended
            && !alone_too_long
            && !st.held.is_empty()
            && let Some(crash) = st.crash_at
        {
            let crashed = !st.advance(crash);
            assert!(crashed, "advancing the clock to the crash crashes");
            wake_all(shared, &st);
            return Err(Halt);
        }
        st.end_run(ended, alone_too_long);
        wake_all(shared, &st);
        return Err(Halt);
    };
    if next != me {
        let now = st.now;
        trace!(st.trace, "t={now} run {next}");
    }
    st.current = next;
    if next != me {
        st.threads[next].turn.notify_one();
    }
    if st.threads[me].status == Status::Done {
        return Ok(st);
    }
    let turn = Arc::clone(&st.threads[me].turn);
    let st = await_turn(&turn, st, me);
    if matches!(st.phase, Phase::Running) {
        Ok(st)
    } else {
        Err(Halt)
    }
}

/// Wait until the current thread is `me` or the process has ended.
fn await_turn<'a>(turn: &Condvar, st: Guard<'a>, me: usize) -> Guard<'a> {
    let others = |st: &mut State| matches!(st.phase, Phase::Running) && st.current != me;
    st.waited(|st| {
        turn.wait_while(st, others)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    })
}

impl State {
    /// End the run with no thread able to run and no event due: held when an op is held, in
    /// flight when a socket op of a thread that is no daemon waits after every such thread
    /// returned, finished when no other did not, else deadlocked.
    fn end_run(&mut self, ended: bool, alone_too_long: bool) {
        self.events.clear();
        if !self.held.is_empty() {
            let held = std::mem::take(&mut self.held);
            let ops: Vec<String> = held
                .iter()
                .map(|e| {
                    format!(
                        "{:?} {:?}",
                        e.op.kind(),
                        self.path_of(&e.op).unwrap_or_default()
                    )
                })
                .collect();
            self.phase = Phase::Held(ops.join(", "));
        } else if ended {
            let live = self.net.describe(|e| !self.threads[e.submitter].daemon);
            self.phase = if live.is_empty() {
                Phase::Finished
            } else {
                Phase::InFlight(live)
            };
        } else {
            let blocked: Vec<String> = self
                .threads
                .iter()
                .enumerate()
                .filter(|(_, t)| t.status != Status::Done)
                .map(|(i, t)| format!("thread {i} {:?} {:?}", t.name, t.status))
                .collect();
            let alone = if alone_too_long {
                format!("only daemons ran for {DAEMONS_ALONE} switches; ")
            } else {
                String::new()
            };
            let waiting = self.net.describe(|_| true);
            let waiting = if waiting.is_empty() {
                waiting
            } else {
                format!("; socket ops waiting on their peers: {waiting}")
            };
            self.phase = Phase::Deadlocked(format!("{alone}{}{waiting}", blocked.join(", ")));
        }
    }

    fn is_daemon_timer(&self, event: &Event) -> bool {
        matches!(event.op, Op::Timer { .. }) && self.threads[event.submitter].daemon
    }

    /// Returns each thread able to run.
    fn runnable(&self) -> impl Iterator<Item = usize> + '_ {
        let threads = self.threads.iter().enumerate();
        threads.filter_map(|(i, t)| (t.status == Status::Runnable).then_some(i))
    }

    /// Count a switch among the threads able to run toward the run of daemons alone. Returns
    /// whether the run has gone past [`DAEMONS_ALONE`].
    fn daemons_too_long(&mut self) -> bool {
        let alone = self.runnable().all(|i| self.threads[i].daemon)
            && self
                .events
                .values()
                .all(|e| self.threads[e.submitter].daemon);
        self.daemons_alone = if alone { self.daemons_alone + 1 } else { 0 };
        self.daemons_alone > DAEMONS_ALONE
    }

    /// Move the clock to `target`, delivering every event due by then.
    ///
    /// Returns false if the crash time came first and the process crashed.
    fn advance(&mut self, target: u64) -> bool {
        let stop = self.crash_at.map_or(target, |c| c.min(target));
        while let Some(entry) = self.events.first_entry() {
            let (due, _) = *entry.key();
            if due > stop {
                break;
            }
            let event = entry.remove();
            self.now = self.now.max(due);
            self.deliver(event);
        }
        self.now = self.now.max(stop);
        if self.crash_at.is_some_and(|c| c <= target) {
            self.crash();
            return false;
        }
        true
    }

    fn ctx(&mut self) -> (&mut Disk, Ctx<'_>) {
        (
            &mut self.disk,
            Ctx {
                rng: &mut self.faults,
                faults: &self.config.faults,
                trace: &mut self.trace,
            },
        )
    }

    fn set_faults(&mut self, faults: Faults) {
        let now = &self.config.faults;
        assert!(
            faults.geometry == now.geometry,
            "the device's geometry is fixed for a simulation: {:?}, not {:?}",
            now.geometry,
            faults.geometry
        );
        self.config.faults = faults;
    }

    fn ino(&self, file: FileId) -> Ino {
        self.handles
            .get(file.get() as usize)
            .and_then(|h| h.as_ref())
            .map(|(ino, _)| *ino)
            .unwrap_or_else(|| panic!("{file:?} is not open in this process"))
    }

    /// Returns the path `op` names: the path a file was opened at, and a rename's new name.
    fn path_of(&self, op: &Op) -> Option<String> {
        match op {
            Op::Open { path, .. }
            | Op::CreateNew { path }
            | Op::Remove { path }
            | Op::RemoveDir { path }
            | Op::OpenRoot { path } => Some(path.clone()),
            Op::SyncDir { dir } | Op::List { dir } | Op::CreateDir { dir } => Some(dir.clone()),
            Op::Rename { to, .. } => Some(to.clone()),
            Op::Beneath { root, op } => self.path_of(op).and_then(|p| self.joined(*root, &p).ok()),
            Op::Read { file, .. }
            | Op::Write { file, .. }
            | Op::Size { file }
            | Op::Allocate { file, .. }
            | Op::Sync { file }
            | Op::Close { file } => self
                .handles
                .get(file.get() as usize)
                .and_then(|h| h.as_ref())
                .map(|(_, path)| path.clone()),
            Op::Timer { .. } => None,
            op => self.net.path_of(op),
        }
    }

    fn opened(&mut self, ino: Ino, path: String, len: u64) -> Done {
        self.handles.push(Some((ino, path)));
        Done::Opened {
            file: FileId::from_raw((self.handles.len() - 1) as u32),
            len,
        }
    }

    fn deliver(&mut self, event: Event) {
        if event.op.kind().is_net() {
            return self.deliver_net(event);
        }
        let Event {
            ring,
            ticket: id,
            submitter,
            op,
            upto,
            injected,
            logged,
        } = event;
        let now = self.now;
        trace!(self.trace, "t={now} complete {id}");
        for (log, at) in logged {
            log.complete(at, Instant::from_nanos(now), None);
        }
        let (buf, result) = match injected {
            None => self.perform(op, upto),
            Some(Injected::Tear(mask)) => {
                trace!(self.trace, "  planned tear of units {mask:?}");
                let Op::Write { file, offset, buf } = op else {
                    unreachable!("only a write is planned torn")
                };
                let ino = self.ino(file);
                let (disk, cx) = self.ctx();
                let result = disk.write(ino, offset, &buf, cx).map(|()| Done::Written);
                if result.is_ok() {
                    self.disk.tear(ino, offset, mask);
                }
                (Some(buf), result)
            }
            Some(Injected::Flip(at)) => {
                trace!(self.trace, "  planned flip of byte {at}");
                let Op::Write { file, offset, buf } = op else {
                    unreachable!("only a write is planned flipped")
                };
                let mut landed = buf.to_vec();
                landed[at] ^= 0xff;
                let ino = self.ino(file);
                let (disk, cx) = self.ctx();
                let result = disk.write(ino, offset, &landed, cx).map(|()| Done::Written);
                (Some(buf), result)
            }
            Some(injected) => {
                trace!(self.trace, "  planned {injected:?}");
                let buf = match op {
                    Op::Read { buf, .. } | Op::Write { buf, .. } => Some(buf),
                    _ => None,
                };
                let result = match injected {
                    Injected::Fail(error) => Err(error),
                    Injected::Lose => Ok(Done::Written),
                    Injected::Tear(_) | Injected::Flip(_) => {
                        unreachable!("a tear or a flip runs on the disk")
                    }
                    Injected::Short(_) => unreachable!("only the network shortens an op"),
                };
                (buf, result)
            }
        };
        trace!(self.trace, "  {result:?}");
        self.rings[ring].push_back(Completion {
            ticket: ticket(id),
            buf,
            result,
        });
        self.unpark(submitter);
    }

    /// Run the network op of `event`, due now, completing it unless it waits.
    fn deliver_net(&mut self, event: Event) {
        let now = self.now;
        trace!(
            self.trace,
            "t={now} run {} {:?}",
            event.ticket,
            event.op.kind()
        );
        let mut q = Queues {
            events: &mut self.events,
            held: &mut self.held,
            trace: &mut self.trace,
            now,
        };
        let ran = match event.op {
            Op::Cancel { target } => {
                if let Some(taken) = self.net.withdraw(target, &mut q) {
                    self.finish(taken, Err(IoError::Canceled));
                }
                Ran::Done(event, Ok(Done::Settled))
            }
            _ => self.net.run(event, &mut q),
        };
        if let Ran::Done(event, result) = ran {
            self.finish(event, result);
        }
    }

    /// Complete the network op of `event` with `result`, logging the bytes a `Send` or `Recv`
    /// moved.
    fn finish(&mut self, event: Event, result: Result<Done, IoError>) {
        let (buf, moved) = crate::net::returned(event.op, &result);
        let now = self.now;
        trace!(self.trace, "t={now} complete {} {result:?}", event.ticket);
        for (log, at) in event.logged {
            log.complete(at, Instant::from_nanos(now), moved.as_deref());
        }
        self.rings[event.ring].push_back(Completion {
            ticket: ticket(event.ticket),
            buf,
            result,
        });
        self.unpark(event.submitter);
    }

    /// Run `op` on the disk. Returns its buffer and result.
    fn perform(&mut self, op: Op, upto: u64) -> (Option<AlignedBuf>, Result<Done, IoError>) {
        match op {
            Op::Open {
                path,
                how: OpenFor::Foreign,
            } if self.disk.is_dir(&path) => (None, Err(IoError::Irregular)),
            Op::Open { path, how } => {
                let r = self.disk.open(&path, how == OpenFor::Creating);
                let r = r.map(|(ino, len)| self.opened(ino, path, len));
                if let (OpenFor::Reading | OpenFor::Foreign, Ok(Done::Opened { file, .. })) =
                    (how, &r)
                {
                    self.reading.insert(*file);
                }
                (None, r)
            }
            Op::CreateNew { path } => {
                let r = self.disk.create_new(&path);
                (None, r.map(|(ino, len)| self.opened(ino, path, len)))
            }
            Op::Read {
                file,
                offset,
                mut buf,
            } => {
                let ino = self.ino(file);
                let (disk, cx) = self.ctx();
                let r = disk.read(ino, offset, &mut buf, cx).map(Done::Read);
                (Some(buf), r)
            }
            Op::Write { file, buf, .. } if self.reading.contains(&file) => {
                (Some(buf), Err(IoError::Failed))
            }
            Op::Allocate { file, len }
                if self.reading.contains(&file) && len > self.disk.size(self.ino(file)) =>
            {
                (None, Err(IoError::Failed))
            }
            Op::Write { file, offset, buf } => {
                let ino = self.ino(file);
                let (disk, cx) = self.ctx();
                let r = disk.write(ino, offset, &buf, cx).map(|()| Done::Written);
                (Some(buf), r)
            }
            Op::Size { file } => (None, Ok(Done::Size(self.disk.size(self.ino(file))))),
            Op::Allocate { file, len } => {
                let ino = self.ino(file);
                let (disk, cx) = self.ctx();
                (None, disk.allocate(ino, len, cx).map(|()| Done::Allocated))
            }
            Op::Sync { file } => {
                let ino = self.ino(file);
                let (disk, cx) = self.ctx();
                (None, disk.sync(ino, upto, cx).map(|()| Done::Synced))
            }
            Op::SyncDir { dir } => {
                let (disk, cx) = self.ctx();
                (None, disk.sync_dir(&dir, upto, cx).map(|()| Done::Synced))
            }
            Op::List { dir } => (
                None,
                self.disk.list(&dir, &mut self.faults).map(Done::Listed),
            ),
            Op::Remove { path } => (
                None,
                self.disk.remove(&path).map(|ino| {
                    self.release(ino);
                    Done::Removed
                }),
            ),
            Op::RemoveDir { path } => (None, self.disk.remove_dir(&path).map(|()| Done::Removed)),
            Op::Rename { from, to, replace } => (
                None,
                self.disk
                    .rename(&from, &to, replace)
                    .map(|()| Done::Renamed),
            ),
            Op::CreateDir { dir } => (
                None,
                self.disk
                    .create_dir(&dir)
                    .map(|made| if made { Done::Created } else { Done::Present }),
            ),
            Op::Close { file } => {
                if self.roots.remove(&file).is_none() {
                    self.close(file);
                }
                (None, Ok(Done::Closed))
            }
            Op::Timer { .. } => (None, Ok(Done::Fired)),
            Op::OpenRoot { path } => (None, self.open_root(path)),
            Op::Beneath { root, op } => match self.beneath(root, *op) {
                Ok(op) => {
                    let (buf, result) = self.perform(op, upto);
                    let base = self.roots.get(&root.0).cloned().unwrap_or_default();
                    (buf, result.map(|done| from_root(&base, done)))
                }
                Err(e) => (None, Err(e)),
            },
            op => unreachable!("{:?} is refused at submission", op.kind()),
        }
    }

    /// Open the directory `path` names as a root, each `.` component and empty one after the
    /// first left out as a host's file system resolves them.
    fn open_root(&mut self, path: String) -> Result<Done, IoError> {
        let (lead, rest) = path.split_at(usize::from(path.starts_with('/')));
        let parts: Vec<&str> = rest
            .split('/')
            .filter(|c| !matches!(*c, "" | "."))
            .collect();
        let path = format!("{lead}{}", parts.join("/"));
        if !self.disk.is_dir(&path) {
            return Err(IoError::NotFound);
        }
        self.handles.push(None);
        let file = FileId::from_raw((self.handles.len() - 1) as u32);
        self.roots.insert(file, path);
        Ok(Done::Root(RootId(file)))
    }

    /// Returns `rel` resolved from root `root`. Fail with `Outside` when it is absolute or names
    /// an empty component, `.` or `..`, or passes a symbolic link.
    fn joined(&self, root: RootId, rel: &str) -> Result<String, IoError> {
        let base = (self.roots.get(&root.0).cloned())
            .unwrap_or_else(|| panic!("{root:?} is not open in this process"));
        if rel.is_empty() {
            return Ok(base);
        }
        if rel
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
        {
            return Err(IoError::Outside);
        }
        let path = match base.as_str() {
            "" => rel.to_owned(),
            _ => format!("{base}/{rel}"),
        };
        let links = || Path::new(&path).ancestors().map(Path::to_string_lossy);
        match links().any(|p| self.links.contains(&*p)) {
            true => Err(IoError::Outside),
            false => Ok(path),
        }
    }

    /// Returns the path op `op` with its paths resolved from `root`.
    ///
    /// Panics:
    /// - `op` is not a path op.
    fn beneath(&self, root: RootId, op: Op) -> Result<Op, IoError> {
        let at = |p: &str| self.joined(root, p);
        Ok(match op {
            Op::Open { path, how } => Op::Open {
                path: at(&path)?,
                how,
            },
            Op::CreateNew { path } => Op::CreateNew { path: at(&path)? },
            Op::SyncDir { dir } => Op::SyncDir { dir: at(&dir)? },
            Op::List { dir } => Op::List { dir: at(&dir)? },
            Op::Remove { path } => Op::Remove { path: at(&path)? },
            Op::RemoveDir { path } => Op::RemoveDir { path: at(&path)? },
            Op::Rename { from, to, replace } => Op::Rename {
                from: at(&from)?,
                to: at(&to)?,
                replace,
            },
            Op::CreateDir { dir } => Op::CreateDir { dir: at(&dir)? },
            other => panic!("a `Beneath` op runs a path op, not {:?}", other.kind()),
        })
    }

    fn close(&mut self, file: FileId) {
        let ino = self.ino(file);
        let busy = self.events.values().chain(&self.held).any(|e| match &e.op {
            Op::Read { file: f, .. }
            | Op::Write { file: f, .. }
            | Op::Size { file: f }
            | Op::Allocate { file: f, .. }
            | Op::Sync { file: f }
            | Op::Close { file: f } => *f == file,
            _ => false,
        });
        assert!(!busy, "{file:?} is closed with an op on it in flight");
        self.handles[file.get() as usize] = None;
        self.release(ino);
    }

    fn release(&mut self, ino: Ino) {
        if !self.handles.iter().flatten().any(|(i, _)| *i == ino) {
            self.disk.release(ino);
        }
    }

    fn unpark(&mut self, t: usize) {
        let thread = &mut self.threads[t];
        match thread.status {
            Status::Parked => thread.status = Status::Runnable,
            Status::Done => {}
            _ => thread.token = true,
        }
    }

    fn crash(&mut self) {
        let now = self.now;
        let what = match self.crash {
            Crash::Power => "crash",
            Crash::Process => "end of the process alone",
        };
        trace!(self.trace, "t={now} {what}");
        let events = std::mem::take(&mut self.events);
        let held = std::mem::take(&mut self.held);
        let in_flight = events
            .into_values()
            .chain(held)
            .filter(|e| e.injected.is_none())
            .filter_map(|e| match e.op {
                Op::Write { file, offset, buf } => Some(InFlight {
                    ino: self.ino(file),
                    offset,
                    data: buf.to_vec(),
                }),
                _ => None,
            })
            .collect();
        let crash = self.crash;
        let (disk, cx) = self.ctx();
        match crash {
            Crash::Power => disk.crash(in_flight, cx),
            Crash::Process => disk.end_process(in_flight, cx),
        }
        self.rings.clear();
        self.phase = Phase::Crashed;
    }
}

/// The runtime handle the engine runs on inside a [`Sim`].
#[derive(Clone)]
pub struct SimRuntime {
    shared: Arc<Shared>,
    process: u64,
}

impl std::fmt::Debug for SimRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimRuntime")
            .field("process", &self.process)
            .finish_non_exhaustive()
    }
}

impl SimRuntime {
    /// Returns the state lock if the process is running and the caller may act on it.
    fn enter(&self) -> Option<Guard<'_>> {
        if thread::panicking() {
            return None;
        }
        let mut st = lock(&self.shared.state);
        if !matches!(st.phase, Phase::Running) || st.process != self.process {
            return None;
        }
        if crashed_at_panic(&self.shared, &mut st) {
            drop(st);
            panic::resume_unwind(Box::new(Halt));
        }
        let me = st.current;
        st.threads[me].waiting = false;
        Some(st)
    }

    /// Install the calling thread's switch points in page memory if the configuration switches
    /// there.
    fn switch_points(&self) -> Option<pages::SwitchPoints> {
        let rate = lock(&self.shared.state).config.switch_rate;
        let rt = self.clone();
        (rate > 0.0).then(|| pages::switch_points(move || rt.switch_point()))
    }

    fn switch_point(&self) {
        let Some(mut st) = self.enter() else { return };
        let rate = st.config.switch_rate;
        if st.switches.chance(rate) {
            drop(self.reschedule(st));
        }
    }

    /// Let the other threads run while the calling thread, which unwinds, waits for a lock one of
    /// them may hold. Return at once when the process has ended: they then unwind on their own.
    fn yield_unwinding(&self) {
        let mut st = lock(&self.shared.state);
        let ended = !matches!(st.phase, Phase::Running) || st.process != self.process;
        if ended || crashed_at_panic(&self.shared, &mut st) {
            return;
        }
        let me = st.current;
        st.threads[me].waiting = true;
        drop(switch(&self.shared, st, me));
    }

    fn reschedule<'a>(&'a self, st: Guard<'a>) -> Guard<'a> {
        let me = st.current;
        match switch(&self.shared, st, me) {
            Ok(st) => st,
            Err(Halt) => panic::resume_unwind(Box::new(Halt)),
        }
    }
}

impl SimRuntime {
    /// Returns what `act` returns, run on the network of this process with the queues an op it
    /// wakes goes back to and the calling thread.
    pub(crate) fn on_net<T>(&self, act: impl FnOnce(&mut Net, &mut Queues<'_>, usize) -> T) -> T {
        let mut st = lock(&self.shared.state);
        let st = &mut *st;
        let mut q = Queues {
            events: &mut st.events,
            held: &mut st.held,
            trace: &mut st.trace,
            now: st.now,
        };
        act(&mut st.net, &mut q, st.current)
    }

    /// Crash this run once the clock has moved `after` past now, in place of any crash scheduled
    /// before.
    pub fn crash_after(&self, after: Duration) {
        let mut st = lock(&self.shared.state);
        let after = u64::try_from(after.as_nanos()).expect("a crash within the clock's range");
        st.crash_at = Some(st.now + after);
    }

    /// Report `host` as the host's size, or its failure, to every later read of it.
    pub fn set_host(&self, host: Result<HostSize, HostUnread>) {
        lock(&self.shared.state).host = host;
    }

    /// Change the faults the device injects from now on, from inside a run.
    ///
    /// Panic if `faults` changes the device's sector or atomic unit.
    pub fn set_faults(&self, faults: Faults) {
        lock(&self.shared.state).set_faults(faults);
    }

    /// Returns whether no thread but the calling one can make progress, now or once an event
    /// other than a daemon's timer is delivered: every other thread is parked, joining, done, or
    /// last yielded waiting for a lock.
    pub fn stalled(&self) -> bool {
        let st = lock(&self.shared.state);
        let me = st.current;
        let runnable = (0..st.threads.len()).any(|i| {
            let t = &st.threads[i];
            i != me && t.status == Status::Runnable && !t.waiting
        });
        !runnable && st.events.values().all(|e| st.is_daemon_timer(e))
    }

    /// Offer the processor to another thread, first moving the clock to the next event other than
    /// a daemon's timer when no other thread can make progress before it.
    pub fn yield_to_event(&self) {
        let Some(mut st) = self.enter() else { return };
        let me = st.current;
        let runnable = (0..st.threads.len()).any(|i| {
            let t = &st.threads[i];
            i != me && t.status == Status::Runnable && !t.waiting
        });
        let pending = st.events.values().any(|e| !st.is_daemon_timer(e));
        if !runnable
            && pending
            && let Some((&(due, _), _)) = st.events.first_key_value()
            && !st.advance(due)
        {
            wake_all(&self.shared, &st);
            drop(st);
            panic::resume_unwind(Box::new(Halt));
        }
        drop(self.reschedule(st));
    }

    /// Returns the number of I/O queues opened since the simulation began.
    pub fn queues(&self) -> usize {
        lock(&self.shared.state).rings.len()
    }

    /// Returns the number of events recorded so far, or 0 when the simulation is not recording.
    pub fn recorded(&self) -> usize {
        lock(&self.shared.state)
            .disk
            .recording()
            .map_or(0, Recording::len)
    }

    /// Copy the host's directory `dir`, with each entry of it and of the directories under it that
    /// `keep` keeps, to the same absolute path of the device, every byte forced, over the one there. What a
    /// symbolic link names is copied to the link's path, which no op beneath a root passes.
    pub fn take_in(&self, dir: &Path, keep: &dyn Fn(&Path) -> bool) {
        let dir = std::path::absolute(dir).expect("a directory has an absolute path");
        (lock(&self.shared.state).disk).place_dir(&dir.to_string_lossy());
        for entry in std::fs::read_dir(&dir).into_iter().flatten() {
            let path = entry.expect("the host lists its directory").path();
            if path.is_symlink() {
                let link = path.to_string_lossy().into_owned();
                lock(&self.shared.state).links.insert(link);
            }
            if !keep(&path) {
                continue;
            }
            if path.is_dir() {
                self.take_in(&path, keep);
            } else {
                let bytes = std::fs::read(&path).expect("the host reads its file");
                let path = path.to_string_lossy().into_owned();
                lock(&self.shared.state).disk.place(path, bytes);
            }
        }
    }

    /// Returns the contents of every file as a reader would see it now.
    pub fn files(&self) -> BTreeMap<String, Vec<u8>> {
        lock(&self.shared.state).disk.files()
    }

    /// Returns the number of files this process has open.
    pub fn files_open(&self) -> usize {
        lock(&self.shared.state).handles.iter().flatten().count()
    }

    /// Act on the ops of the rest of this run as `plan` states, in place of the plan before. The
    /// rules end with the run; the numbered actions last until taken or disarmed.
    pub fn plan(&self, plan: Plan) {
        lock(&self.shared.plan).plan(plan);
    }

    /// Add the rules and numbered actions of `plan` to the plan, its rules after the plan's own.
    pub fn extend(&self, plan: Plan) {
        lock(&self.shared.plan).extend(plan);
    }

    /// Number the ops `ops` matches from now on, continuing the numbers of earlier ops.
    pub fn arm(&self, ops: Match) {
        let recorded = self.recorded();
        lock(&self.shared.plan).arm(ops, recorded);
    }

    /// Stop numbering ops and drop the plan's numbered actions not taken. Returns how many ops
    /// were numbered.
    pub fn disarm(&self) -> u64 {
        lock(&self.shared.plan).disarm()
    }

    /// Returns the ops numbered so far, in this process and earlier ones.
    pub fn numbered(&self) -> Numbered {
        lock(&self.shared.plan).numbered()
    }

    /// Returns a count of the ops `ops` matches submitted from now on.
    pub fn counted(&self, ops: Match) -> Count {
        lock(&self.shared.plan).counted(ops)
    }

    /// Returns a log of the ops `ops` matches submitted from now on.
    pub fn logged(&self, ops: Match) -> OpLog {
        lock(&self.shared.plan).logged(ops)
    }
}

impl Clock for SimRuntime {
    fn now(&self) -> Instant {
        Instant::from_nanos(lock(&self.shared.state).now)
    }

    fn wall(&self) -> SystemTime {
        let state = lock(&self.shared.state);
        state.config.wall_origin + Duration::from_nanos(state.now)
    }
}

impl Entropy for SimRuntime {
    fn next_u64(&self) -> u64 {
        lock(&self.shared.state).entropy.next_u64()
    }
}

impl SimRuntime {
    fn start_thread(&self, name: &str, daemon: bool, body: Box<dyn FnOnce() + Send>) -> ThreadId {
        let Some(mut st) = self.enter() else {
            return ThreadId::from_raw(u64::MAX);
        };
        let id = st.threads.len();
        st.threads.push(SimThread {
            name: name.to_owned(),
            daemon,
            status: Status::Runnable,
            waiting: false,
            token: false,
            turn: Arc::new(Condvar::new()),
        });
        let now = st.now;
        trace!(st.trace, "t={now} spawn {id} {name:?}");
        let shared = self.shared.clone();
        let rt = self.clone();
        let body = move || {
            let _switches = rt.switch_points();
            body();
        };
        panics::install();
        #[expect(
            clippy::disallowed_methods,
            reason = "goes if simulated threads stop running on host threads"
        )]
        let handle = thread::Builder::new()
            .name(format!("sim-{id}-{name}"))
            .spawn(move || thread_main(&shared, id, body))
            .expect("the host refused a thread");
        lock(&self.shared.os).push(handle);
        drop(self.reschedule(st));
        ThreadId::from_raw(id as u64)
    }
}

impl Threads for SimRuntime {
    #[inline]
    fn spawn<F>(&self, name: &str, body: F) -> ThreadId
    where
        F: FnOnce() + Send + 'static,
    {
        self.start_thread(name, false, Box::new(body))
    }

    #[inline]
    fn spawn_daemon<F>(&self, name: &str, body: F) -> ThreadId
    where
        F: FnOnce() + Send + 'static,
    {
        self.start_thread(name, true, Box::new(body))
    }

    fn current(&self) -> ThreadId {
        ThreadId::from_raw(lock(&self.shared.state).current as u64)
    }

    fn park(&self) {
        let Some(mut st) = self.enter() else { return };
        let me = st.current;
        let thread = &mut st.threads[me];
        if thread.token {
            thread.token = false;
        } else {
            thread.status = Status::Parked;
        }
        drop(self.reschedule(st));
    }

    fn unpark(&self, thread: ThreadId) {
        if thread::panicking() {
            let mut st = lock(&self.shared.state);
            if matches!(st.phase, Phase::Running) && st.process == self.process {
                st.unpark(thread.get() as usize);
            }
            return;
        }
        let Some(mut st) = self.enter() else { return };
        st.unpark(thread.get() as usize);
        drop(self.reschedule(st));
    }

    fn yield_now(&self) {
        let Some(st) = self.enter() else { return };
        drop(self.reschedule(st));
    }

    fn lock_wait(&self) -> LockWait {
        LockWait::Yield
    }

    fn yield_waiting(&self) {
        if thread::panicking() {
            return self.yield_unwinding();
        }
        let Some(mut st) = self.enter() else { return };
        let me = st.current;
        st.threads[me].waiting = true;
        drop(self.reschedule(st));
    }

    fn join(&self, thread: ThreadId) {
        let Some(mut st) = self.enter() else { return };
        let me = st.current;
        let target = thread.get() as usize;
        assert!(target != me, "a thread cannot join itself");
        if st.threads[target].status != Status::Done {
            st.threads[me].status = Status::Joining(target);
        }
        drop(self.reschedule(st));
    }
}

fn thread_main<F: FnOnce()>(shared: &Arc<Shared>, id: usize, body: F) {
    {
        let st = lock(&shared.state);
        let turn = Arc::clone(&st.threads[id].turn);
        let st = await_turn(&turn, st, id);
        if !matches!(st.phase, Phase::Running) {
            return;
        }
    }
    let result = {
        let _inside = panics::inside();
        let _ending = panics::end_with(crash_at_panic(shared));
        panic::catch_unwind(AssertUnwindSafe(body))
    };
    let result = result.or_else(|p| {
        if adtb_sys::fatal::ends_only_thread(&*p) {
            Ok(())
        } else {
            Err(p)
        }
    });
    settle(shared, id, result);
}

impl Runtime for SimRuntime {
    type Io = SimIo;

    fn io(&self) -> SimIo {
        let mut st = lock(&self.shared.state);
        st.rings.push(VecDeque::new());
        SimIo {
            rt: self.clone(),
            ring: st.rings.len() - 1,
            unrun: VecDeque::new(),
        }
    }

    fn host(&self) -> Result<HostSize, HostUnread> {
        lock(&self.shared.state).host.clone()
    }
}

/// One I/O queue of a [`SimRuntime`].
#[derive(Debug)]
pub struct SimIo {
    rt: SimRuntime,
    ring: usize,
    /// The failed completions of ops submitted once the process stopped running or on a
    /// panicking thread, none of which ran.
    unrun: VecDeque<Completion>,
}

impl SimIo {
    /// Complete `op` failed without running it. Returns its ticket.
    fn unrun(&mut self, op: Op) -> Ticket {
        let n = {
            let mut st = lock(&self.rt.shared.state);
            st.next_ticket += 1;
            st.next_ticket - 1
        };
        let ticket = ticket(n);
        let buf = match op {
            Op::Read { buf, .. }
            | Op::Write { buf, .. }
            | Op::Recv { buf, .. }
            | Op::Send { buf, .. } => Some(buf),
            _ => None,
        };
        self.unrun.push_back(Completion {
            ticket,
            buf,
            result: Err(IoError::Failed),
        });
        ticket
    }
}

impl Io for SimIo {
    fn submit(&mut self, op: Op) -> Ticket {
        let Some(st) = self.rt.enter() else {
            return self.unrun(op);
        };
        let path = st.path_of(&op);
        let unit = st.config.faults.geometry.atomic_unit();
        let thread = st.threads[st.current].name.clone();
        drop(st);
        let mut decision = lock(&self.rt.shared.plan).decide(&op, path.as_deref(), &thread);
        let (injected, timing) = injection(decision.take_action(), op.kind());
        if let (Some(injected), Op::Write { buf, .. }) = (&injected, &op) {
            injected.fits(buf.len(), unit);
        }
        let Some(mut st) = self.rt.enter() else {
            return self.unrun(op);
        };
        if let Some(busy) = st.net.busy(&op, st.events.values().chain(&st.held)) {
            drop(st);
            panic!("{busy}");
        }
        let ticket = st.next_ticket;
        st.next_ticket += 1;
        let now = st.now;
        let due = match op {
            Op::Timer { at } => now.max(at.as_nanos()),
            _ if st.config.delay_completions => {
                let (lo, hi) = st.config.latency;
                now + st.sched.between(nanos(lo), nanos(hi))
            }
            _ => now,
        };
        let due = match timing {
            Timing::Late(late) => due + nanos(late),
            Timing::Drawn | Timing::Never => due,
        };
        trace!(
            st.trace,
            "t={now} submit {ticket} ring {} due {due} {op:?}", self.ring
        );
        let upto = st.disk.seq();
        let submitter = st.current;
        let recorded = st.disk.recording().map_or(0, Recording::len);
        let at = Instant::from_nanos(now);
        let logged = decision.logged(&op, path, self::ticket(ticket), at, recorded);
        let event = Event {
            ring: self.ring,
            ticket,
            submitter,
            op,
            upto,
            injected,
            logged,
        };
        if timing == Timing::Never {
            trace!(st.trace, "  held");
            st.held.push(event);
        } else {
            st.events.insert((due, ticket), event);
        }
        drop(self.rt.reschedule(st));
        self::ticket(ticket)
    }

    fn poll(&mut self) -> Option<Completion> {
        if let Some(c) = self.unrun.pop_front() {
            return Some(c);
        }
        let st = self.rt.enter()?;
        let mut st = self.rt.reschedule(st);
        st.rings[self.ring].pop_front()
    }

    fn ready(&self) -> bool {
        !self.unrun.is_empty()
            || self
                .rt
                .enter()
                .is_some_and(|st| !st.rings[self.ring].is_empty())
    }
}

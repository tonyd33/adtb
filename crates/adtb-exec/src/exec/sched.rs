use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::task::{Wake, Waker};

use adtb_store::daemon::{self, Daemon, Poke, Role, Running};
use adtb_sys::fatal::contain;
use adtb_sys::lock::{Changes, Lock};
use adtb_sys::{pages, worker};

use super::ledger::{Admission, Caller, Fits, Ledger, Unfit};
use super::links::{Connection, Linked, Links};
use crate::mvcc::WorkRecord;
use crate::ranks;
use crate::runtime::{FatalIo, Instant, Runtime, ThreadId, Ticket};

/// Work a worker runs to completion.
#[cfg_attr(
    not(test),
    expect(
        unreachable_pub,
        reason = "goes if the tests stop importing it from `exec`"
    )
)]
pub type Task = Box<dyn FnOnce() + Send + 'static>;

/// A [`Task`] with what the call it is a part of runs, which the thread that runs it runs too,
/// and nothing of its own.
struct Queued {
    of: WorkRecord,
    task: Task,
}

impl Queued {
    /// Returns `task` as a part of what the calling thread runs.
    fn part(task: Task) -> Queued {
        Queued {
            of: WorkRecord::here(),
            task,
        }
    }

    /// Returns the stop of `call`, a part of no work, whoever stops it.
    fn stopping(call: Box<dyn Resumable>, why: Stopped) -> Queued {
        Queued {
            of: WorkRecord::default(),
            task: Box::new(move || call.stop(why)),
        }
    }

    fn run(self) {
        self.of.run(self.task);
    }
}

/// The priority class of a call, lowest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    AdHoc,
    Background,
    Regular,
}

/// Where an admitted call queues, and when it stops waiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Whose call it is.
    pub caller: Caller,
    pub priority: Priority,
    /// The call's priority within its class, higher first.
    pub rank: u8,
    /// The start of the call's transaction.
    pub start: Instant,
    /// The memory the call's owned arguments and metadata hold.
    pub bytes: usize,
    /// The instant from which the call stops with `DeadlineExceeded` instead of starting or
    /// resuming.
    pub deadline: Option<Instant>,
}

/// How a step of a call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Done,
    /// The call registered its waker with a dependency and runs again once woken.
    Wait,
    /// As `Wait`, and the call is also woken at the instant.
    WaitUntil(Instant),
}

/// Why a call was stopped without running again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stopped {
    Cancelled,
    DeadlineExceeded,
    ShutDown,
    /// The scheduler never admitted it; said by whom [`Scheduler::admit`] hands the call back to.
    Refused(Refusal),
}

/// Why [`Scheduler::admit`] refused a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The admission queue was full, or the caller's share of it. The same call may be admitted
    /// later.
    Overloaded,
    /// The call holds more than `most` bytes, the most any call is admitted with.
    TooLarge {
        most: usize,
    },
    ShutDown,
}

/// A call [`Scheduler::admit`] refused, and why.
pub struct Refused {
    pub reason: Refusal,
    pub call: Box<dyn Resumable>,
}

impl std::fmt::Debug for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Refused")
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

/// A call the scheduler runs in steps on its workers.
pub trait Resumable: Send + 'static {
    /// Run until the call finishes, or until it must wait for a dependency.
    ///
    /// Postconditions: on `Wait`, `waker` is registered with the dependency, and no latch is
    /// held. Every step of one call is passed the same waker.
    fn run(&mut self, waker: &Waker) -> Step;

    /// End a call that will not run again: it was cancelled, its deadline passed or the
    /// scheduler shut down while it was queued, ready or waiting, or while it ran a step that
    /// then returned `Wait`. Withdraw any registration of its waker.
    fn stop(self: Box<Self>, why: Stopped);

    /// End a call whose step raised the fatal I/O failure `failure`: it will not run again.
    /// Withdraw any registration of its waker.
    fn fatal(self: Box<Self>, failure: FatalIo);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct CallId(u64);

/// Highest class first, then highest rank, then the oldest transaction, then the earliest
/// admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Order {
    class: Reverse<Priority>,
    rank: Reverse<u8>,
    start: Instant,
    id: CallId,
}

/// A ready call taken to run, with its waker.
struct Taken {
    id: CallId,
    call: Box<dyn Resumable>,
    waker: Waker,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Queued, and not to start before its first wake.
    Held,
    Queued,
    Ready,
    Running {
        woken: bool,
        stop: Option<Stopped>,
    },
    Waiting,
}

struct Slot {
    entry: Entry,
    state: State,
    /// `None` while the call runs.
    call: Option<Box<dyn Resumable>>,
    waker: Waker,
    /// When a waiting call is woken, whether or not its dependency is ready.
    alarm: Option<Instant>,
}

struct Calls {
    slots: BTreeMap<CallId, Slot>,
    /// Queued and ready calls.
    ready: BTreeSet<Order>,
    /// The deadline of each call with one that is not running.
    deadlines: BTreeSet<(Instant, CallId)>,
    /// The alarm of each waiting call with one.
    alarms: BTreeSet<(Instant, CallId)>,
    /// What the held and queued calls count for.
    queued: Ledger,
    next: CallId,
    /// The earliest timer the deadline thread has in flight.
    armed: Option<Instant>,
    /// Set by shutdown: no call is admitted or runs another step.
    closed: bool,
}

impl Calls {
    fn new(bound: Admission) -> Calls {
        Calls {
            slots: BTreeMap::new(),
            ready: BTreeSet::new(),
            deadlines: BTreeSet::new(),
            alarms: BTreeSet::new(),
            queued: Ledger::new(bound),
            next: CallId::default(),
            armed: None,
            closed: false,
        }
    }

    fn order(&self, id: CallId) -> Order {
        let e = &self.slots[&id].entry;
        Order {
            class: Reverse(e.priority),
            rank: Reverse(e.rank),
            start: e.start,
            id,
        }
    }

    /// Remove call `id`, which is not running. Returns it.
    fn remove(&mut self, id: CallId) -> Box<dyn Resumable> {
        let order = self.order(id);
        let slot = self.slots.remove(&id).expect("the call has a slot");
        self.ready.remove(&order);
        if let Some(d) = slot.entry.deadline {
            self.deadlines.remove(&(d, id));
        }
        if let Some(a) = slot.alarm {
            self.alarms.remove(&(a, id));
        }
        if matches!(slot.state, State::Held | State::Queued) {
            self.queued.leave(slot.entry.caller, slot.entry.bytes);
        }
        slot.call
            .expect("a call that is not running is held by its slot")
    }

    /// Returns the first ready call whose deadline has not passed at `now`, marked running.
    /// Queue on `tasks` the stop of each ready call before it whose deadline has passed.
    fn take(&mut self, now: Instant, tasks: &mut VecDeque<Queued>) -> Option<Taken> {
        let id = loop {
            let Order { id, .. } = self.ready.pop_first()?;
            if self.slots[&id].entry.deadline.is_some_and(|d| d <= now) {
                tasks.push_back(Queued::stopping(self.remove(id), Stopped::DeadlineExceeded));
            } else {
                break id;
            }
        };
        let slot = self.slots.get_mut(&id).expect("a ready call has a slot");
        if slot.state == State::Queued {
            self.queued.leave(slot.entry.caller, slot.entry.bytes);
        }
        if let Some(d) = slot.entry.deadline {
            self.deadlines.remove(&(d, id));
        }
        slot.state = State::Running {
            woken: false,
            stop: None,
        };
        let call = slot.call.take().expect("a ready call is held by its slot");
        Some(Taken {
            id,
            call,
            waker: slot.waker.clone(),
        })
    }

    /// Record `id`'s deadline. Returns whether it is earlier than every armed timer.
    fn watch_deadline(&mut self, id: CallId) -> bool {
        let Some(d) = self.slots[&id].entry.deadline else {
            return false;
        };
        self.deadlines.insert((d, id));
        self.armed.is_none_or(|a| d < a)
    }

    /// Make waiting call `id` ready, withdrawing its alarm.
    fn ready(&mut self, id: CallId) {
        let slot = self.slots.get_mut(&id).expect("a waiting call has a slot");
        slot.state = State::Ready;
        if let Some(a) = slot.alarm.take() {
            self.alarms.remove(&(a, id));
        }
        let order = self.order(id);
        self.ready.insert(order);
    }

    /// Returns the earliest deadline or alarm.
    fn next_timer(&self) -> Option<Instant> {
        let d = self.deadlines.first().map(|(d, _)| *d);
        let a = self.alarms.first().map(|(a, _)| *a);
        d.into_iter().chain(a).min()
    }
}

pub(super) struct Inner {
    queue: Lock<VecDeque<Queued>>,
    calls: Lock<Calls>,
    /// Workers parked, or about to park, on an empty queue.
    idle: Lock<Vec<ThreadId>>,
    /// The threads parked until each job of a run has ended.
    ending: Arc<Changes>,
    stop: AtomicBool,
    /// Set to have the deadline thread wake every call.
    failed: AtomicBool,
    ran: AtomicUsize,
    deadlines: Lock<Option<Poke>>,
}

/// Worker threads that take tasks from one queue, morsels of every running query, and steps of
/// admitted calls.
pub struct Scheduler<R: Runtime> {
    rt: R,
    inner: Arc<Inner>,
    workers: Lock<Vec<ThreadId>>,
    deadlines: Arc<Daemon<R>>,
    links: Arc<Links<R>>,
    /// The worker and deadline threads it started.
    threads: Vec<ThreadId>,
    /// The scheduler that takes the connections attached after this one shuts down.
    successor: OnceLock<Arc<Scheduler<R>>>,
}

adtb_sys::debug_name!([R: Runtime] Scheduler<R>);

/// An admitted call.
pub struct Admitted<R: Runtime> {
    rt: R,
    inner: Weak<Inner>,
    id: CallId,
}

impl<R: Runtime> Clone for Admitted<R> {
    fn clone(&self) -> Self {
        Admitted {
            rt: self.rt.clone(),
            inner: self.inner.clone(),
            id: self.id,
        }
    }
}

impl<R: Runtime> std::fmt::Debug for Admitted<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Admitted")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl<R: Runtime> Admitted<R> {
    /// Returns the waker the call's steps are passed.
    pub fn waker(&self) -> Waker {
        Waker::from(Arc::new(Wakeup {
            rt: self.rt.clone(),
            inner: self.inner.clone(),
            id: self.id,
        }))
    }

    /// Stop the call with `Cancelled`: at once if it is queued or waiting, else when its
    /// running step returns `Wait` or `WaitUntil`. Does nothing once the call has finished or
    /// stopped.
    pub fn cancel(&self) {
        if let Some(inner) = self.inner.upgrade() {
            inner.stop_call(&self.rt, self.id, Stopped::Cancelled);
        }
    }
}

struct Wakeup<R: Runtime> {
    rt: R,
    inner: Weak<Inner>,
    id: CallId,
}

impl<R: Runtime> Wake for Wakeup<R> {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let _inside = adtb_sys::panics::inside();
        if let Some(inner) = self.inner.upgrade() {
            inner.wake(&self.rt, self.id);
        }
    }
}

/// The wake of every call of a scheduler, which takes no lock.
struct WakeAll<R: Runtime> {
    rt: R,
    inner: Weak<Inner>,
    deadlines: Poke,
}

impl<R: Runtime> Wake for WakeAll<R> {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(inner) = self.inner.upgrade() {
            inner.failed.store(true, Ordering::Release);
            self.deadlines.poke(&self.rt);
        }
    }
}

impl<R: Runtime> Scheduler<R> {
    /// Start `workers` worker threads through the runtime, admitting calls within the default
    /// bounds.
    pub fn start(rt: R, workers: usize) -> Arc<Scheduler<R>> {
        Scheduler::start_with(rt, workers, Admission::default())
    }

    /// Start `workers` worker threads and a deadline thread through the runtime, with
    /// admission bounded by `admission`.
    pub fn start_with(rt: R, workers: usize, admission: Admission) -> Arc<Scheduler<R>> {
        let inner = Arc::new(Inner {
            queue: Lock::ranked(ranks::TASK_QUEUE, VecDeque::new()),
            calls: Lock::ranked(ranks::CALLS, Calls::new(admission)),
            idle: Lock::ranked(ranks::IDLE, Vec::new()),
            ending: Arc::default(),
            stop: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            ran: AtomicUsize::new(0),
            deadlines: Lock::new(None),
        });
        let links = Arc::new(Links::new(&rt, workers));
        let ids: Vec<ThreadId> = (0..workers)
            .map(|i| {
                let (rt2, inner, links) = (rt.clone(), inner.clone(), links.clone());
                daemon::spawn_worker(&rt, i, move || {
                    let (rt3, inner3, links3) = (rt2.clone(), inner.clone(), links.clone());
                    let on: Box<dyn Fn()> = Box::new(move || {
                        if links3.pending(i) && links3.reap(&rt3, i) {
                            inner3.unpark_idle(&rt3);
                        }
                    });
                    worker::begin(on);
                    work(&rt2, &inner, &links, i);
                })
            })
            .collect();
        let deadlines = Daemon::new(rt.clone(), Role::Deadlines);
        let (rt2, inner2) = (rt.clone(), inner.clone());
        deadlines.start(move |run| keep_deadlines(run, &rt2, &inner2));
        let poke = deadlines.poker();
        let threads = ids.iter().copied().chain(poke.as_ref().map(Poke::thread));
        let threads = threads.collect();
        *inner.deadlines.lock(&rt) = poke;
        Arc::new(Scheduler {
            rt,
            inner,
            workers: Lock::new(ids),
            deadlines,
            links,
            threads,
            successor: OnceLock::new(),
        })
    }

    /// Returns a waker that wakes every call admitted before its wake, whatever each waits for, and
    /// takes no lock. It wakes none once the scheduler has shut down.
    pub fn wakes_all(&self) -> Waker {
        let deadlines = self.deadlines.poker();
        Waker::from(Arc::new(WakeAll {
            rt: self.rt.clone(),
            inner: Arc::downgrade(&self.inner),
            deadlines: deadlines.expect("the deadline thread runs until the shutdown"),
        }))
    }

    /// Name `next` the scheduler that takes the connections attached after this one shuts down.
    ///
    /// Preconditions: it is called before this scheduler shuts down, and at most once.
    pub fn hand_over(&self, next: Arc<Scheduler<R>>) {
        (self.successor.set(next)).expect("a scheduler hands over to one successor");
    }

    /// Returns the last of this scheduler and the successors each hands over to in turn.
    pub fn current(self: &Arc<Self>) -> Arc<Scheduler<R>> {
        let mut at = self.clone();
        while let Some(next) = at.successor.get().cloned() {
            at = next;
        }
        at
    }

    /// Run `conn` in steps on the workers, its first step soon. Returns its wake, or `conn` back
    /// once the scheduler has shut down.
    pub fn attach(
        &self,
        conn: Box<dyn Connection<R>>,
    ) -> Result<Linked<R>, Box<dyn Connection<R>>> {
        let id = self.links.attach(&self.rt, conn)?;
        self.inner.unpark_idle(&self.rt);
        Ok(Linked {
            rt: self.rt.clone(),
            links: Arc::downgrade(&self.links),
            inner: Arc::downgrade(&self.inner),
            id,
        })
    }

    /// Returns whether `thread` is one of the scheduler's own threads.
    pub fn runs_on(&self, thread: ThreadId) -> bool {
        self.threads.contains(&thread)
    }

    /// Returns the runtime its workers run on.
    pub fn runtime(&self) -> &R {
        &self.rt
    }

    pub fn submit(&self, task: Task) {
        self.inner.submit(&self.rt, task);
    }

    /// Queue `call` to run once it is first in the ready order and a worker is free.
    ///
    /// Refuse `call`, queueing nothing: with `ShutDown` once the scheduler
    /// has shut down, with `TooLarge` when it holds more than half the admission byte bound, and
    /// with `Overloaded` when, with it counted, the calls of its caller admitted and not yet
    /// started would hold more of the admission bounds than those of every caller leave free, in
    /// calls or in bytes.
    pub fn admit(&self, entry: Entry, call: Box<dyn Resumable>) -> Result<Admitted<R>, Refused> {
        self.admit_as(State::Queued, Fits::Share, entry, call)
    }

    /// Queue `call` as [`Scheduler::admit`] does, not to start before the first wake of
    /// [`Admitted::waker`]. It counts against the admission bounds until it starts, and stops as
    /// a queued call does.
    pub fn admit_held(
        &self,
        entry: Entry,
        call: Box<dyn Resumable>,
    ) -> Result<Admitted<R>, Refused> {
        self.admit_as(State::Held, Fits::Share, entry, call)
    }

    /// Queue `call` as [`Scheduler::admit`] does, past the admission bounds, against which it
    /// counts until it starts. Refuse it only with `ShutDown`.
    ///
    /// Preconditions: the caller bounds how many calls it admits so.
    pub fn admit_past(
        &self,
        entry: Entry,
        call: Box<dyn Resumable>,
    ) -> Result<Admitted<R>, Refused> {
        self.admit_as(State::Queued, Fits::Anything, entry, call)
    }

    fn admit_as(
        &self,
        state: State,
        fits: Fits,
        entry: Entry,
        call: Box<dyn Resumable>,
    ) -> Result<Admitted<R>, Refused> {
        let (id, early) = {
            let mut c = self.inner.calls.lock(&self.rt);
            if c.closed {
                let reason = Refusal::ShutDown;
                return Err(Refused { reason, call });
            }
            if let Err(unfit) = c.queued.check(entry.caller, entry.bytes, fits) {
                let reason = match unfit {
                    Unfit::Full => Refusal::Overloaded,
                    Unfit::TooLarge { most } => Refusal::TooLarge { most },
                };
                return Err(Refused { reason, call });
            }
            let id = self.queue(&mut c, state, entry, call);
            (id, c.watch_deadline(id))
        };
        self.inner.unpark_idle(&self.rt);
        if early {
            self.inner.unpark_deadlines(&self.rt);
        }
        Ok(Admitted {
            rt: self.rt.clone(),
            inner: Arc::downgrade(&self.inner),
            id,
        })
    }

    /// Queue `call` in `c` at `entry`, as `state` says. Returns its id.
    fn queue(&self, c: &mut Calls, state: State, entry: Entry, call: Box<dyn Resumable>) -> CallId {
        let id = c.next;
        c.next = CallId(id.0 + 1);
        let waker = Waker::from(Arc::new(Wakeup {
            rt: self.rt.clone(),
            inner: Arc::downgrade(&self.inner),
            id,
        }));
        let slot = Slot {
            entry,
            state,
            call: Some(call),
            waker,
            alarm: None,
        };
        c.slots.insert(id, slot);
        c.queued.enter(entry.caller, entry.bytes);
        if state == State::Queued {
            let order = c.order(id);
            c.ready.insert(order);
        }
        id
    }

    /// Queue `call`, stopped before it could end, to end in steps, past the admission bounds,
    /// against which it counts for the engine. Stop it with `ShutDown` once the scheduler has shut
    /// down.
    pub fn resume(&self, call: Box<dyn Resumable>) {
        let entry = Entry {
            caller: Caller::Engine,
            priority: Priority::Regular,
            rank: u8::MAX,
            start: self.rt.now(),
            bytes: 0,
            deadline: None,
        };
        {
            let mut c = self.inner.calls.lock(&self.rt);
            if c.closed {
                drop(c);
                return call.stop(Stopped::ShutDown);
            }
            self.queue(&mut c, State::Queued, entry, call);
        }
        self.inner.unpark_idle(&self.rt);
    }

    /// Run one queued task on the calling thread. Returns false when the queue was empty.
    pub fn help(&self) -> bool {
        let task = self.inner.queue.lock(&self.rt).pop_front();
        task.map(Queued::run).is_some()
    }

    /// Returns what the end of a run's jobs is announced to.
    pub(super) fn ending(&self) -> &Arc<Changes> {
        &self.inner.ending
    }

    /// Returns how many tasks the workers have run, not counting those run by `help`.
    #[cfg(any(test, feature = "testing"))]
    pub fn ran(&self) -> usize {
        self.inner.ran.load(Ordering::Acquire)
    }

    /// Refuse every later connection and wake every attached one, whose later steps see the
    /// scheduler closing.
    pub fn refuse_connections(&self) {
        self.links.close(&self.rt);
        self.inner.unpark_idle(&self.rt);
    }

    /// Refuse and wake connections as [`Scheduler::refuse_connections`] does. Then, unless called
    /// on one of its workers, wait until each has ended.
    pub fn end_connections(&self) {
        self.refuse_connections();
        if !self.runs_on(self.rt.current()) {
            self.links.wait_ended(&self.rt);
        }
    }

    /// Stop every queued, ready and waiting call with `ShutDown`, and every running call once
    /// its step returns `Wait` or `WaitUntil`; refuse every later call and connection, and wake
    /// every attached connection, whose later steps see the scheduler closing. Then stop the
    /// workers once no task is left and every attached connection has ended, wait for every one
    /// but the calling thread to return, and run any task still queued on the calling thread.
    pub fn shutdown(&self) {
        self.end_connections();
        {
            let mut q = self.inner.queue.lock(&self.rt);
            let mut c = self.inner.calls.lock(&self.rt);
            c.closed = true;
            let idle: Vec<CallId> = c
                .slots
                .iter()
                .filter(|(_, s)| !matches!(s.state, State::Running { .. }))
                .map(|(id, _)| *id)
                .collect();
            for id in idle {
                q.push_back(Queued::stopping(c.remove(id), Stopped::ShutDown));
            }
        }
        self.inner.stop.store(true, Ordering::Release);
        let workers = std::mem::take(&mut *self.workers.lock(&self.rt));
        for &w in &workers {
            self.rt.unpark(w);
        }
        self.deadlines.stop();
        let me = self.rt.current();
        for w in workers {
            if w != me {
                self.rt.join(w);
            }
        }
        while self.help() {}
    }
}

impl<R: Runtime> Drop for Scheduler<R> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Inner {
    fn submit<R: Runtime>(&self, rt: &R, task: Task) {
        self.queue.lock(rt).push_back(Queued::part(task));
        self.unpark_idle(rt);
    }

    /// Have each idle worker look for work.
    pub(super) fn unpark_idle<R: Runtime>(&self, rt: &R) {
        let idle = std::mem::take(&mut *self.idle.lock(rt));
        for t in idle {
            rt.unpark(t);
        }
    }

    fn unpark_deadlines<R: Runtime>(&self, rt: &R) {
        let poke = self.deadlines.lock(rt).clone();
        if let Some(p) = poke {
            p.poke(rt);
        }
    }

    fn wake<R: Runtime>(&self, rt: &R, id: CallId) {
        {
            let mut c = self.calls.lock(rt);
            let Some(slot) = c.slots.get_mut(&id) else {
                return;
            };
            match &mut slot.state {
                State::Waiting => c.ready(id),
                State::Held => {
                    slot.state = State::Queued;
                    let order = c.order(id);
                    c.ready.insert(order);
                }
                State::Running { woken, .. } => {
                    *woken = true;
                    return;
                }
                State::Queued | State::Ready => return,
            }
        }
        self.unpark_idle(rt);
    }

    fn stop_call<R: Runtime>(&self, rt: &R, id: CallId, why: Stopped) {
        {
            let mut q = self.queue.lock(rt);
            let mut c = self.calls.lock(rt);
            let Some(slot) = c.slots.get_mut(&id) else {
                return;
            };
            if let State::Running { stop, .. } = &mut slot.state {
                stop.get_or_insert(why);
                return;
            }
            q.push_back(Queued::stopping(c.remove(id), why));
        }
        self.unpark_idle(rt);
    }

    /// Run one step of call `id`, then queue it again, leave it waiting, stop it or drop it. Panic,
    /// in debug builds, if the step waits holding a page latch.
    fn step<R: Runtime>(&self, rt: &R, id: CallId, mut call: Box<dyn Resumable>, waker: &Waker) {
        let step = match contain(AssertUnwindSafe(|| call.run(waker))) {
            Ok(step) => step,
            Err(failure) => {
                self.calls.lock(rt).slots.remove(&id);
                call.fatal(failure);
                return;
            }
        };
        assert!(
            step == Step::Done || pages::latched_by_this_thread() == 0,
            "a call's step returned {step:?} holding a page latch"
        );
        let mut c = self.calls.lock(rt);
        let closed = c.closed;
        let slot = c.slots.get_mut(&id).expect("a running call keeps its slot");
        let State::Running { woken, stop } = slot.state else {
            unreachable!("only the worker running a call changes it from running");
        };
        if step == Step::Done {
            c.slots.remove(&id);
            return;
        }
        let passed = slot.entry.deadline.is_some_and(|d| d <= rt.now());
        let why = stop
            .or(passed.then_some(Stopped::DeadlineExceeded))
            .or(closed.then_some(Stopped::ShutDown));
        if let Some(why) = why {
            c.slots.remove(&id);
            drop(c);
            call.stop(why);
            return;
        }
        slot.call = Some(call);
        slot.state = State::Waiting;
        let alarm = match step {
            Step::WaitUntil(at) if !woken => Some(at),
            _ => None,
        };
        slot.alarm = alarm;
        let mut early = false;
        if woken {
            c.ready(id);
        } else if let Some(at) = alarm {
            c.alarms.insert((at, id));
            early = c.armed.is_none_or(|a| at < a);
        }
        early |= c.watch_deadline(id);
        drop(c);
        if early {
            self.unpark_deadlines(rt);
        }
    }
}

enum Next {
    Task(Queued),
    Call(CallId, Box<dyn Resumable>, Waker),
    Park,
}

/// Run worker `i`: before it takes work and before it parks, hand each completion on its queue
/// to the connection that submitted it; then run a ready connection's step, a task or a call's
/// step, in that order.
fn work<R: Runtime>(rt: &R, inner: &Inner, links: &Links<R>, i: usize) {
    loop {
        if links.reap(rt, i) {
            inner.unpark_idle(rt);
        }
        if let Some(taken) = links.take(rt) {
            if links.step(rt, i, taken) {
                inner.unpark_idle(rt);
            }
            continue;
        }
        let (next, stopped) = {
            let mut q = inner.queue.lock(rt);
            match q.pop_front() {
                Some(t) => (Next::Task(t), false),
                None => {
                    let mut c = inner.calls.lock(rt);
                    let taken = c.take(rt.now(), &mut q);
                    let stopped = !q.is_empty();
                    let next = match taken {
                        Some(Taken { id, call, waker }) => Next::Call(id, call, waker),
                        None if stopped => continue,
                        None => {
                            // Registered idle under the calls lock and before the last look at
                            // the connections, so a wake after either finds this worker.
                            inner.idle.lock(rt).push(rt.current());
                            if links.has_ready(rt) {
                                continue;
                            }
                            if inner.stop.load(Ordering::Acquire) && !links.attached(rt) {
                                return;
                            }
                            Next::Park
                        }
                    };
                    drop(c);
                    (next, stopped)
                }
            }
        };
        if stopped {
            inner.unpark_idle(rt);
        }
        match next {
            Next::Task(t) => {
                t.run();
                inner.ran.fetch_add(1, Ordering::AcqRel);
            }
            Next::Call(id, call, waker) => inner.step(rt, id, call, &waker),
            Next::Park => rt.park(),
        }
    }
}

/// Stop queued, ready and waiting calls as their deadlines pass, sleeping on runtime timers
/// between them, and wake every call when asked to.
fn keep_deadlines<R: Runtime>(run: &mut Running<R>, rt: &R, inner: &Inner) {
    let mut timers: BTreeMap<Ticket, Instant> = BTreeMap::new();
    loop {
        while let Some(done) = run.done() {
            timers.remove(&done);
        }
        if inner.stop.load(Ordering::Acquire) {
            return;
        }
        if inner.failed.swap(false, Ordering::AcqRel) {
            let all: Vec<CallId> = inner.calls.lock(rt).slots.keys().copied().collect();
            all.into_iter().for_each(|id| inner.wake(rt, id));
        }
        let (stopped, woken) = {
            let mut q = inner.queue.lock(rt);
            let mut c = inner.calls.lock(rt);
            let now = rt.now();
            let (mut stopped, mut woken) = (false, false);
            while let Some(&(d, id)) = c.deadlines.first()
                && d <= now
            {
                q.push_back(Queued::stopping(c.remove(id), Stopped::DeadlineExceeded));
                stopped = true;
            }
            while let Some(&(a, id)) = c.alarms.first()
                && a <= now
            {
                c.ready(id);
                woken = true;
            }
            if let Some(at) = c.next_timer()
                && timers.values().all(|&t| at < t)
            {
                timers.insert(run.timer(at), at);
            }
            c.armed = timers.values().min().copied();
            (stopped, woken)
        };
        if stopped || woken {
            inner.unpark_idle(rt);
        }
        run.park();
    }
}

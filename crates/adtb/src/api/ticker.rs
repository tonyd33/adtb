//! A thread running a step at an interval until stopped.

use std::sync::Arc;
use std::time::Duration;

use adtb_sys::fatal::serving;
use adtb_sys::lock::Lock;

use crate::runtime::{Instant, Io, Op, Runtime, ThreadId};

/// A thread that runs a step each interval.
pub(in crate::api) struct Ticker<R: Runtime> {
    rt: R,
    control: Lock<Control>,
}

#[derive(Default)]
struct Control {
    stopped: bool,
    /// While set it runs no step.
    paused: bool,
    /// Set while it runs a step.
    stepping: bool,
    /// Its thread, once started.
    thread: Option<ThreadId>,
}

/// How long a ticker waits before it asks again for an interval when it has none.
const IDLE: Duration = Duration::from_secs(1);

impl<R: Runtime> Ticker<R> {
    /// Start thread `name`, which waits `every()` and then runs `step` with the time since it
    /// last woke or started, until stopped. While `every()` is `None` it runs nothing and asks
    /// again a second later.
    pub(in crate::api) fn start(
        rt: R,
        name: &'static str,
        every: impl Fn() -> Option<Duration> + Send + 'static,
        mut step: impl FnMut(Duration) + Send + 'static,
    ) -> Arc<Ticker<R>> {
        let me = Arc::new(Ticker {
            rt: rt.clone(),
            control: Lock::default(),
        });
        let run = me.clone();
        let t = rt.spawn_daemon(
            name,
            serving(move || {
                let mut last = run.rt.now();
                let mut io = run.rt.io();
                while let Some(now) = run.wait(&mut io, every().unwrap_or(IDLE)) {
                    if every().is_some() && run.enter_step() {
                        step(now.saturating_since(last));
                        run.control.lock(&run.rt).stepping = false;
                    }
                    last = now;
                }
            }),
        );
        me.control.lock(&rt).thread = Some(t);
        me
    }

    /// Returns whether a step may run now, marking it running.
    fn enter_step(&self) -> bool {
        let mut c = self.control.lock(&self.rt);
        c.stepping = !c.paused;
        c.stepping
    }

    /// Run no step until [`Ticker::resume`], waiting for the one running to end.
    pub(in crate::api) fn pause(&self) {
        self.control.lock(&self.rt).paused = true;
        while self.control.lock(&self.rt).stepping {
            self.rt.yield_waiting();
        }
    }

    pub(in crate::api) fn resume(&self) {
        self.control.lock(&self.rt).paused = false;
    }

    /// Wait `d` on `io`. Returns the instant it woke, `None` once stopped.
    fn wait(&self, io: &mut R::Io, d: Duration) -> Option<Instant> {
        io.submit(Op::Timer {
            at: self.rt.now() + d,
        });
        while io.poll().is_none() {
            if self.control.lock(&self.rt).stopped {
                return None;
            }
            self.rt.park();
        }
        (!self.control.lock(&self.rt).stopped).then(|| self.rt.now())
    }

    /// Stop the thread and wait for it to return, unless it is the calling thread.
    pub(in crate::api) fn stop(&self) {
        let thread = {
            let mut c = self.control.lock(&self.rt);
            c.stopped = true;
            c.thread.take()
        };
        if let Some(t) = thread {
            self.rt.unpark(t);
            if t != self.rt.current() {
                self.rt.join(t);
            }
        }
    }
}

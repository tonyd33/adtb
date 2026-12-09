//! A thread running a step at an interval until stopped.

use std::sync::Arc;
use std::time::Duration;

use adtb_sys::fatal::serving;
use adtb_sys::lock::Lock;

use crate::runtime::{Instant, Io, Op, Runtime, ThreadId};

/// A thread that runs a step each interval.
pub(in crate::api) struct Ticker<R: Runtime> {
    rt: R,
    /// Whether it is stopped, and its thread once started.
    control: Lock<(bool, Option<ThreadId>)>,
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
            control: Lock::new((false, None)),
        });
        let run = me.clone();
        let t = rt.spawn_daemon(
            name,
            serving(move || {
                let mut last = run.rt.now();
                while let Some(now) = run.wait(every().unwrap_or(IDLE)) {
                    if every().is_some() {
                        step(now.saturating_since(last));
                    }
                    last = now;
                }
            }),
        );
        me.control.lock(&rt).1 = Some(t);
        me
    }

    /// Wait `d`. Returns the instant it woke, `None` once stopped.
    fn wait(&self, d: Duration) -> Option<Instant> {
        let mut io = self.rt.io();
        io.submit(Op::Timer {
            at: self.rt.now() + d,
        });
        while io.poll().is_none() {
            if self.control.lock(&self.rt).0 {
                return None;
            }
            self.rt.park();
        }
        (!self.control.lock(&self.rt).0).then(|| self.rt.now())
    }

    /// Stop the thread and wait for it to return, unless it is the calling thread.
    pub(in crate::api) fn stop(&self) {
        let thread = {
            let mut c = self.control.lock(&self.rt);
            c.0 = true;
            c.1.take()
        };
        if let Some(t) = thread {
            self.rt.unpark(t);
            if t != self.rt.current() {
                self.rt.join(t);
            }
        }
    }
}

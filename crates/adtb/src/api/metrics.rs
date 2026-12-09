//! The engine's counters as the program reads them: a snapshot on demand, and a callback at an
//! interval set at open.

use std::sync::Arc;
use std::time::Duration;

use crate::runtime::Runtime;
use crate::write::{self, Metrics};

use super::Database;
use super::ticker::Ticker;

/// A function the engine calls with a snapshot of its counters every `interval`, on a thread of
/// its own, from open until close.
#[derive(Clone)]
pub struct MetricsCallback {
    interval: Duration,
    f: Arc<dyn Fn(&Metrics) + Send + Sync>,
}

impl MetricsCallback {
    /// Returns a callback calling `f` every `interval`.
    pub fn new(interval: Duration, f: impl Fn(&Metrics) + Send + Sync + 'static) -> Self {
        MetricsCallback {
            interval,
            f: Arc::new(f),
        }
    }
}

impl std::fmt::Debug for MetricsCallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetricsCallback")
            .field("interval", &self.interval)
            .finish_non_exhaustive()
    }
}

impl<R: Runtime> Database<R> {
    /// Returns a snapshot of the engine's counters.
    pub fn metrics(&self) -> Metrics {
        let e = self.engine.enter();
        e.db.metrics(e.schema())
    }
}

/// Start the thread that calls `callback` with the counters of `db` each interval. The counters
/// are read before the call and the call holds no lock of the engine, so a slow callback delays
/// only the next call.
pub(super) fn report<R: Runtime>(
    rt: R,
    db: Arc<write::Database<R>>,
    schema: Arc<adtb_lang::schema::Committed>,
    callback: MetricsCallback,
) -> Arc<Ticker<R>> {
    let interval = callback.interval;
    Ticker::start(
        rt,
        "metrics",
        move || Some(interval),
        move |_| {
            let m = db.metrics(&schema);
            let _outside = adtb_sys::panics::outside();
            (callback.f)(&m);
        },
    )
}

#[cfg(test)]
#[path = "metrics_tests.rs"]
mod tests;

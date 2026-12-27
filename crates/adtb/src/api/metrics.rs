//! The engine's counters as the program reads them: a snapshot on demand, and a callback at an
//! interval set at open.

use std::sync::Arc;
use std::time::Duration;

use adtb_sys::outside::{Embedded, outside};

use crate::runtime::Runtime;
use crate::write::Metrics;

use super::{Database, Engine};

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
        let f = Embedded::new(f);
        MetricsCallback {
            interval,
            f: Arc::new(move |counters| f(counters)),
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

impl<R: Runtime> Engine<R> {
    /// Start the thread that calls the program's metrics callback with the counters each
    /// interval, when open gave one and no stop has come. The counters are read before the call
    /// and the call holds no lock of the engine, so a slow callback delays only the next call.
    ///
    /// Precondition: every handle on the database reaches this engine, so a call the callback
    /// makes finds the threads its close waits for.
    pub(super) fn report(&self) {
        let (Some(callback), Some(reporter)) = (&self.options.on_metrics, self.reporters.first())
        else {
            return;
        };
        let (interval, f) = (callback.interval, callback.f.clone());
        let (db, schema) = (self.db.clone(), self.schema().clone());
        reporter.clone().ticking(
            move || Some(interval),
            move |_| {
                let m = db.metrics(&schema);
                let _reporting = db.reporting();
                let _outside = outside();
                f(&m);
            },
        );
    }
}

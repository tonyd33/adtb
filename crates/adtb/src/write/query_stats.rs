//! The execution statistics of calls, the rows of `sys::query_stats`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use adtb_lang::ids::{CatFieldId, engine_ctor as k, engine_field as f};
use adtb_sys::lock::Lock;

use crate::exec::{Val, saturated};
use crate::runtime::Runtime;

use super::{Database, EngineRow, Error};

/// The key of a row of `sys::query_stats`: the call's row of `catalog::registered`, its
/// fingerprint and its `Current` row of `catalog::plans`.
pub(crate) type QueryKey = (Option<i64>, [u8; 8], Option<i64>);

/// What the calls of one key did.
#[derive(Debug)]
pub(crate) struct QueryTally {
    query: Option<i64>,
    fingerprint: [u8; 8],
    calls: AtomicU64,
    rows: AtomicU64,
    micros: AtomicU64,
    serialization_failures: AtomicU64,
    retries: AtomicU64,
}

impl QueryTally {
    fn new(query: Option<i64>, fingerprint: [u8; 8]) -> QueryTally {
        QueryTally {
            query,
            fingerprint,
            calls: AtomicU64::new(0),
            rows: AtomicU64::new(0),
            micros: AtomicU64::new(0),
            serialization_failures: AtomicU64::new(0),
            retries: AtomicU64::new(0),
        }
    }

    /// Returns the row of `catalog::registered` and the fingerprint the calls it counts have.
    pub(crate) fn key(&self) -> (Option<i64>, [u8; 8]) {
        (self.query, self.fingerprint)
    }

    /// Count `n` rows the call returned.
    pub(crate) fn returned(&self, n: usize) {
        self.rows.fetch_add(n as u64, Ordering::Relaxed);
    }

    /// Count `micros` microseconds an attempt of the call ran.
    pub(crate) fn ran(&self, micros: u64) {
        self.micros.fetch_add(micros, Ordering::Relaxed);
    }

    /// Count a serialization failure of an attempt, and a retry when `retried`.
    pub(crate) fn conflicted(&self, retried: bool) {
        self.serialization_failures.fetch_add(1, Ordering::Relaxed);
        if retried {
            self.retries.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The tallies of the calls since the open, and the `Current` plan of each registered call.
#[derive(Debug, Default)]
pub(super) struct Queries {
    tallies: Lock<BTreeMap<QueryKey, Arc<QueryTally>>>,
    plans: Lock<BTreeMap<i64, i64>>,
}

/// The fields of a row of `sys::query_stats`, in the order [`Database::query_stats`] gives them.
const QUERY_STATS: [CatFieldId; 10] = [
    f::QUERY_STATS_QUERY,
    f::QUERY_STATS_FINGERPRINT,
    f::QUERY_STATS_PLAN,
    f::QUERY_STATS_CALLS,
    f::QUERY_STATS_ROWS,
    f::QUERY_STATS_TOTAL,
    f::QUERY_STATS_MEAN,
    f::QUERY_STATS_STORAGE,
    f::QUERY_STATS_SERIALIZATION_FAILURES,
    f::QUERY_STATS_RETRIES,
];

impl<R: Runtime> Database<R> {
    /// Returns the tally of a call of registered call `query`, `None` for ad hoc text, whose body
    /// has fingerprint `fingerprint`, under the `Current` plan of `query`, counting the call.
    pub(crate) fn query_tally(&self, query: Option<i64>, fingerprint: [u8; 8]) -> Arc<QueryTally> {
        let q = self.stats.queries();
        let plan = query.and_then(|c| q.plans.lock(&self.rt).get(&c).copied());
        let mut tallies = q.tallies.lock(&self.rt);
        let tally = tallies
            .entry((query, fingerprint, plan))
            .or_insert_with(|| Arc::new(QueryTally::new(query, fingerprint)))
            .clone();
        tally.calls.fetch_add(1, Ordering::Relaxed);
        tally
    }

    /// Hold `plans`, the `Current` plan of registered calls by their rows of
    /// `catalog::registered`, as the plans later calls of them count under.
    pub(crate) fn current_plans(&self, plans: BTreeMap<i64, i64>) {
        self.stats.queries().plans.lock(&self.rt).extend(plans);
    }

    /// Returns the rows of `sys::query_stats`.
    pub(super) fn query_stats(&self) -> Result<BTreeSet<Val>, Error> {
        let layout = EngineRow::new(&self.schema, k::QUERY_STATS, QUERY_STATS)?;
        let key = |id: Option<i64>| id.map_or_else(Val::none, |id| Val::some(Val::Int(id)));
        let tallies = self.stats.queries().tallies.lock(&self.rt);
        Ok((tallies.iter())
            .map(|((query, fingerprint, plan), t)| {
                let calls = t.calls.load(Ordering::Relaxed);
                let micros = t.micros.load(Ordering::Relaxed);
                layout.row([
                    key(*query),
                    Val::Bytes(fingerprint.as_slice().into()),
                    key(*plan),
                    Val::Int(saturated(calls)),
                    Val::Int(saturated(t.rows.load(Ordering::Relaxed))),
                    Val::Duration(saturated(micros)),
                    Val::Duration(saturated(micros.checked_div(calls).unwrap_or(0))),
                    Val::text(""),
                    Val::Int(saturated(t.serialization_failures.load(Ordering::Relaxed))),
                    Val::Int(saturated(t.retries.load(Ordering::Relaxed))),
                ])
            })
            .collect())
    }
}

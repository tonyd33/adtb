//! The execution statistics of calls, the rows of `sys::query_stats` and
//! `sys::query_ctor_stats`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use adtb_lang::ids::{CatFieldId, engine_ctor as k, engine_field as f};
use adtb_sys::lock::{Lock, Ranked, RankedGuard};

use crate::exec::{RowsRead, Val, saturated};
use crate::plan::HeapId;
use crate::ranks;
use crate::runtime::Runtime;

use super::held::Order;
use super::query_windows::Open;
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
    /// The rows the calls read of each heap, and the calls that read none of a heap their
    /// programs list.
    heaps: Lock<BTreeMap<HeapId, (u64, u64)>>,
    window: Open,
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
            heaps: Lock::new(BTreeMap::new()),
            window: Open::default(),
        }
    }

    pub(super) fn window(&self) -> &Open {
        &self.window
    }

    /// Returns the row of `catalog::registered` and the fingerprint the calls it counts have.
    pub(crate) fn key(&self) -> (Option<i64>, [u8; 8]) {
        (self.query, self.fingerprint)
    }

    /// Count `n` rows the call returned.
    pub(crate) fn returned(&self, n: usize) {
        self.rows.fetch_add(n as u64, Ordering::Relaxed);
        self.window.returned(n as u64);
    }

    /// Count `micros` microseconds an attempt of the call ran.
    pub(crate) fn ran(&self, rt: &impl Runtime, micros: u64) {
        self.micros.fetch_add(micros, Ordering::Relaxed);
        self.window.ran(rt, micros);
    }

    /// Count a serialization failure of an attempt, and a retry when `retried`.
    pub(crate) fn conflicted(&self, retried: bool) {
        self.serialization_failures.fetch_add(1, Ordering::Relaxed);
        self.window.conflicted();
        if retried {
            self.retries.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The rows one program run of a call reads of each heap its program lists, added to the call's
/// tally once the run is dropped.
pub(super) struct HeapReads<R: Runtime> {
    rt: R,
    tally: Arc<QueryTally>,
    listed: Vec<(HeapId, AtomicU64)>,
}

impl<R: Runtime> HeapReads<R> {
    /// Returns the reads of a run of a program listing `heaps`, added to `tally`.
    pub(super) fn new(
        rt: R,
        tally: Arc<QueryTally>,
        heaps: impl IntoIterator<Item = HeapId>,
    ) -> HeapReads<R> {
        let listed = heaps.into_iter().map(|h| (h, AtomicU64::new(0))).collect();
        HeapReads { rt, tally, listed }
    }
}

impl<R: Runtime> std::fmt::Debug for HeapReads<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeapReads")
            .field("listed", &self.listed)
            .finish_non_exhaustive()
    }
}

impl<R: Runtime> RowsRead for HeapReads<R> {
    fn read(&self, heap: HeapId, rows: usize) {
        if let Some((_, n)) = self.listed.iter().find(|(h, _)| *h == heap) {
            n.fetch_add(rows as u64, Ordering::Relaxed);
        }
    }
}

impl<R: Runtime> Drop for HeapReads<R> {
    fn drop(&mut self) {
        let mut heaps = self.tally.heaps.lock(&self.rt);
        for (h, n) in &self.listed {
            let n = n.load(Ordering::Relaxed);
            let (rows, pruned) = heaps.entry(*h).or_default();
            *rows += n;
            *pruned += u64::from(n == 0);
        }
    }
}

/// The tallies of the calls since the open, and the hold on what registered calls run.
#[derive(Debug)]
pub(super) struct Queries {
    tallies: Lock<BTreeMap<QueryKey, Arc<QueryTally>>>,
    holding: Ranked<Order>,
}

impl Default for Queries {
    fn default() -> Queries {
        Queries {
            tallies: Lock::default(),
            holding: Ranked::new(ranks::CALLS_HELD, Order::default()),
        }
    }
}

impl Queries {
    /// Returns the hold on what every registration's calls run, waiting for it.
    pub(super) fn holding<'q>(&'q self, rt: &impl Runtime) -> RankedGuard<'q, Order> {
        self.holding.lock(rt)
    }

    /// Returns each key's tally.
    pub(super) fn tallies(&self, rt: &impl Runtime) -> Vec<(QueryKey, Arc<QueryTally>)> {
        let tallies = self.tallies.lock(rt);
        tallies.iter().map(|(k, t)| (*k, t.clone())).collect()
    }
}

/// The fields of a row of `sys::query_ctor_stats`, in the order [`Database::query_ctor_stats`]
/// gives them.
const QUERY_CTOR_STATS: [CatFieldId; 7] = [
    f::QUERY_CTOR_STATS_QUERY,
    f::QUERY_CTOR_STATS_FINGERPRINT,
    f::QUERY_CTOR_STATS_PLAN,
    f::QUERY_CTOR_STATS_RELATION,
    f::QUERY_CTOR_STATS_CTOR,
    f::QUERY_CTOR_STATS_ROWS_READ,
    f::QUERY_CTOR_STATS_PRUNED,
];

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
    /// has fingerprint `fingerprint`, under row `plan` of `catalog::plans`, counting the call.
    pub(crate) fn query_tally(
        &self,
        query: Option<i64>,
        fingerprint: [u8; 8],
        plan: Option<i64>,
    ) -> Arc<QueryTally> {
        let q = self.stats.queries();
        let mut tallies = q.tallies.lock(&self.rt);
        let tally = tallies
            .entry((query, fingerprint, plan))
            .or_insert_with(|| Arc::new(QueryTally::new(query, fingerprint)))
            .clone();
        tally.calls.fetch_add(1, Ordering::Relaxed);
        tally.window.called();
        tally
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

    /// Returns the rows of `sys::query_ctor_stats`: of each tally, each constructor relation
    /// whose heap a run of its calls listed.
    pub(super) fn query_ctor_stats(&self) -> Result<BTreeSet<Val>, Error> {
        let layout = EngineRow::new(&self.schema, k::QUERY_CTOR_STATS, QUERY_CTOR_STATS)?;
        let key = |id: Option<i64>| id.map_or_else(Val::none, |id| Val::some(Val::Int(id)));
        let keys = self.heap_keys()?;
        let tallies = self.stats.queries().tallies.lock(&self.rt).clone();
        let mut out = BTreeSet::new();
        for ((query, fingerprint, plan), t) in tallies {
            let heaps = t.heaps.lock(&self.rt).clone();
            for (heap, (rows, pruned)) in heaps {
                let Some((rel, ctor)) = keys.get(&heap) else {
                    continue;
                };
                out.insert(layout.row([
                    key(query),
                    Val::Bytes(fingerprint.as_slice().into()),
                    key(plan),
                    rel.clone(),
                    ctor.clone(),
                    Val::Int(saturated(rows)),
                    Val::Int(saturated(pruned)),
                ]));
            }
        }
        Ok(out)
    }
}

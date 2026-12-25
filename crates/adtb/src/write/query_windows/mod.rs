//! The windows of `sys::query_windows`: what the calls of each key did while one window was open,
//! the sketch of their durations, and the fields a kept row holds a window's row as.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use adtb_lang::ids::{CatFieldId, engine_ctor as k, engine_field as f};
use adtb_sys::lock::Lock;

use crate::catalog::{KeptField, saturated};
use crate::exec::Val;
use crate::runtime::Runtime;

use super::query_stats::QueryKey;
use super::{Database, EngineRow, Error};

/// A bucket of durations: how many it counts and the largest.
#[derive(Clone, Copy, Debug, Default)]
struct Bucket {
    count: u64,
    max: u64,
}

/// The durations of attempts in microseconds: their count and sum, and a histogram that counts
/// each value below 32 in a bucket of its own and each other value `v` in a bucket spanning a
/// sixteenth of the power of two at or below `v`, keeping the largest value of each bucket.
#[derive(Debug, Default)]
pub(super) struct Durations {
    count: u64,
    sum: u64,
    buckets: BTreeMap<u16, Bucket>,
}

/// Returns the bucket of [`Durations`] that counts `micros`.
fn bucket(micros: u64) -> u16 {
    let Some(top) = micros.checked_ilog2().filter(|&e| e >= 5) else {
        return u16::try_from(micros).expect("a value below 32 fits a bucket");
    };
    let sub = (micros >> (top - 4)) & 15;
    u16::try_from(32 + u64::from(top - 5) * 16 + sub).expect("64 powers of two fit a bucket")
}

/// What the calls of one key did while a window was open.
#[derive(Debug)]
pub(super) struct Counts {
    pub(super) calls: u64,
    /// The rows they returned.
    pub(super) rows: u64,
    pub(super) serialization_failures: u64,
    /// Of their attempts.
    pub(super) durations: Durations,
}

/// Add the counts of `b` to `a`.
pub(super) fn merge(a: &mut Counts, b: Counts) {
    a.calls += b.calls;
    a.rows += b.rows;
    a.serialization_failures += b.serialization_failures;
    a.durations.count += b.durations.count;
    a.durations.sum = a.durations.sum.saturating_add(b.durations.sum);
    for (k, Bucket { count: n, max }) in b.durations.buckets {
        let Bucket {
            count: an,
            max: amax,
        } = a.durations.buckets.entry(k).or_default();
        *an += n;
        *amax = (*amax).max(max);
    }
}

impl Durations {
    pub(super) fn add(&mut self, micros: u64) {
        self.count += 1;
        self.sum = self.sum.saturating_add(micros);
        let Bucket { count: n, max } = self.buckets.entry(bucket(micros)).or_default();
        *n += 1;
        *max = (*max).max(micros);
    }

    /// Returns the mean, 0 for no attempt.
    fn mean(&self) -> u64 {
        self.sum.checked_div(self.count).unwrap_or(0)
    }

    /// Returns the largest value of the bucket holding the value of nearest rank 99 in 100: at
    /// least that value, and over it by at most a sixteenth of it. Returns 0 for no attempt.
    fn p99(&self) -> u64 {
        let rank = (self.count * 99).div_ceil(100);
        let mut seen = 0;
        for &Bucket { count: n, max } in self.buckets.values() {
            seen += n;
            if seen >= rank {
                return max;
            }
        }
        0
    }
}

/// What the calls of one key did since the window open now began. Each count is taken in the
/// window open when the engine records it: a call as it is admitted, its rows as they are
/// returned, and an attempt's duration and serialization failure as the attempt ends.
#[derive(Debug, Default)]
pub(super) struct Open {
    calls: AtomicU64,
    rows: AtomicU64,
    serialization_failures: AtomicU64,
    durations: Lock<Durations>,
}

impl Open {
    pub(super) fn called(&self) {
        self.calls.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn returned(&self, n: u64) {
        self.rows.fetch_add(n, Ordering::Relaxed);
    }

    pub(super) fn ran(&self, rt: &impl Runtime, micros: u64) {
        self.durations.lock(rt).add(micros);
    }

    pub(super) fn conflicted(&self) {
        self.serialization_failures.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns what this counted, counting from nothing again. Returns `None` when it counted
    /// nothing.
    pub(super) fn take(&self, rt: &impl Runtime) -> Option<Counts> {
        let calls = self.calls.swap(0, Ordering::Relaxed);
        let rows = self.rows.swap(0, Ordering::Relaxed);
        let failures = self.serialization_failures.swap(0, Ordering::Relaxed);
        let durations = std::mem::take(&mut *self.durations.lock(rt));
        let none = calls == 0 && rows == 0 && failures == 0 && durations.count == 0;
        (!none).then_some(Counts {
            calls,
            rows,
            serialization_failures: failures,
            durations,
        })
    }
}

/// A row of `sys::query_windows`, times in microseconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WindowRow {
    query: Option<i64>,
    fingerprint: [u8; 8],
    plan: Option<i64>,
    start: i64,
    length: i64,
    calls: i64,
    rows: i64,
    mean: i64,
    p99: i64,
    serialization_failures: i64,
}

/// The fields of a row of `sys::query_windows`, in the order [`WindowRow::val`] gives them.
const QUERY_WINDOW: [CatFieldId; 10] = [
    f::QUERY_WINDOW_QUERY,
    f::QUERY_WINDOW_FINGERPRINT,
    f::QUERY_WINDOW_PLAN,
    f::QUERY_WINDOW_START,
    f::QUERY_WINDOW_LENGTH,
    f::QUERY_WINDOW_CALLS,
    f::QUERY_WINDOW_ROWS,
    f::QUERY_WINDOW_MEAN,
    f::QUERY_WINDOW_P99,
    f::QUERY_WINDOW_SERIALIZATION_FAILURES,
];

/// Returns `id` as a kept row holds an optional key: whether it is present, then the key or 0.
fn optional(id: Option<i64>) -> [KeptField; 2] {
    [
        KeptField::Int(i64::from(id.is_some())),
        KeptField::Int(id.unwrap_or(0)),
    ]
}

/// Returns the optional key `fields` hold as [`optional`] writes it, `None` for any other pair.
fn read_optional(present: &KeptField, id: &KeptField) -> Option<Option<i64>> {
    match (present, id) {
        (KeptField::Int(0), KeptField::Int(0)) => Some(None),
        (KeptField::Int(1), KeptField::Int(id)) => Some(Some(*id)),
        _ => None,
    }
}

impl WindowRow {
    pub(crate) fn start(&self) -> i64 {
        self.start
    }

    /// Returns the instant the window closed.
    pub(crate) fn end(&self) -> i64 {
        self.start.saturating_add(self.length)
    }

    /// Returns the fields of a kept row holding this row.
    pub(crate) fn kept(&self) -> Vec<KeptField> {
        let int = KeptField::Int;
        let mut out = Vec::with_capacity(12);
        out.extend(optional(self.query));
        out.push(int(i64::from_le_bytes(self.fingerprint)));
        out.extend(optional(self.plan));
        out.push(KeptField::Instant(self.start));
        out.extend(
            [
                self.length,
                self.calls,
                self.rows,
                self.mean,
                self.p99,
                self.serialization_failures,
            ]
            .map(int),
        );
        out
    }

    /// Returns the row the fields of a kept row hold, as [`WindowRow::kept`] writes them. Returns
    /// `None` for fields it does not write: another count or kind of field, a flag other than 0
    /// or 1, a key beside a flag of 0 other than 0, or a negative length or count.
    pub(crate) fn read(fields: &[KeptField]) -> Option<WindowRow> {
        let [
            q,
            query,
            KeptField::Int(fingerprint),
            p,
            plan,
            KeptField::Instant(start),
            rest @ ..,
        ] = fields
        else {
            return None;
        };
        let counts: Vec<i64> = (rest.iter())
            .map(|f| match f {
                KeptField::Int(n) if *n >= 0 => Some(*n),
                _ => None,
            })
            .collect::<Option<_>>()?;
        let [length, calls, rows, mean, p99, serialization_failures] = counts[..] else {
            return None;
        };
        Some(WindowRow {
            query: read_optional(q, query)?,
            fingerprint: fingerprint.to_le_bytes(),
            plan: read_optional(p, plan)?,
            start: *start,
            length,
            calls,
            rows,
            mean,
            p99,
            serialization_failures,
        })
    }

    /// Returns this row as a value of `sys::QueryWindow`, its fields placed as `layout` places
    /// them.
    pub(crate) fn val(&self, layout: &WindowLayout) -> Val {
        let key = |id: Option<i64>| id.map_or_else(Val::none, |id| Val::some(Val::Int(id)));
        layout.0.row([
            key(self.query),
            Val::Bytes(self.fingerprint.as_slice().into()),
            key(self.plan),
            Val::Instant(self.start),
            Val::Duration(self.length),
            Val::Int(self.calls),
            Val::Int(self.rows),
            Val::Duration(self.mean),
            Val::Duration(self.p99),
            Val::Int(self.serialization_failures),
        ])
    }
}

/// Where a schema places each field of a row of `sys::query_windows`.
#[derive(Clone, Debug)]
pub(crate) struct WindowLayout(EngineRow<10>);

impl WindowLayout {
    /// Fail with `Broken` when `schema` does not declare `sys::QueryWindow` as the engine names
    /// it.
    pub(crate) fn new(schema: &adtb_lang::schema::Schema) -> Result<WindowLayout, Error> {
        EngineRow::new(schema, k::QUERY_WINDOW, QUERY_WINDOW).map(WindowLayout)
    }
}

/// The source of the rows of `sys::query_windows`, read at each read of it.
pub(crate) trait WindowSource: Send + Sync {
    /// Returns the rows of `sys::query_windows`, `None` once the windows they come from are
    /// gone.
    fn rows(&self) -> Option<Result<BTreeSet<Val>, Error>>;
}

impl<R: Runtime> Database<R> {
    /// Read the rows of `sys::query_windows` from `source` from now on.
    ///
    /// Panic if a source is watched already.
    pub(crate) fn watch_windows(&self, source: Arc<dyn WindowSource>) {
        if self.windows.set(source).is_err() {
            panic!("a database watches one source of windows");
        }
    }

    /// Returns the rows of `sys::query_windows`, `None` while no source of them is watched.
    pub(super) fn window_rows(&self) -> Option<Result<BTreeSet<Val>, Error>> {
        self.windows.get()?.rows()
    }

    /// Returns the rows of the window from `start` that lasted `length`, each key's that counted
    /// anything since the last window closed, its evicted tallies' among them, and count each key
    /// from nothing again.
    pub(crate) fn close_window(&self, start: i64, length: i64) -> Vec<WindowRow> {
        let (mut counted, tallies) = self.stats.queries().closing(&self.rt);
        for (key, t) in tallies {
            if let Some(c) = t.window().take(&self.rt) {
                match counted.entry(key) {
                    Entry::Vacant(v) => drop(v.insert(c)),
                    Entry::Occupied(mut o) => merge(o.get_mut(), c),
                }
            }
        }
        let mut out = Vec::new();
        for (
            QueryKey {
                query,
                fingerprint,
                plan,
            },
            Counts {
                calls,
                rows,
                serialization_failures: failures,
                durations,
            },
        ) in counted
        {
            out.push(WindowRow {
                query,
                fingerprint,
                plan,
                start,
                length,
                calls: saturated(calls),
                rows: saturated(rows),
                mean: saturated(durations.mean()),
                p99: saturated(durations.p99()),
                serialization_failures: saturated(failures),
            });
        }
        out
    }
}

#[cfg(test)]
mod tests;

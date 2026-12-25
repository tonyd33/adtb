//! The sampled waits of role sessions' calls, as `sys::wait_samples` and `sys::wait_totals` show
//! them, and the thread that samples them.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use adtb_lang::ids::{engine_ctor as k, engine_field as f};
use adtb_lang::schema::Schema;
use adtb_store::daemon::{Daemon, Role};
use adtb_sys::lock::Lock;

use crate::catalog::saturated;
use crate::exec::Val;
use crate::runtime::Runtime;
use crate::write::{self, EngineRow};

use super::super::micros;
use super::activity::{Activity, Reason};

/// One call's wait, sampled.
pub(super) struct Sampled {
    /// Its key in `sys::calls`.
    pub(super) call: i64,
    pub(super) session: u64,
    /// Its row of `catalog::registered`.
    pub(super) query: Option<i64>,
    pub(super) fingerprint: [u8; 8],
    /// What it waits for.
    pub(super) reason: Reason,
}

/// What `sys::wait_totals` sums: a reason, a query and a fingerprint, both `None` for the total
/// over every call.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Totaled {
    reason: Reason,
    query: Option<i64>,
    fingerprint: Option<[u8; 8]>,
}

/// The samples kept and the totals since open.
pub(in crate::api) struct Waits<R: Runtime> {
    rt: R,
    state: Lock<State>,
}

struct State {
    /// The interval between samples and how long a sample is kept.
    every: Duration,
    keep: Duration,
    /// The samples kept, oldest first, each with the wall instant it was taken, in microseconds.
    samples: VecDeque<(i64, Sampled)>,
    /// The samples of each reason and the time they stand for.
    totals: BTreeMap<Totaled, (i64, Duration)>,
}

impl<R: Runtime> Waits<R> {
    pub(super) fn new(rt: R) -> Waits<R> {
        Waits {
            rt,
            state: Lock::new(State {
                every: Duration::from_secs(1),
                keep: Duration::from_secs(30 * 24 * 3600),
                samples: VecDeque::new(),
                totals: BTreeMap::new(),
            }),
        }
    }

    /// Sample every `every` from the next sample on, and keep each sample `keep`.
    pub(in crate::api) fn configure(&self, every: Duration, keep: Duration) {
        let mut s = self.state.lock(&self.rt);
        (s.every, s.keep) = (every, keep);
    }

    fn every(&self) -> Duration {
        self.state.lock(&self.rt).every
    }

    /// Record `sampled`, taken at wall instant `at`, each standing for `every`.
    pub(super) fn sample(&self, at: i64, every: Duration, sampled: Vec<Sampled>) {
        let mut s = self.state.lock(&self.rt);
        for one in sampled {
            let Sampled {
                query,
                fingerprint,
                reason: on,
                ..
            } = &one;
            for key in [
                Totaled {
                    reason: on.clone(),
                    query: *query,
                    fingerprint: Some(*fingerprint),
                },
                Totaled {
                    reason: on.clone(),
                    query: None,
                    fingerprint: None,
                },
            ] {
                let total = s.totals.entry(key).or_insert((0, Duration::ZERO));
                *total = (total.0 + 1, total.1 + every);
            }
            s.samples.push_back((at, one));
        }
        s.forget_before(at);
    }

    pub(super) fn sample_rows(&self, schema: &Schema) -> Result<BTreeSet<Val>, write::Error> {
        let layout = EngineRow::new(
            schema,
            k::WAIT_SAMPLE,
            [
                f::WAIT_SAMPLE_AT,
                f::WAIT_SAMPLE_CALL,
                f::WAIT_SAMPLE_SESSION,
                f::WAIT_SAMPLE_QUERY,
                f::WAIT_SAMPLE_FINGERPRINT,
                f::WAIT_SAMPLE_ON,
            ],
        )?;
        let mut s = self.state.lock(&self.rt);
        s.forget_before(micros(self.rt.wall()));
        (s.samples.iter())
            .map(
                |(
                    at,
                    Sampled {
                        call,
                        session,
                        query,
                        fingerprint,
                        reason: on,
                    },
                )| {
                    Ok(layout.row([
                        Val::Instant(*at),
                        Val::Int(*call),
                        Val::Int(saturated(*session)),
                        optional(query.map(Val::Int)),
                        Val::Bytes(fingerprint.as_slice().into()),
                        on.value(schema)?,
                    ]))
                },
            )
            .collect()
    }

    pub(super) fn total_rows(&self, schema: &Schema) -> Result<BTreeSet<Val>, write::Error> {
        let layout = EngineRow::new(
            schema,
            k::WAIT_TOTAL,
            [
                f::WAIT_TOTAL_REASON,
                f::WAIT_TOTAL_QUERY,
                f::WAIT_TOTAL_FINGERPRINT,
                f::WAIT_TOTAL_COUNT,
                f::WAIT_TOTAL_TIME,
            ],
        )?;
        let s = self.state.lock(&self.rt);
        (s.totals.iter())
            .map(
                |(
                    Totaled {
                        reason: on,
                        query,
                        fingerprint,
                    },
                    (count, time),
                )| {
                    Ok(layout.row([
                        on.value(schema)?,
                        optional(query.map(Val::Int)),
                        optional(fingerprint.map(|p| Val::Bytes(p.as_slice().into()))),
                        Val::Int(*count),
                        Val::Duration(saturated(time.as_micros())),
                    ]))
                },
            )
            .collect()
    }
}

impl State {
    /// Drop the samples older than `keep` at wall instant `now`.
    fn forget_before(&mut self, now: i64) {
        let oldest = now.saturating_sub(saturated(self.keep.as_micros()));
        while self.samples.front().is_some_and(|(at, _)| *at < oldest) {
            self.samples.pop_front();
        }
    }
}

fn optional(v: Option<Val>) -> Val {
    v.map_or_else(Val::none, Val::some)
}

/// Start the thread that samples the calls of `activity` each interval of the `WaitSampling`
/// setting, crediting each sample with the time since the last.
pub(in crate::api) fn sample<R: Runtime>(rt: R, activity: Arc<Activity<R>>) -> Arc<Daemon<R>> {
    let every = activity.clone();
    let wall = rt.clone();
    Daemon::new(rt, Role::WaitSampler).ticking(
        move || Some(every.waits().every()).filter(|e| !e.is_zero()),
        move |elapsed| activity.sample(micros(wall.wall()), elapsed),
    )
}

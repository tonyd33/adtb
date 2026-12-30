//! The file settings the engine reads from `catalog::settings`, the open-time settings it
//! shows in `sys::process_options` and the format settings it shows in `sys::format`.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use adtb_lang::ids::{engine_ctor as k, engine_field as f, engine_rel};
use adtb_lang::schema::Schema;
use adtb_lang::types::RelId;

use crate::catalog::{
    Catalog, Codec, NonNegative, Reading, SettingRow, engine_relation, saturated,
};
use crate::exec::{F64, Val};
use crate::mvcc::Transactions;
use crate::runtime::Runtime;
use crate::write::{self, EngineRow};
use adtb_store::storage::Pager;

use super::cause::Corruption;
use super::{OpenError, bundle, corrupt};

/// Returns the bundles and settings the file holds: no bundle and each setting at its default when
/// the database is refused whole, or when the open that made `reading` created the catalog and
/// has written neither.
pub(super) fn deployed_state<R: Runtime>(
    catalog: &Catalog,
    reading: &mut Reading,
    pager: &Pager<R>,
    txns: &Transactions<R>,
) -> Result<(bundle::Stored, Settings), OpenError> {
    if pager.refused_whole() || reading.created {
        return Ok((bundle::Stored::default(), Settings::default()));
    }
    Ok((
        bundle::stored(catalog, reading, pager, txns)?,
        Settings::stored(catalog, pager, txns)?,
    ))
}

/// Returns the name of the first setting of `rows` the engine does not act on that holds another
/// value than its default.
pub(super) fn not_in_effect<'c>(
    codec: &'c Codec<SettingRow>,
    rows: &[SettingRow],
) -> Option<&'c str> {
    let defaults = SettingRow::defaults();
    rows.iter()
        .find(|&r| Settings::default().set(r) == Effect::NotYet && !defaults.contains(r))
        .map(|r| codec.name(*r))
}

/// How waits are sampled: the interval between samples and how long a sample is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Sampling {
    pub(super) every: Duration,
    pub(super) keep: Duration,
}

/// The windows of query statistics: their length and how long a window is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StatsWindows {
    pub(super) length: Duration,
    pub(super) keep: Duration,
}

/// The file settings the engine acts on, each in microseconds or a count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Settings {
    /// The lease of a bundle whose header states none.
    pub(super) lease: i64,
    /// How long past its lease the primary still serves a bundle.
    pub(super) grace: i64,
    /// The reruns of a serialization failure when a call or block states no `retry n`.
    pub(super) retries: u64,
    /// The length of the retention window.
    pub(super) window: Duration,
    /// How long a committed request's reply is kept for a resend.
    pub(super) requests: Duration,
    /// The period of the background scrub, `None` for no scrub.
    pub(super) scrub: Option<Duration>,
    /// The share of time vacuum and the scrub may spend working: the least of the fractions of
    /// `VacuumBudget`.
    pub(super) budget: F64,
    /// The rows `sys::conflicts` keeps.
    conflicts: u64,
    /// The ad hoc rows `sys::query_stats` keeps.
    shapes: u64,
    sampling: Sampling,
    stats: StatsWindows,
    statement: Option<Duration>,
    transaction: Option<Duration>,
    idle: Option<Duration>,
    stream_idle: Duration,
}

/// Whether the engine acts on a setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Effect {
    Read,
    /// No part of the engine reads the setting yet.
    NotYet,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings::of(&SettingRow::defaults())
    }
}

fn micros(d: NonNegative) -> Duration {
    Duration::from_micros(d.unsigned())
}

impl Settings {
    pub(super) fn sampling(&self) -> Sampling {
        self.sampling
    }

    pub(super) fn stats(&self) -> StatsWindows {
        self.stats
    }

    /// Keep in `db` at most the rows of `sys::conflicts` and the ad hoc rows of
    /// `sys::query_stats`, and the replies of requests for as long, as these settings state.
    pub(super) fn keep_rows<R: Runtime>(&self, db: &write::Database<R>) {
        db.keep_conflicts(self.conflicts);
        db.keep_query_shapes(self.shapes);
        db.keep_requests(self.requests);
    }

    /// Returns how long each statement of a call that states no limit may run.
    pub(super) fn statement(&self) -> Option<Duration> {
        self.statement
    }

    /// Returns how long an interactive transaction may stay open.
    pub(super) fn transaction(&self) -> Option<Duration> {
        self.transaction
    }

    /// Returns how long an interactive transaction may stay open with no call running.
    pub(super) fn idle(&self) -> Option<Duration> {
        self.idle
    }

    /// Returns how long a result stream may stay blocked on credit.
    pub(super) fn stream_idle(&self) -> Duration {
        self.stream_idle
    }

    /// Returns the settings `rows` state.
    ///
    /// Precondition: `rows` holds a row of every setting.
    pub(super) fn of(rows: &[SettingRow]) -> Settings {
        let mut out = Settings {
            lease: 0,
            grace: 0,
            retries: 0,
            window: Duration::ZERO,
            requests: Duration::ZERO,
            scrub: None,
            budget: F64::new(0.0),
            conflicts: 0,
            shapes: 0,
            sampling: Sampling {
                every: Duration::ZERO,
                keep: Duration::ZERO,
            },
            stats: StatsWindows {
                length: Duration::ZERO,
                keep: Duration::ZERO,
            },
            statement: None,
            transaction: None,
            idle: None,
            stream_idle: Duration::ZERO,
        };
        for row in rows {
            out.set(row);
        }
        out
    }

    /// Returns the settings the rows of `catalog::settings` the latest commit holds state.
    ///
    /// Fail as corrupt when the file holds no row of a setting.
    pub(super) fn stored<R: Runtime>(
        catalog: &Catalog,
        pager: &Pager<R>,
        txns: &Transactions<R>,
    ) -> Result<Settings, OpenError> {
        let codec = Codec::<SettingRow>::new(catalog.schema());
        let rows = catalog.committed(pager, txns, &codec).map_err(corrupt)?;
        if let Some(setting) = not_in_effect(&codec, &rows) {
            return Err(OpenError::PastLimits {
                object: format!("setting {setting} at another value than its default"),
            });
        }
        if let Some(setting) = codec.unheld(&rows) {
            return Err(corrupt(Corruption::NoSetting(setting.to_owned())));
        }
        Ok(Settings::of(&rows))
    }

    /// Take the setting `row` in place of the one it replaces. Returns whether the engine reads
    /// it.
    pub(super) fn set(&mut self, row: &SettingRow) -> Effect {
        use SettingRow as S;
        match *row {
            S::DefaultLease(d) => self.lease = d.get(),
            S::LeaseGrace(d) => self.grace = d.get(),
            S::RetryLimit(n) => self.retries = n.unsigned(),
            S::RetentionWindow(d) => self.window = micros(d),
            S::ScrubInterval(every) => self.scrub = every.map(micros),
            S::VacuumBudget { io, cpu } => self.budget = F64::new(io.get().min(cpu.get())),
            S::StatementLimit(l) => self.statement = l.map(micros),
            S::TransactionLimit(l) => self.transaction = l.map(micros),
            S::IdleLimit(l) => self.idle = l.map(micros),
            S::ConflictLog(n) => self.conflicts = n.unsigned(),
            S::QueryStatsLimit(n) => self.shapes = n.unsigned(),
            S::WaitSampling { every, keep } => {
                self.sampling = Sampling {
                    every: micros(every),
                    keep: micros(keep),
                }
            }
            S::StatsWindow(l) => self.stats.length = micros(l),
            S::StatsRetention(k) => self.stats.keep = micros(k),
            S::StreamIdleLimit(l) => self.stream_idle = micros(l),
            S::RequestWindow(k) => self.requests = micros(k),
            S::SafePointDelay(_)
            | S::ReplicaWait(_)
            | S::FeedRetention(_)
            | S::BlockingNoticePeriod(_)
            | S::ReplicaVacuumWait(_) => return Effect::NotYet,
        }
        Effect::Read
    }
}

/// One open-time setting as `sys::process_options` shows it.
pub(super) struct Shown {
    pub(super) name: &'static str,
    pub(super) value: String,
    /// Whether the engine derived the value, the program giving none.
    pub(super) derived: bool,
}

/// Returns the rows of `sys::process_options` of `schema` showing `shown`.
pub(super) fn process_options(
    schema: &Schema,
    shown: &[Shown],
) -> Result<BTreeMap<RelId, BTreeSet<Val>>, write::Error> {
    let rel = engine_relation(schema, engine_rel::PROCESS_OPTIONS);
    let fields = [
        f::PROCESS_OPTION_ID,
        f::PROCESS_OPTION_NAME,
        f::PROCESS_OPTION_VALUE,
        f::PROCESS_OPTION_DERIVED,
    ];
    let layout = EngineRow::new(schema, k::PROCESS_OPTION, fields)?;
    let rows = shown
        .iter()
        .enumerate()
        .map(|(i, s)| {
            layout.row([
                Val::Int(saturated(i + 1)),
                Val::text(s.name),
                Val::text(&s.value),
                Val::bool(s.derived),
            ])
        })
        .collect();
    Ok(BTreeMap::from([(rel, rows)]))
}

/// The first release that opens a file of [`FILE_FORMAT`](adtb_store::storage::FILE_FORMAT).
const READABLE_BY: &str = match adtb_store::storage::FILE_FORMAT {
    12 => "0.1.0",
    _ => panic!("name the first release that opens the file format"),
};

/// Returns the one row of `sys::format` of `schema`, showing the file `pager` holds, opened as
/// `file`.
pub(super) fn format_row<R: Runtime>(
    schema: &Schema,
    pager: &Pager<R>,
    file: &str,
) -> Result<Val, write::Error> {
    let fields = [
        f::FORMAT_ID,
        f::FORMAT_FILE,
        f::FORMAT_PAGE_SIZE,
        f::FORMAT_FORMAT,
        f::FORMAT_READABLE_BY,
        f::FORMAT_FINALIZED,
        f::FORMAT_RELEASE,
    ];
    let layout = EngineRow::new(schema, k::FORMAT, fields)?;
    Ok(layout.row([
        Val::Int(1),
        Val::text(file),
        Val::Int(saturated(pager.page_size())),
        Val::Int(i64::from(pager.file_format())),
        Val::text(READABLE_BY),
        Val::bool(pager.finalized()),
        Val::text(env!("CARGO_PKG_VERSION")),
    ]))
}

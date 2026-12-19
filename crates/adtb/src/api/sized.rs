//! The open options with each resource size the program gave none of derived from the host.

use std::ops::Deref;

use adtb_sys::runtime::{HostSize, HostUnread};

use adtb_store::daemon;
use adtb_store::storage::{self, LATCHES_PER_THREAD};

use super::settings::Shown;
use super::{OpenError, OpenOptions, PAGE_SIZE};

/// The part of the host's memory the page pool takes by default, and the query memory budget
/// apart from it, as a divisor.
const HOST_SHARE: u64 = 4;
/// The part of the query memory budget one query's grant may hold by default, as a divisor.
const QUERY_SHARE: u64 = 4;

/// Open options with the page pool and the workers sized.
pub(super) struct Sized<'o> {
    options: &'o OpenOptions,
    pool_frames: usize,
    workers: usize,
    /// The query memory budget and the most one query's grant may hold of it.
    query_memory: (u64, u64),
}

impl Deref for Sized<'_> {
    type Target = OpenOptions;

    fn deref(&self) -> &OpenOptions {
        self.options
    }
}

impl<'o> Sized<'o> {
    /// Returns `options` sized: the workers it gives, else one per core of the host, at least
    /// one; the pool of the bytes it gives, else a quarter of the host's memory, in whole pages
    /// and at least the frames every latching thread needs; the query memory budget it gives,
    /// else another quarter of the host's memory; and the per-query bound it gives, else a
    /// quarter of the budget, at most the budget. Read the host through `host` only when a size
    /// needs it.
    ///
    /// Fail with `Io` naming what of the host could not be read.
    pub(super) fn of(
        options: &'o OpenOptions,
        host: impl FnOnce() -> Result<HostSize, HostUnread>,
    ) -> Result<Sized<'o>, OpenError> {
        let (budget, per_query) = options.query_memory.parts();
        let given = [options.pool_bytes, budget];
        let host = if options.workers.is_some() && given.iter().all(Option::is_some) {
            None
        } else {
            Some(host().map_err(|e| OpenError::Io(std::io::Error::other(e)))?)
        };
        let workers = options.workers.or(host.map(HostSize::cores));
        let workers = workers.unwrap_or_default().max(1);
        let share = host.map(|h| h.memory() / HOST_SHARE);
        let pool = options.pool_bytes.or(share).unwrap_or_default();
        let budget = budget.or(share).unwrap_or_default();
        let bound = per_query.unwrap_or(budget / QUERY_SHARE).min(budget);
        let frames = usize::try_from(pool / u64::from(PAGE_SIZE)).unwrap_or(usize::MAX);
        let pool_frames = frames.max((workers + daemon::latching()) * LATCHES_PER_THREAD);
        Ok(Sized {
            options,
            pool_frames,
            workers,
            query_memory: (budget, bound),
        })
    }

    /// Returns the query memory budget and the most one query's grant may hold of it.
    pub(super) fn query_memory(&self) -> (usize, usize) {
        let bytes = |b: u64| usize::try_from(b).unwrap_or(usize::MAX);
        (bytes(self.query_memory.0), bytes(self.query_memory.1))
    }

    pub(super) fn workers(&self) -> usize {
        self.workers
    }

    /// Returns the threads that may latch pages at once: the workers and each other thread the
    /// engine spawns that may latch.
    fn latching(&self) -> usize {
        self.workers + daemon::latching()
    }

    fn pool_bytes(&self) -> u64 {
        self.pool_frames as u64 * u64::from(PAGE_SIZE)
    }

    /// Returns the storage options of the file `name`, or `PastLimits` naming the page size the
    /// create options state when this build does not write it.
    pub(super) fn storage(&self, name: &str) -> Result<storage::Options, OpenError> {
        Ok(storage::Options {
            pool_frames: self.pool_frames,
            threads: self.latching(),
            ..self.options.files(name)?
        })
    }

    /// Returns each setting as `sys::process_options` shows it, derived when the value in
    /// effect is not the one the program gave.
    pub(super) fn shown(&self) -> Vec<Shown> {
        let o = self.options;
        let shown = |name, value: String, given: bool| Shown {
            name,
            value,
            derived: !given,
        };
        let (budget, bound) = self.query_memory;
        let (given_budget, given_bound) = o.query_memory.parts();
        let rounds = o.exec().fix_rounds;
        let root = o
            .file_root
            .as_ref()
            .map_or_else(|| ".".to_owned(), |p| p.display().to_string());
        let roots: Vec<String> = o
            .file_roots
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        let pool = self.pool_bytes();
        vec![
            shown("pool_bytes", pool.to_string(), o.pool_bytes == Some(pool)),
            shown(
                "query_memory_bytes",
                budget.to_string(),
                given_budget == Some(budget),
            ),
            shown(
                "per_query_memory_bytes",
                bound.to_string(),
                given_bound == Some(bound),
            ),
            shown(
                "workers",
                self.workers.to_string(),
                o.workers == Some(self.workers),
            ),
            shown("fix_rounds", rounds.to_string(), o.fix_rounds.is_some()),
            shown("file_root", root, o.file_root.is_some()),
            shown("file_roots", roots.join(", "), !o.file_roots.is_empty()),
            shown("host_fns", o.host_fns.names().join(", "), true),
            shown(
                "log_archive",
                o.archive_dir().unwrap_or_default(),
                o.log_archive.is_some(),
            ),
        ]
    }
}

/// The query memory open setting: the budget the grants of running queries may hold together,
/// and the most one query's grant may hold of it. Each part is derived when not given.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueryMemory {
    budget: Option<u64>,
    per_query: Option<u64>,
}

impl QueryMemory {
    /// Returns this with a budget of `bytes`, derived when `None`.
    pub fn with_budget(self, bytes: Option<u64>) -> QueryMemory {
        QueryMemory {
            budget: bytes,
            ..self
        }
    }

    /// Returns this with a per-query bound of `bytes`, derived when `None`.
    pub fn with_per_query(self, bytes: Option<u64>) -> QueryMemory {
        QueryMemory {
            per_query: bytes,
            ..self
        }
    }

    /// Returns the budget and the per-query bound given.
    pub(super) fn parts(self) -> (Option<u64>, Option<u64>) {
        (self.budget, self.per_query)
    }
}

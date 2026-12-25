//! The open options with each resource size the program gave none of derived from the host.

use std::ops::Deref;
use std::path::PathBuf;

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

/// Query memory: the budget and the most one query's grant may hold of it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Memory<T> {
    pub(super) budget: T,
    pub(super) per_query: T,
}

/// Open options with the page pool and the workers sized.
pub(super) struct Sized<'o> {
    options: &'o OpenOptions,
    pool_frames: usize,
    workers: usize,
    /// The query memory budget and the most one query's grant may hold of it.
    query_memory: Memory<u64>,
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
        let Memory { budget, per_query } = options.query_memory.parts();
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
            query_memory: Memory {
                budget,
                per_query: bound,
            },
        })
    }

    /// Returns the query memory budget and the most one query's grant may hold of it.
    pub(super) fn query_memory(&self) -> Memory<usize> {
        let bytes = |b: u64| usize::try_from(b).unwrap_or(usize::MAX);
        Memory {
            budget: bytes(self.query_memory.budget),
            per_query: bytes(self.query_memory.per_query),
        }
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
        let paths = |ps: &[PathBuf]| {
            let shown: Vec<String> = ps.iter().map(|p| p.display().to_string()).collect();
            (shown.join(", "), !ps.is_empty())
        };
        let Memory {
            budget,
            per_query: bound,
        } = self.query_memory;
        let Memory {
            budget: given_budget,
            per_query: given_bound,
        } = o.query_memory.parts();
        let pool = self.pool_bytes();
        let shown = |setting: OpenSetting| {
            let (value, given) = match setting {
                OpenSetting::PoolBytes => (pool.to_string(), o.pool_bytes == Some(pool)),
                OpenSetting::QueryMemoryBytes => (budget.to_string(), given_budget == Some(budget)),
                OpenSetting::PerQueryMemoryBytes => (bound.to_string(), given_bound == Some(bound)),
                OpenSetting::Workers => (self.workers.to_string(), o.workers == Some(self.workers)),
                OpenSetting::FixRounds => (o.exec().fix_rounds.to_string(), o.fix_rounds.is_some()),
                OpenSetting::FileRoot => (
                    (o.file_root.as_ref())
                        .map_or_else(|| ".".to_owned(), |p| p.display().to_string()),
                    o.file_root.is_some(),
                ),
                OpenSetting::FileRoots => paths(&o.file_roots),
                OpenSetting::ExportRoots => paths(&o.export_roots),
                OpenSetting::HostFns => (o.host_fns.names().join(", "), true),
                OpenSetting::LogArchive => {
                    (o.archive_dir().unwrap_or_default(), o.log_archive.is_some())
                }
            };
            Shown {
                name: setting.name(),
                value,
                derived: !given,
            }
        };
        OpenSetting::ALL.iter().copied().map(shown).collect()
    }
}

/// Declare [`OpenSetting`] with a variant for each `VARIANT = "NAME"`, [`OpenSetting::ALL`]
/// holding them in that order and [`OpenSetting::name`].
macro_rules! open_settings {
    ($($setting:ident = $name:literal),* $(,)?) => {
        /// An open setting, by the name `sys::process_options` shows it with.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum OpenSetting {
            $($setting),*
        }

        impl OpenSetting {
            /// Every open setting, in the order `sys::process_options` numbers them.
            pub const ALL: &'static [OpenSetting] = &[$(OpenSetting::$setting),*];

            /// Returns the name `sys::process_options` shows the setting by.
            pub fn name(self) -> &'static str {
                match self {
                    $(OpenSetting::$setting => $name),*
                }
            }
        }
    };
}

open_settings! {
    PoolBytes = "pool_bytes",
    QueryMemoryBytes = "query_memory_bytes",
    PerQueryMemoryBytes = "per_query_memory_bytes",
    Workers = "workers",
    FixRounds = "fix_rounds",
    FileRoot = "file_root",
    FileRoots = "file_roots",
    ExportRoots = "export_roots",
    HostFns = "host_fns",
    LogArchive = "log_archive",
}

impl OpenSetting {
    /// Returns the setting named `name`, `None` when no open setting is.
    pub fn named(name: &str) -> Option<OpenSetting> {
        OpenSetting::ALL.iter().copied().find(|s| s.name() == name)
    }

    /// Returns whether a text gives the setting: every one but the host functions, which a
    /// program binds in code, and the rounds a fixpoint may take, a knob of a run.
    pub fn takes_text(self) -> bool {
        match self {
            OpenSetting::PoolBytes
            | OpenSetting::QueryMemoryBytes
            | OpenSetting::PerQueryMemoryBytes
            | OpenSetting::Workers
            | OpenSetting::FileRoot
            | OpenSetting::FileRoots
            | OpenSetting::ExportRoots
            | OpenSetting::LogArchive => true,
            OpenSetting::FixRounds | OpenSetting::HostFns => false,
        }
    }

    /// Give `options` this setting the value `value` states, written as `sys::process_options`
    /// shows it: a whole number of bytes, a number of workers, a path, paths separated by `, `,
    /// or for the log archive a path or nothing for none.
    ///
    /// Fail naming why `value` gives no value: a setting [`takes_text`](Self::takes_text)
    /// refuses, a number that does not parse, 0 workers, and an empty root path.
    pub fn give(self, options: &mut OpenOptions, value: &str) -> Result<(), String> {
        let bytes =
            || (value.parse::<u64>()).map_err(|_| format!("`{value}` is no whole number of bytes"));
        let roots = || -> Result<Vec<PathBuf>, String> {
            if value.is_empty() {
                return Ok(Vec::new());
            }
            (value.split(", ")).map(root).collect()
        };
        match self {
            OpenSetting::PoolBytes => options.pool_bytes = Some(bytes()?),
            OpenSetting::QueryMemoryBytes => {
                options.query_memory = options.query_memory.with_budget(Some(bytes()?));
            }
            OpenSetting::PerQueryMemoryBytes => {
                options.query_memory = options.query_memory.with_per_query(Some(bytes()?));
            }
            OpenSetting::Workers => {
                let n = value.parse::<usize>().ok().filter(|n| *n > 0);
                options.workers =
                    Some(n.ok_or_else(|| format!("`{value}` is no number of workers above 0"))?);
            }
            OpenSetting::FileRoot => options.file_root = Some(root(value)?),
            OpenSetting::FileRoots => options.file_roots = roots()?,
            OpenSetting::ExportRoots => options.export_roots = roots()?,
            OpenSetting::LogArchive => {
                options.log_archive = (!value.is_empty()).then(|| PathBuf::from(value));
            }
            OpenSetting::FixRounds | OpenSetting::HostFns => {
                return Err(format!(
                    "`{}` is given by the program, not by text",
                    self.name()
                ));
            }
        }
        Ok(())
    }
}

/// Returns the root path `path`, or why it is none: it is empty.
fn root(path: &str) -> Result<PathBuf, String> {
    if path.is_empty() {
        return Err("an empty path is no root".to_owned());
    }
    Ok(PathBuf::from(path))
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
    pub(super) fn parts(self) -> Memory<Option<u64>> {
        Memory {
            budget: self.budget,
            per_query: self.per_query,
        }
    }
}

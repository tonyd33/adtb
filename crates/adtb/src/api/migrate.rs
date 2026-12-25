//! The migrations an open applies beyond the file's own, and those `apply migrations` applies by
//! opening the file again.

use std::collections::{BTreeMap, BTreeSet};

use adtb_lang::check::Compiled;
use adtb_lang::evolve::Privilege;
use adtb_lang::norm::{self, NormalProgram};
use adtb_lang::parse::parse_migration;

use crate::catalog::{self, Catalog};
use crate::faults::{self, Step};
use crate::mvcc::Transactions;
use crate::runtime::Runtime;
use crate::write;
use adtb_store::storage::Pageless;
use adtb_store::storage::{MarkFailure, Opening, Pager, Quarantine};

use super::cause::{Broken, Failure, corrupt};
use super::server::migration_commit_row;
use super::text::parse_new;
use super::{Engine, Error, FatalReason, Log, OpenError, Opened, TxnId, diverged, registered};

/// An open of `pager` past its migrations, each durable once it committed. A later step of the
/// open runs through [`Migrated::then`] and fails the open with its own failure, every migration
/// still applied.
pub(super) struct Migrated<'p, R: Runtime> {
    pager: &'p Pager<R>,
}

impl<'p, R: Runtime> Migrated<'p, R> {
    /// Returns the token of an open of `pager` that applies no migration to a file it does not
    /// write.
    pub(super) fn unwritten(pager: &'p Pager<R>) -> Migrated<'p, R> {
        Migrated { pager }
    }

    /// Run `run`, a step of the open after its migrations. Returns its value, or fails with its
    /// own failure.
    #[track_caller]
    pub(super) fn then<T>(
        &self,
        run: impl FnOnce() -> Result<T, OpenError>,
    ) -> Result<T, OpenError> {
        let root = self.pager.catalog_root();
        match faults::damaged(Step::Opening, self.pager, root) {
            Some(e) => Err(corrupt(catalog::Error::from(e))),
            None => run(),
        }
    }
}

/// Apply the migrations of `log` beyond the file's own, each as its own schema change, stopping
/// at the first refused one or the first across which a bundle of `live` has no translation. A
/// migration failing on damage that marks a constructor relation or an index is refused with the
/// quarantine of what it marked.
pub(super) fn migrate<'p, R: Runtime>(
    catalog: &mut Catalog,
    (pager, txns, opening): (&'p Pager<R>, &Transactions<R>, &Opening),
    log: &Log,
    live: &[registered::Live],
    replay: Option<&BTreeSet<(String, Privilege, String)>>,
) -> Result<Migrated<'p, R>, OpenError> {
    let stored = catalog.source().log().len();
    let deployed = catalog.committed_deployed(pager, txns).map_err(corrupt)?;
    for text in log.migrations.iter().skip(stored) {
        let version = catalog.source().version() + 1;
        let refused = move |reason| OpenError::MigrationRefused { version, reason };
        let decls = catalog.source().decls().iter().map(|d| d.text.as_str());
        let _spend = replay
            .is_none()
            .then(|| parse_new(text, decls, parse_migration))
            .transpose()
            .map_err(|why| refused(Error::schema_refused(String::new(), vec![("", why)])))?;
        registered::recheck(catalog, text, live, &deployed).map_err(refused)?;
        let marked = pager.quarantined();
        let applied = if let Some(held) = replay {
            catalog.replay_holding((pager, txns), text, held).map(drop)
        } else {
            let principal = super::server::owner_principal(catalog.schema()).map_err(refused)?;
            let commit = |rewrite: &catalog::Rewritten<'_>, n| {
                migration_commit_row(rewrite, n, (super::OWNER_ROLE, &principal))
            };
            let author = catalog::Author {
                role: super::OWNER_ROLE,
                principal: &principal,
                commit: &commit,
            };
            catalog.migrate_by((pager, txns), text, author)
        };
        applied.map_err(|e| match e {
            catalog::Error::Refused(why) => refused(Error::schema_refused(
                String::new(),
                why.into_iter().map(|w| ("", w)).collect(),
            )),
            catalog::Error::RefusedBy { operator, why } => refused(Error::schema_refused(
                operator,
                why.into_iter().map(|w| ("", w)).collect(),
            )),
            catalog::Error::Internal(what) => refused(Error::internal(Broken::Catalog(*what))),
            catalog::Error::Quarantined(_, what) => refused(Error::Fatal {
                reason: FatalReason::Quarantined { what },
            }),
            catalog::Error::MissingFunction(name) => OpenError::HostFnMissing { name },
            catalog::Error::OtherVersion(name) => OpenError::HostFnMismatch { name },
            catalog::Error::Exec(e) => {
                refused(Error::of_exec(TxnId::NONE, e.into_error(), |_| None))
            }
            e @ (catalog::Error::Page(_)
            | catalog::Error::Heap(_)
            | catalog::Error::Index(_)
            | catalog::Error::Txn(_)) => {
                quarantined(catalog, (pager, txns, opening), &marked, BTreeMap::new())
                    .map_or(corrupt(e), refused)
            }
            e @ catalog::Error::Corrupt(catalog::Rot::Orphaned(owner)) => {
                orphaned(catalog, (pager, txns, opening), &marked, owner)
                    .map_or(corrupt(e), refused)
            }
            e @ (catalog::Error::Missing(_)
            | catalog::Error::Corrupt(_)
            | catalog::Error::Unaccepted(..)
            | catalog::Error::PastLimits(_)
            | catalog::Error::FormatTooOld(_)
            | catalog::Error::Conflict(_)
            | catalog::Error::Spill(_)) => corrupt(e),
        })?;
    }
    Ok(Migrated { pager })
}

/// Mark the index whose tree `owner` owns, which holds an entry naming no version, then refuse as
/// [`quarantined`] does. Returns `None` when no index of `catalog` has that tree.
fn orphaned<R: Runtime>(
    catalog: &Catalog,
    (pager, txns, opening): (&Pager<R>, &Transactions<R>, &Opening),
    marked: &BTreeSet<Quarantine>,
    owner: u32,
) -> Option<Error> {
    let holder = catalog.structures().tree_holder(owner)?;
    let set = pager
        .map_pageless(Pageless::Finding, holder, opening)
        .ok()?;
    let failed = set
        .into_iter()
        .filter_map(|(object, set)| set.err().map(|e| (object, e)))
        .collect();
    quarantined(catalog, (pager, txns, opening), marked, failed)
}

/// Map the damage the open recorded. Returns the refusal naming what it or `failed`, the marks set
/// before it that failed, marked that `marked` lacks, the database alone when it marked the
/// database, each with why its mark holds only in memory if it does; `None` when it marked
/// nothing new.
fn quarantined<R: Runtime>(
    catalog: &Catalog,
    (pager, txns, opening): (&Pager<R>, &Transactions<R>, &Opening),
    marked: &BTreeSet<Quarantine>,
    mut failed: BTreeMap<Quarantine, MarkFailure>,
) -> Option<Error> {
    failed.extend(super::mark_open_damage(pager, opening, catalog, txns));
    let mut new: BTreeSet<Quarantine> = pager.quarantined();
    new.extend(failed.keys());
    new.retain(|m| !marked.contains(m));
    if new.contains(&Quarantine::Database) {
        new = BTreeSet::from([Quarantine::Database]);
    }
    let objects: BTreeMap<_, _> = new
        .into_iter()
        .map(|m| (m, failed.get(&m).copied()))
        .collect();
    let structures = catalog.structures();
    let what = write::named(&objects, |m| structures.client_name(m));
    (!objects.is_empty()).then_some(Error::Fatal {
        reason: FatalReason::Quarantined { what },
    })
}

/// Returns the version of the first migration of `log` past the file's, `None` when it has none.
pub(super) fn unapplied(catalog: &Catalog, log: &Log) -> Option<u64> {
    (log.migrations.len() > catalog.source().log().len()).then(|| catalog.source().version() + 1)
}

impl<R: Runtime> Opened<R> {
    /// Fail with `MigrationRefused` naming `unapplied`, the first migration the open left
    /// unapplied under the whole-database mark, its reason the failure every call on the database
    /// returns.
    pub(super) fn refusing_unapplied(self, unapplied: Option<u64>) -> Result<Opened<R>, OpenError> {
        let Some(version) = unapplied else {
            return Ok(self);
        };
        let refused = self
            .db
            .mapping()
            .refusal()
            .expect("the whole-database mark an open found holds until the engine closes");
        let schema = self.parts.compiled.committed();
        let reason = Error::of_write(&self.db, schema, TxnId::NONE, refused);
        Err(OpenError::MigrationRefused { version, reason })
    }
}

/// Returns the normal program of `compiled`, refusing the file when a body expands past this
/// build's limits.
pub(super) fn normal(compiled: &Compiled) -> Result<NormalProgram, OpenError> {
    norm::program(compiled)
        .map_err(|e| corrupt(catalog::not_normal(compiled.schema(), e, stored_not_normal)))
}

fn stored_not_normal(e: norm::Error) -> catalog::Error {
    catalog::Error::Internal(Box::new(catalog::Broken::StoredNotNormal(e)))
}

impl<R: Runtime> Engine<R> {
    /// Returns the log of this file's migrations before the first of `set`, then `set`.
    ///
    /// Fail with `Invalid` naming the numbers when those of `set` are out of order, repeat or
    /// have a gap, when its first migration above the current version is not the next, and when
    /// one at or below it differs from the log; and as [`lifted`] states when the log's hashes do
    /// not read.
    fn log_with(&self, set: &[(u64, String)]) -> Result<Log, Error> {
        let current = self.catalog.source().version();
        for pair in set.windows(2) {
            let ((a, _), (b, _)) = (&pair[0], &pair[1]);
            let wrong = if b < a {
                "is out of order"
            } else if b == a {
                "repeats a number"
            } else if *b != a + 1 {
                "has a gap"
            } else {
                continue;
            };
            return Err(Error::invalid(format!(
                "the migration set {wrong}: {b} follows {a}"
            )));
        }
        let first = set.first().map_or(current + 1, |(n, _)| *n);
        if first > current + 1 {
            return Err(Error::invalid(format!(
                "the first migration of the set above version {current} is {first}, not {}",
                current + 1
            )));
        }
        let kept = usize::try_from(first - 1).expect("a version below the current fits a usize");
        let stored = self.catalog.source().log().iter().take(kept);
        let log = Log::new(
            stored
                .map(|m| m.text().to_owned())
                .chain(set.iter().map(|(_, t)| t.clone())),
        );
        diverged(&self.catalog, &log).map_err(lifted)?;
        Ok(log)
    }

    /// Apply `set`, each migration file's number and text, as `apply migrations` does: check the
    /// set against the log, hold this engine with no call running and no transaction open, and
    /// open the file again with the migrations beyond it as this engine's successor. Returns the
    /// versions produced, empty when none.
    ///
    /// Postconditions:
    /// - A refused set changes nothing and keeps this engine.
    /// - Once the file opens again, every version produced before a refused migration remains,
    ///   and the successor serves calls at the last of them.
    ///
    /// Fail with the refusal of [`Engine::log_with`] before waiting for calls; with `Invalid`
    /// naming what kept calls running or transactions open when no moment came without them,
    /// and when a compaction switched the database or a compaction or reindex job runs; with
    /// the failure of the close's write of the query windows, the file opened again with no
    /// migration; with the refusal of the first migration refused; and with `Storage` naming
    /// the refused migration when the file does not open again after it.
    pub(super) fn switch_applying(
        &self,
        set: &[(u64, String)],
    ) -> Result<std::ops::RangeInclusive<u64>, Error> {
        let from = self.catalog.source().version() + 1;
        let log = self.log_with(set)?;
        let through = set.last().map_or(0, |(n, _)| *n);
        let mapping = self.db.mapping();
        let _paused = self.pause_reporter();
        let quiet = self.quiet(&mapping).map_err(|e| {
            let open = *self.open.write(&self.rt);
            if !open && self.successor().is_some() {
                Error::invalid(
                    "a compaction switched the database to its compacted file while \
                     `apply migrations` waited; it applied nothing",
                )
            } else {
                e
            }
        })?;
        let Some(mut open) = quiet else {
            let running: Vec<String> = self.db.holding().iter().map(i64::to_string).collect();
            let held = if running.is_empty() {
                "calls kept running".to_owned()
            } else {
                format!("transactions {} stayed open", running.join(", "))
            };
            return Err(Error::invalid(format!(
                "{held}; `apply migrations` applied nothing"
            )));
        };
        self.join_finished();
        if !self.reindexing.threads.lock(&self.rt).is_empty() {
            return Err(Error::invalid(
                "a compaction or reindex job runs; `apply migrations` applied nothing",
            ));
        }
        if through < from {
            return Ok(from..=through);
        }
        let closed = self.close_for_switch();
        #[cfg(target_os = "linux")]
        let held = self.held.lock(&self.rt).take();
        let targets = self.targets.lock(&self.rt).clone();
        let (next, refused) = match closed {
            Err(e) => (
                self.reopened(&Log::default()),
                Some(("the query windows were not written".to_owned(), e)),
            ),
            Ok(()) => match self.reopened(&log) {
                Ok(engine) => (Ok(engine), None),
                Err(OpenError::MigrationRefused { version, reason }) => (
                    self.reopened(&Log::default()),
                    Some((format!("migration {version} was refused"), reason)),
                ),
                Err(e) => (
                    self.reopened(&Log::default()),
                    Some(("the migrations did not open".to_owned(), lifted(e))),
                ),
            },
        };
        let why = refused.as_ref().map_or_else(
            || "the database did not open again after `apply migrations`".to_owned(),
            |(what, _)| format!("the database did not open again after {what}"),
        );
        let lost = next
            .as_ref()
            .err()
            .map(|e| Error::storage(Failure::Lost(format!("{why}: {e}"))));
        let next = next.inspect(|engine| {
            #[cfg(target_os = "linux")]
            {
                *engine.held.lock(&engine.rt) = held;
            }
            *engine.targets.lock(&engine.rt) = targets;
        });
        self.succeed(next, &why);
        *open = false;
        drop(open);
        let sched = self.sched.lock(&self.rt).clone();
        if let Some(s) = sched {
            s.shutdown();
        }
        match (lost, refused) {
            (Some(lost), _) => Err(lost),
            (None, Some((_, reason))) => Err(reason),
            (None, None) => Ok(from..=through),
        }
    }
}

/// Returns the error a caller of `apply migrations` gets for open error `e`, of the same class:
/// a divergence and a refused program as `Invalid`, a refused migration or bundle as its
/// refusal, a missing host function as `MissingFunction` and a file that does not open or read
/// as `Storage`.
fn lifted(e: OpenError) -> Error {
    match e {
        OpenError::Diverged { version } => Error::invalid(format!(
            "migration {version} differs from version {version} of the log: the log has diverged"
        )),
        OpenError::MigrationRefused { reason, .. }
        | OpenError::RegistrationRefused { reason, .. } => reason,
        OpenError::HostFnMissing { name } => Error::Fatal {
            reason: FatalReason::MissingFunction { function: name },
        },
        e @ (OpenError::HostFnMismatch { .. } | OpenError::DowngradeRefused { .. }) => {
            Error::invalid(e.to_string())
        }
        e @ (OpenError::Locked { .. }
        | OpenError::AlreadyOpen
        | OpenError::NotFound
        | OpenError::KeyRequired
        | OpenError::WrongKey
        | OpenError::FormatTooNew { .. }
        | OpenError::FormatTooOld { .. }
        | OpenError::Corrupt { .. }
        | OpenError::PastLimits { .. }
        | OpenError::Io(_)) => Error::storage(Failure::Reopen(e)),
    }
}

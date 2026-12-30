//! The migrations an open applies beyond the file's own, and those `apply migrations` applies by
//! opening the file again.

use std::collections::{BTreeMap, BTreeSet};

use adtb_lang::check::Compiled;
use adtb_lang::limit::Account;
use adtb_lang::norm::{self, NormalProgram};
use adtb_lang::parse::parse_migration;
use adtb_lang::signature;

use crate::catalog::{self, Catalog};
use crate::mvcc::Transactions;
use crate::runtime::Runtime;
use crate::write::{self, Met};
use adtb_store::storage::{Opening, Pageless, Pager, Quarantine};

use super::cause::{Broken, Failure, corrupt};
use super::server::migration_commit_row;
use super::stop::Stops;
use super::text::{New, parse_new};
use super::{
    Engine, Error, FatalReason, Log, OpenError, Opened, Replay, TxnId, diverged, registered,
};

/// Apply the migrations of `log` beyond the file's own, each as its own schema change, stopping
/// at the first refused one or the first across which a bundle of `live` has no translation. A
/// migration failing on damage that marks the database, a constructor relation or an index is
/// refused with the quarantine of what that damage marks.
///
/// A replay holds the drops the bundles it pins hold at the last version of `log`.
pub(super) fn migrate<R: Runtime>(
    catalog: &mut Catalog,
    pager: &Pager<R>,
    txns: &Transactions<R>,
    opening: &Opening,
    log: &Log,
    live: &[registered::Live],
    replay: Option<&Replay>,
) -> Result<(), OpenError> {
    let stored = catalog.source().log().len();
    let pins = replay.map(|r| &r.pins);
    let pins = pins.filter(|p| p.values().any(|&v| v < log.migrations.len() as u64));
    // The migration at which a log does not fold refuses it below.
    let mut holds = pins
        .and_then(|pins| {
            let log = log.migrations.iter().map(String::as_str);
            Some(catalog::holds(&signature::replay(log).ok()?, pins))
        })
        .unwrap_or_default();
    let deployed = catalog.committed_deployed(pager, txns).map_err(corrupt)?;
    for (at, text) in log.migrations.iter().enumerate().skip(stored) {
        let version = catalog.source().version() + 1;
        let refused = move |reason| OpenError::MigrationRefused { version, reason };
        if pins.is_some() {
            catalog.hold(holds.remove(&version).unwrap_or_default());
        }
        let decls = catalog.source().decls().iter().map(|d| d.text.as_str());
        let new = replay
            .is_none()
            .then(|| parse_new(text, decls, parse_migration))
            .transpose()
            .map_err(|why| refused(Error::schema_refused(String::new(), vec![("", why)])))?;
        let mut account = new.map_or_else(Account::of_stored, New::into_account);
        registered::recheck(catalog, text, live, &deployed, &mut account).map_err(refused)?;
        let applied = if account.is_new() {
            let principal = super::server::owner_principal(catalog.schema()).map_err(refused)?;
            let commit = |rewrite: &catalog::Rewritten<'_>, n| {
                migration_commit_row(rewrite, n, super::OWNER_ROLE, &principal)
            };
            let author = catalog::Author {
                role: super::OWNER_ROLE,
                principal: &principal,
                commit: &commit,
                later: match log.alone {
                    true => &[],
                    false => &log.migrations[at + 1..],
                },
            };
            catalog.migrate_by(pager, txns, text, &mut account, author)
        } else {
            let held = replay.cloned().unwrap_or_default().grants;
            catalog.replay_holding(pager, txns, text, &held).map(drop)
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
            | catalog::Error::Txn(_)
            | catalog::Error::Corrupt(catalog::Rot::Orphaned(_))) => {
                quarantined(catalog, pager, txns, opening, met(&e)).map_or(corrupt(e), refused)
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
    Ok(())
}

/// Returns the damage `e`, the failure of a migration, met.
fn met(e: &catalog::Error) -> Option<Met> {
    match e {
        catalog::Error::Corrupt(catalog::Rot::Orphaned(owner)) => Some(Met::Orphan(*owner)),
        e => write::Error::from(e.clone()).met(),
    }
}

/// Map the damage the open recorded, and mark the index holding an entry `met` found naming no
/// version. Returns the refusal naming what the damage `met` is marks, each with why its mark
/// holds only in memory if it does, the database alone once it is marked; `None` when it marks
/// nothing, as a page the device failed to read does not, whatever else the mapping marked.
fn quarantined<R: Runtime>(
    catalog: &Catalog,
    pager: &Pager<R>,
    txns: &Transactions<R>,
    opening: &Opening,
    met: Option<Met>,
) -> Option<Error> {
    let structures = catalog.structures();
    let mut objects = BTreeSet::new();
    let mut failed = BTreeMap::new();
    if let Some(Met::Orphan(owner)) = met {
        let holder = structures.tree_holder(owner)?;
        for (object, kept) in pager
            .map_pageless(Pageless::Finding, holder, opening)
            .ok()?
        {
            objects.insert(object);
            failed.extend(kept.err().map(|e| (object, e)));
        }
    }
    failed.extend(super::mark_open_damage(pager, opening, catalog, txns));
    if let Some(Met::Page(page)) = met {
        objects = write::marked_by(pager, page);
    }
    if pager.database_marked() {
        objects = BTreeSet::from([Quarantine::Database]);
    }
    let objects: BTreeMap<_, _> = objects
        .into_iter()
        .map(|m| (m, failed.get(&m).copied()))
        .collect();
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
    /// Returns the log of this file's migrations before the first of `set`, then `set`, each judged
    /// alone.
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
        // A refusal of a later migration of the set must leave a version this engine opens.
        let log = Log {
            alone: true,
            ..Log::new(
                stored
                    .map(|m| m.text().to_owned())
                    .chain(set.iter().map(|(_, t)| t.clone())),
            )
        };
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
    /// naming the transaction that stayed open all the while it waited; with what `stops` it before
    /// no call runs; and with `Invalid` when a compaction switched the database or a compaction or
    /// reindex job runs; with the failure of the close's write of the query windows, the file
    /// opened again with no migration; with the refusal of the first migration refused; and with
    /// `Storage` naming the refused migration when the file does not open again after it.
    pub(super) fn switch_applying(
        &self,
        set: &[(u64, String)],
        stops: &Stops<'_>,
    ) -> Result<std::ops::RangeInclusive<u64>, Error> {
        let from = self.catalog.source().version() + 1;
        let log = self.log_with(set)?;
        let through = set.last().map_or(0, |(n, _)| *n);
        if through < from {
            return Ok(from..=through);
        }
        let mapping = self.db.mapping();
        let stop = &stops.waiting(&self.rt);
        let quiet = (self.pause_reporters(&mapping, stop))
            .and_then(|paused| Ok((paused, self.quiet(&mapping, stop)?)));
        let (_paused, open) = quiet.map_err(|e| {
            let e = match e.cause() {
                Ok(cause) => {
                    let within = (self.db.within_other())
                        .map_or_else(String::new, |(by, holds)| {
                            format!(", within the {by} under way, which {holds}")
                        });
                    return Error::invalid(format!(
                        "{cause}; `apply migrations` applied nothing{within}"
                    ));
                }
                Err(e) => e,
            };
            if self.switched() {
                Error::invalid(
                    "a compaction switched the database to its compacted file while \
                     `apply migrations` waited; it applied nothing",
                )
            } else {
                e
            }
        })?;
        self.join_finished();
        if !self.reindexing.threads.lock(&self.rt).is_empty() {
            return Err(Error::invalid(
                "a compaction or reindex job runs; `apply migrations` applied nothing",
            ));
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
        self.hand_over_scheduler(open);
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
        e @ (OpenError::HostFnMismatch { .. }
        | OpenError::DowngradeRefused { .. }
        | OpenError::NotAdmitted { .. }) => Error::invalid(e.to_string()),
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

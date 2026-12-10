//! The migrations an open applies beyond the file's own.

use std::collections::{BTreeMap, BTreeSet};

use adtb_lang::check::Compiled;
use adtb_lang::evolve::Privilege;
use adtb_lang::norm::{self, NormalProgram};
use adtb_lang::parse::parse_migration;

use crate::catalog::{self, Catalog};
use crate::faults::{self, Step};
use crate::mvcc::Transactions;
use crate::runtime::Runtime;
use crate::storage::policy::Pageless;
use crate::storage::{MarkFailure, Opening, Pager, Quarantine};
use crate::write;

use super::cause::{Broken, corrupt};
use super::text::parse_new;
use super::{Error, FatalReason, Log, OpenError, Opened, TxnId, registered};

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
            catalog.migrate(pager, txns, text)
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
            catalog::Error::Exec(e) => refused(Error::of_exec(TxnId(0), e.into_error(), |_| None)),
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
        let reason = Error::of_write(&self.db, schema, TxnId(0), refused);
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

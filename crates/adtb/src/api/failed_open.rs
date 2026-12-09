use std::collections::BTreeMap;
use std::io::ErrorKind;

use crate::catalog::{Catalog, Structures};
use crate::mvcc::Transactions;
use crate::runtime::{IoError, Runtime};
use crate::storage::policy::{self, Phase};
use crate::storage::{self, MapPoint, MarkFailure, Opening, Pager, Quarantine, Unpublished};

use super::{Engine, OpenError, corrupt, unsettled};

/// Publish `new` once `opened` holds its engine, or discard it.
pub(super) fn finish_create<R: Runtime>(
    rt: R,
    pager: &Pager<R>,
    new: &Unpublished,
    opened: Result<Engine<R>, OpenError>,
    hold: storage::Hold<'_>,
) -> Result<Engine<R>, OpenError> {
    let published = opened.and_then(|mut engine| match new.publish(pager, hold) {
        Ok(()) => Ok(engine),
        Err(e) => {
            engine.archiver = None;
            Err(failed_create(e))
        }
    });
    if published.is_err() {
        new.discard(rt, hold).map_err(failed_create)?;
    }
    published
}

/// Returns the refusal a failure of a create or of publishing its database makes.
pub(super) fn failed_create(e: storage::OpenError) -> OpenError {
    match e {
        storage::OpenError::Locked => OpenError::Locked { pid: None },
        storage::OpenError::Io(e) => OpenError::Io(host_error(e)),
        storage::OpenError::Settle(e) => unsettled(*e),
        storage::OpenError::SegmentSize(n) => OpenError::Io(std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("segment size {n} is not a positive multiple of the log block"),
        )),
        other => corrupt(other),
    }
}

/// Returns the host's error of `e`'s kind.
pub(super) fn host_error(e: IoError) -> std::io::Error {
    std::io::Error::from(match e {
        IoError::NotFound => ErrorKind::NotFound,
        IoError::Exists => ErrorKind::AlreadyExists,
        IoError::NotADirectory => ErrorKind::NotADirectory,
        IoError::Full => ErrorKind::StorageFull,
        IoError::Failed => ErrorKind::Other,
        IoError::Outside => ErrorKind::PermissionDenied,
    })
}

/// Returns the damage an open that failed may still answer `verify` over: a page that failed
/// verification on a database quarantined whole. Returns `None` while any page is unreadable,
/// but one whose damage holds the database for the open alone and the one the open is unarmed by,
/// whose failure every call but `verify` and `dump` names.
pub(super) fn open_damage<R: Runtime>(pager: &Pager<R>) -> Option<storage::PageError> {
    if !pager.database_marked() {
        return None;
    }
    let unarmed_by = match pager.unarmed() {
        Some(storage::Unarmed::Page(e)) => Some(e.pid),
        _ => None,
    };
    let open_only = |pid: storage::Pid, damage: storage::Damage| {
        pager.held_unwalked(pid).is_some_and(|holder| {
            policy::mark(policy::Fault::Page(damage), holder, Phase::Opening).open_only()
        })
    };
    let damaged: Vec<_> = pager
        .damaged()
        .into_iter()
        .filter(|&(pid, damage)| !open_only(pid, damage) && Some(pid) != unarmed_by)
        .collect();
    if damaged
        .iter()
        .any(|(_, d)| matches!(d, storage::Damage::Unreadable))
    {
        return None;
    }
    damaged
        .into_iter()
        .next()
        .map(|(pid, damage)| storage::PageError { pid, damage })
}

/// Map the damage recorded and not yet mapped during `opening` through the catalog's structures
/// and mark what holds it, then mark what the commit log's damage refusing the database whole
/// marks. A page of the catalog or commit log marks the database. A page nothing maps marks
/// nothing. A failure to write a mark is left to the next open, which maps the same records.
/// Returns each object whose mark holds only in memory, with why.
pub(super) fn mark_open_damage<R: Runtime>(
    pager: &Pager<R>,
    opening: &Opening,
    catalog: &Catalog,
    txns: &Transactions<R>,
) -> BTreeMap<Quarantine, MarkFailure> {
    let structures = catalog.structures();
    let failed = pager.map_at(
        &MapPoint::open(opening),
        |pid| structures.holders(pager, txns, pid, Phase::Opening),
        opening,
    );
    pager.map_open_cause(opening);
    failed
}

/// Map the damage recorded after `opening` failed: by the catalog's structures, else by what
/// [`Structures::unopened`] reads from the root page. Load the catalog before the mapping
/// begins, and only while a record of a page is unmapped. The commit log's damage the failed
/// attempt kept, and the reload's, refuse neither the reload nor what opens after.
pub(super) fn mark_failed_open_damage<R: Runtime>(rt: R, pager: &Pager<R>, opening: &Opening) {
    pager.end_open_attempt(opening);
    let loaded = if pager.any_record_unmapped() {
        let loaded = Catalog::load(rt, pager).ok();
        loaded.map(|(catalog, txns)| (catalog.structures(), txns))
    } else {
        None
    };
    let mut unopened = None;
    pager.map_at(
        &MapPoint::open(opening),
        |pid| match &loaded {
            Some((structures, txns)) => structures.holders(pager, txns, pid, Phase::Opening),
            None => {
                let unopened = unopened.get_or_insert_with(|| Structures::unopened(pager));
                unopened.holders(pager, pid)
            }
        },
        opening,
    );
    pager.end_open_attempt(opening);
}

//! Restore's validation as it held whole relations in memory, the oracle the bounded one is
//! checked against.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};

use adtb_lang::types::RelId;
use adtb_sys::worker::{HeldWait, OwnThread};

use crate::exec::{Priority, Val};
use crate::plan::IndexId;
use crate::runtime::Runtime;

use super::super::change::ChangeSet;
use super::super::eval::Stmt;
use super::super::grant::unbounded;
use super::super::schema::Indexed;
use super::super::violation::{Violations, Violator, shared, violate, violate_key};
use super::super::{Error, Stop};
use super::Restoring;

static WHOLE: AtomicBool = AtomicBool::new(false);

/// Make every later restore of this process validate as [`check`] does when `whole`.
pub(crate) fn choose(whole: bool) {
    WHOLE.store(whole, Ordering::Relaxed);
}

pub(super) fn chosen() -> bool {
    WHOLE.load(Ordering::Relaxed)
}

/// Write every row `read` passes into the heap of constructor `rc` as one transaction, holding
/// them all in one set.
pub(super) fn write<R: Runtime, E>(
    restoring: &Restoring<'_, R>,
    rc: (RelId, u32),
    failed: impl Fn(Error) -> E,
    read: impl FnOnce(&mut dyn FnMut(Vec<Val>) -> Result<(), E>) -> Result<(), E>,
) -> Result<(), E> {
    let mut all = BTreeSet::new();
    read(&mut |rows| {
        all.extend(rows);
        Ok(())
    })?;
    let db = restoring.db;
    let grant = db
        .admit_grant(
            Priority::AdHoc,
            db.rt.now(),
            None,
            &Stop::parking(OwnThread::held_by(HeldWait::PrivateDatabase)),
        )
        .map_err(&failed)?;
    restoring
        .write(&grant, BTreeMap::from([(rc, all)]))
        .map_err(failed)
}

/// Record the violations of each of `duplicated` and of the references and domains of every row
/// of `rels`, each relation's rows held whole.
pub(super) fn check<R: Runtime>(
    stmt: &Stmt<'_, R>,
    duplicated: &[(RelId, IndexId, &Indexed, &str)],
    rels: &[RelId],
    viol: &mut Violations,
) -> Result<(), Error> {
    for &(r, id, ix, name) in duplicated {
        duplicates(stmt, r, id, ix, name, viol)?;
    }
    for r in rels {
        let mut set = ChangeSet::new(&unbounded());
        for (_, row) in stmt.rows(*r, None)? {
            set.insert(*r, row)?;
        }
        stmt.check_rows(&set, viol)?;
    }
    Ok(())
}

/// Record the violation of unique index `id`, `ix`, of `rel`, holding the key or unique `name`:
/// each key two rows share for its key index, else each pair of rows that share one of its keys.
fn duplicates<R: Runtime>(
    stmt: &Stmt<'_, R>,
    rel: RelId,
    id: IndexId,
    ix: &Indexed,
    name: &str,
    viol: &mut Violations,
) -> Result<(), Error> {
    let r = stmt.rel(rel);
    let stored = &stmt.db.bindings.indexes()[&id];
    let of: Vec<u32> = stored.ctors.values().copied().collect();
    let types = stmt.store.key_types(id)?;
    let mut groups: BTreeMap<Vec<u8>, BTreeMap<Val, Val>> = BTreeMap::new();
    for (c, row) in stmt.rows(rel, Some(&of))? {
        let at = stmt.stored(r.ctors[c as usize].heap, &row)?;
        if let Some(key) = ix.keys.key(c, &at, &types)? {
            let group = groups
                .entry(stored.index.schema().encode(&key)?)
                .or_default();
            if id == r.key_index {
                group.insert(row.clone(), row);
            } else {
                group.insert(stmt.key_of(rel, &row)?, row);
            }
        }
    }
    groups.retain(|_, g| g.len() > 1);
    if id == r.key_index {
        for row in groups.values().filter_map(|g| g.values().next()) {
            violate_key(viol, name, rel, stmt.key_of(rel, row)?)?;
        }
    } else {
        violate(
            viol,
            Violator::Unique(id),
            name,
            &r.elem,
            shared(groups.values()),
        )?;
    }
    Ok(())
}

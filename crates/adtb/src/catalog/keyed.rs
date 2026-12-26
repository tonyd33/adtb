//! The engine's keyed storage: the deployment facts and kept rows, held as rows of the roots
//! heap, each under a key that two writers of conflict over. They are engine-internal: no
//! system relation holds them, and no format or engine hash names them.

use std::fmt;

use crate::heap::{Flags, Version};
use crate::mvcc::{Conflict, Hold, Logged, On, Probe, Reader, Transactions, Write, Xid};
use crate::runtime::Runtime;
use adtb_store::storage::Pager;

use super::Error;
use super::deployment::Fact;
use super::roots::RootsRow;
use super::roots_heap::Roots;

/// A running transaction of the write path, as keyed storage writes in it: its id and the hold
/// of its snapshot.
#[derive(Clone, Copy)]
pub(crate) struct Writer<'a> {
    hold: &'a Hold,
    x: Xid,
}

impl fmt::Debug for Writer<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Writer")
            .field("x", &self.x)
            .finish_non_exhaustive()
    }
}

impl<'a> Writer<'a> {
    /// Returns the writer of transaction `x`, whose snapshot `hold` holds.
    pub(crate) fn new(hold: &'a Hold, x: Xid) -> Writer<'a> {
        Writer { hold, x }
    }
}

/// What two writers of keyed storage conflict over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Key {
    /// The mark that the file records family owners: one key for every deploy, so any two
    /// deploys that write it conflict.
    Marked,
    Family(String),
    Registered(i64),
    Expired(i64),
    /// The kept rows of the relation of this catalog id.
    Kept(i64),
}

impl Key {
    /// Returns what a conflict over this key is on.
    fn on(&self) -> On {
        match self {
            Key::Marked | Key::Family(_) | Key::Registered(_) | Key::Expired(_) => On::Deployment,
            Key::Kept(relation) => On::Kept(*relation),
        }
    }
}

impl RootsRow {
    /// Returns the key this row is stored under, `None` for a row of no keyed storage.
    pub(super) fn key(&self) -> Option<Key> {
        match self {
            RootsRow::Deployment(Fact::Deployed) => Some(Key::Marked),
            RootsRow::Deployment(Fact::Family(family, _)) => Some(Key::Family(family.clone())),
            RootsRow::Deployment(Fact::Registered(bundle, _)) => Some(Key::Registered(*bundle)),
            RootsRow::Deployment(Fact::Expired(bundle, _)) => Some(Key::Expired(*bundle)),
            RootsRow::Kept { relation, .. } => Some(Key::Kept(*relation)),
            RootsRow::HeapRoot { .. }
            | RootsRow::IndexRoot { .. }
            | RootsRow::OrderKey { .. }
            | RootsRow::Migration { .. }
            | RootsRow::HistoryHeap { .. }
            | RootsRow::HistoryIndex { .. }
            | RootsRow::Held { .. }
            | RootsRow::Dormant { .. } => None,
        }
    }
}

/// Make each of `keys` in turn hold the rows `next` returns, given its position and the rows it
/// holds at the snapshot of `w` with the writes of `w` and those made for the keys before it.
///
/// Fail with a conflict when another transaction that is running, or that committed after the
/// snapshot of `w`, wrote a row of one of `keys`.
pub(super) fn put<R: Runtime>(
    pager: &Pager<R>,
    txns: &Transactions<R>,
    roots: &Roots,
    w: Writer<'_>,
    keys: &[Key],
    mut next: impl FnMut(usize, &[RootsRow]) -> Vec<RootsRow>,
) -> Result<(), Error> {
    if keys.is_empty() {
        return Ok(());
    }
    let reader = txns.reader(pager, w.hold, Some(w.x));
    let held = seen(pager, &reader, roots, w.x, keys)?;
    let mut after: Vec<RootsRow> = held.iter().map(|(_, row)| row.clone()).collect();
    for (i, key) in keys.iter().enumerate() {
        let of: Vec<RootsRow> = after
            .extract_if(.., |r| r.key().as_ref() == Some(key))
            .collect();
        after.extend(next(i, &of));
    }
    for (v, row) in &held {
        if after.contains(row) {
            continue;
        }
        roots.delete_version(pager, v, w.x)?;
    }
    let fresh = (after.into_iter()).filter(|r| !held.iter().any(|(_, h)| h == r));
    roots.insert(pager, txns, w.x, &roots.admit(fresh)?)?;
    unrivalled(pager, &reader, roots, w.x, keys)
}

/// Make the rows of `key` that `part` holds `rows`, leaving its other rows as they are, given
/// the rows it holds at the snapshot of `w` with the writes of `w`.
///
/// Fail with a conflict as [`put`] does.
pub(super) fn put_part<R: Runtime>(
    pager: &Pager<R>,
    txns: &Transactions<R>,
    roots: &Roots,
    w: Writer<'_>,
    key: &Key,
    part: impl Fn(&RootsRow) -> bool,
    rows: Vec<RootsRow>,
) -> Result<(), Error> {
    let reader = txns.reader(pager, w.hold, Some(w.x));
    let keys = std::slice::from_ref(key);
    let held = seen(pager, &reader, roots, w.x, keys)?;
    let held: Vec<(Version, RootsRow)> = held.into_iter().filter(|(_, r)| part(r)).collect();
    for (v, row) in &held {
        if !rows.contains(row) {
            roots.delete_version(pager, v, w.x)?;
        }
    }
    let fresh = rows
        .into_iter()
        .filter(|r| !held.iter().any(|(_, h)| h == r));
    roots.insert(pager, txns, w.x, &roots.admit(fresh)?)?;
    unrivalled(pager, &reader, roots, w.x, keys)
}

/// Returns each version of one of `keys` in `roots` that `reader` sees, with its row. Fail with a
/// conflict when a transaction other than `x` deletes one and is running or committed after
/// the snapshot of `reader`.
fn seen<R: Runtime>(
    pager: &Pager<R>,
    reader: &Reader<Logged<R>>,
    roots: &Roots,
    x: Xid,
    keys: &[Key],
) -> Result<Vec<(Version, RootsRow)>, Error> {
    let heap = roots.id();
    'scan: loop {
        let mut out = Vec::new();
        for (v, row) in roots.versions(pager)? {
            let Some(key) = row.key().filter(|k| keys.contains(k)) else {
                continue;
            };
            let Some(seen) = v.looked_up(pager, reader.sees(&v.header.writers))? else {
                continue 'scan;
            };
            if !seen.visible() {
                continue;
            }
            let checked = reader.check_write(x, &v.header.writers, heap);
            match v.looked_up(pager, checked)? {
                None => continue 'scan,
                Some(Write::Proceed) => out.push((v, row)),
                Some(Write::Wait(other)) => {
                    return Err(Error::Conflict(
                        Conflict::running(heap, other).over(key.on()),
                    ));
                }
                Some(Write::Fail(f)) => return Err(Error::Conflict(f.over(key.on()))),
            }
        }
        return Ok(out);
    }
}

/// Fail with a conflict when a version of one of `keys` in `roots` was written by a transaction other
/// than `x` that is running or committed after the snapshot of `reader`.
fn unrivalled<R: Runtime>(
    pager: &Pager<R>,
    reader: &Reader<Logged<R>>,
    roots: &Roots,
    x: Xid,
    keys: &[Key],
) -> Result<(), Error> {
    let heap = roots.id();
    'scan: loop {
        for (v, row) in roots.versions(pager)? {
            let Some(key) = row.key().filter(|k| keys.contains(k)) else {
                continue;
            };
            let taken_back = v.flags.contains(Flags::TAKEN_BACK);
            let probed = reader.probe_unique(x, &v.header.writers, taken_back, heap);
            match v.looked_up(pager, probed)? {
                None => continue 'scan,
                Some(Probe::Skip | Probe::Conflict) => {}
                Some(Probe::Wait(other)) => {
                    return Err(Error::Conflict(
                        Conflict::running(heap, other).over(key.on()),
                    ));
                }
                Some(Probe::Fail(f)) => return Err(Error::Conflict(f.over(key.on()))),
            }
        }
        return Ok(());
    }
}

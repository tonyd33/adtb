//! The write of a restore's rows without checks, and the one check of the whole database after.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use adtb_lang::schema::Generator;
use adtb_lang::types::RelId;
use adtb_sys::worker::{HeldWait, OwnThread};

use crate::btree::BTree;
use crate::catalog::{Catalog, Denial, Denier, Within};
use crate::exec::Val;
use crate::heap::Abandons;
use crate::plan::IndexId;
use crate::runtime::Runtime;
use adtb_store::storage::Pid;

use super::admit::Admitted;
use super::change::ChangeSet;
use super::eval::Stmt;
use super::grant::unbounded;
use super::reindex::Scan;
use super::schema::Indexed;
use super::violation::{Violations, Violator, refuse, violate, violate_key};
use super::{Broken, Database, Error, Recorded, Rows, Stop, Txn};

/// The bytes of rows, by [`Val::size`], past which a restore commits the rows it holds.
const WRITTEN: usize = 64 << 10;

/// The database a restore fills.
#[derive(Debug)]
pub(crate) struct Restoring<'d, R: Runtime> {
    db: &'d Database<R>,
}

impl<R: Runtime> Database<R> {
    /// Returns the handle that writes rows into this database without checking them.
    ///
    /// Precondition: the caller is a restore, nothing else holds this database, and no reader
    /// may open it before [`Restoring::validate`] succeeds.
    pub(crate) fn admit_restored_rows(&self) -> Restoring<'_, R> {
        Restoring { db: self }
    }
}

impl<R: Runtime> Abandons for Restoring<'_, R> {}

impl<R: Runtime> Restoring<'_, R> {
    /// Write each row `read` passes to its callback into the heap of constructor `ctor` of `rel`,
    /// once however often it is passed, checking only its size and entering no index entry.
    /// Hold an eighth of a grant of the rows in memory and the rest in sorted runs of a spill
    /// file, and commit them in transactions of about `WRITTEN` bytes each.
    pub(crate) fn write_distinct<E>(
        &self,
        rel: RelId,
        ctor: u32,
        failed: impl Fn(Error) -> E,
        read: impl FnOnce(&mut dyn FnMut(Vec<Val>) -> Result<(), E>) -> Result<(), E>,
    ) -> Result<(), E> {
        #[cfg(test)]
        if whole::chosen() {
            return whole::write(self, (rel, ctor), failed, read);
        }
        let db = self.db;
        let grant = db
            .admit_grant(
                crate::exec::Priority::AdHoc,
                db.rt.now(),
                None,
                &Stop::parking(OwnThread::held_by(HeldWait::PrivateDatabase)),
            )
            .map_err(&failed)?;
        let spill = crate::exec::Spill::new(
            db.pager.drives(),
            grant.clone(),
            usize::MAX,
            crate::exec::Stop::default(),
        );
        let mut sorted = crate::exec::Distinct::new(&grant);
        read(&mut |rows| {
            rows.into_iter()
                .try_for_each(|row| sorted.insert(row, &spill))
                .map_err(|e| failed(e.into()))
        })?;
        let mut merged = sorted.merge(&spill).map_err(|e| failed(e.into()))?;
        let mut rows = BTreeSet::new();
        let mut held = 0;
        loop {
            let next = merged.pop().map_err(|e| failed(e.into()))?;
            if !rows.is_empty() && (next.is_none() || held >= WRITTEN) {
                let rows = BTreeMap::from([((rel, ctor), std::mem::take(&mut rows))]);
                self.write(&grant, rows).map_err(&failed)?;
                held = 0;
            }
            let Some(row) = next else {
                return Ok(());
            };
            held += row.size();
            rows.insert(row);
        }
    }

    /// Write `rows` into their heaps as one committed transaction under `grant`, checking only
    /// their sizes and entering no index entry.
    fn write(&self, grant: &Arc<crate::exec::Grant>, rows: Rows) -> Result<(), Error> {
        let tx = self.db.begin()?;
        let stmt = Stmt::reader(self.db, &tx, grant.clone());
        let mut set = ChangeSet::new(&unbounded());
        let written = rows
            .into_iter()
            .flat_map(|((r, _), rows)| rows.into_iter().map(move |row| (r, row)))
            .try_for_each(|(r, row)| set.insert(r, row))
            .and_then(|()| stmt.check_sizes(set))
            .and_then(|set| self.insert(&stmt, &tx, &set));
        drop(stmt);
        match written {
            Ok(()) => self.db.commit(tx, Recorded::Restore).map(drop),
            Err(e) => Err(self.db.abandoned(tx, e)),
        }
    }

    fn insert(&self, stmt: &Stmt<'_, R>, tx: &Txn, set: &Admitted) -> Result<(), Error> {
        let db = self.db;
        let xid = tx.writer()?;
        let mut most: BTreeMap<RelId, i64> = BTreeMap::new();
        for ((r, c), row) in set.plus() {
            let heap = stmt.rel(*r).ctors[*c as usize].heap;
            let stored = stmt.stored(heap, row)?;
            let h = &db.bindings.heaps()[&heap].heap;
            let mut judge = db.session.txns.judge_now(&db.pager, h.id().get());
            h.insert_pruning(&db.pager, xid, &stored, &mut judge)
                .kept(self)?;
            if let Val::Int(k) = stmt.key_of(*r, row)? {
                let m = most.entry(*r).or_insert(k);
                *m = (*m).max(k);
            }
        }
        for (r, k) in most {
            let rel = stmt.rel(r);
            if rel.generate == Some(Generator::Sequence) && rel.single_key {
                db.advance_sequence(r, k)?;
            }
        }
        Ok(())
    }

    /// Build every index of each of `rels` from its heaps, then check every key, unique,
    /// reference, domain, and constraint and check of `catalog`, once over the whole database.
    ///
    /// Fail with the violation of least name, as a statement does. A constraint reads the change
    /// as empty: `inserted` and `deleted` are empty and `prior` is the relation.
    pub(crate) fn validate(self, catalog: &Catalog, rels: &[RelId]) -> Result<(), Error> {
        let db = self.db;
        let mut duplicated = Vec::new();
        for r in rels {
            for (id, ix) in &db.rels[r].indexes {
                if let Some(name) = self.build(*r, *id, ix)? {
                    duplicated.push((*r, *id, ix, name));
                }
            }
        }
        let mut viol = Violations::new(&unbounded());
        let tx = db.begin_read()?;
        let checked = db
            .admit_grant(
                crate::exec::Priority::AdHoc,
                tx.began(),
                None,
                &Stop::parking(OwnThread::held_by(HeldWait::PrivateDatabase)),
            )
            .map(|grant| Stmt::reader(db, &tx, grant))
            .and_then(|stmt| {
                #[cfg(test)]
                if whole::chosen() {
                    return whole::check(&stmt, &duplicated, rels, &mut viol)
                        .and_then(|()| self.check_denials(catalog, &stmt, &mut viol));
                }
                duplicated
                    .iter()
                    .try_for_each(|&(r, id, ix, name)| {
                        duplicates(&stmt, r, id, ix, name, &mut viol)
                    })
                    .and_then(|()| check_rows(&stmt, rels, &mut viol))
                    .and_then(|()| self.check_denials(catalog, &stmt, &mut viol))
            });
        db.abort_returning(tx, checked)?;
        refuse(viol)
    }

    /// Build index `id` of `rel` from its heaps into its tree. Returns the name of the key or
    /// unique it holds when two rows share one of its keys, the tree then built without that
    /// check.
    ///
    /// Precondition: the index's tree holds only its root.
    fn build<'i>(
        &self,
        rel: RelId,
        id: IndexId,
        ix: &'i Indexed,
    ) -> Result<Option<&'i str>, Error> {
        let db = self.db;
        let grant = db.admit_grant(
            crate::exec::Priority::Background,
            db.rt.now(),
            None,
            &Stop::parking(OwnThread::held_by(HeldWait::PrivateDatabase)),
        )?;
        let scan = Scan::new(db, &db.rels[&rel], id, ix, grant)?;
        let stop = || false;
        let owner = db.bindings.indexes()[&id].index.tree().owner();
        let build = |unique, made: &mut Vec<Pid>| {
            let tx = db.begin_read()?;
            let runs = scan.runs(None, Some(&tx));
            let runs = db.abort_returning(tx, runs)?;
            BTree::bulk(
                &db.pager,
                owner,
                scan.merged(runs, unique, &stop)?,
                made,
                &stop,
            )
        };
        let unique = ix.unique.as_deref();
        let mut made = Vec::new();
        let (built, duplicated) = match build(unique.is_some(), &mut made) {
            Ok(built) => (built, None),
            Err(Error::Internal(b)) if matches!(*b, Broken::DuplicateKey(_)) => {
                db.free_built(owner, &made);
                (build(false, &mut Vec::new())?, unique)
            }
            Err(e) => return Err(e),
        };
        let held = db.latches[&id].lock(&db.rt);
        held.index().take_over(&db.pager, built, None)?;
        Ok(duplicated)
    }

    /// Check every constraint and check of `catalog` over the empty change.
    fn check_denials(
        &self,
        catalog: &Catalog,
        stmt: &Stmt<'_, R>,
        viol: &mut Violations,
    ) -> Result<(), Error> {
        let db = self.db;
        let within = Within::Grant(stmt.grant().clone(), db.options);
        let denials = |of: &Denier, _: &BTreeSet<RelId>| matches!(of, Denier::Denial { .. });
        catalog.denied(&stmt.store, &db.normal, &within, denials, |d| match d {
            Denial::Violated { of, rows, ty } => {
                let violator = match &of {
                    Denier::Denial { of, .. } => Violator::Denial(*of),
                    Denier::Domain { of, .. } => Violator::Domain(*of),
                };
                violate(viol, violator, of.name(), &ty, rows)
            }
            Denial::Failed { error, .. } => Err(Error::Exec(error)),
            Denial::Damaged(e) => Err(e.into()),
        })
    }
}

/// Check the references and domains of every row of `rels`, a morsel of rows at a time.
fn check_rows<R: Runtime>(
    stmt: &Stmt<'_, R>,
    rels: &[RelId],
    viol: &mut Violations,
) -> Result<(), Error> {
    let morsel = stmt.db.options.morsel_rows.max(1);
    for r in rels {
        let mut set = ChangeSet::new(&unbounded());
        let mut held = 0;
        stmt.each_row(*r, None, |_, row| -> Result<(), Error> {
            set.insert(*r, row)?;
            held += 1;
            if held == morsel {
                stmt.check_rows(&set, viol)?;
                (set, held) = (ChangeSet::new(&unbounded()), 0);
            }
            Ok(())
        })?;
        stmt.check_rows(&set, viol)?;
    }
    Ok(())
}

/// Record the violation of unique index `id`, `ix`, of `rel`, holding the key or unique `name`:
/// each key two rows share for its key index, else each row sharing one of its keys with a row of
/// another key.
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
    let mut keyed = Keyed::new(stmt.db, stmt.grant());
    stmt.each_row(rel, Some(&of), |c, row| -> Result<(), Error> {
        let at = stmt.stored(r.ctors[c as usize].heap, &row)?;
        if let Some(key) = ix.keys.key(c, &at, &types)? {
            let encoded = stored.index.schema().encode(&key)?;
            let ord = if id == r.key_index {
                row.clone()
            } else {
                stmt.key_of(rel, &row)?
            };
            keyed.insert(encoded, ord, row)?;
        }
        Ok(())
    })?;
    keyed.shared(|rows| {
        if id == r.key_index {
            violate_key(viol, name, rel, stmt.key_of(rel, &rows[0].1)?)
        } else {
            let rows = rows.into_iter().map(|(_, row)| row);
            violate(viol, Violator::Unique(id), name, &r.elem, rows)
        }
    })
}

/// Rows by the encoded key of an index, each with its order, held in key order in a spilling set:
/// an eighth of a grant in memory and the rest in sorted runs of a spill file.
pub(super) struct Keyed<R: Runtime> {
    spill: crate::exec::Spill<R>,
    sorted: crate::exec::Distinct,
}

impl<R: Runtime> Keyed<R> {
    pub(super) fn new(db: &Database<R>, grant: &Arc<crate::exec::Grant>) -> Keyed<R> {
        Keyed {
            spill: crate::exec::Spill::new(
                db.pager.drives(),
                grant.clone(),
                usize::MAX,
                crate::exec::Stop::default(),
            ),
            sorted: crate::exec::Distinct::new(grant),
        }
    }

    /// Hold `row`, of order `ord`, under the encoded key `key`.
    pub(super) fn insert(&mut self, key: Vec<u8>, ord: Val, row: Val) -> Result<(), Error> {
        let entry = Val::record(vec![Val::Bytes(key.into()), ord, row]);
        Ok(self.sorted.insert(entry, &self.spill)?)
    }

    /// Call `each` with the rows of each key that rows of two orders or more hold, in key order:
    /// the least row of each order, with its order, in order. Hold the rows of one key at a time.
    pub(super) fn shared(
        self,
        mut each: impl FnMut(Vec<(Val, Val)>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut merged = self.sorted.merge(&self.spill)?;
        let mut group: Vec<(Val, Val)> = Vec::new();
        let mut at: Option<Val> = None;
        loop {
            let next = merged.pop()?;
            let parts = next.as_ref().map(|v| match v {
                Val::Record(fs) => (fs[0].clone(), fs[1].clone(), fs[2].clone()),
                v => unreachable!("a duplicate's entry is a record: {v:?}"),
            });
            if parts.as_ref().map(|(k, _, _)| k) != at.as_ref() {
                if group.len() > 1 {
                    each(std::mem::take(&mut group))?;
                }
                group.clear();
                at = parts.as_ref().map(|(k, _, _)| k.clone());
            }
            let Some((_, ord, row)) = parts else {
                return Ok(());
            };
            if group.last().is_none_or(|(last, _)| *last != ord) {
                group.push((ord, row));
            }
        }
    }
}

#[cfg(test)]
#[path = "restore_whole.rs"]
pub(crate) mod whole;

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// Add to `out` each source file under `dir` that names the unchecked write's constructor, by its
    /// path under `root`, with the number of times it does.
    fn callers(root: &Path, dir: &Path, out: &mut Vec<(String, usize)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                callers(root, &path, out);
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let n = text.matches(concat!("admit_restored_rows", "(")).count();
            if n > 0 {
                let name = path.strip_prefix(root).unwrap().to_string_lossy();
                out.push((name.replace('\\', "/"), n));
            }
        }
    }

    #[test]
    fn only_a_restore_writes_rows_unchecked() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found = Vec::new();
        callers(&root, &root, &mut found);
        found.sort();
        let expected = [("api/dump.rs", 1), ("write/restore.rs", 1)];
        assert_eq!(expected.map(|(p, n)| (p.to_owned(), n)).to_vec(), found);
    }
}

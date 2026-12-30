//! A test's rewrite of the rows of `catalog::migrations` and of the roots, as damage that keeps
//! every page whole or an earlier build leaves them.

#[cfg(test)]
use std::collections::BTreeSet;

use crate::key::Value;
use crate::mvcc::{Scope, Transactions};
use crate::runtime::Runtime;
use adtb_store::storage::Pager;

use super::codec::{Codec, MigrationRow, SettingRow};
use super::{Catalog, Change, Error, Hash, Migrating, Snapshot, delete_rows, read};
#[cfg(test)]
use super::{
    ROOTS,
    indexed::HeldIndex,
    readers::{Kind, Pending},
    roots::RootsRow,
};
use crate::exec;

impl Catalog {
    /// Replace the hash the row of version `version` of `catalog::migrations` holds by `hash`, or
    /// delete the row when `hash` is `None`, as one committed transaction.
    ///
    /// Fail with [`super::Rot::NoMigration`] when no row has that version.
    pub(crate) fn restamp<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        version: u64,
        hash: Option<Hash>,
    ) -> Result<(), Error> {
        let change = Change::begin(pager, txns, Scope::Every)?;
        match self.restamp_in(change.writes(), version, hash) {
            Ok(()) => {
                let landed = change.commit()?;
                self.end_landed(pager, txns, landed);
                Ok(())
            }
            Err(e) => Err(change.abandon(e)),
        }
    }

    /// Delete the row of setting `name` from `catalog::settings`, as one committed transaction.
    /// Returns whether it held one.
    pub(crate) fn unseed<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        name: &str,
    ) -> Result<bool, Error> {
        let schema = self.schema();
        let r = Codec::<SettingRow>::new(schema).relation();
        let ctors = schema.ty(schema.relation(r).elem_def).ctors();
        let change = Change::begin(pager, txns, Scope::Every)?;
        let m = change.writes();
        let deleted = self.rows(&Snapshot::of(m), r).and_then(|rows| {
            let found = rows
                .into_iter()
                .find(|(c, _)| ctors[*c as usize].name == name);
            found.map_or(Ok(false), |(c, row)| {
                delete_rows(m, self.heap(r, c), &[row]).map(|()| true)
            })
        });
        match deleted {
            Ok(deleted) => {
                let landed = change.commit()?;
                self.end_landed(pager, txns, landed);
                Ok(deleted)
            }
            Err(e) => Err(change.abandon(e)),
        }
    }

    /// Delete the root of each index a pending drop keeps, as one committed transaction.
    #[cfg(test)]
    pub(crate) fn unroot<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
    ) -> Result<(), Error> {
        let of = |p: &Pending| match &p.kind {
            Kind::Unique(index) | Kind::Key { index, .. } => self.indexes.get(index),
            Kind::Constraint(_) | Kind::Check(_) => None,
        };
        let kept = self.readers.pending.iter().filter_map(of);
        let gone: Vec<RootsRow> = kept.map(HeldIndex::root).collect();
        let change = Change::begin(pager, txns, Scope::Heaps(BTreeSet::from([ROOTS])))?;
        self.roots.delete(change.writes(), &gone)?;
        let landed = change.commit()?;
        self.end_landed(pager, txns, landed);
        Ok(())
    }

    fn restamp_in<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        version: u64,
        hash: Option<Hash>,
    ) -> Result<(), Error> {
        let codec = Codec::<MigrationRow>::new(self.schema());
        let r = codec.relation();
        let mut found = None;
        for (c, row) in self.rows(&Snapshot::of(m), r)? {
            if codec.decode(c, &row)?.version() == version {
                found = Some((c, row));
            }
        }
        let missing = || read::no_migration(self.schema(), self.heap(r, 0), version);
        let (c, row) = found.ok_or_else(missing)?;
        delete_rows(m, self.heap(r, c), std::slice::from_ref(&row))?;
        let Some(hash) = hash else {
            return Ok(());
        };
        let at = exec::row(self.schema(), r, c)
            .iter()
            .position(|(n, _)| n == "hash")
            .expect("a row of catalog::migrations has a hash");
        let mut restamped = row;
        restamped[at] = Value::Bytes(hash.to_vec());
        self.insert(m, r, c, &restamped)
    }
}

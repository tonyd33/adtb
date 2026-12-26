use std::collections::BTreeMap;

use adtb_lang::ids::CatIndexId;
use adtb_lang::types::RelId;

use crate::key::{Entry, Tid, Value};
use crate::runtime::Runtime;

use super::admit::{Admitted, Entering, Keyed};
use super::ids::{ctor_id, ctor_index, relation, stored};
use super::indexed::HeldIndex;
use super::keying::row_key;
use super::{Catalog, Error, Migrating};

impl Catalog {
    /// Insert `row` of constructor `c` into relation `r` as `m.x`, with an entry in every index
    /// over `c`, once [`Catalog::admitted`] admits it.
    pub(super) fn insert<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        r: RelId,
        c: u32,
        row: &[Value],
    ) -> Result<(), Error> {
        self.insert_one(m, r, c, row).map(drop)
    }

    /// Insert `row` as [`Catalog::insert`] does. Returns the TID of its version.
    pub(super) fn insert_one<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        r: RelId,
        c: u32,
        row: &[Value],
    ) -> Result<Tid, Error> {
        let (r, c, rows) = self.admitted(m.pager, r, c, [row])?.parts();
        let mut at = None;
        self.insert_ctor(m, r, c, rows.into_iter().map(Ok), |tid| at = Some(tid))?;
        Ok(at.expect("an admitted row is inserted"))
    }

    /// Insert `rows` as `m.x`, each constructor relation's in order, with an entry in every index
    /// over its constructor. Each row is encoded as its heap takes it.
    ///
    /// Panics:
    /// - `rows` holds a relation or constructor this catalog's schema lacks.
    pub(super) fn insert_all<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        rows: &Admitted,
    ) -> Result<(), Error> {
        for (&rid, ctors) in rows.rows() {
            let r =
                relation(self.schema(), rid).expect("admitted rows are of the catalog's relations");
            for (&cid, rows) in ctors {
                let c = ctor_index(self.schema(), r, cid).expect("a constructor of the relation");
                let heap = self.heap(r, c);
                let keyed = rows.iter().map(|row| {
                    let mut keys = Vec::new();
                    for HeldIndex {
                        spec,
                        index,
                        keys: k,
                    } in self.indexes.of(r)
                    {
                        if let Some(key) = row_key(k, index.schema(), c, row)? {
                            keys.push((spec.id, key));
                        }
                    }
                    Ok(Keyed {
                        row: heap.encoded(row)?,
                        keys,
                    })
                });
                self.insert_ctor(m, r, c, keyed, |_| {})?;
            }
        }
        Ok(())
    }

    /// Insert `rows` as `m.x`, in order, with an entry in every index over their constructor.
    ///
    /// Precondition: this catalog admitted `rows`.
    pub(super) fn insert_entering<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        rows: Entering,
    ) -> Result<(), Error> {
        let (r, c, rows) = rows.parts();
        self.insert_ctor(m, r, c, rows.into_iter().map(Ok), |_| {})
    }

    /// Insert the rows of `parts`, all of relation `r`, as `m.x`, each constructor relation's in
    /// order, and fill each index over `r` with their entries at once.
    ///
    /// Fail with the index's [`crate::btree::Error::NotEmpty`] when an index over `r` holds an entry.
    ///
    /// Preconditions: this catalog admitted `parts`, `m` made every heap and index of `r`, and each
    /// heap holds nothing yet.
    ///
    /// Panics:
    /// - `parts` holds a relation other than `r`.
    pub(super) fn insert_filling<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        r: RelId,
        parts: Vec<Entering>,
    ) -> Result<(), Error> {
        let mut entries: BTreeMap<CatIndexId, Vec<Entry>> = BTreeMap::new();
        for part in parts {
            let (of, c, rows) = part.parts();
            assert_eq!(r, of, "a filled part is of `r`");
            let ctor = stored(ctor_id(self.schema(), r, c));
            let keyed = rows.into_iter().map(|k| Ok((k.row, k.keys)));
            m.insert_all(self.heap(r, c), keyed, |keys, tid| {
                for (id, key) in keys {
                    (entries.entry(id).or_default()).push(Entry { key, ctor, tid });
                }
                Ok(())
            })?;
        }
        for HeldIndex { spec, index, .. } in self.indexes.of(r) {
            index.fill(m.pager, entries.get(&spec.id).map_or(&[], Vec::as_slice))?;
        }
        Ok(())
    }

    /// Insert `rows` of constructor `c` of relation `r` as `m.x`, with the entries their keys
    /// give, passing the TID of each version to `placed`.
    fn insert_ctor<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        r: RelId,
        c: u32,
        rows: impl Iterator<Item = Result<Keyed, Error>>,
        mut placed: impl FnMut(Tid),
    ) -> Result<(), Error> {
        let ctor = stored(ctor_id(self.schema(), r, c));
        let keyed = rows.map(|k| k.map(|k| (k.row, k.keys)));
        m.insert_all(self.heap(r, c), keyed, |keys, tid| {
            placed(tid);
            for (id, key) in keys {
                let index = &self.indexes[&id].index;
                let fresh = index.insert(m.pager, &Entry { key, ctor, tid })?;
                assert!(fresh, "a new row's entry is not in its index yet");
            }
            Ok(())
        })
    }
}

use adtb_lang::types::RelId;

use crate::key::{Entry, Tid, Value};
use crate::runtime::Runtime;

use super::admit::Admitted;
use super::ids::{ctor_id, ctor_index, relation, stored};
use super::indexed::HeldIndex;
use super::keying::row_key;
use super::{Catalog, Error, Migrating};

/// A row and the entry each index over its constructor takes for it, by `I` naming the index.
struct Keyed<I, T> {
    row: T,
    entries: Vec<(I, Vec<Value>)>,
}

impl<I, T: AsRef<[Value]>> AsRef<[Value]> for Keyed<I, T> {
    fn as_ref(&self) -> &[Value] {
        self.row.as_ref()
    }
}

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
        self.insert_all(m, &self.admitted(m.pager, r, c, [row.to_vec()])?)
    }

    /// Insert `row` of constructor `c` into relation `r` as `m.x`, with an entry in every index
    /// over `c`, once [`Catalog::admitted`] admits it. Returns the TID of its version.
    pub(super) fn insert_one<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        r: RelId,
        c: u32,
        row: &[Value],
    ) -> Result<Tid, Error> {
        let admitted = self.admitted(m.pager, r, c, [row.to_vec()])?;
        let mut at = None;
        for rows in admitted.rows().values().flat_map(|ctors| ctors.values()) {
            self.insert_ctor(m, r, c, rows, &mut |tid| at = Some(tid))?;
        }
        Ok(at.expect("an admitted row is inserted"))
    }

    /// Insert `rows` as `m.x`, each constructor relation's in order, with an entry in every index
    /// over its constructor.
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
                self.insert_ctor(m, r, c, rows, &mut |_| {})?;
            }
        }
        Ok(())
    }

    /// Insert the rows of `parts`, all of relation `r`, as `m.x`, each constructor relation's in
    /// order, and fill each index over `r` with their entries at once.
    ///
    /// Fail with the index's [`crate::btree::Error::NotEmpty`] when an index over `r` holds an entry.
    ///
    /// Preconditions: `m` made every heap and index of `r`, and each heap holds nothing yet.
    ///
    /// Panics:
    /// - `parts` holds a relation other than `r`, or a constructor this catalog's schema lacks.
    pub(super) fn insert_filling<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        r: RelId,
        parts: &[Admitted],
    ) -> Result<(), Error> {
        let held: Vec<_> = self.indexes.of(r).collect();
        let mut entries: Vec<Vec<Entry>> = vec![Vec::new(); held.len()];
        for (&rid, ctors) in parts.iter().flat_map(Admitted::rows) {
            assert_eq!(
                Some(r),
                relation(self.schema(), rid),
                "a filled part is of `r`"
            );
            for (&cid, rows) in ctors {
                let c = ctor_index(self.schema(), r, cid).expect("a constructor of the relation");
                let ctor = stored(cid);
                let keyed = rows.iter().map(|row| {
                    let mut keys = Vec::new();
                    for (i, HeldIndex { index, keys: k, .. }) in held.iter().enumerate() {
                        if let Some(key) = row_key(k, index.schema(), c, row)? {
                            keys.push((i, key));
                        }
                    }
                    Ok(Keyed { row, entries: keys })
                });
                m.insert_all(self.heap(r, c), keyed, |k, tid| {
                    for (i, key) in k.entries {
                        entries[i].push(Entry { key, ctor, tid });
                    }
                    Ok(())
                })?;
            }
        }
        for (HeldIndex { index, .. }, of) in held.iter().zip(&entries) {
            index.fill(m.pager, of)?;
        }
        Ok(())
    }

    /// Insert `rows` of constructor `c` of relation `r` as `m.x`, with an entry in every index
    /// over `c`, passing the TID of each version to `placed`.
    fn insert_ctor<R: Runtime>(
        &self,
        m: &Migrating<'_, R>,
        r: RelId,
        c: u32,
        rows: &[Vec<Value>],
        placed: &mut dyn FnMut(Tid),
    ) -> Result<(), Error> {
        let pager = m.pager;
        let ctor = stored(ctor_id(self.schema(), r, c));
        let keyed = rows.iter().map(|row| {
            let mut entries = Vec::new();
            for HeldIndex { index, keys, .. } in self.indexes.of(r) {
                if let Some(key) = row_key(keys, index.schema(), c, row)? {
                    entries.push((index, key));
                }
            }
            Ok(Keyed { row, entries })
        });
        m.insert_all(self.heap(r, c), keyed, |k, tid| {
            placed(tid);
            for (index, key) in k.entries {
                let fresh = index.insert(pager, &Entry { key, ctor, tid })?;
                assert!(fresh, "a new row's entry is not in its index yet");
            }
            Ok(())
        })
    }
}

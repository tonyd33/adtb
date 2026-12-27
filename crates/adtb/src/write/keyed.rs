use std::collections::BTreeMap;
use std::ops::ControlFlow;

use adtb_lang::textual::key_names;
use adtb_lang::types::RelId;

use crate::exec::{self, Val, to_key};
use crate::heap::Refused;
use crate::key::Tid;
use crate::runtime::Runtime;

use super::eval::Stmt;
use super::{Broken, Database, Error, Rot, Txn};

/// A row of a key, with its constructor and the TID of its version.
#[derive(Clone, Debug)]
pub(super) struct KeyRow {
    pub(super) ctor: u32,
    pub(super) tid: Tid,
    pub(super) row: Val,
}

/// Rows of one key, each with its constructor and the TID of its version.
pub(super) type KeyRows = Vec<KeyRow>;

impl<R: Runtime> Stmt<'_, R> {
    /// Returns the row of `rel` with key `key` the statement's reads see, with its constructor
    /// and the TID of its version.
    ///
    /// Errors:
    /// - [`Broken::DuplicateKey`] when the statement's reads see two rows of `key`.
    pub(super) fn by_key(&self, rel: RelId, key: &Val) -> Result<Option<KeyRow>, Error> {
        let (prefix, mut rows) = self.keyed(rel, key)?;
        if rows.len() > 1 {
            let index = &self.db.bindings.indexes()[&self.rel(rel).key_index].index;
            return Err(Broken::DuplicateKey(index.schema().encode(&prefix)?).into());
        }
        Ok(rows.pop())
    }

    /// Refuse the page of the version of `row`, a row of constructor `c` of `rel` with key `key`
    /// that the statement read and its reads no longer see, while the version is still there as
    /// read. Returns when the version changed before the refusal: the caller reads again.
    ///
    /// Errors:
    /// - The refusal of the version's page.
    /// - [`Rot::Unkeyed`] when the key index names no version of `row`.
    pub(super) fn refuse_unseen(
        &self,
        rel: RelId,
        key: &Val,
        c: u32,
        row: &Val,
    ) -> Result<(), Error> {
        let r = self.rel(rel);
        let (prefix, _) = self.keyed(rel, key)?;
        let pager = &self.db.pager;
        let heap = &self.db.bindings.heaps()[&r.ctors[c as usize].heap].heap;
        for n in self.probe(r.key_index, &prefix, &r.routes(r.all_ctors()))? {
            if n.ctor != c {
                continue;
            }
            for link in heap.hot_run(pager, n.tid)? {
                let Some(v) = heap.read(pager, link.tid)? else {
                    continue;
                };
                if self.row(rel, c, &v.row)? != *row {
                    continue;
                }
                return match v.refuse_frame(pager) {
                    Refused::Page(e) => Err(e.into()),
                    Refused::Gone => Ok(()),
                };
            }
        }
        Err(Rot::Unkeyed(r.qualified.clone()).into())
    }

    /// Returns every row of `rel` with key `key` the statement's reads see, with its constructor
    /// and the TID of its version.
    pub(super) fn all_by_key(&self, rel: RelId, key: &Val) -> Result<KeyRows, Error> {
        Ok(self.keyed(rel, key)?.1)
    }

    /// Returns `key` as the key index of `rel` stores it, with every row of `rel` of that key the
    /// statement's reads see, each version once.
    fn keyed(&self, rel: RelId, key: &Val) -> Result<(Vec<crate::key::Value>, KeyRows), Error> {
        let r = self.rel(rel);
        let parts: Vec<Val> = if r.single_key {
            vec![key.clone()]
        } else {
            let names = key_names(self.schema(), rel);
            let fs = key.fields()?;
            r.key_fields
                .iter()
                .map(|n| fs[names.iter().position(|m| m == n).expect("a key field")].clone())
                .collect()
        };
        let types = self.store.key_types(r.key_index)?;
        let prefix: Vec<crate::key::Value> = types
            .iter()
            .zip(&parts)
            .map(|(t, v)| to_key(t, v))
            .collect::<Result<_, _>>()?;
        let all = r.routes(r.all_ctors());
        let mut out = BTreeMap::new();
        for n in self.probe(r.key_index, &prefix, &all)? {
            let c = n.ctor;
            let Some((at, stored)) = self.store.fetch(r.ctors[c as usize].heap, &n)? else {
                continue;
            };
            let v = self.row(rel, c, &stored)?;
            if self.key_of(rel, &v)? == *key {
                out.insert((c, at), v);
            }
        }
        Ok((
            prefix,
            out.into_iter()
                .map(|((c, at), v)| KeyRow {
                    ctor: c,
                    tid: at,
                    row: v,
                })
                .collect(),
        ))
    }
}

impl<R: Runtime> Database<R> {
    /// Pass the rows of `rel` that `tx` reads whose key begins with `prefix` and holds next a value
    /// from `from` to `to`, each with whether it is included, to `each` in the order of the key,
    /// until it breaks. A row is read only once `each` has gone on past the one before it.
    ///
    /// Precondition: the key has a field after `prefix`, whose type is ordered.
    pub(crate) fn key_range(
        &self,
        tx: &Txn,
        rel: RelId,
        prefix: &[Val],
        from: Option<(Val, bool)>,
        to: Option<(Val, bool)>,
        each: &mut dyn FnMut(Val) -> Result<ControlFlow<()>, Error>,
    ) -> Result<(), Error> {
        let grant = super::grant::unbounded();
        let s = Stmt::reader(self, tx, grant.clone());
        let r = s.rel(rel);
        let types = s.store.key_types(r.key_index)?;
        let mut first = grant.held::<Vec<crate::key::Value>>();
        for (t, v) in types.iter().zip(prefix) {
            first.push(to_key(t, v)?)?;
        }
        let end = |end: Option<(Val, bool)>| {
            let key =
                |(v, included)| Ok::<_, exec::Error>((to_key(&types[prefix.len()], &v)?, included));
            end.map(key).transpose()
        };
        let (from, to) = (end(from)?, end(to)?);
        let bounds = exec::ProbeBounds {
            grant: &grant,
            check: &|| Ok(()),
        };
        let mut ended: Option<Result<(), Error>> = None;
        let mut read = None;
        let mut next = |n: exec::Named| -> Result<ControlFlow<()>, Error> {
            let c = n.ctor;
            let Some((at, stored)) = s.store.fetch(r.ctors[c as usize].heap, &n)? else {
                return Ok(ControlFlow::Continue(()));
            };
            if read.replace((c, at)) == Some((c, at)) {
                return Ok(ControlFlow::Continue(()));
            }
            each(s.row(rel, c, &stored)?)
        };
        let ranged = s.store.range_each(
            r.key_index,
            &first,
            from,
            to,
            &r.routes(r.all_ctors()),
            bounds,
            &mut |n| {
                ended = match next(n) {
                    Ok(ControlFlow::Continue(())) => return Ok(()),
                    Ok(ControlFlow::Break(())) => Some(Ok(())),
                    Err(e) => Some(Err(e)),
                };
                Err(exec::Error::Cancelled)
            },
        );
        tx.noted(ended.unwrap_or_else(|| ranged.map_err(Error::from)))
    }

    /// Pass each row of `rel` that `tx` reads to `each`, holding at most `batch` of them at once.
    pub(crate) fn each_row_of<E: From<exec::Error>>(
        &self,
        tx: &Txn,
        rel: RelId,
        batch: usize,
        mut each: impl FnMut(Val) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut s = Stmt::reader(self, tx, super::grant::unbounded());
        s.options.morsel_rows = batch;
        tx.noted(s.each_row(rel, None, |_, row| each(row)))
    }
}

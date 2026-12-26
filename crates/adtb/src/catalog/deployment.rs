//! Deployment facts the roots heap holds beside the catalog's own: the durable owner of each
//! bundle family and each bundle's successful registration.

use std::collections::BTreeMap;

use crate::mvcc::{Hold, Transactions};
use crate::runtime::Runtime;
use adtb_store::storage::Pager;

use super::keyed::{self, Key, Writer};
use super::roots::RootsRow;
use super::roots_heap::{Reading, Roots, SeenRow};
use super::rot::Rot;
use super::{Catalog, Error};

/// Who registered a bundle: an open given it, or a role through the registration command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    Open,
    Command,
}

/// A bundle's successful registration: the id of the role that registered it, how, and the
/// text of its file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mark {
    pub role: i64,
    pub origin: Origin,
    pub text: String,
}

/// The deployment facts the latest commit holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Deployed {
    /// Whether the file records family owners; a file written before it did has none.
    pub marked: bool,
    /// The id of each family's owner, by family.
    pub families: BTreeMap<String, i64>,
    /// The successful registration of each bundle, by bundle id.
    pub registered: BTreeMap<i64, Mark>,
    /// The latest renewal latched as expired of each bundle, by bundle id. A later renewal is
    /// not latched.
    pub expired: BTreeMap<i64, i64>,
}

/// One deployment fact to write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Fact {
    Deployed,
    Family(String, i64),
    Registered(i64, Mark),
    /// The lease of the bundle of this id, last renewed at this instant, stays expired.
    Expired(i64, i64),
}

/// The writer of deployment facts into transactions of the write path.
#[derive(Clone)]
pub(crate) struct Deployment {
    roots: Roots,
}

impl Deployed {
    /// Returns the deployment facts among `rows`.
    ///
    /// Fail with [`Rot::Twice`] when two hold a fact of one key.
    fn at(rows: &[SeenRow]) -> Result<Deployed, Error> {
        let mut out = Deployed::default();
        let mut keys = Vec::new();
        for SeenRow { row, .. } in rows {
            match row {
                RootsRow::Deployment(f) => {
                    let key = row.key();
                    if keys.contains(&key) {
                        return Err(Rot::Twice(row.what()).into());
                    }
                    keys.push(key);
                    out.record(std::slice::from_ref(f));
                }
                RootsRow::HeapRoot { .. }
                | RootsRow::IndexRoot { .. }
                | RootsRow::OrderKey { .. }
                | RootsRow::Migration { .. }
                | RootsRow::HistoryHeap { .. }
                | RootsRow::HistoryIndex { .. }
                | RootsRow::Held { .. }
                | RootsRow::Dormant { .. }
                | RootsRow::Kept { .. } => {}
            }
        }
        Ok(out)
    }

    /// Hold `facts` as well, once they commit.
    pub(crate) fn record(&mut self, facts: &[Fact]) {
        for f in facts {
            match f {
                Fact::Deployed => self.marked = true,
                Fact::Family(family, role) => {
                    self.families.insert(family.clone(), *role);
                }
                Fact::Registered(bundle, m) => {
                    self.registered.insert(*bundle, m.clone());
                }
                Fact::Expired(bundle, renewed) => self.latch(*bundle, *renewed),
            }
        }
    }

    /// Returns the facts that make `other`, which holds no fact this one lacks, hold these.
    pub(crate) fn beyond(&self, other: &Deployed) -> Vec<Fact> {
        let marked = (self.marked && !other.marked).then_some(Fact::Deployed);
        let families = (self.families.iter())
            .filter(|&(f, role)| other.families.get(f) != Some(role))
            .map(|(f, role)| Fact::Family(f.clone(), *role));
        let registered = (self.registered.iter())
            .filter(|&(b, m)| other.registered.get(b) != Some(m))
            .map(|(b, m)| Fact::Registered(*b, m.clone()));
        let expired = (self.expired.iter())
            .filter(|&(b, at)| other.expired.get(b) != Some(at))
            .map(|(b, at)| Fact::Expired(*b, *at));
        marked
            .into_iter()
            .chain(families)
            .chain(registered)
            .chain(expired)
            .collect()
    }

    fn latch(&mut self, bundle: i64, renewed: i64) {
        let latest = self.expired.entry(bundle).or_insert(renewed);
        *latest = renewed.max(*latest);
    }
}

impl Catalog {
    /// Returns the deployment facts the latest commit holds.
    pub(crate) fn deployed<R: Runtime>(
        &self,
        reading: &mut Reading,
        pager: &Pager<R>,
        txns: &Transactions<R>,
    ) -> Result<Deployed, Error> {
        Deployed::at(reading.rows(&self.roots, pager, txns)?)
    }

    /// Returns the writer of deployment facts.
    pub(crate) fn deployment(&self) -> Deployment {
        Deployment {
            roots: self.roots.clone(),
        }
    }

    pub(super) fn write_facts<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        w: Writer<'_>,
        facts: &[Fact],
    ) -> Result<(), Error> {
        self.deployment().insert(pager, txns, w, facts)
    }
}

impl Deployment {
    /// Returns the deployment facts the snapshot of `hold` sees.
    pub(crate) fn at<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        hold: &Hold,
    ) -> Result<Deployed, Error> {
        Deployed::at(&self.roots.rows(pager, txns, hold)?)
    }

    #[doc(hidden)]
    #[cfg(test)]
    pub(crate) fn roots(&self) -> &crate::heap::Heap {
        self.roots.heap()
    }

    /// Write `facts` in the transaction of `w`, so that they commit or abort with it: each
    /// replaces the fact of its key, and an expired renewal replaces only an earlier one.
    ///
    /// Fail with a conflict when another transaction that is running, or that committed after
    /// the snapshot of `w`, wrote the key of one of `facts`.
    pub(crate) fn insert<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        w: Writer<'_>,
        facts: &[Fact],
    ) -> Result<(), Error> {
        let rows = facts.iter().map(|f| RootsRow::Deployment(f.clone()));
        let keys: Vec<Key> = rows
            .map(|r| r.key().expect("a deployment fact is keyed"))
            .collect();
        keyed::put(
            pager,
            txns,
            &self.roots,
            w,
            &keys,
            |_| true,
            |i, now| match &facts[i] {
                Fact::Expired(bundle, renewed) => {
                    let latest = now
                        .iter()
                        .filter_map(|r| match r {
                            RootsRow::Deployment(Fact::Expired(_, at)) => Some(*at),
                            _ => None,
                        })
                        .fold(*renewed, i64::max);
                    vec![RootsRow::Deployment(Fact::Expired(*bundle, latest))]
                }
                f @ (Fact::Deployed | Fact::Family(..) | Fact::Registered(..)) => {
                    vec![RootsRow::Deployment(f.clone())]
                }
            },
        )
    }
}

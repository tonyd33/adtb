use std::collections::BTreeMap;
use std::collections::btree_map;
use std::ops;
use std::sync::Arc;

use adtb_lang::ids::CatIndexId;
use adtb_lang::types::RelId;

use crate::btree::Index;
use crate::exec;

use super::roots::RootsRow;
use super::{IndexKeys, IndexSpec};

/// An index of the catalog.
#[derive(Clone, Debug)]
pub(super) struct HeldIndex {
    /// Its declaration.
    pub(super) spec: IndexSpec,
    /// Its tree.
    pub(super) index: Index,
    /// The keys its rows give it.
    pub(super) keys: Arc<IndexKeys>,
}

impl HeldIndex {
    /// Returns the roots row naming its tree.
    pub(super) fn root(&self) -> RootsRow {
        RootsRow::IndexRoot {
            index: self.spec.id,
            at: self.index.tree().root(),
        }
    }
}

/// The indexes of a catalog by id, and the ids of each relation's indexes in order.
#[derive(Default)]
pub(super) struct Indexes {
    by_id: BTreeMap<CatIndexId, HeldIndex>,
    by_relation: BTreeMap<RelId, Vec<CatIndexId>>,
}

impl FromIterator<(CatIndexId, HeldIndex)> for Indexes {
    fn from_iter<I: IntoIterator<Item = (CatIndexId, HeldIndex)>>(indexes: I) -> Indexes {
        let by_id: BTreeMap<CatIndexId, HeldIndex> = indexes.into_iter().collect();
        let mut by_relation: BTreeMap<RelId, Vec<CatIndexId>> = BTreeMap::new();
        for (&id, HeldIndex { spec, .. }) in &by_id {
            by_relation.entry(spec.relation).or_default().push(id);
        }
        Indexes { by_id, by_relation }
    }
}

impl ops::Index<&CatIndexId> for Indexes {
    type Output = HeldIndex;

    fn index(&self, id: &CatIndexId) -> &HeldIndex {
        &self.by_id[id]
    }
}

impl Indexes {
    pub(super) fn get(&self, id: &CatIndexId) -> Option<&HeldIndex> {
        self.by_id.get(id)
    }

    pub(super) fn iter(&self) -> btree_map::Iter<'_, CatIndexId, HeldIndex> {
        self.by_id.iter()
    }

    pub(super) fn values(&self) -> btree_map::Values<'_, CatIndexId, HeldIndex> {
        self.by_id.values()
    }

    pub(super) fn len(&self) -> usize {
        self.by_id.len()
    }

    /// Returns the indexes over relation `r`, by id.
    pub(super) fn of(&self, r: RelId) -> impl Iterator<Item = &HeldIndex> {
        let ids = self.by_relation.get(&r).map_or(&[][..], Vec::as_slice);
        ids.iter().map(|id| &self.by_id[id])
    }

    /// Drop the indexes whose ids `gone` holds and add `built`.
    pub(super) fn replace(&mut self, gone: &[CatIndexId], built: Vec<(CatIndexId, HeldIndex)>) {
        *self = (std::mem::take(&mut self.by_id).into_iter())
            .filter(|(id, _)| !gone.contains(id))
            .chain(built)
            .collect();
    }

    /// Bind the host function bodies of `hosts` to the keys of every index.
    pub(super) fn set_hosts(&mut self, hosts: &Arc<exec::Hosts>) {
        for HeldIndex { keys, .. } in self.by_id.values_mut() {
            let mut bound = (**keys).clone();
            bound.set_hosts(hosts);
            *keys = Arc::new(bound);
        }
    }
}

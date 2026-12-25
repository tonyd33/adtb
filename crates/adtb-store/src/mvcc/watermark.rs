use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::SystemTime;

use adtb_sys::lock::Lock;
use adtb_sys::runtime::Threads;

use super::Xid;

/// The heaps a snapshot holds back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// A reader whose reads are unknown, such as an interactive transaction.
    Every,
    /// A reader that can read only these heaps, by heap id.
    Heaps(BTreeSet<u32>),
}

impl Scope {
    pub(super) fn covers(&self, heap: u32) -> bool {
        match self {
            Scope::Every => true,
            Scope::Heaps(hs) => hs.contains(&heap),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SnapshotId(u64);

/// Words a caller attaches to a transaction to name its holder, kept with its snapshot's hold and
/// its serializer entry. The store never reads them.
#[derive(Debug)]
pub struct Label(Lock<Option<[u64; 4]>>);

impl Default for Label {
    fn default() -> Label {
        Label(Lock::new(None))
    }
}

impl Label {
    pub fn set(&self, threads: &impl Threads, words: [u64; 4]) {
        *self.0.lock(threads) = Some(words);
    }

    pub fn get(&self, threads: &impl Threads) -> Option<[u64; 4]> {
        *self.0.lock(threads)
    }
}

/// A snapshot holding back reclamation: its xmin, the heaps it holds back, the wall instant it was
/// taken and its holder's label.
#[derive(Debug)]
struct HeldSnapshot {
    xmin: Xid,
    scope: Scope,
    at: SystemTime,
    label: Arc<Label>,
}

/// The snapshot holding back a heap that was taken first.
#[derive(Clone, Debug)]
pub struct FirstHold {
    pub xmin: Xid,
    /// The wall instant it was taken.
    pub at: SystemTime,
    /// Its holder's.
    pub label: Arc<Label>,
}

/// The snapshots and replica reports that bound reclamation, heap by heap.
#[derive(Debug, Default)]
pub struct Holds {
    issued: u64,
    snapshots: BTreeMap<SnapshotId, HeldSnapshot>,
    replicas: BTreeMap<u64, BTreeMap<u32, Xid>>,
}

impl Holds {
    /// Hold back every heap in `scope` at `xmin`, for a snapshot taken at wall instant `at` by
    /// the holder `label` names, until the returned id is released.
    pub fn hold(
        &mut self,
        xmin: Xid,
        scope: Scope,
        at: SystemTime,
        label: Arc<Label>,
    ) -> SnapshotId {
        self.issued += 1;
        let id = SnapshotId(self.issued);
        self.snapshots.insert(
            id,
            HeldSnapshot {
                xmin,
                scope,
                at,
                label,
            },
        );
        id
    }

    /// Returns the snapshot holding back `heap` that was taken first. No snapshot taken later has
    /// an older xmin.
    pub fn first(&self, heap: u32) -> Option<FirstHold> {
        (self.snapshots.values())
            .find(|h| h.scope.covers(heap))
            .map(|h| FirstHold {
                xmin: h.xmin,
                at: h.at,
                label: h.label.clone(),
            })
    }

    /// Returns the number of snapshots held so far, released or not.
    pub(super) fn issued(&self) -> u64 {
        self.issued
    }

    /// Returns whether a snapshot is held that was among the first `issued` held.
    pub(super) fn holds_any_of(&self, issued: u64) -> bool {
        self.snapshots
            .keys()
            .next()
            .is_some_and(|id| id.0 <= issued)
    }

    /// Returns the label of each snapshot held.
    pub fn labels(&self) -> Vec<Arc<Label>> {
        (self.snapshots.values()).map(|h| h.label.clone()).collect()
    }

    /// Panics:
    /// - `id` is not held.
    pub(super) fn release(&mut self, id: SnapshotId) {
        self.snapshots
            .remove(&id)
            .unwrap_or_else(|| panic!("{id:?} released twice"));
    }

    /// Replace what `replica` last reported with `oldest`, the oldest snapshot it holds per heap.
    #[cfg(test)]
    pub fn report_replica(&mut self, replica: u64, oldest: BTreeMap<u32, Xid>) {
        self.replicas.insert(replica, oldest);
    }

    #[cfg(test)]
    pub fn forget_replica(&mut self, replica: u64) {
        self.replicas.remove(&replica);
    }

    /// Returns the watermark of `heap` when no reader holds it below `next`, the next id to assign.
    pub fn watermark(&self, heap: u32, next: Xid) -> Xid {
        let local = self
            .snapshots
            .values()
            .filter(|h| h.scope.covers(heap))
            .map(|h| h.xmin);
        let remote = self.replicas.values().filter_map(|r| r.get(&heap).copied());
        local.chain(remote).fold(next, Xid::min)
    }
}

//! The ledger: a descriptor of each commit that writes rows of `catalog::audit`, naming its
//! position and the `seq` of each row, and a seal of each block of descriptors.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::heap::{FieldType, Heap, LargeStore};
use crate::key::{Scalar, Value};
use crate::mvcc::{Transactions, Xid};
use crate::runtime::Runtime;
use adtb_store::daemon::Poke;
use adtb_store::storage::{Pager, Pid, Stamp};
use adtb_sys::lock::Lock;

use super::root::Root;
use super::{Abandoning, Broken, Error, Rot};

/// A heap of the ledger and its large-value store, by heap id and root page each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LedgerHeap {
    pub(super) heap: (u32, Pid),
    pub(super) large: (u32, Pid),
}

/// The position field of a descriptor, the first.
const POSITION: usize = 0;

/// A commit position as the ledger stores it: the epoch, then the LSN.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct At {
    pub(crate) epoch: u64,
    pub(crate) lsn: u64,
}

/// What one commit wrote to `catalog::audit`: its position and the `seq` of each row, ascending.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Descriptor {
    pub(crate) position: At,
    pub(crate) seqs: Vec<i64>,
}

/// What the seal of a block keeps of one of its entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SealedEntry {
    pub(crate) hash: [u8; 32],
    /// The hash of the rows the entry's commit wrote.
    pub(crate) rows: [u8; 32],
}

/// The seal of block `number`: its `count` descriptors from position `first` to `last`, the
/// catalog version its rows are encoded at, the hashes of each entry in commit order, the Merkle
/// root of the entries' own and the block's hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Seal {
    pub(crate) number: u64,
    pub(crate) first: At,
    pub(crate) last: At,
    pub(crate) version: u64,
    pub(crate) entries: Vec<SealedEntry>,
    pub(crate) root: [u8; 32],
    pub(crate) hash: [u8; 32],
}

/// Returns the type of a position, whose history the ledger does not read.
fn i64s() -> FieldType {
    FieldType::Record(vec![FieldType::Scalar(Scalar::I64); 3])
}

fn descriptor_type() -> Vec<FieldType> {
    vec![i64s(), FieldType::Scalar(Scalar::Bytes)]
}

fn seal_type() -> Vec<FieldType> {
    let mut row = vec![FieldType::Scalar(Scalar::I64); 2];
    row.extend([i64s(), i64s(), FieldType::Scalar(Scalar::I64)]);
    row.extend([const { FieldType::Scalar(Scalar::Bytes) }; 3]);
    row
}

fn int(n: u64) -> Result<Value, Error> {
    i64::try_from(n)
        .map(Value::I64)
        .map_err(|_| Broken::Ledger("a count of the ledger is below 2^63").into())
}

fn position_value(p: At) -> Result<Value, Error> {
    Ok(Value::Record(vec![
        int(p.epoch)?,
        int(p.lsn)?,
        Value::I64(0),
    ]))
}

fn position_of(v: &Value) -> Option<At> {
    let Value::Record(fs) = v else { return None };
    let [Value::I64(epoch), Value::I64(lsn), Value::I64(_)] = fs.as_slice() else {
        return None;
    };
    Some(At {
        epoch: u64::try_from(*epoch).ok()?,
        lsn: u64::try_from(*lsn).ok()?,
    })
}

fn u64_of(v: &Value) -> Option<u64> {
    let Value::I64(n) = v else { return None };
    u64::try_from(*n).ok()
}

fn hash_of(v: &Value) -> Option<[u8; 32]> {
    let Value::Bytes(b) = v else { return None };
    b.as_slice().try_into().ok()
}

impl Descriptor {
    /// Returns the row of a descriptor whose position the commit stamps, all ones until then.
    fn unstamped(seqs: &[i64]) -> Vec<Value> {
        let ones = Value::Record(vec![Value::I64(-1); 3]);
        vec![
            ones,
            Value::Bytes(seqs.iter().flat_map(|s| s.to_le_bytes()).collect()),
        ]
    }

    fn encode(&self) -> Result<Vec<Value>, Error> {
        let seqs = self.seqs.iter().flat_map(|s| s.to_le_bytes()).collect();
        Ok(vec![position_value(self.position)?, Value::Bytes(seqs)])
    }

    pub(super) fn decode(row: &[Value]) -> Option<Descriptor> {
        let [position, Value::Bytes(seqs)] = row else {
            return None;
        };
        let (chunks, []) = seqs.as_chunks::<8>() else {
            return None;
        };
        Some(Descriptor {
            position: position_of(position)?,
            seqs: chunks.iter().map(|c| i64::from_le_bytes(*c)).collect(),
        })
    }
}

impl Seal {
    /// Returns the hash of each entry, the leaves of the root.
    pub(crate) fn hashes(&self) -> Vec<[u8; 32]> {
        self.entries.iter().map(|e| e.hash).collect()
    }

    fn encode(&self) -> Result<Vec<Value>, Error> {
        Ok(vec![
            int(self.number)?,
            int(self.entries.len() as u64)?,
            position_value(self.first)?,
            position_value(self.last)?,
            int(self.version)?,
            Value::Bytes((self.entries.iter().flat_map(|e| [e.hash, e.rows].concat())).collect()),
            Value::Bytes(self.root.to_vec()),
            Value::Bytes(self.hash.to_vec()),
        ])
    }

    pub(super) fn decode(row: &[Value]) -> Option<Seal> {
        let [
            number,
            count,
            first,
            last,
            version,
            Value::Bytes(entries),
            root,
            hash,
        ] = row
        else {
            return None;
        };
        let count = usize::try_from(u64_of(count)?).ok()?;
        let (hashes, []) = entries.as_chunks::<32>() else {
            return None;
        };
        let (pairs, []) = hashes.as_chunks::<2>() else {
            return None;
        };
        if pairs.len() != count {
            return None;
        }
        Some(Seal {
            number: u64_of(number)?,
            first: position_of(first)?,
            last: position_of(last)?,
            version: u64_of(version)?,
            entries: (pairs.iter())
                .map(|&[hash, rows]| SealedEntry { hash, rows })
                .collect(),
            root: hash_of(root)?,
            hash: hash_of(hash)?,
        })
    }
}

/// What a snapshot sees of the ledger: every descriptor and every seal, each in no order.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Read {
    pub(crate) descriptors: Vec<Descriptor>,
    pub(crate) seals: Vec<Seal>,
}

/// The heaps of the ledger, the descriptors' and the seals'.
#[derive(Clone, Debug)]
pub(crate) struct Ledger {
    descriptors: Arc<Heap>,
    seals: Arc<Heap>,
    /// The count of versions written to the catalog's rows, whose vacuum sweeps these heaps.
    written: Arc<AtomicU64>,
    landed: Arc<Landed>,
}

/// The commits that inserted a descriptor since the open, each counted once it is visible.
#[derive(Debug, Default)]
struct Landed {
    count: AtomicU64,
    /// The thread waiting for the next.
    waiting: Lock<Option<Poke>>,
}

impl Ledger {
    /// Create the empty heaps of a ledger in `pager`, of heap ids `from` to `from + 3`, counting
    /// each version written to them in `written`.
    pub(super) fn create<R: Runtime>(
        pager: &Pager<R>,
        from: u32,
        written: Arc<AtomicU64>,
    ) -> Result<Ledger, Error> {
        Ok(Ledger {
            descriptors: Arc::new(Heap::create(pager, from, from + 1, descriptor_type())?),
            seals: Arc::new(Heap::create(pager, from + 2, from + 3, seal_type())?),
            written,
            landed: Arc::default(),
        })
    }

    /// Returns the ledger the catalog root `root` names.
    ///
    /// Fail with `Missing` when it names none.
    pub(super) fn open<R: Runtime>(
        pager: &Pager<R>,
        root: &Root,
        written: Arc<AtomicU64>,
    ) -> Result<Ledger, Error> {
        let [descriptors, seals] = root.ledger;
        let open = |LedgerHeap {
                        heap: (id, at),
                        large: (large, large_at),
                    }: LedgerHeap,
                    row|
         -> Result<Arc<Heap>, Error> {
            if at == Pid::NONE {
                return Err(Error::Missing("the heaps of the ledger".to_owned()));
            }
            let store = LargeStore::open(large, large_at);
            Ok(Arc::new(Heap::open(pager, id, at, row, store)?))
        };
        Ok(Ledger {
            descriptors: open(descriptors, descriptor_type())?,
            seals: open(seals, seal_type())?,
            written,
            landed: Arc::default(),
        })
    }

    /// Name its heaps in `root`.
    pub(super) fn name(&self, root: &mut Root) {
        let named = |h: &Heap| LedgerHeap {
            heap: (h.id().get(), h.root()),
            large: (h.large().id(), h.large().root()),
        };
        root.ledger = [named(&self.descriptors), named(&self.seals)];
    }

    /// Returns its heaps, the descriptors' first.
    pub(crate) fn heaps(&self) -> [&Arc<Heap>; 2] {
        [&self.descriptors, &self.seals]
    }

    /// Returns how many commits [`Ledger::landed`] counted since the open.
    pub(crate) fn described(&self) -> u64 {
        self.landed.count.load(Ordering::Acquire)
    }

    /// Count a commit that inserted a descriptor and poke the thread [`Ledger::wait_past`] keeps.
    ///
    /// Precondition: a snapshot taken from now on sees the commit.
    pub(crate) fn landed<R: Runtime>(&self, rt: &R) {
        self.landed.count.fetch_add(1, Ordering::Release);
        let waiting = self.landed.waiting.lock(rt).take();
        if let Some(poke) = waiting {
            poke.poke(rt);
        }
    }

    /// Keep `poke` for the next commit counted, unless one was since the count was `passed`.
    /// Returns whether it is kept.
    pub(crate) fn wait_past<R: Runtime>(&self, rt: &R, passed: u64, poke: Poke) -> bool {
        let mut waiting = self.landed.waiting.lock(rt);
        let none = self.described() == passed;
        *waiting = none.then_some(poke);
        none
    }

    /// Insert, as `x`, the descriptor of a commit of `x` writing the rows of `catalog::audit`
    /// numbered `seqs`, its position all ones. Returns the stamp of its position. The caller calls
    /// [`Ledger::landed`] once `x` has committed.
    pub(crate) fn describe<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        x: Xid,
        seqs: &[i64],
    ) -> Result<Stamp, Error> {
        let tid = self.put(
            pager,
            txns,
            x,
            &self.descriptors,
            &Descriptor::unstamped(seqs),
        )?;
        (self.descriptors.stamp(tid, POSITION))
            .ok_or_else(|| Broken::Ledger("a descriptor's position lies in its fixed part").into())
    }

    /// Insert `descriptors` and `seals` as `x`, as they are.
    pub(crate) fn write<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        x: Xid,
        read: &Read,
    ) -> Result<(), Error> {
        for d in &read.descriptors {
            self.put(pager, txns, x, &self.descriptors, &d.encode()?)?;
        }
        for s in &read.seals {
            self.put(pager, txns, x, &self.seals, &s.encode()?)?;
        }
        Ok(())
    }

    /// Count a version written to its heaps, as a delete of a version of them writes one.
    pub(super) fn wrote(&self) {
        self.written.fetch_add(1, Ordering::Relaxed);
    }

    fn put<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        x: Xid,
        heap: &Heap,
        row: &[Value],
    ) -> Result<crate::key::Tid, Error> {
        self.written.fetch_add(1, Ordering::Relaxed);
        let mut judge = txns.judge_now(pager, heap.id().get());
        Ok(heap
            .insert_pruning(pager, x, row, &mut judge)
            .kept(&Abandoning(()))?)
    }

    /// Returns the ledger whose descriptors' heap holds `descriptors` and whose seals' heap
    /// holds `seals`.
    ///
    /// Fail with `Corrupt` when a row does not read as the ledger writes it.
    pub(super) fn decoded(descriptors: &[Vec<Value>], seals: &[Vec<Value>]) -> Result<Read, Error> {
        let rot = || Rot::CatalogRow {
            row: "the ledger".to_owned(),
            detail: "a row does not read as the ledger writes it".to_owned(),
        };
        Ok(Read {
            descriptors: (descriptors.iter())
                .map(|r| Descriptor::decode(r).ok_or_else(rot))
                .collect::<Result<_, _>>()?,
            seals: (seals.iter())
                .map(|r| Seal::decode(r).ok_or_else(rot))
                .collect::<Result<_, _>>()?,
        })
    }
}

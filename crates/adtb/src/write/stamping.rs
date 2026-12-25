//! The `Commit` row of `catalog::audit` a commit writes, and the stamp of its position.

use std::cell::Ref;

use adtb_lang::ids::engine_rel;
use adtb_lang::types::RelId;
use adtb_store::storage::Stamp;

use crate::catalog::{AuditRow, COMMIT_HEAD, COMMIT_POSITION, Codec, engine_relation};
use crate::exec::Val;
use crate::heap::Heap;
use crate::key::Tid;
use crate::plan::HeapId;
use crate::runtime::Runtime;

use super::compacting::{ChangeRows, ChangedRows, TxnChanges};
use super::finish::Recorded;
use super::{Broken, Database, Error, Txn};

/// Where a transaction is in inserting the `Commit` row its commit stamps.
#[derive(Debug, Default)]
pub(super) enum Stamping {
    #[default]
    Off,
    /// The next insert into heap `heap` is the `Commit` row, its position field `field`.
    Armed {
        heap: HeapId,
        field: usize,
    },
    Stamped(Stamp),
}

/// The `Commit` row a commit inserted: the stamp of its position, and where the row keeps the
/// position as a value, at field `field` of constructor `ctor` of relation `rel`.
#[derive(Debug)]
pub(super) struct Placed {
    pub(super) stamp: Stamp,
    pub(super) rel: RelId,
    pub(super) ctor: u32,
    pub(super) field: usize,
}

impl Txn {
    /// Returns the rows its statements that succeeded left inserted and deleted.
    pub(crate) fn change_rows(&self) -> Ref<'_, ChangeRows> {
        Ref::map(self.copied.borrow(), TxnChanges::set)
    }

    /// Take the stamp of the version at `tid` that a statement inserted into `h`, the heap
    /// `heap`, when it is the `Commit` row the transaction's commit inserts.
    ///
    /// Fail with `Broken` when the heap stores no `Position` in that field, or a second row is
    /// inserted into it while the commit inserts its row.
    pub(super) fn inserted(&self, heap: HeapId, h: &Heap, tid: Tid) -> Result<(), Error> {
        let mut stamping = self.stamping.borrow_mut();
        match *stamping {
            Stamping::Armed { heap: armed, field } if armed == heap => {
                let stamp = h.stamp(tid, field).ok_or(Broken::CommitRow(
                    "the heap of `Commit` stores its position in its fixed part",
                ))?;
                *stamping = Stamping::Stamped(stamp);
                Ok(())
            }
            Stamping::Stamped(_) => {
                Err(Broken::CommitRow("a commit inserts one `Commit` row").into())
            }
            Stamping::Off | Stamping::Armed { .. } => Ok(()),
        }
    }
}

impl<R: Runtime> Database<R> {
    /// Run `insert`, which inserts one row into the heap of constructor `ctor` of `rel`, an
    /// engine relation whose rows keep a `Position` at field `field`, and stamp that field with
    /// the position `tx` commits at.
    ///
    /// Fail with the failure of `insert`, and with `Broken` when it inserted no row there, the
    /// heap keeps no `Position` in its fixed part at that field, or `tx` stamps such a row
    /// already.
    pub(crate) fn insert_stamped(
        &self,
        tx: &Txn,
        rel: RelId,
        ctor: u32,
        field: usize,
        insert: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let heap = (self.rels.get(&rel))
            .and_then(|r| r.ctors.get(ctor as usize))
            .ok_or(Broken::CommitRow(
                "the catalog describes a stamped row's heap",
            ))?
            .heap;
        if tx.also.borrow().is_some() {
            return Err(
                Broken::CommitRow("a commit stamps one row besides its `Commit` row").into(),
            );
        }
        *tx.stamping.borrow_mut() = Stamping::Armed { heap, field };
        let inserted = insert();
        let stamping = tx.stamping.take();
        inserted?;
        let Stamping::Stamped(stamp) = stamping else {
            return Err(Broken::CommitRow("a stamped insert inserts its row").into());
        };
        *tx.also.borrow_mut() = Some(Placed {
            stamp,
            rel,
            ctor,
            field,
        });
        Ok(())
    }

    /// Insert the ledger's descriptor of `tx` when its statements inserted a row of
    /// `catalog::audit`, naming the `seq` of each. Returns the stamp of its position, `None` when
    /// they inserted none.
    ///
    /// Fail with the failure of the insert, and with `Broken` when a row inserted holds no `seq`
    /// or the database holds no ledger.
    pub(super) fn described(&self, tx: &Txn) -> Result<Option<Stamp>, Error> {
        let audit = engine_relation(&self.schema, engine_rel::AUDIT);
        let (_, at) = Codec::<AuditRow>::new(&self.schema).place(COMMIT_HEAD.seq);
        let mut seqs = Vec::new();
        for ChangedRows {
            rel: r, inserted, ..
        } in tx.change_rows().rows()
        {
            for row in inserted.iter().filter(|_| r == audit) {
                let Val::Ctor(_, fields) = row else {
                    return Err(
                        Broken::CommitRow("a row of `catalog::audit` is a constructor").into(),
                    );
                };
                let Some(&Val::Int(seq)) = fields.get(at) else {
                    return Err(Broken::CommitRow("a row of `catalog::audit` holds a `seq`").into());
                };
                seqs.push(seq);
            }
        }
        if seqs.is_empty() {
            return Ok(None);
        }
        seqs.sort_unstable();
        let ledger =
            (self.structures.book()).ok_or(Broken::CommitRow("the database holds a ledger"))?;
        let x = tx
            .xid
            .ok_or(Broken::CommitRow("a transaction that wrote rows has an id"))?;
        Ok(Some(ledger.describe(
            &self.pager,
            &self.session.txns,
            x,
            &seqs,
        )?))
    }

    /// Insert the `Commit` row of `tx` as `recorded` says, when a statement of `tx` stored a row
    /// of a user relation. Returns where the row keeps its position, `None` when no row is due.
    ///
    /// Fail with the failure of the insert, and with `Broken` when it inserted no `Commit` row or
    /// `recorded` says the commit stores rows of the engine's relations alone and it stored a
    /// user relation's.
    pub(super) fn commit_row(
        &self,
        tx: &Txn,
        recorded: Recorded<'_>,
    ) -> Result<Option<Placed>, Error> {
        let audit = engine_relation(&self.schema, engine_rel::AUDIT);
        let s = &self.schema;
        let user = |r: RelId| !s.module(s.relation(r).module).engine;
        let stored = tx.written.borrow().wrote_any(user);
        let insert = match recorded {
            Recorded::By(insert) if stored => insert,
            Recorded::EngineOnly if stored => {
                let holds =
                    "a commit of the engine's relations alone stores no user relation's row";
                return Err(Broken::CommitRow(holds).into());
            }
            _ => return Ok(None),
        };
        let (ctor, field) = Codec::<AuditRow>::new(&self.schema).place(COMMIT_POSITION);
        let heap = (self.rels.get(&audit))
            .and_then(|r| r.ctors.get(ctor as usize))
            .ok_or(Broken::CommitRow(
                "the catalog describes `catalog::audit.Commit`",
            ))?
            .heap;
        *tx.stamping.borrow_mut() = Stamping::Armed { heap, field };
        let inserted = insert(tx);
        let stamping = tx.stamping.take();
        inserted?;
        match stamping {
            Stamping::Stamped(stamp) => Ok(Some(Placed {
                stamp,
                rel: audit,
                ctor,
                field,
            })),
            Stamping::Off | Stamping::Armed { .. } => {
                Err(Broken::CommitRow("a commit inserts its `Commit` row").into())
            }
        }
    }
}

//! The gate every call of a program passes before it runs.

use std::sync::Arc;
use std::time::SystemTime;

use adtb_lang::types::Ty;

use crate::exec::{self, Caller, Entry, Priority, Val};
use crate::runtime::{Instant, Runtime};
use crate::write::{Ask, Bounds, Leave, OnWait, Stop, Txn};

use super::server::Judged;
use super::text::{Issuer, Prepared};
use super::{Entered, Error, TxnId};

/// The bytes a queued call's metadata counts for besides its text and arguments.
pub(super) const CALL_BYTES: usize = 256;

/// Returns the bytes the names and the types of `params`, the parameters of a text, take.
pub(super) fn types_bytes(params: &[(&str, Ty, Val)]) -> usize {
    fn of(ty: &Ty) -> usize {
        size_of::<Ty>()
            + match ty {
                Ty::Set(t) | Ty::NonEmpty(t) => of(t),
                Ty::Record(fields) => fields.iter().map(|(n, t)| n.len() + of(t)).sum(),
                _ => 0,
            }
    }
    (params.iter()).map(|(n, t, _)| n.len() + of(t)).sum()
}

/// A checked program the database admits, holding no more than a call may wait with, with where
/// it queues. Only [`Engine::admit_program`] builds one.
pub(super) struct Admitted {
    prepared: Prepared,
    entry: Entry,
    ask: Ask,
    /// Whether the rows it loads are held outside its grant.
    loads: bool,
}

/// An admitted call with the leave to run it.
#[derive(Clone, Copy)]
pub(super) struct Allowed<'a> {
    pub(super) admitted: &'a Admitted,
    pub(super) leave: &'a Leave,
}

impl Admitted {
    pub(super) fn prepared(&self) -> &Prepared {
        &self.prepared
    }

    /// Returns the call as a bulk load's, its rows held outside its grant.
    pub(super) fn loading(self) -> Admitted {
        Admitted {
            loads: true,
            ..self
        }
    }

    /// Returns the call queued as one admitted at `start`.
    pub(super) fn queued_since(self, start: Instant) -> Admitted {
        Admitted {
            entry: Entry {
                start,
                ..self.entry
            },
            ..self
        }
    }

    pub(super) fn entry(&self) -> Entry {
        self.entry
    }

    pub(super) fn ask(&self) -> &Ask {
        &self.ask
    }

    /// Returns the leave to run the call under `grant`, as [`Leave::admitted`] does.
    pub(super) fn judged<T, E>(
        &self,
        grant: &Arc<exec::Grant>,
        judge: impl FnOnce() -> Result<T, E>,
    ) -> Result<(Leave, T), E> {
        Leave::admitted(grant, self.loads, judge)
    }

    pub(super) fn under<'a>(&'a self, leave: &'a Leave) -> Allowed<'a> {
        Allowed {
            admitted: self,
            leave,
        }
    }

    pub(super) fn issuer_mut(&mut self) -> Option<&mut Issuer> {
        self.prepared.issuer.as_mut()
    }
}

/// Under whose authority a call runs.
pub(super) enum Authority {
    /// The embedded owner's, in process, holding every privilege.
    Owner,
    /// A role's, judged by the server's gate.
    Role(Judged),
}

/// Where a call queues: whose it is, its class, its rank within the class, and when it stops
/// waiting.
pub(super) struct Queued {
    caller: Caller,
    class: Priority,
    rank: Option<u8>,
    deadline: Option<SystemTime>,
    /// The bytes the call holds while it waits.
    bytes: usize,
    ask: Ask,
}

impl Queued {
    pub(super) fn new(
        caller: Caller,
        class: Priority,
        rank: Option<u8>,
        deadline: Option<SystemTime>,
        bytes: usize,
    ) -> Queued {
        Queued {
            caller,
            class,
            rank,
            deadline,
            bytes,
            ask: Ask::default(),
        }
    }

    /// Returns where a call `caller` makes of the bundle `h` heads queues, in the bundle's priority
    /// class, asking of the budget what its header states.
    pub(super) fn of_bundle(
        caller: Caller,
        h: &super::bundle::Header,
        rank: Option<u8>,
        deadline: Option<SystemTime>,
        bytes: usize,
    ) -> Queued {
        Queued {
            caller,
            class: h.priority,
            rank,
            deadline,
            bytes,
            ask: Ask::bundle(&h.name, h.share()),
        }
    }
}

impl Queued {
    /// Returns the queue entry of a call admitted now on `rt`.
    pub(super) fn entry<R: Runtime>(&self, rt: &R) -> Entry {
        let deadline = self.deadline.map(|d| {
            let left = d.duration_since(rt.wall()).unwrap_or_default();
            rt.now() + left
        });
        Entry {
            caller: self.caller,
            priority: self.class,
            rank: self.rank.unwrap_or(u8::MAX),
            start: rt.now(),
            bytes: self.bytes,
            deadline,
        }
    }
}

impl<R: Runtime> Entered<'_, R> {
    /// Admit `p` to run as a call queued as `queued`, under `authority`, counting it in
    /// `sys::query_stats` under its fingerprint.
    ///
    /// Refuse it: on a database quarantined whole with `Quarantined`, unless it is one run of
    /// `verify` or `dump` alone; and with the statement limit of the most bytes a call may wait
    /// with when it holds more.
    pub(super) fn admit_program(
        &self,
        mut p: Prepared,
        queued: &Queued,
        authority: Authority,
    ) -> Result<Admitted, Error> {
        if let Authority::Role(judged) = authority {
            p.issuer = judged.issuer();
        }
        let prepared = self.admit_text(Ok(p))?;
        self.db
            .may_wait(queued.bytes)
            .map_err(|e| self.write_error(TxnId::NONE, e))?;
        let mut ask = queued.ask.clone();
        ask.outside = prepared.only_stops();
        let (query, fingerprint) = prepared.fingerprint();
        let plan = prepared.plan();
        let prepared = prepared.counting(self.db.query_tally(query, fingerprint, plan));
        Ok(Admitted {
            prepared,
            entry: queued.entry(&self.rt),
            ask,
            loads: false,
        })
    }

    /// Returns `bounds` holding a grant of the call `admitted` of the interactive transaction
    /// `tx`, if any, taken from the budget in its place in the queue, by the start of `tx` when
    /// given, the calling thread waiting there until the stops of `bounds` end the wait. A call
    /// that `bounds` already grants keeps its grant. Returns the call's leave with them, once
    /// `judge` lets it run under that grant.
    pub(super) fn granted(
        &self,
        admitted: &Admitted,
        tx: Option<&Txn>,
        bounds: Bounds,
        judge: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(Bounds, Leave), Error> {
        if let Some(grant) = &bounds.grant {
            let (leave, ()) = admitted.judged(grant, judge)?;
            return Ok((bounds, leave));
        }
        let own = (bounds.wait.parks()).map_err(|e| self.write_error(TxnId::NONE, e.into()))?;
        let stop = Stop::of(&bounds, None, OnWait::Park(own));
        let entry = Entry {
            start: tx.map_or(admitted.entry.start, Txn::began),
            ..admitted.entry
        };
        let grant: Arc<exec::Grant> = self
            .db
            .admit_entry(&entry, &admitted.ask, tx.and_then(Txn::xid), &stop)
            .map_err(|e| self.write_error(TxnId::NONE, e))?;
        let (leave, ()) = admitted.judged(&grant, judge)?;
        let bounds = Bounds {
            grant: Some(grant),
            ..bounds
        };
        Ok((bounds, leave))
    }
}

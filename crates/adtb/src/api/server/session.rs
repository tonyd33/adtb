use std::sync::Arc;

use crate::api::entered::{Enters, WeakHandle};
use adtb_lang::types::{Base, Fields, RelId, Ty};
use adtb_wire::wire::{self, Type};

use adtb_lang::ids::engine_ctor as k;

use crate::catalog::{
    AuditRow, COMMIT_CHANGES, COMMIT_HEAD, COMMIT_ORIGIN, COMMIT_POSITION, Codec, Numbered,
    Rewritten,
};
use crate::exec::{Grant, Val};
use crate::runtime::Runtime;
use crate::write::{self, Broken, Recorded, Txn};
use adtb_store::storage::Position;

use super::super::bundle::BundleWriter;
use super::super::error_value::Sums;
use super::super::wire::{change_set, from_wire, migration_change_set};
use super::super::{Entered, Error, RejectReason, TxnId};
use super::activity::Live;
use super::store::{self, Changes};
use super::tables::{Actor, CallOrigin, CallRow, CommitBy, RoleId, Tables, service};
use super::{Capability, RoleAuthority, require};

#[derive(Clone, Debug)]
pub struct RoleSession<R: Runtime = adtb_sys::os::OsRuntime> {
    pub(super) live: Arc<Live>,
    pub(super) engine: WeakHandle<R>,
    pub(super) id: RoleId,
    pub(super) name: String,
}

impl<R: Runtime> RoleSession<R> {
    /// Returns the session's id, as `sys::sessions` shows it.
    pub fn id(&self) -> u64 {
        self.live.id()
    }

    /// Returns the role name authenticated when the session was issued.
    pub fn role_name(&self) -> &str {
        &self.name
    }

    /// Returns `params`, the parameters of a CallText, as the names, types and values
    /// [`RoleSession::submit_text`] takes.
    ///
    /// Fail with `Malformed` naming a parameter whose value no value of its type encodes as, and
    /// with `Invalid` naming one whose type is not a base type, a set or an anonymous record of
    /// them, which the engine does not take as a parameter yet.
    pub fn text_params(&self, params: &[wire::Param]) -> Result<Vec<(String, Ty, Val)>, Error> {
        let e = self.engine.upgrade().ok_or_else(Error::closed)?;
        let schema = e.enter().schema().clone();
        (params.iter())
            .map(|p| {
                let ty = param_ty(&p.ty).ok_or_else(|| {
                    Error::invalid(format!(
                        "parameter `{}` is of a type the server does not take yet",
                        p.name
                    ))
                })?;
                let v = from_wire(&schema, &ty, &p.ty, &p.value).ok_or_else(|| {
                    Error::malformed(format!("parameter `{}` is no value of its type", p.name))
                })?;
                Ok((p.name.clone(), ty, v))
            })
            .collect()
    }

    pub(super) fn authority(&self) -> RoleAuthority<R> {
        RoleAuthority {
            engine: self.engine.clone(),
        }
    }
}

impl<R: Runtime> RoleAuthority<R> {
    /// Derive a principal after checking the session and assertion capability.
    pub fn principal(
        &self,
        session: &RoleSession<R>,
        assertion: Option<&Val>,
    ) -> Result<Val, Error> {
        self.access(false, |e, tx, id, _| {
            self.derive(
                session,
                &Tables::new(e.schema(), id, None),
                e,
                tx,
                assertion,
            )
        })
    }

    pub(super) fn derive(
        &self,
        session: &RoleSession<R>,
        t: &Tables<'_>,
        e: &Entered<'_, R>,
        tx: &Txn,
        assertion: Option<&Val>,
    ) -> Result<Val, Error> {
        self.checked(session, t, e, tx)?;
        let Some(assertion) = assertion else {
            return Ok(service(e.schema(), &session.name));
        };
        require(&t.grants(e, tx)?, session, Capability::Assert, false)?;
        e.principal(Some(assertion))
    }

    pub(super) fn record_refusal<T>(
        &self,
        session: &RoleSession<R>,
        caller: &Val,
        origin: &CallOrigin,
        got: Result<T, Error>,
    ) -> Result<T, Error> {
        if matches!(
            got,
            Err(Error::Rejected {
                reason: RejectReason::Denied { .. }
            })
        ) {
            let e = self.engine.upgrade().ok_or_else(Error::closed)?;
            let e = &e.call()?;
            if let Some(quarantined) = e.refusal() {
                return Err(quarantined);
            }
            e.audit_denied(&session.name, caller, origin, None)?;
        }
        got
    }
}

impl<R: Runtime> BundleWriter<'_, R> {
    /// Replace `old` of the relation `bundles` by `new` and record that `who` retired `bundle`, in
    /// a transaction of its own charged to the call's `grant`.
    pub(in super::super) fn retire_row(
        &self,
        e: &Entered<'_, R>,
        bundles: RelId,
        old: Val,
        new: Val,
        who: Actor<'_>,
        bundle: &str,
        grant: &Arc<Grant>,
    ) -> Result<(), Error> {
        let grant = Some(grant);
        store::run_under(e, true, grant, &mut |e, _, id, changes| {
            changes.delete(bundles, old.clone());
            changes.insert(bundles, new.clone());
            Tables::new(e.schema(), id, grant).audit_retire(e, changes, who, bundle)
        })
    }
}

/// Returns the BLAKE3-256 hash of `text`.
pub(super) fn text_hash(text: &str) -> [u8; 32] {
    *blake3::hash(text.as_bytes()).as_bytes()
}

impl<R: Runtime> Entered<'_, R> {
    /// Add the row of call `call`, the transaction `id`, to `tx` before its commit, charged to the
    /// call's `grant`.
    pub(super) fn audit_call_in(
        &self,
        tx: &Txn,
        id: TxnId,
        call: &CallRow<'_>,
        grant: Option<&Arc<Grant>>,
    ) -> Result<(), Error> {
        let seq = self.audit_seq()?;
        let t = Tables::new(self.schema(), id, grant);
        let mut changes = Changes::default();
        changes.insert(t.audit_relation(), t.call_row(self, seq, call)?);
        changes
            .apply(self, tx, grant)
            .map_err(|error| self.write_error(id, error))
    }

    /// Commit `tx`, the transaction `id`, its `Commit` row stating `by` charged to `grant`.
    /// Returns its commit position.
    ///
    /// On a failure, returns `Ok` with the commit's failure once the abort is recorded, else
    /// `Err` with the abort record's failure.
    pub(in super::super) fn commit_by(
        &self,
        id: TxnId,
        tx: Txn,
        by: &CommitBy<'_>,
        grant: Option<&Arc<Grant>>,
    ) -> Result<Position, Result<Error, Error>> {
        let mut insert = match self.commit_insert(id, by, grant) {
            Ok(insert) => insert,
            Err(err) => return Err(self.abandon(id, tx, || err)),
        };
        (self.db.commit_ending(tx, Recorded::By(&mut insert))).map_err(|ended| match ended {
            Ok(err) => Ok(self.write_error(id, err)),
            Err(record) => Err(self.write_error(id, record)),
        })
    }

    /// Returns the insert of the `Commit` row `by` states, by a statement of the transaction
    /// `id`, charged to `grant`.
    fn commit_insert<'a>(
        &'a self,
        id: TxnId,
        by: &'a CommitBy<'_>,
        grant: Option<&'a Arc<Grant>>,
    ) -> Result<impl FnMut(&Txn) -> Result<(), write::Error> + 'a, Error> {
        let t = Tables::new(self.schema(), id, grant);
        let principal = t.printed(by.caller, self.schema().principal)?;
        let audit = t.audit_relation();
        Ok(move |tx: &Txn| {
            let set = change_set(self.schema(), &tx.change_rows())
                .map_err(|e| Broken::CommitChanges(e.to_string()))?;
            let seq = self.db.deployment_id(audit, 1)?;
            let mut changes = Changes::default();
            let digest = *blake3::hash(&set).as_bytes();
            changes.insert(audit, t.commit_row(self, seq, by, &principal, digest));
            changes.apply(self, tx, grant)
        })
    }

    /// Returns the next audit sequence number, drawn outside any transaction that adds a row so
    /// that concurrent calls do not conflict over it.
    pub(super) fn audit_seq(&self) -> Result<i64, Error> {
        let audit = Tables::new(self.schema(), TxnId::NONE, None).audit_relation();
        self.db
            .deployment_id(audit, 1)
            .map_err(|error| self.write_error(TxnId::NONE, error))
    }

    /// Returns the failure of a change that must record a row of `catalog::audit`, while a mark
    /// on the database, or on a constructor or index of the audit, stops that row.
    pub(super) fn audit_unwritable(&self) -> Option<Error> {
        let audit = Tables::new(self.schema(), TxnId::NONE, None).audit_relation();
        let marked = self.db.admit_relation(audit).err()?;
        Some(self.write_error(TxnId::NONE, marked))
    }

    /// Record the call `call`, in a transaction of its own charged to the call's `grant`, unless
    /// a mark stops the row.
    pub(super) fn audit_call(
        &self,
        call: &CallRow<'_>,
        grant: Option<&Arc<Grant>>,
    ) -> Result<(), Error> {
        self.audit_unless_marked(|| {
            let seq = self.audit_seq()?;
            store::run_under(self, true, grant, &mut |e, _, id, changes| {
                let t = Tables::new(e.schema(), id, grant);
                changes.insert(t.audit_relation(), t.call_row(e, seq, call)?);
                Ok(())
            })
        })
    }

    /// Run `write`, the row of a call that changed nothing. A mark on the audit, found before or
    /// by `write`, leaves the row unwritten and the call's answer standing.
    pub(super) fn audit_unless_marked(
        &self,
        write: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let _open = self.enter()?;
        if self.audit_unwritable().is_some() {
            return Ok(());
        }
        write().or_else(|err| match self.audit_unwritable() {
            Some(_) => Ok(()),
            None => Err(err),
        })
    }

    /// Record, in a transaction of its own charged to the call's `grant`, that `role` running for
    /// `caller` was refused the call of `origin`, unless a mark stops the row.
    pub(in super::super) fn audit_denied(
        &self,
        role: &str,
        caller: &Val,
        origin: &CallOrigin,
        grant: Option<&Arc<Grant>>,
    ) -> Result<(), Error> {
        self.audit_unless_marked(|| {
            store::run_under(self, true, grant, &mut |e, _, id, changes| {
                Tables::new(e.schema(), id, grant).audit_denied(e, changes, role, caller, origin)
            })
        })
    }
}

/// Returns the type a parameter's descriptor `w` describes: a base type, a set of one, or an
/// anonymous record of them with no name twice. Returns `None` for any other.
fn param_ty(w: &Type) -> Option<Ty> {
    Some(Ty::Base(match w {
        Type::I8 => Base::I8,
        Type::I16 => Base::I16,
        Type::I32 => Base::I32,
        Type::I64 => Base::I64,
        Type::F32 => Base::F32,
        Type::F64 => Base::F64,
        Type::Decimal(s) => Base::Decimal(*s),
        Type::Text => Base::Text,
        Type::Bytes => Base::Bytes,
        Type::Instant => Base::Instant,
        Type::Date => Base::Date,
        Type::Time => Base::Time,
        Type::DateTime => Base::DateTime,
        Type::ZonedDateTime => Base::ZonedDateTime,
        Type::Duration => Base::Duration,
        Type::Period => Base::Period,
        Type::SortKey => Base::SortKey,
        Type::Set(e) => return Some(Ty::Set(Box::new(param_ty(e)?))),
        Type::Record { name, fields } if name.is_empty() && fields.is_empty() => {
            return Some(Ty::Unit);
        }
        Type::Record { name, fields } if name.is_empty() => {
            let mut names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
            names.sort_unstable();
            names.windows(2).all(|n| n[0] != n[1]).then_some(())?;
            let fs = (fields.iter())
                .map(|f| Some((f.name.clone(), param_ty(&f.ty)?)))
                .collect::<Option<Vec<_>>>()?;
            return Some(Ty::Record(Fields::new(fs)));
        }
        Type::Uuid
        | Type::Record { .. }
        | Type::Sum { .. }
        | Type::Key { .. }
        | Type::Newtype { .. } => return None,
    }))
}

/// Returns the `Commit` row of a migration rewriting rows as `rewrite` states, numbered as `n`,
/// stating `role` and `principal`: a row of `catalog::audit` at the schema the migration
/// produces, its position all ones and its `changes` the digest of the migration's change set.
/// Returns why when a row has no wire encoding.
pub(in crate::api) fn migration_commit_row(
    rewrite: &Rewritten<'_>,
    n: Numbered,
    role: &str,
    principal: &str,
) -> Result<Val, String> {
    let set = migration_change_set(
        rewrite.before,
        &rewrite.deleted,
        rewrite.after,
        &rewrite.inserted,
    )
    .map_err(|e| e.to_string())?;
    let digest = blake3::hash(&set);
    let origin = CallOrigin::Migration { version: n.version };
    let head = COMMIT_HEAD;
    let fields = vec![
        (head.seq, Val::Int(n.seq)),
        (head.at, Val::Instant(n.at)),
        (head.role, Val::text(role)),
        (head.principal, Val::text(principal)),
        (
            COMMIT_POSITION,
            Val::ctor(0, vec![Val::Int(-1), Val::Int(-1)]),
        ),
        (COMMIT_ORIGIN, Sums::new(rewrite.after).origin(&origin)),
        (
            COMMIT_CHANGES,
            Val::Bytes(Arc::from(&digest.as_bytes()[..])),
        ),
    ];
    let (c, fields) = Codec::<AuditRow>::new(rewrite.after).encode(k::AUDIT_COMMIT, fields);
    Ok(Val::ctor(c, fields))
}

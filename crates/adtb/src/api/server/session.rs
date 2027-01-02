use std::cell::Cell;
use std::sync::Arc;
use std::task::Waker;
use std::time::{Duration, SystemTime};

use crate::api::entered::{Enters, RETRY, WeakHandle};
use adtb_lang::types::{RelId, Ty};
use adtb_wire::wire::{self, Space, Type};

use adtb_lang::ids::engine_ctor as k;

use crate::catalog::{
    AUDIT, COMMIT_CHANGES, COMMIT_HEAD, COMMIT_ORIGIN, COMMIT_POSITION, Numbered, Rewritten,
};
use crate::exec::{Allotment, Declined, Grant, Val};
use crate::runtime::Runtime;
use crate::write::{self, Broken, Recorded, Txn, Waited};
use adtb_store::storage::Position;

use super::super::admitted::types_bytes;
use super::super::bundle::BundleWriter;
use super::super::door::OwnEntrance;
use super::super::error_value::Sums;
use super::super::stop::Stops;
use super::super::wire::{change_set, copied, from_wire, migration_change_set, structure};
use super::super::{Engine, Entered, Error, OWNER_ROLE, TxnId};
use super::activity::Live;
use super::ending::{CallRow, served, undecoded};
use super::gate::judges;
use super::requests::RequestId;
use super::store::{self, Changes};
use super::tables::{CallOrigin, CommitBy, RoleId, Stated, Tables, owner_principal, service};
use super::{Capability, RoleAuthority, require};

/// The memory a message of a session decodes to, of what every message may. Dropped, it gives the
/// memory back.
#[derive(Debug)]
pub struct Decoding(Allotment);

impl Decoding {
    /// Returns what `decode` makes of a message in this room, or `None` where it must wait for its
    /// turn to decode it from the start, or for the next step of its connection: `spent` says
    /// whether this one decoded a message that asks for room, and is set where this does.
    ///
    /// `judge` is asked before the message takes more than asks for no room, and before its failure
    /// is told, and its refusal goes before either.
    pub fn decoded<T>(
        &self,
        spent: &Cell<bool>,
        judge: impl Fn() -> Result<(), Error>,
        decode: impl Fn() -> Result<T, Error>,
    ) -> Result<Option<T>, Error> {
        let mut read = Ok(None);
        if !self.0.declined() {
            read = decode().map(Some);
        }
        if self.0.asks() {
            judge()?;
            self.0.admit();
        }
        if self.0.declined() && !(self.0.waits() || spent.replace(true)) {
            read = decode().map(Some);
        }
        match read {
            Err(_) if self.0.declined() => Ok(None),
            read => read.map_err(|err| judge().err().unwrap_or(err)),
        }
    }
}

impl Space for Decoding {
    fn take(&self, bytes: usize) -> wire::Result<()> {
        self.0.take(bytes).map_err(|declined| match declined {
            Declined::Overloaded => wire::Error::NoRoom,
            Declined::TooLarge { most } => wire::Error::Memory { most },
        })
    }
}

#[derive(Clone, Debug)]
pub struct RoleSession<R: Runtime = adtb_sys::os::OsRuntime> {
    pub(super) live: Arc<Live>,
    pub(super) engine: WeakHandle<R>,
    pub(super) id: RoleId,
    pub(super) name: String,
    /// How its requests come to the engine from a connection, the place of the first that waits.
    pub(super) entrance: OwnEntrance<R>,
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

    /// Have `waker` woken once the session is terminated, unless it was given one before.
    pub fn wake_when_terminated(&self, waker: &Waker) {
        if let Some(e) = self.engine.upgrade() {
            e.enter().activity.wake_when_terminated(&self.live, waker);
        }
    }

    /// Fail with `Terminated` once the session is terminated.
    pub fn live(&self) -> Result<(), Error> {
        self.live.open()
    }

    /// Run `f`, a step of a connection as [`RoleAuthority::step`] runs one, which begins a call or a
    /// transaction of the session, unless a migration or a compaction waits for its moment too.
    /// Else return `Ok(Err(after))`, how soon to try again, having run nothing.
    ///
    /// The first request that waits so on this handle is let in before a migration or a compaction
    /// asked for after it, which each clone holds for itself. That holds only for a caller that
    /// tries again within a second each time, on the same handle: one that tries less often, or on
    /// a clone made for each try, may wait through later ones too.
    ///
    /// Fail with what ends a request that waits: `Terminated` once the session is terminated, and
    /// `DeadlineExceeded` once `deadline` has passed.
    pub fn step<T>(
        &self,
        deadline: Option<SystemTime>,
        f: impl FnOnce() -> T,
    ) -> Result<Result<T, Duration>, Error> {
        let e = self.engine.upgrade().ok_or_else(Error::closed)?;
        let entered = (self.entrance).come(&e.enter().rt, |entrance| e.step(entrance));
        if let Ok(None) = entered {
            return self.waits(deadline, RETRY).map(Err);
        }
        Ok(Ok(f()))
    }

    /// Returns how soon to look again at a request of `deadline` that waits, `after` at most. Fail
    /// with what ends it, as [`RoleSession::step`] does.
    pub fn waits(&self, deadline: Option<SystemTime>, after: Duration) -> Result<Duration, Error> {
        let e = self.engine.upgrade().ok_or_else(Error::closed)?;
        self.live.open()?;
        let stops = Stops {
            deadline,
            ..Stops::default()
        };
        let e = e.enter();
        stops.check(&e.rt)?;
        let left = deadline.and_then(|by| by.duration_since(e.rt.wall()).ok());
        Ok(left.map_or(after, |left| left.min(after)))
    }

    /// Returns what a message of the session decodes in, to drop once its call is submitted or
    /// refused. Where it waits for its turn, `waker` is told when that comes.
    pub fn decoding(&self, waker: &Waker) -> Result<Decoding, Error> {
        let e = self.engine.upgrade().ok_or_else(Error::closed)?;
        Ok(Decoding(e.enter().db.allotment(
            self.id.0,
            self.id(),
            waker,
        )))
    }

    /// Returns the parameters of `text` as the names, types and values
    /// [`RoleSession::submit_text`] takes.
    ///
    /// Fail with `Malformed` naming a parameter whose value no value of its type encodes as, and
    /// with `Invalid` naming one whose type is not a base type, a set or an anonymous record of
    /// them, which the engine does not take as a parameter yet. Fail before they take memory that
    /// `decoding` does not give: with `Overloaded` when it may later, and with the statement limit of
    /// the most bytes a call may wait with when they take more than one message may.
    pub fn text_params(
        &self,
        text: &wire::TextCall,
        decoding: &Decoding,
    ) -> Result<Vec<(String, Ty, Val)>, Error> {
        let e = self.engine.upgrade().ok_or_else(Error::closed)?;
        let e = e.enter();
        let schema = e.schema().clone();
        let params = text.params(decoding).map_err(undecoded)?;
        let slots = 2 * params.len() * size_of::<(String, Ty, Val)>();
        decoding.take(slots).map_err(undecoded)?;
        (params.iter())
            .map(|p| {
                let ty = param_ty(&p.ty).ok_or_else(|| {
                    Error::invalid(format!(
                        "parameter `{}` is of a type the server does not take yet",
                        p.name
                    ))
                })?;
                let typed = types_bytes(&[(&p.name, ty.clone(), Val::Int(0))]);
                (decoding.take(2 * typed + copied(&p.value))).map_err(undecoded)?;
                let v = from_wire(&schema, &ty, &p.ty, &p.value).ok_or_else(|| {
                    Error::malformed(format!("parameter `{}` is no value of its type", p.name))
                })?;
                Ok((p.name.clone(), ty, v))
            })
            .collect()
    }

    /// Refuse `text`, recording that, from a role that may send no text, but not one `request` sends
    /// again, which its parameters match to its record.
    pub fn may_send(&self, text: &str, request: Option<RequestId>) -> Result<(), Error> {
        self.judged(CallOrigin::AdHoc(text_hash(text)), request, |row| {
            let looking = RoleAuthority {
                looks: true,
                ..self.authority()
            };
            looking.admit_caller(self, row, None)
        })
        .map(drop)
        .map_err(served)
    }

    /// Admit the role by `admit`, recording a refusal as one of a request from `origin`, or let a
    /// refused one on when `request` is known. Returns the row of the request.
    pub(super) fn judged(
        &self,
        origin: CallOrigin,
        request: Option<RequestId>,
        admit: impl FnOnce(&mut CallRow) -> Result<(), Error>,
    ) -> Result<CallRow, Error> {
        let e = self.engine.upgrade().ok_or_else(Error::closed)?;
        let mut row = CallRow::new(self, origin)?;
        let Err(refused) = admit(&mut row) else {
            return Ok(row);
        };
        match request {
            Some(id) if judges(&refused) && self.known(&e, id)? => Ok(row),
            _ => Err(row.refuse(&e, refused.into())),
        }
    }

    pub(super) fn authority(&self) -> RoleAuthority<R> {
        RoleAuthority {
            engine: self.engine.clone(),
            looks: false,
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
        who: CommitBy<'_>,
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

impl<R: Runtime> Engine<R> {
    /// Returns the insert of the `Commit` row `by` states, or for `None` that of a change the
    /// engine makes by itself, by a statement of the transaction `id` of a call that waited
    /// `waited`, charged to `grant`.
    pub(in super::super) fn commit_insert<'a>(
        &'a self,
        id: TxnId,
        by: Option<Stated>,
        grant: Option<&'a Arc<Grant>>,
        waited: Waited,
    ) -> impl FnMut(&Txn) -> Result<(), write::Error> + 'a {
        move |tx: &Txn| {
            let unstated = |e: Error| Broken::CommitChanges(e.to_string());
            let t = Tables::new(self.schema(), id, grant);
            let audit = t.audit_relation();
            let by = match by.clone() {
                Some(by) => by,
                None => Stated {
                    role: OWNER_ROLE.to_owned(),
                    principal: owner_principal(self.schema()).map_err(unstated)?,
                    origin: CallOrigin::Textless,
                },
            };
            let set = change_set(self.schema(), &tx.change_rows()).map_err(unstated)?;
            let seq = self.db.deployment_id(audit, 1)?;
            let mut changes = Changes::default();
            let digest = *blake3::hash(&set).as_bytes();
            changes.insert(audit, t.commit_row(self, seq, &by, digest));
            changes.apply(self, tx, grant, waited.clone())
        }
    }
}

impl<R: Runtime> Entered<'_, R> {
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
        let by = match Tables::new(self.schema(), id, grant).stated(by) {
            Ok(by) => by,
            Err(err) => return Err(self.abandon(id, tx, || err)),
        };
        let mut insert = self.commit_insert(id, Some(by), grant, self.waited());
        (self.db.commit_ending(tx, Recorded::By(&mut insert))).map_err(|ended| match ended {
            Ok(err) => Ok(self.write_error(id, err)),
            Err(record) => Err(self.write_error(id, record)),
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
}

/// Returns the type a parameter's descriptor `w` describes: a base type, a set of one, or an
/// anonymous record of them with no name twice. Returns `None` for any other.
fn param_ty(w: &Type) -> Option<Ty> {
    fn takes(w: &Type) -> bool {
        match w {
            Type::Set(e) => takes(e),
            Type::Record { name, fields } => {
                let mut names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
                names.sort_unstable();
                name.is_empty()
                    && names.windows(2).all(|n| n[0] != n[1])
                    && fields.iter().all(|f| takes(&f.ty))
            }
            Type::Uuid | Type::Sum { .. } | Type::Key { .. } | Type::Newtype { .. } => false,
            Type::I8
            | Type::I16
            | Type::I32
            | Type::I64
            | Type::F32
            | Type::F64
            | Type::Decimal(_)
            | Type::Text
            | Type::Bytes
            | Type::Instant
            | Type::Date
            | Type::Time
            | Type::DateTime
            | Type::ZonedDateTime
            | Type::Duration
            | Type::Period
            | Type::SortKey => true,
        }
    }
    takes(w).then(|| structure(w))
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
        (COMMIT_POSITION, Val::ctor(0, vec![Val::Int(-1); 3])),
        (COMMIT_ORIGIN, Sums::new(rewrite.after).origin(&origin)),
        (
            COMMIT_CHANGES,
            Val::Bytes(Arc::from(&digest.as_bytes()[..])),
        ),
    ];
    let (c, fields) = AUDIT.encode(k::AUDIT_COMMIT, fields);
    Ok(Val::ctor(c, fields))
}

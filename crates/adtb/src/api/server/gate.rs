//! The gate a role's call passes: the judgements of its principal, capabilities and grants, at
//! submit and again after its last wait before it runs. Whoever asks it answers what it refuses.

use crate::api::entered::{Enters, Handle};

use adtb_lang::ast::{self, AdhocItem};
use adtb_lang::check::{Command, Compiled};
use adtb_lang::schema::{ModuleDef, Schema, ValueDef};
use adtb_lang::types::{RelId, Ty};

use crate::exec::{Priority, Val};
use crate::runtime::Runtime;

use super::super::admitted::{Admitted, Authority, CALL_BYTES, Queued, types_bytes};
use super::super::bundle::bundle_name;
use super::super::command::{Need, free_params, need};
use super::super::registered::Callee;
use super::super::text::{Issuer, Parsed, Prepared, TextError, declared};
use super::super::{Entered, Error, FatalReason, OWNER_ROLE, RejectReason};
use super::adhoc::{Holds, refused_text, unanalysed};
use super::binding::{RoleBinding, Target, holds_call, owns};
use super::call::Work;
use super::ending::{CallRow, GateRefusal, is_denied};
use super::grant::Calls;
use super::manage::{Issued, Manage};
use super::requests::Sent;
use super::session::RoleSession;
use super::tables::{Tables, service};
use super::task::{TaskOptions, args_hash};
use super::{Capability, RoleAuthority, denied};

/// The authority of a role's call, judged by this gate alone: the issuer of its text, which
/// holds what the role held when judged.
pub(in crate::api) struct Judged(Option<Box<Issuer>>);

impl Judged {
    pub(in crate::api) fn issuer(self) -> Option<Issuer> {
        self.0.map(|i| *i)
    }
}

/// How a text comes to the gate.
pub(super) struct Coming<'t> {
    /// What its transaction declares beside the schema.
    pub(super) temps: Option<&'t Compiled>,
    /// Whether it runs in a transaction of its own.
    pub(super) own: bool,
    /// The hash of its arguments, once a request number has asked for it.
    pub(super) args: Option<[u8; 32]>,
}

/// A call of a session admitted: its program, its work, what the role's call is checked again by
/// and the engine held open.
pub(super) struct AdmittedAs<'e, R: Runtime> {
    pub(super) admitted: Admitted,
    pub(super) work: Work,
    pub(super) readmission: Readmission<R>,
    pub(super) entered: Entered<'e, R>,
}

impl<R: Runtime> RoleSession<R> {
    /// Admit ad hoc `text` of the session, each free name typed and bound by `params`, to run as
    /// a task under `opts`, `coming` as it states; in a transaction of its own, text that is one
    /// statement of roles or peer mappings runs as that statement, noting its caller and its
    /// arguments in `row` once they are known. Returns the admitted program, its work and the engine
    /// held open.
    pub(super) fn admit_text<'e>(
        &self,
        e: &'e Handle<R>,
        text: &str,
        coming: Coming<'_>,
        params: &[(&str, Ty, Val)],
        opts: &TaskOptions,
        row: &mut CallRow,
    ) -> Result<AdmittedAs<'e, R>, GateRefusal> {
        let Coming { temps, own, args } = coming;
        let authority = self.authority();
        let assertion = opts.call.assert.clone();
        authority.admit_caller(self, row, assertion.as_ref())?;
        let caller = row.caller.clone();
        let names: Vec<String> = params.iter().map(|(n, ..)| (*n).to_owned()).collect();
        let parsed = Prepared::parsed(text);
        let entered = e.call()?;
        let e = &entered;
        let mut issuer = match &parsed {
            Ok(parsed) => authority.admit_items(self, e, parsed.items(), &names)?,
            Err(_) => None,
        };
        let held = (self.name != OWNER_ROLE)
            .then(|| authority.holds(self))
            .transpose()?;
        let unseen = held.as_ref().filter(|h| !h.schema);
        if unseen.is_some_and(|h| {
            params
                .iter()
                .any(|(_, ty, _)| !declared(e.schema(), ty) || !h.names.may_type(e.schema(), ty))
        }) {
            return Err(refused_text(&self.name).into());
        }
        row.args = Some(names_hash(&names));
        if let Some((name, ..)) = params.iter().find(|(_, ty, _)| !declared(e.schema(), ty)) {
            let err = Error::invalid(format!("parameter `{name}` has no type of the schema"));
            return Err(GateRefusal::checked(err));
        }
        let given = params.iter().map(|(n, t, v)| (*n, t, v)).collect();
        let items = parsed.as_ref().ok().map(Parsed::items);
        row.args = Some(text_args(e.schema(), items, args, given).map_err(GateRefusal::checked)?);
        let capability_only = parsed
            .as_ref()
            .is_ok_and(|p| p.items().iter().all(is_capability_command));
        let hides = unseen.is_some() && parsed.is_ok() && !capability_only;
        let scope = unseen.map(|h| {
            let commanded = match &parsed {
                Ok(p) if capability_only => commanded(e.schema(), p.items()),
                _ => Vec::new(),
            };
            h.names.naming(commanded).scope(e.schema())
        });
        let checked = parsed
            .map_err(|err| TextError::Other(e.refusal().unwrap_or(err)))
            .and_then(|mut parsed| {
                let managed = match parsed.items() {
                    [item] if own => Manage::of(item, params).map_err(TextError::Other)?,
                    _ => None,
                };
                let items = match managed {
                    Some(_) => parsed.take_items(),
                    None => parsed.items().to_vec(),
                };
                let mut p = Prepared::naming(
                    &e.over(temps.unwrap_or(&e.compiled)),
                    scope.as_ref(),
                    &e.explained(),
                    &parsed,
                    params,
                    caller.clone(),
                )?;
                p.writes |= managed.is_some();
                let p = e.admit_text(Ok(p)).map_err(TextError::Other)?;
                let work = managed.map_or(Work::Text, |statement| {
                    Work::Manage(Box::new(Issued {
                        statement,
                        by: self.name.clone(),
                    }))
                });
                Ok((p, work, items))
            });
        let (p, work, items) = match checked {
            Ok(checked) => checked,
            Err(TextError::Checker(_)) if hides => return Err(refused_text(&self.name).into()),
            Err(TextError::Checker(err)) => {
                return Err(GateRefusal::checked(e.refusal().unwrap_or(err)));
            }
            Err(TextError::Other(err)) => return Err(GateRefusal::checked(err)),
        };
        if let Some(issuer) = &mut issuer {
            issuer.holds = Some(authority.admit_prepared(self, &p)?);
        }
        let readmission = match self.name == OWNER_ROLE {
            true => Readmission::Standing,
            false => Readmission::Text {
                session: self.clone(),
                items,
                params: names,
                assertion,
            },
        };
        let queued = Queued::new(
            self.live.caller(),
            Priority::AdHoc,
            opts.call.priority,
            opts.call.deadline,
            CALL_BYTES + text.len() + p.bytes() + types_bytes(params),
        );
        let admitted =
            e.admit_program(p, &queued, Authority::Role(Judged(issuer.map(Box::new))))?;
        Ok(AdmittedAs {
            admitted,
            work,
            readmission,
            entered,
        })
    }
}

impl<R: Runtime> RoleSession<R> {
    /// Returns what answers the call `row`, `refused` by the gate and sent under `sent`: the reply
    /// of the request it sends again, that its number has expired, else the refusal.
    pub(super) fn refused_sent<'e>(
        &self,
        e: &'e Handle<R>,
        row: &CallRow,
        refused: GateRefusal,
        sent: Option<&Sent<R>>,
    ) -> Result<AdmittedAs<'e, R>, GateRefusal> {
        match sent {
            Some(sent) if sent.resent.is_some() => self.replays(e, row, refused),
            Some(sent) if sent.expired && judges(&refused.error) => {
                let expired = Error::rejected(RejectReason::RequestExpired);
                Err(GateRefusal::checked(expired))
            }
            _ => Err(refused),
        }
    }

    /// Admit a request sent again whose call, `row`, is `refused`, to return its reply without
    /// running: to the schema owner, and to no other role, which the refusal shows may not read it.
    /// Fail with `refused` when it is no verdict on the call.
    fn replays<'e>(
        &self,
        e: &'e Handle<R>,
        row: &CallRow,
        refused: GateRefusal,
    ) -> Result<AdmittedAs<'e, R>, GateRefusal> {
        if !judges(&refused.error) {
            return Err(refused);
        }
        let why = (self.name != OWNER_ROLE).then_some(refused.error);
        self.nothing(e, row, Work::Replays(why), Readmission::Standing)
    }

    /// Admit a call that runs nothing, its request having run.
    fn nothing<'e>(
        &self,
        e: &'e Handle<R>,
        row: &CallRow,
        work: Work,
        readmission: Readmission<R>,
    ) -> Result<AdmittedAs<'e, R>, GateRefusal> {
        let entered = e.call()?;
        let nothing = Prepared::parsed("()")?;
        let over = entered.over(&entered.compiled);
        let caller = row.caller.clone();
        let p = Prepared::of_items(&over, &entered.explained(), &nothing, &[], caller)?;
        let from = self.live.caller();
        let queued = Queued::new(from, Priority::AdHoc, None, None, CALL_BYTES);
        let admitted = entered.admit_program(p, &queued, Authority::Role(Judged(None)))?;
        Ok(AdmittedAs {
            admitted,
            work,
            readmission,
            entered,
        })
    }
}

impl<R: Runtime> RoleBinding<R> {
    /// Admit the call of `ordinal` sent again under the number of a request that committed or runs,
    /// to return its reply whatever became of the bundle, when the session's role may still make
    /// the call.
    pub(super) fn admit_resent<'e>(
        &self,
        e: &'e Handle<R>,
        ordinal: u32,
        opts: &TaskOptions,
        row: &mut CallRow,
    ) -> Result<AdmittedAs<'e, R>, GateRefusal> {
        let assertion = opts.call.assert.clone();
        if let Err(refused) = self.admit_call(ordinal, assertion.as_ref(), row, false) {
            return self.session().replays(e, row, refused.into());
        }
        let work = Work::Registered(Box::new(self.registered().unadmitted(ordinal)));
        let readmission = Readmission::Registered {
            binding: self.clone(),
            ordinal,
            assertion,
        };
        self.session().nothing(e, row, work, readmission)
    }

    /// Admit the call of `ordinal` with `args` to run as a task under `opts`, in a transaction of
    /// its own when `in_txn` is `None`, else in one that is read-only when it holds `true`, noting
    /// its caller and its arguments in `row` once they are known. Returns the admitted program, the
    /// work of its result and the engine held open.
    pub(super) fn admit_registered<'e>(
        &self,
        e: &'e Handle<R>,
        ordinal: u32,
        args: &[Val],
        opts: &TaskOptions,
        in_txn: Option<bool>,
        row: &mut CallRow,
    ) -> Result<AdmittedAs<'e, R>, GateRefusal> {
        let session = self.session();
        let assertion = opts.call.assert.clone();
        self.admit_call(ordinal, assertion.as_ref(), row, false)?;
        let entered = e.call()?;
        let e = &entered;
        if row.args.is_none() {
            row.args = Some(self.registered().arguments(ordinal, args)?);
        }
        let caller = row.caller.clone();
        let (bound, mut p) = (self.registered().bound(e, ordinal, args, caller, in_txn))
            .map_err(GateRefusal::checked)?;
        p.definer = Some(self.registered().name().to_owned());
        let readmission = Readmission::Registered {
            binding: self.clone(),
            ordinal,
            assertion,
        };
        let queued = self.registered().queued(
            session.live.caller(),
            args,
            opts.call.priority,
            opts.call.deadline,
        );
        let admitted = e.admit_program(p, &queued, Authority::Role(Judged(None)))?;
        Ok(AdmittedAs {
            admitted,
            work: Work::Registered(Box::new(bound)),
            readmission,
            entered,
        })
    }

    /// Refuse the call of `ordinal`, about to run, as [`submit`](RoleBinding::submit) does. Returns
    /// whether it renews the bundle's lease.
    fn recheck(
        &self,
        e: &Entered<'_, R>,
        ordinal: u32,
        assertion: Option<&Val>,
        row: &mut CallRow,
    ) -> Result<bool, Error> {
        self.admit_call(ordinal, assertion, row, false)?;
        e.admit(self.registered().name(), self.callee(ordinal).name)
    }

    /// Note in `row` the principal of a call of `ordinal`, from one observation of the role and its
    /// grants. Refuse with one `Denied` detail a stale session, an assertion without `assert`, and a
    /// role holding no grant of the call.
    pub(super) fn admit_call(
        &self,
        ordinal: u32,
        assertion: Option<&Val>,
        row: &mut CallRow,
        looks: bool,
    ) -> Result<(), Error> {
        let session = self.session();
        let bundle = self.registered().name();
        let callee = self.callee(ordinal);
        let authority = RoleAuthority {
            looks,
            ..session.authority()
        };
        let observed = authority.access(false, |e, tx, id, _| {
            let t = Tables::new(e.schema(), id, None);
            let principal = authority.derive(session, &t, e, tx, assertion)?;
            let stored = e.deployed.read(&e.rt);
            if owns(&stored, stored.bundles.get(bundle), session.id.0) {
                return Ok((principal, true));
            }
            let target = Target::new(bundle, callee.name, callee.function);
            let grants = t.grants(e, tx)?;
            let held = holds_call(e, &Calls::new(e), &grants, &session.name, &target);
            Ok((principal, held))
        });
        match observed {
            Ok((principal, held)) => {
                row.caller = principal;
                if held {
                    return Ok(());
                }
            }
            Err(err) if is_denied(&err) => {
                let e = session.engine.upgrade().ok_or_else(Error::closed)?;
                row.caller = service(e.enter().schema(), &session.name);
            }
            Err(err) => return Err(err),
        }
        Err(denied(format!(
            "role `{}` may not make this call",
            session.name
        )))
    }

    /// Returns what `ordinal`, an ordinal of a submitted call, names.
    fn callee(&self, ordinal: u32) -> Callee<'_> {
        (self.registered().callee(ordinal)).expect("a submitted call's ordinal names a callable")
    }
}

impl<R: Runtime> RoleAuthority<R> {
    /// Note in `row` the principal ad hoc text of `session` runs for, refusing with `Denied` a
    /// dropped role and a role lacking `adhoc`, or `assert` when `assertion` is given, for the
    /// role's own principal. A database quarantined whole has no grants to read, and the embedded
    /// owner holds `adhoc` without them.
    pub(super) fn admit_caller(
        &self,
        session: &RoleSession<R>,
        row: &mut CallRow,
        assertion: Option<&Val>,
    ) -> Result<(), Error> {
        let e = self.engine.upgrade().ok_or_else(Error::closed)?;
        let e = e.enter();
        let service = service(e.schema(), &session.name);
        if session.name == OWNER_ROLE && assertion.is_none() && e.db.admit_database().is_err() {
            row.caller = service;
            return Ok(());
        }
        let judged = (self.require(session, Capability::Adhoc, false))
            .and_then(|()| self.principal(session, assertion));
        match judged {
            Ok(principal) => row.caller = principal,
            Err(err) => {
                if is_denied(&err) {
                    row.caller = service;
                }
                return Err(err);
            }
        }
        Ok(())
    }

    /// Refuse parsed ad hoc `items` of `session` unless the role may issue the commands among
    /// them and they hold no statement of management, with `Denied`, before the checker reads
    /// them. Returns the issuer of a role but the schema owner; [`RoleAuthority::admit_prepared`]
    /// decides its queries and writes once they are checked.
    fn admit_items(
        &self,
        session: &RoleSession<R>,
        e: &Entered<'_, R>,
        items: &[AdhocItem],
        params: &[String],
    ) -> Result<Option<Issuer>, Error> {
        if session.name == OWNER_ROLE {
            return Ok(None);
        }
        let params = free_params(e.schema(), params);
        for item in items {
            let c = match item {
                AdhocItem::Command(c, _) => c,
                AdhocItem::Expr(_)
                | AdhocItem::Write(_)
                | AdhocItem::Transact(_)
                | AdhocItem::Temp(_) => continue,
                AdhocItem::Role(..) | AdhocItem::Peer(..) => {
                    self.require(session, Capability::Schema, false)?;
                    continue;
                }
                AdhocItem::Grant(_) | AdhocItem::Revoke(_) => {
                    return Err(denied(
                        "management statements run only for the embedded owner's role",
                    ));
                }
            };
            match need(c, &params) {
                Need::Capabilities(capabilities, files) => {
                    for capability in capabilities.iter().chain(&files) {
                        self.require(session, *capability, false)?;
                    }
                }
                Need::BundleOwner(bundle) => {
                    let name = bundle_name(bundle);
                    let deployed = e.deployed.read(&e.rt);
                    let owner = deployed.bundles.get(&name).map(|r| deployed.owner_of(r));
                    drop(deployed);
                    if owner != Some(session.id.0) {
                        return Err(denied(format!(
                            "role `{}` does not own bundle {name}",
                            session.name
                        )));
                    }
                }
                Need::SchemaOwner => {
                    return Err(denied(
                        "this command as written runs only for the embedded owner's role",
                    ));
                }
            }
        }
        Ok(Some(Issuer {
            role: session.name.clone(),
            session: session.live.id(),
            holds: None,
        }))
    }

    /// Refuse text `p` of `session` with `Denied` unless the role now holds all it reads and
    /// writes, and name what it lacks only to a role that may read the schema. Refuse a text it
    /// cannot analyse. Returns what the role holds.
    fn admit_prepared(&self, session: &RoleSession<R>, p: &Prepared) -> Result<Holds, GateRefusal> {
        let holds = self.holds(session)?;
        let lacking = (holds.lacked_by(p)).map_err(|err| GateRefusal::checked(unanalysed(err)))?;
        let uncalled = p.functions().iter().find(|f| {
            let def = &p.schema().functions[f.0 as usize];
            !p.schema().module(def.module).engine && !holds.may_call(**f)
        });
        let unseen = p
            .commands()
            .iter()
            .any(|c| matches!(c.command, Command::PrintSchema))
            && !holds.schema;
        let Some(detail) = lacking
            .first()
            .map(|r| r.text(p.schema()))
            .or(uncalled.map(|f| {
                let name = &p.schema().functions[f.0 as usize].name;
                (format!("calls `{name}`"), "call")
            }))
            .or(unseen.then(|| ("reads the schema".to_owned(), "read")))
        else {
            return Ok(holds);
        };
        Err(GateRefusal::from(if holds.schema {
            denied(format!(
                "role `{}` {} and lacks {}",
                session.name, detail.0, detail.1
            ))
        } else {
            refused_text(&session.name)
        }))
    }
}

/// What a task rechecks after its last wait before it runs.
pub(super) enum Readmission<R: Runtime> {
    /// Nothing: text of the schema owner, or a call that runs nothing.
    Standing,
    Text {
        session: RoleSession<R>,
        items: Vec<AdhocItem>,
        params: Vec<String>,
        assertion: Option<Val>,
    },
    Registered {
        binding: RoleBinding<R>,
        ordinal: u32,
        assertion: Option<Val>,
    },
}

/// What a call that may run stands on.
#[derive(Default)]
pub(super) struct Standing {
    /// What the role of a text holds now.
    pub(super) holds: Option<Holds>,
    /// Whether the call renews its bundle's lease.
    pub(super) renews: bool,
}

impl<R: Runtime> Readmission<R> {
    /// Refuse the call, whose row is `row`, with `Denied` unless the session's role may still make
    /// it, and a registered call whose bundle has left its lifecycle. Judge a text under its own
    /// spend, refusing it past the spend as at its submit.
    pub(super) fn check(
        &self,
        e: &Entered<'_, R>,
        admitted: &Admitted,
        row: &mut CallRow,
    ) -> Result<Standing, GateRefusal> {
        match self {
            Readmission::Standing => Ok(Standing::default()),
            Readmission::Text {
                session,
                items,
                params,
                assertion,
            } => {
                let authority = session.authority();
                authority.admit_caller(session, row, assertion.as_ref())?;
                let issuer = authority.admit_items(session, e, items, params)?;
                let holds = issuer
                    .map(|_| authority.admit_prepared(session, admitted.prepared()))
                    .transpose()?;
                Ok(Standing {
                    holds,
                    renews: false,
                })
            }
            Readmission::Registered {
                binding,
                ordinal,
                assertion,
            } => {
                let renews = binding.recheck(e, *ordinal, assertion.as_ref(), row)?;
                Ok(Standing {
                    holds: None,
                    renews,
                })
            }
        }
    }
}

/// Returns whether `item` is a command a capability alone decides, holding no expression the
/// role's grants decide.
fn is_capability_command(item: &AdhocItem) -> bool {
    use ast::Command as C;
    let AdhocItem::Command(command, _) = item else {
        return false;
    };
    match command {
        C::Vacuum(_)
        | C::Verify(_)
        | C::Reindex { .. }
        | C::Compact(_)
        | C::FinalizeUpgrade
        | C::RetireBundle(_)
        | C::SupersedeBundle(..)
        | C::RegisterBundle(_)
        | C::ApplyMigrations(_)
        | C::PrintSchema
        | C::LedgerDigest
        | C::RotateKek(_)
        | C::RotateDek
        | C::DestroyDek(_)
        | C::Backup { .. } => true,
        C::Explain { .. }
        | C::PinPlan(_)
        | C::UnpinPlan(_)
        | C::CancelCall(_)
        | C::TerminateSession(_)
        | C::SetSetting(..)
        | C::Export { .. }
        | C::ArchiveAudit { .. }
        | C::Dump { .. }
        | C::Restore { .. } => false,
    }
}

/// Returns the parameters `items` give as the passphrase of a `dump` or `restore`, or `None` when
/// an operand is not a bare name.
fn passphrases(items: &[AdhocItem]) -> Option<Vec<&str>> {
    let operands = items.iter().filter_map(|item| match item {
        AdhocItem::Command(ast::Command::Dump { encrypt, .. }, _) => encrypt.as_ref(),
        AdhocItem::Command(ast::Command::Restore { decrypt, .. }, _) => decrypt.as_deref(),
        AdhocItem::Role(ast::RoleStmt::AlterPassword(_, password), _) => Some(password),
        _ => None,
    });
    let names = operands.map(|k| match &k.kind {
        ast::ExprKind::Name(q) if q.module.is_none() => Some(q.name.text.as_str()),
        _ => None,
    });
    names.collect()
}

/// Returns every relation of a user module the relation names in `items` may denote.
fn commanded(schema: &Schema, items: &[AdhocItem]) -> Vec<RelId> {
    let mut out = Vec::new();
    for item in items {
        let AdhocItem::Command(
            ast::Command::Vacuum(name)
            | ast::Command::Verify(Some(name))
            | ast::Command::Reindex { relation: name, .. },
            _,
        ) = item
        else {
            continue;
        };
        let denoted = |module: &ModuleDef| match module.values.get(&*name.name.text) {
            Some(ValueDef::Relation(r)) if !module.engine => Some(*r),
            _ => None,
        };
        match &name.module {
            Some(m) => out.extend(
                schema
                    .module_named(&m.text)
                    .and_then(|id| denoted(schema.module(id))),
            ),
            None => out.extend(schema.modules.iter().filter_map(|m| denoted(m))),
        }
    }
    out
}

/// Returns whether `refused`, the refusal of a call, is a verdict on the call: on its text, its
/// bundle, its size or its role's rights. Any other says something of the moment it came at, the
/// session it came from or the engine.
pub(super) fn judges(refused: &Error) -> bool {
    use RejectReason as R;
    match refused {
        Error::Rejected { reason } => matches!(
            reason,
            R::Denied { .. }
                | R::Invalid { .. }
                | R::Untranslatable { .. }
                | R::StatementLimit { .. }
                | R::HistoryUnavailable { .. }
                | R::WrongVersion { .. }
                | R::VersionMismatch { .. }
                | R::CatalogMismatch { .. }
                | R::UnknownQuery
                | R::UnknownBundle { .. }
                | R::Retired { .. }
                | R::BundleExpired { .. }
                | R::BundleStale { .. }
                | R::BundleSuperseded { .. }
        ),
        Error::Fatal { reason } => matches!(
            reason,
            FatalReason::Quarantined { .. } | FatalReason::MissingFunction { .. }
        ),
        Error::Retry { .. } => false,
    }
}

/// Returns the arguments hash the request of a text with `params` is recorded with. A text whose
/// request is recorded holds no passphrase, so it is the audit's.
pub(super) fn request_args(schema: &Schema, params: &[(&str, Ty, Val)]) -> Result<[u8; 32], Error> {
    if !params.iter().all(|(_, ty, _)| declared(schema, ty)) {
        return Err(Error::invalid("a parameter has no type of the schema"));
    }
    let given: Vec<_> = params.iter().map(|(n, t, v)| (*n, t, v)).collect();
    args_hash(schema, &given)
}

/// Returns the audit's arguments hash of a text of `items`, `None` when it does not parse, with
/// `params` as parameters: that of the names alone unless each passphrase it gives is known, and
/// `all`, that of every parameter when it is known, when it gives none.
///
/// Preconditions: every declaration a type of `params` names is one of `schema`.
fn text_args(
    schema: &Schema,
    items: Option<&[AdhocItem]>,
    all: Option<[u8; 32]>,
    mut params: Vec<(&str, &Ty, &Val)>,
) -> Result<[u8; 32], Error> {
    let Some(secret) = items.and_then(passphrases) else {
        let names: Vec<String> = params.iter().map(|(n, ..)| (*n).to_owned()).collect();
        return Ok(names_hash(&names));
    };
    if let Some(all) = all.filter(|_| secret.is_empty()) {
        return Ok(all);
    }
    params.retain(|(n, ..)| !secret.contains(n));
    args_hash(schema, &params)
}

/// Returns the audit's arguments hash of `text` with `params`, stopped before its check, as its
/// check would have.
pub(super) fn unchecked_args(
    schema: &Schema,
    text: &str,
    params: Vec<(&str, &Ty, &Val)>,
) -> [u8; 32] {
    let parsed = Prepared::parsed(text);
    let items = parsed.as_ref().ok().map(Parsed::items);
    let names: Vec<String> = params.iter().map(|(n, ..)| (*n).to_owned()).collect();
    (params.iter().all(|(_, ty, _)| declared(schema, ty)))
        .then(|| text_args(schema, items, None, params).ok())
        .flatten()
        .unwrap_or_else(|| names_hash(&names))
}

/// Returns the audit's arguments hash of a text whose values do not print: that of their names.
fn names_hash(names: &[String]) -> [u8; 32] {
    let mut sorted: Vec<&String> = names.iter().collect();
    sorted.sort();
    let mut hasher = blake3::Hasher::new();
    for name in sorted {
        hasher.update(name.as_bytes());
        hasher.update(&[0]);
    }
    *hasher.finalize().as_bytes()
}

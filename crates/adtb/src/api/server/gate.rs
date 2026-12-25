//! The gate a role's call passes: the judgements of its principal, capabilities and grants, at
//! submit and again when it leaves the queue, each refusal for privilege recorded in the audit.

use crate::api::entered::{Enters, Handle};

use adtb_lang::ast::{self, AdhocItem};
use adtb_lang::check::{Command, Compiled};
use adtb_lang::schema::{ModuleDef, Schema, ValueDef};
use adtb_lang::types::{RelId, Ty};

use crate::exec::{Priority, Val};
use crate::runtime::Runtime;

use super::super::admitted::{Admitted, Authority, CALL_BYTES, Queued};
use super::super::bundle::bundle_name;
use super::super::command::{Need, free_params, need};
use super::super::registered::{Callee, Registered};
use super::super::text::{Issuer, Parsed, Prepared, TextError, declared};
use super::super::{Entered, Error, OWNER_ROLE, RejectReason};
use super::adhoc::{Holds, refused_text, unanalysed};
use super::binding::{RoleBinding, Target, holds_call, owns};
use super::call::{RoleCall, Work};
use super::grant::Calls;
use super::manage::{Issued, Manage};
use super::session::{RoleSession, text_hash};
use super::tables::{CallOrigin, CallRow, Tables, service};
use super::task::{TaskOptions, args_hash};
use super::unchecked::NamedParam;
use super::{Capability, RoleAuthority, denied};

/// The authority of a role's call, judged by this gate alone: the issuer of its text, which
/// holds what the role held when judged.
pub(in crate::api) struct Judged(Option<Box<Issuer>>);

impl Judged {
    pub(in crate::api) fn issuer(self) -> Option<Issuer> {
        self.0.map(|i| *i)
    }
}

/// A role session asking for ad hoc text, and the caller it asks as.
struct Asking<'a, R: Runtime> {
    session: &'a RoleSession<R>,
    caller: &'a Val,
}

/// A call of a session admitted: its program, its work, what the role's call keeps and the engine
/// held open.
pub(super) struct AdmittedAs<'e, R: Runtime> {
    pub(super) admitted: Admitted,
    pub(super) work: Work,
    pub(super) call: RoleCall<R>,
    pub(super) entered: Entered<'e, R>,
}

impl<R: Runtime> RoleSession<R> {
    /// Admit ad hoc `text` of the session, each free name typed and bound by `params`, to run as
    /// a task under `opts`, in a transaction of its own when `own` holds, where text that is one
    /// statement of roles or peer mappings runs as that statement. Returns the admitted program,
    /// its work, its call and the engine held open.
    #[expect(clippy::too_many_lines, reason = "split it below the threshold")]
    pub(super) fn admit_text<'e>(
        &self,
        e: &'e Handle<R>,
        text: &str,
        temps: Option<&Compiled>,
        own: bool,
        params: &[(&str, Ty, Val)],
        opts: &TaskOptions,
    ) -> Result<AdmittedAs<'e, R>, Error> {
        let authority = RoleAuthority {
            engine: self.engine.clone(),
        };
        let assertion = opts.call.assert.clone();
        let hash = text_hash(text);
        let origin = CallOrigin::AdHoc(hash);
        let caller = authority.admit_caller(self, &hash, assertion.as_ref())?;
        let names: Vec<String> = params.iter().map(|(n, ..)| (*n).to_owned()).collect();
        let parsed = Prepared::parsed(text);
        let entered = e.call()?;
        let e = &entered;
        let mut issuer = match &parsed {
            Ok(parsed) => {
                let asking = Asking {
                    session: self,
                    caller: &caller,
                };
                authority.admit_items(asking, e, parsed.items(), &names, &hash)?
            }
            Err(_) => None,
        };
        let held = (self.name != OWNER_ROLE)
            .then(|| authority.holds(self))
            .transpose()?;
        let unseen = held.as_ref().filter(|h| !h.schema);
        let refused = || {
            if let Some(quarantined) = e.refusal() {
                return quarantined;
            }
            match e.audit_denied(&self.name, &caller, &origin, None) {
                Ok(()) => refused_text(&self.name),
                Err(err) => err,
            }
        };
        let failed = |args: &[u8; 32], err: Error| {
            e.audit_call(
                &CallRow {
                    role: &self.name,
                    caller: &caller,
                    origin: &origin,
                    args,
                    failed: Some(&err),
                },
                None,
            )
            .map_or_else(|audit| audit, |()| err)
        };
        if unseen.is_some_and(|h| {
            params
                .iter()
                .any(|(_, ty, _)| !declared(e.schema(), ty) || !h.names.may_type(e.schema(), ty))
        }) {
            return Err(refused());
        }
        if let Some((name, ..)) = params.iter().find(|(_, ty, _)| !declared(e.schema(), ty)) {
            let err = Error::invalid(format!("parameter `{name}` has no type of the schema"));
            return Err(failed(&names_hash(&names), err));
        }
        let given = params.iter().map(|(n, t, v)| (*n, t, v)).collect();
        let args = match text_args(e.schema(), parsed.as_ref().ok().map(Parsed::items), given) {
            Ok(args) => args,
            Err(err) => return Err(failed(&names_hash(&names), err)),
        };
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
            Err(TextError::Checker(_)) if hides => return Err(refused()),
            Err(TextError::Checker(err)) => {
                let err = e.refusal().unwrap_or(err);
                return Err(failed(&args, err));
            }
            Err(TextError::Other(err)) => return Err(failed(&args, err)),
        };
        if let Some(issuer) = &mut issuer {
            let asking = Asking {
                session: self,
                caller: &caller,
            };
            issuer.holds = Some(authority.admit_prepared(asking, e, &p, issuer, Some(&args))?);
        }
        let readmission = (self.name != OWNER_ROLE).then(|| Readmission::Text {
            session: self.clone(),
            text: hash,
            items,
            params: names,
            assertion,
        });
        let call = RoleCall {
            role: self.name.clone(),
            session: self.live.clone(),
            origin,
            args,
            readmission,
        };
        let queued = Queued::new(
            self.live.caller(),
            Priority::AdHoc,
            opts.call.priority,
            opts.call.deadline,
            CALL_BYTES + text.len() + p.bytes(),
        );
        let admitted =
            e.admit_program(p, &queued, Authority::Role(Judged(issuer.map(Box::new))))?;
        Ok(AdmittedAs {
            admitted,
            work,
            call,
            entered,
        })
    }
}

impl<R: Runtime> RoleBinding<R> {
    /// Admit the call of `ordinal` with `args` to run as a task under `opts`, in a transaction of
    /// its own when `in_txn` is `None`, else in one that is read-only when it holds `true`.
    /// Returns the admitted program, the work of its result, its call and the engine held open.
    pub(super) fn admit_registered<'e>(
        &self,
        e: &'e Handle<R>,
        ordinal: u32,
        args: &[Val],
        opts: &TaskOptions,
        in_txn: Option<bool>,
    ) -> Result<AdmittedAs<'e, R>, Error> {
        let session = self.session();
        let callee = self
            .registered()
            .callee(ordinal)
            .ok_or_else(|| Error::rejected(RejectReason::UnknownQuery))?;
        let origin = self.origin(&callee, ordinal);
        if let Some(refused) = e.enter().refused_whole() {
            return Err(refused);
        }
        let assertion = opts.call.assert.clone();
        let caller = session.authority().admit_call(
            session,
            self.registered(),
            &callee,
            &origin,
            assertion.as_ref(),
        )?;
        let entered = e.call()?;
        let e = &entered;
        let hash = self.registered().arguments(ordinal, args)?;
        let (bound, p) = match (self.registered()).bound(e, ordinal, args, caller.clone(), in_txn) {
            Ok(bound) => bound,
            Err(err) => {
                e.audit_call(
                    &CallRow {
                        role: &session.name,
                        caller: &caller,
                        origin: &origin,
                        args: &hash,
                        failed: Some(&err),
                    },
                    None,
                )?;
                return Err(err);
            }
        };
        let call = RoleCall {
            role: session.name.clone(),
            session: session.live.clone(),
            origin,
            args: hash,
            readmission: Some(Readmission::Registered {
                binding: self.clone(),
                ordinal,
                assertion,
            }),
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
            call,
            entered,
        })
    }

    /// Refuse the call of `ordinal`, leaving the queue, as [`submit`](RoleBinding::submit) does.
    fn recheck(
        &self,
        e: &Entered<'_, R>,
        ordinal: u32,
        assertion: Option<&Val>,
    ) -> Result<(), Error> {
        let callee = self
            .registered()
            .callee(ordinal)
            .expect("a submitted call's ordinal names a callable");
        let origin = self.origin(&callee, ordinal);
        self.session().authority().admit_call(
            self.session(),
            self.registered(),
            &callee,
            &origin,
            assertion,
        )?;
        e.admit(self.registered().name(), callee.name).map(drop)
    }
}

impl<R: Runtime> RoleAuthority<R> {
    /// Returns the principal ad hoc text of hash `text` of `session` runs for, refusing a dropped
    /// role and a role lacking `adhoc`, or `assert` when `assertion` is given, with `Denied`
    /// recorded in the audit. A database quarantined whole has no grants to read, and the embedded
    /// owner holds `adhoc` without them.
    pub(super) fn admit_caller(
        &self,
        session: &RoleSession<R>,
        text: &[u8; 32],
        assertion: Option<&Val>,
    ) -> Result<Val, Error> {
        let e = self.engine.upgrade().ok_or_else(Error::closed)?;
        let e = e.enter();
        let service = service(e.schema(), &session.name);
        let origin = CallOrigin::AdHoc(*text);
        if session.name == OWNER_ROLE && assertion.is_none() && e.db.admit_database().is_err() {
            return Ok(service);
        }
        self.demand(session, &service, &origin, Capability::Adhoc)?;
        if assertion.is_some() {
            self.demand(session, &service, &origin, Capability::Assert)?;
        }
        self.admit_principal(session, &service, &origin, assertion)
    }

    /// Returns the principal of `session`, recording a `Denied` refusal for `service`.
    pub(super) fn admit_principal(
        &self,
        session: &RoleSession<R>,
        service: &Val,
        origin: &CallOrigin,
        assertion: Option<&Val>,
    ) -> Result<Val, Error> {
        let got = self.principal(session, assertion);
        self.record_refusal(session, service, origin, got)
    }

    /// Refuse parsed ad hoc `items` of `session` unless the role may issue the commands among
    /// them and they hold no statement of management, with `Denied` recorded in the audit, before
    /// the checker reads them. Returns the issuer of a role but the schema owner;
    /// [`RoleAuthority::admit_prepared`] decides its queries and writes once they are checked.
    fn admit_items(
        &self,
        Asking { session, caller }: Asking<'_, R>,
        e: &Entered<'_, R>,
        items: &[AdhocItem],
        params: &[String],
        text: &[u8; 32],
    ) -> Result<Option<Issuer>, Error> {
        if session.name == OWNER_ROLE {
            return Ok(None);
        }
        let params = free_params(e.schema(), params);
        let origin = CallOrigin::AdHoc(*text);
        let refuse = |detail: &str| -> Result<Option<Issuer>, Error> {
            if let Some(quarantined) = e.refusal() {
                return Err(quarantined);
            }
            e.audit_denied(&session.name, caller, &origin, None)?;
            Err(denied(detail))
        };
        for item in items {
            let c = match item {
                AdhocItem::Command(c, _) => c,
                AdhocItem::Expr(_)
                | AdhocItem::Write(_)
                | AdhocItem::Transact(_)
                | AdhocItem::Temp(_) => continue,
                AdhocItem::Role(..) | AdhocItem::Peer(..) => {
                    self.demand(session, caller, &origin, Capability::Schema)?;
                    continue;
                }
                AdhocItem::Grant(_) | AdhocItem::Revoke(_) => {
                    return refuse("management statements run only for the embedded owner's role");
                }
            };
            match need(c, &params) {
                Need::Capabilities(capabilities, files) => {
                    for capability in capabilities.iter().chain(&files) {
                        self.demand(session, caller, &origin, *capability)?;
                    }
                }
                Need::BundleOwner(bundle) => {
                    let name = bundle_name(bundle);
                    let deployed = e.deployed.read(&e.rt);
                    let owner = deployed.bundles.get(&name).map(|r| deployed.owner_of(r));
                    drop(deployed);
                    if owner != Some(session.id.0) {
                        return refuse(&format!(
                            "role `{}` does not own bundle {name}",
                            session.name
                        ));
                    }
                }
                Need::SchemaOwner => {
                    return refuse(
                        "this command as written runs only for the embedded owner's role",
                    );
                }
            }
        }
        Ok(Some(Issuer {
            role: session.name.clone(),
            text: *text,
            session: session.live.id(),
            holds: None,
        }))
    }

    fn demand(
        &self,
        session: &RoleSession<R>,
        caller: &Val,
        origin: &CallOrigin,
        capability: Capability,
    ) -> Result<(), Error> {
        let got = self.require(session, capability, false);
        self.record_refusal(session, caller, origin, got)
    }

    /// Refuse text `p` of `session` unless the role now holds all it reads and writes, with
    /// `Denied` recorded in the audit, and name what it lacks only to a role that may read the
    /// schema. Refuse a text it cannot analyse, with its `Call` row recorded under `args` when
    /// given. Returns what the role holds.
    fn admit_prepared(
        &self,
        Asking { session, caller }: Asking<'_, R>,
        e: &Entered<'_, R>,
        p: &Prepared,
        issuer: &Issuer,
        args: Option<&[u8; 32]>,
    ) -> Result<Holds, Error> {
        let holds = self.holds(session)?;
        let origin = CallOrigin::AdHoc(issuer.text);
        let deny = |refusal: Error| match e.refusal() {
            Some(quarantined) => quarantined,
            None => e
                .audit_denied(&session.name, caller, &origin, None)
                .map_or_else(|audit| audit, |()| refusal),
        };
        let lacking = holds.lacked_by(p).map_err(|err| {
            let err = unanalysed(err);
            let Some(args) = args else {
                return err;
            };
            e.audit_call(
                &CallRow {
                    role: &session.name,
                    caller,
                    origin: &origin,
                    args,
                    failed: Some(&err),
                },
                None,
            )
            .map_or_else(|audit| audit, |()| err)
        })?;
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
        Err(deny(if holds.schema {
            denied(format!(
                "role `{}` {} and lacks {}",
                session.name, detail.0, detail.1
            ))
        } else {
            refused_text(&session.name)
        }))
    }
    /// Returns the principal of a call of `callee` of `registered`, from one observation of the
    /// role and its grants. Refuse with one `Denied` detail, recorded in the audit, a stale
    /// session, an assertion without `assert`, and a role holding no grant of the call.
    fn admit_call(
        &self,
        session: &RoleSession<R>,
        registered: &Registered<R>,
        callee: &Callee<'_>,
        origin: &CallOrigin,
        assertion: Option<&Val>,
    ) -> Result<Val, Error> {
        let bundle = registered.name();
        let observed = self.access(false, |e, tx, id, _| {
            let t = Tables::new(e.schema(), id, None);
            let principal = self.derive(session, &t, e, tx, assertion)?;
            let stored = e.deployed.read(&e.rt);
            if owns(&stored, stored.bundles.get(bundle), session.id.0) {
                return Ok((principal, true));
            }
            let target = Target::new(bundle, callee.name, callee.function);
            let grants = t.grants(e, tx)?;
            let held = holds_call(e, &Calls::new(e), &grants, &session.name, &target);
            Ok((principal, held))
        });
        let caller = match observed {
            Ok((principal, true)) => return Ok(principal),
            Ok((principal, false)) => principal,
            Err(Error::Rejected {
                reason: RejectReason::Denied { .. },
            }) => {
                let e = self.engine.upgrade().ok_or_else(Error::closed)?;
                service(e.enter().schema(), &session.name)
            }
            Err(err) => return Err(err),
        };
        let refused = denied(format!("role `{}` may not make this call", session.name));
        self.record_refusal(session, &caller, origin, Err(refused))
    }
}

/// What a task rechecks when it leaves the queue.
pub(super) enum Readmission<R: Runtime> {
    Text {
        session: RoleSession<R>,
        text: [u8; 32],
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

impl<R: Runtime> Readmission<R> {
    /// Refuse the call with `Denied`, recorded in the audit, unless the session's role may still
    /// make it, and a registered call whose bundle has left its lifecycle. Judge a text under its
    /// own spend, refusing it past the spend as at its submit. Returns what the role of checked
    /// text `admitted` holds now.
    pub(super) fn check(
        &self,
        e: &Entered<'_, R>,
        admitted: &Admitted,
    ) -> Result<Option<Holds>, Error> {
        match self {
            Readmission::Text {
                session,
                text,
                items,
                params,
                assertion,
            } => {
                let authority = session.authority();
                let caller = authority.admit_caller(session, text, assertion.as_ref())?;
                let asking = || Asking {
                    session,
                    caller: &caller,
                };
                let issuer = authority.admit_items(asking(), e, items, params, text)?;
                issuer
                    .map(|issuer| {
                        let p = admitted.prepared();
                        authority.admit_prepared(asking(), e, p, &issuer, None)
                    })
                    .transpose()
            }
            Readmission::Registered {
                binding,
                ordinal,
                assertion,
            } => binding
                .recheck(e, *ordinal, assertion.as_ref())
                .map(|()| None),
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
        let denoted = |module: &ModuleDef| match module.values.get(&name.name.text) {
            Some(ValueDef::Relation(r)) if !module.engine => Some(*r),
            _ => None,
        };
        match &name.module {
            Some(m) => out.extend(
                schema
                    .module_named(&m.text)
                    .and_then(|id| denoted(schema.module(id))),
            ),
            None => out.extend(schema.modules.iter().filter_map(denoted)),
        }
    }
    out
}

/// Returns the audit's arguments hash of a text of `items`, `None` when it does not parse, with
/// `params` as parameters: that of the names alone unless each passphrase it gives is known.
///
/// Preconditions: every declaration a type of `params` names is one of `schema`.
fn text_args(
    schema: &Schema,
    items: Option<&[AdhocItem]>,
    mut params: Vec<(&str, &Ty, &Val)>,
) -> Result<[u8; 32], Error> {
    let Some(secret) = items.and_then(passphrases) else {
        let names: Vec<String> = params.iter().map(|(n, ..)| (*n).to_owned()).collect();
        return Ok(names_hash(&names));
    };
    params.retain(|(n, ..)| !secret.contains(n));
    args_hash(schema, &params)
}

/// Returns the audit's arguments hash of `text` with `params`, stopped before its check, as its
/// check would have.
pub(super) fn unchecked_args(schema: &Schema, text: &str, params: &[NamedParam]) -> [u8; 32] {
    let parsed = Prepared::parsed(text);
    let items = parsed.as_ref().ok().map(Parsed::items);
    let given = params
        .iter()
        .map(|p| (p.name.as_str(), &p.ty, &p.value))
        .collect();
    (params.iter().all(|p| declared(schema, &p.ty)))
        .then(|| text_args(schema, items, given).ok())
        .flatten()
        .unwrap_or_else(|| {
            let names: Vec<String> = params.iter().map(|p| p.name.clone()).collect();
            names_hash(&names)
        })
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

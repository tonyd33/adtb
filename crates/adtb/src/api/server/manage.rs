//! Statements of roles and peer mappings, applied in a write transaction as the role issuing
//! them.

use adtb_lang::ast::{AdhocItem, ExprKind, PeerStmt, RoleStmt};
use adtb_lang::types::{Base, Ty};
use adtb_wire::scram::{ITERATIONS, SALT, Verifier};

use crate::api::entered::Enters;
use crate::catalog::GrantKind;
use crate::exec::Val;
use crate::runtime::Runtime;
use crate::write::Txn;

use super::super::{Entered, Error, OWNER_ROLE, Position, TxnId};
use super::session::text_hash;
use super::store::Changes;
use super::tables::{self, CallOrigin, CommitBy, PeerRow, Role, Tables};
use super::{RoleAuthority, denied, role_name, store};

/// One statement of roles or peer mappings.
pub(super) enum Manage {
    CreateRole(String),
    /// Drop a role, serialized with registrations.
    DropRole(String),
    Password {
        role: String,
        password: String,
    },
    MapPeer {
        pattern: String,
        listener: String,
        role: String,
    },
    UnmapPeer {
        ordinal: u64,
        listener: String,
    },
}

impl Manage {
    /// Returns the statement `item` is, its password the parameter of `params` it names, or
    /// `None` for an item of no role or peer mapping.
    ///
    /// Refuse a password written other than as a parameter of type `Text`, and a role named
    /// other than as one lowercase identifier, with `Invalid`.
    pub(super) fn of(
        item: &AdhocItem,
        params: &[(&str, Ty, Val)],
    ) -> Result<Option<Manage>, Error> {
        Ok(Some(match item {
            AdhocItem::Role(RoleStmt::Create(role), _) => {
                Manage::CreateRole(role_name(&role.text)?)
            }
            AdhocItem::Role(RoleStmt::Drop(role), _) => Manage::DropRole(role_name(&role.text)?),
            AdhocItem::Role(RoleStmt::AlterPassword(role, password), _) => {
                let given = match &password.kind {
                    ExprKind::Name(q) if q.module.is_none() => {
                        params.iter().find(|(n, ..)| *n == q.name.text)
                    }
                    _ => None,
                };
                let Some((_, Ty::Base(Base::Text), Val::Text(password))) = given else {
                    return Err(Error::invalid(
                        "the password is a parameter of type Text, never written in the text",
                    ));
                };
                Manage::Password {
                    role: role_name(&role.text)?,
                    password: password.to_string(),
                }
            }
            AdhocItem::Peer(
                PeerStmt::Map {
                    pattern,
                    listener,
                    role,
                },
                _,
            ) => Manage::MapPeer {
                pattern: pattern.clone(),
                listener: listener.text.clone(),
                role: role_name(&role.text)?,
            },
            AdhocItem::Peer(PeerStmt::Unmap { ordinal, listener }, _) => Manage::UnmapPeer {
                ordinal: *ordinal,
                listener: listener.text.clone(),
            },
            AdhocItem::Expr(_)
            | AdhocItem::Write(_)
            | AdhocItem::Transact(_)
            | AdhocItem::Command(..)
            | AdhocItem::Grant(_)
            | AdhocItem::Revoke(_)
            | AdhocItem::Temp(_) => return Ok(None),
        }))
    }

    /// Returns whether the statement runs only while no registration does.
    pub(super) fn excludes_registrations(&self) -> bool {
        matches!(self, Manage::DropRole(_))
    }

    /// Stage the statement's rows in `changes`, read in `tx`, the transaction `id`, with its
    /// `Grant` audit row naming `by`.
    ///
    /// Precondition: hold the write side of the deployed bundles when
    /// [`Manage::excludes_registrations`].
    pub(super) fn apply<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        (tx, id): (&Txn, TxnId),
        changes: &mut Changes,
        by: &str,
    ) -> Result<(), Error> {
        let t = Tables::new(e.schema(), id, None);
        let statement = match self {
            Manage::CreateRole(name) => {
                if t.roles(e, tx)?.iter().any(|r| r.name == *name) {
                    return Err(Error::invalid(format!("role `{name}` already exists")));
                }
                let role = Role {
                    id: tables::RoleId(t.next_role_id(e, tx)?),
                    name: name.clone(),
                    created: e.clock(),
                };
                changes.insert(t.roles, t.role_value(&role)?);
                format!("create role {name}")
            }
            Manage::DropRole(name) => {
                drop_role(e, (tx, &t), changes, name)?;
                format!("drop role {name}")
            }
            Manage::Password { role, password } => {
                let named = t.named_role(e, tx, role)?;
                for row in t.credentials_of(e, tx, named.id)? {
                    changes.delete(t.credentials, row);
                }
                let mut salt = [0; SALT];
                e.rt.fill(&mut salt);
                let verifier = Verifier::new(password, &salt, ITERATIONS);
                let next = t.next_credential_id(e, tx)?;
                t.add_credential(changes, next, named.id, &verifier)?;
                format!("alter role {role} password")
            }
            Manage::MapPeer {
                pattern,
                listener,
                role,
            } => {
                t.named_role(e, tx, role)?;
                let last = t
                    .peer_rules(e, tx, listener)?
                    .last()
                    .map_or(0, |p| p.ordinal);
                let rule = PeerRow {
                    listener: listener.clone(),
                    ordinal: last + 1,
                    pattern: pattern.clone(),
                    role: role.clone(),
                };
                t.add_peer(changes, &rule)?;
                let quoted = pattern.replace('\\', "\\\\").replace('"', "\\\"");
                format!("map peer \"{quoted}\" on {listener} to {role}")
            }
            Manage::UnmapPeer { ordinal, listener } => {
                if !t.remove_peer_rule(e, tx, changes, listener, *ordinal)? {
                    return Err(Error::invalid(format!(
                        "listener `{listener}` has no rule {ordinal}"
                    )));
                }
                format!("unmap peer {ordinal} on {listener}")
            }
        };
        t.audit(e, changes, by, statement)
    }
}

/// Stage the deletion of role `name` with the grants it holds, its credentials and peer
/// mappings. Refuse a role the schema log names, that owns a family or a bundle that is not
/// retired, or that is the grantor of a deployment grant, naming those rows.
fn drop_role<R: Runtime>(
    e: &Entered<'_, R>,
    (tx, t): (&Txn, &Tables<'_>),
    changes: &mut Changes,
    name: &str,
) -> Result<(), Error> {
    let role = t.named_role(e, tx, name)?;
    if name == OWNER_ROLE || e.role_mentions.contains(name) {
        return Err(denied("the role is required by the schema log"));
    }
    if let Some(why) = e.ownership(role.id.0) {
        return Err(denied(why));
    }
    let grants = t.grants(e, tx)?;
    let given: Vec<String> = grants
        .iter()
        .filter(|g| g.kind == GrantKind::Deployment && g.grantor == name)
        .map(|g| g.printed(e.schema()))
        .collect();
    if !given.is_empty() {
        return Err(Error::invalid(format!(
            "role `{name}` is the grantor of these grants: {}",
            given.join(", ")
        )));
    }
    changes.delete(t.roles, t.role_value(&role)?);
    for grant in grants {
        if grant.grantee == name {
            changes.delete(t.grants, grant.value);
        }
    }
    for row in t.credentials_of(e, tx, role.id)? {
        changes.delete(t.credentials, row);
    }
    t.remove_peer_mappings(e, tx, changes, name)
}

impl<R: Runtime> RoleAuthority<R> {
    /// Apply `m` in a transaction of its own as the embedded owner. Returns the commit's position
    /// and the attempts made.
    pub(super) fn manage_as_owner(&self, m: &Manage) -> Result<(Position, u32), Error> {
        let engine = self.engine.upgrade().ok_or_else(Error::closed)?;
        let e = &engine.call()?;
        let _writer = m.excludes_registrations().then(|| e.deployed.write(&e.rt));
        let caller = tables::service(e.schema(), OWNER_ROLE);
        let origin = CallOrigin::AdHoc(text_hash(""));
        let commit = CommitBy {
            role: OWNER_ROLE,
            caller: &caller,
            origin: &origin,
        };
        let ((), at, attempts) = store::run_committed(e, &commit, &mut |e, tx, id, changes| {
            m.apply(e, (tx, id), changes, OWNER_ROLE)
        })?;
        Ok((at, attempts))
    }
}

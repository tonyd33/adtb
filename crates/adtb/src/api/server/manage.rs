//! Statements of roles and peer mappings, applied in a write transaction as the role issuing
//! them.

use adtb_lang::ast::{AdhocItem, ExprKind, PeerStmt, RoleStmt};
use adtb_lang::evolve::target_covers;
use adtb_lang::types::{Base, Ty};
use adtb_sys::worker::{HeldWait, OwnThread};
use adtb_wire::scram::{ITERATIONS, SALT, Verifier};

use crate::api::entered::Enters;
use crate::catalog::GrantKind;
use crate::exec::Val;
use crate::runtime::Runtime;
use crate::write::Txn;

use super::super::{Entered, Error, OWNER_ROLE, Position, TxnId};
use super::grant::Calls;
use super::register::Owned;
use super::store::Changes;
use super::tables::{self, Grant, PeerRow, Role, Tables};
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

/// A statement of roles or peer mappings and the role issuing it.
pub(super) struct Issued {
    pub(super) statement: Manage,
    pub(super) by: String,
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

    /// Returns the words the statement starts with.
    pub(super) fn word(&self) -> &'static str {
        match self {
            Manage::CreateRole(_) => "create role",
            Manage::DropRole(_) => "drop role",
            Manage::Password { .. } => "alter role",
            Manage::MapPeer { .. } => "map peer",
            Manage::UnmapPeer { .. } => "unmap peer",
        }
    }

    /// Returns whether the statement, issued by `by`, runs only while no registration does: a
    /// drop, or any statement of a role but the schema owner.
    pub(super) fn excludes_registrations(&self, by: &str) -> bool {
        matches!(self, Manage::DropRole(_)) || by != OWNER_ROLE
    }

    /// Stage the statement's rows in `changes`, read in `tx`, the transaction `id`, with its
    /// `Grant` audit row naming `by`.
    ///
    /// Refuse `by`, unless it is the schema owner, with `Denied` before staging any row when the
    /// role the statement names, or the role of the rule an unmap removes, is the schema owner,
    /// holds a privilege or grant option that no grant of `by` covers, or owns a family or a
    /// bundle that is not retired that `by` does not own.
    ///
    /// Precondition: hold the write side of the deployed bundles when
    /// [`Manage::excludes_registrations`] of `by`.
    pub(super) fn apply<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        (tx, id): (&Txn, TxnId),
        changes: &mut Changes,
        by: &str,
    ) -> Result<(), Error> {
        let t = Tables::new(e.schema(), id, None);
        if let Some(target) = self.target(e, tx, &t)? {
            admit_target(e, (tx, &t), by, &target)?;
        }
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

    /// Returns the role the statement names, or the role of the rule an unmap removes, `None`
    /// when the listener has no such rule.
    fn target<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
        t: &Tables<'_>,
    ) -> Result<Option<String>, Error> {
        Ok(match self {
            Manage::CreateRole(role)
            | Manage::DropRole(role)
            | Manage::Password { role, .. }
            | Manage::MapPeer { role, .. } => Some(role.clone()),
            Manage::UnmapPeer { ordinal, listener } => (t.peer_rules(e, tx, listener)?.into_iter())
                .find(|p| u64::try_from(p.ordinal) == Ok(*ordinal))
                .map(|p| p.role),
        })
    }
}

/// Refuse `by` with `Denied`, unless it is the schema owner, when `target` is the schema owner,
/// holds a privilege, or its grant option, that no grant of `by` covers, or owns a family or a
/// bundle that is not retired that `by` does not own. A dormant grant holds nothing.
fn admit_target<R: Runtime>(
    e: &Entered<'_, R>,
    (tx, t): (&Txn, &Tables<'_>),
    by: &str,
    target: &str,
) -> Result<(), Error> {
    if by == OWNER_ROLE {
        return Ok(());
    }
    if target == OWNER_ROLE {
        return Err(denied(format!("role `{by}` may not name the schema owner")));
    }
    let grants = t.grants(e, tx)?;
    let calls = Calls::new(e);
    let live = |role: &str, g: &Grant| g.grantee == role && !g.dormant;
    let covered = |g: &Grant| {
        grants.iter().any(|a| {
            live(by, a)
                && a.privilege == g.privilege
                && (a.grant_option || !g.grant_option)
                && (a.target == g.target
                    || target_covers(
                        e.schema(),
                        &calls,
                        g.privilege,
                        a.target.as_ref(),
                        g.target.as_ref(),
                    ))
        })
    };
    let owned = || -> Result<Option<Owned>, Error> {
        let roles = t.roles(e, tx)?;
        let id = |name: &str| roles.iter().find(|r| r.name == name).map(|r| r.id.0);
        Ok(match id(target) {
            Some(of) if id(by) != Some(of) => e.ownership(of),
            _ => None,
        })
    };
    match grants.iter().find(|g| live(target, g) && !covered(g)) {
        None => match owned()? {
            None => Ok(()),
            Some(o) => Err(denied(format!(
                "role `{by}` lacks what role `{target}` holds: ownership of {o}"
            ))),
        },
        Some(g) => Err(denied(format!(
            "role `{by}` lacks what role `{target}` holds: {}{}",
            g.printed(e.schema()),
            if g.grant_option {
                " with grant option"
            } else {
                ""
            }
        ))),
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
    match e.ownership(role.id.0) {
        Some(Owned::Family(family)) => {
            return Err(denied(format!("the role owns family {family}")));
        }
        Some(Owned::Bundle(bundle)) => {
            return Err(denied(format!(
                "the role owns bundle {bundle}, which is not retired"
            )));
        }
        None => {}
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
        let _writer = (m.excludes_registrations(OWNER_ROLE)).then(|| {
            e.deployed
                .write(&e.rt, OwnThread::held_by(HeldWait::BundleWriter))
        });
        let ((), at, attempts) = store::run_committed(e, &mut |e, tx, id, changes| {
            m.apply(e, (tx, id), changes, OWNER_ROLE)
        })?;
        Ok((at, attempts))
    }
}

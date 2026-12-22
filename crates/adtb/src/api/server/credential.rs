//! Roles' SCRAM verifiers: storing one for a password, and what a server checks a
//! client's proof against.

use adtb_wire::scram::{ITERATIONS, SALT, Verifier};
use blake3::Hasher;

use crate::api::entered::Enters;
use crate::runtime::Runtime;

use super::super::{Error, OWNER_ROLE};
use super::store;
use super::tables::{Login, Tables};
use super::{RoleAuthority, role_name};

/// What a server checks a SCRAM exchange of a role against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Credential {
    /// The role's stored verifier.
    Stored(Verifier),
    /// A verifier no password matches, derived from the role's name under the file's decoy key,
    /// for a role that does not exist or has no verifier.
    Decoy(Verifier),
}

impl<R: Runtime> RoleAuthority<R> {
    /// Store the verifier of `password` under a fresh salt as role `role`'s credential,
    /// replacing the one it had. Refuse a role that does not exist with `Invalid` naming it.
    pub fn set_password(&self, role: &str, password: &str) -> Result<(), Error> {
        let role = role_name(role)?;
        self.access(true, |e, tx, id, changes| {
            let t = Tables::new(e.schema(), id, None);
            let named = t.named_role(e, tx, &role)?;
            for row in t.credentials_of(e, tx, named.id)? {
                changes.delete(t.credentials, row);
            }
            let mut salt = [0; SALT];
            e.rt.fill(&mut salt);
            let verifier = Verifier::new(password, &salt, ITERATIONS);
            let next = t.next_credential_id(e, tx)?;
            t.add_credential(changes, next, named.id, &verifier)?;
            t.audit(
                e,
                changes,
                OWNER_ROLE,
                format!("alter role {role} password"),
            )
        })
    }

    /// Returns what a SCRAM exchange as role `role` is checked against. Read the decoy key for
    /// every role, so a file whose decoy key does not read fails alike for each.
    pub fn verifier(&self, role: &str) -> Result<Credential, Error> {
        self.access(false, |e, tx, id, _| {
            let t = Tables::new(e.schema(), id, None);
            let key = t.decoy_key(e, tx)?;
            let stored = match t.find_role(e, tx, role)? {
                Some(r) => t.verifier_of(e, tx, r.id)?,
                None => None,
            };
            Ok(match stored {
                Some(v) => Credential::Stored(v),
                None => Credential::Decoy(decoy(&key, role)),
            })
        })
    }

    /// Record the authentication attempt `login` in a transaction of its own, unless a mark on
    /// the audit stops the row.
    pub fn login(&self, login: &Login<'_>) -> Result<(), Error> {
        let engine = self.engine.upgrade().ok_or_else(Error::closed)?;
        let e = &engine.call()?;
        e.audit_unless_marked(|| {
            store::run(e, true, &mut |e, _, id, changes| {
                Tables::new(e.schema(), id, None).audit_login(e, changes, login)
            })
        })
    }
}

/// Returns the decoy verifier of role `role` under the key `key`.
fn decoy(key: &[u8; 32], role: &str) -> Verifier {
    let mut h = Hasher::new_keyed(key);
    h.update(role.as_bytes());
    let mut bytes = [0; SALT + 64];
    h.finalize_xof().fill(&mut bytes);
    let (salt, keys) = bytes.split_at(SALT);
    let (stored, server) = keys.split_at(32);
    Verifier {
        salt: salt.to_vec(),
        iterations: ITERATIONS,
        stored_key: stored.try_into().expect("32 bytes"),
        server_key: server.try_into().expect("32 bytes"),
    }
}

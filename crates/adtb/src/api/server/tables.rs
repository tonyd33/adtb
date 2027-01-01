use std::collections::BTreeMap;
use std::sync::Arc;

use adtb_lang::evolve::{DeployedGrant, GrantRow, Privilege, RowTarget};
use adtb_lang::ids::{CatCtorId, engine_ctor as k, engine_rel};
use adtb_lang::schema::Schema;
use adtb_lang::textual::{Form, print};
use adtb_lang::types::{RelId, Ty, TypeId};

use crate::catalog::{
    AUDIT, CALL_ARGS, CALL_HEAD, CALL_ORIGIN, CALL_OUTCOME, CALL_REASON, COMMIT_CHANGES,
    COMMIT_HEAD, COMMIT_ORIGIN, COMMIT_POSITION, Codec, Ctor, DENIED_HEAD, DENIED_ORIGIN, Decode,
    EXPORT_DIGEST, EXPORT_HEAD, Field, Fields, GRANT_HEAD, GRANT_STATEMENT, GrantKind, Head,
    LOGIN_HEAD, LOGIN_LISTENER, LOGIN_OUTCOME, LOGIN_SOURCE, REGISTER_BUNDLE, REGISTER_HEAD,
    REGISTER_VERSION, RETIRE_BUNDLE, RETIRE_HEAD, Relation, RoleGrant, RoleRow, Rot,
    TRUNCATE_DIGEST, TRUNCATE_HEAD, TRUNCATE_REACHED, TRUNCATE_THROUGH, ctor_fields,
    engine_relation, field, relation,
};
use crate::exec::{self, Val};
use crate::key::Value;
use crate::runtime::Runtime;
use crate::write::{self, Txn};
use adtb_wire::scram::Verifier;

use super::super::cause::Broken;
use super::super::{Engine, Entered, Error, OWNER_ROLE, Position, TxnId};
use super::ending::CallRow;
use super::session::text_hash;
use super::store::Changes;
use super::{Capability, denied};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct RoleId(pub(super) i64);

pub(super) struct Role {
    pub(super) id: RoleId,
    pub(super) name: String,
    pub(super) created: i64,
}

#[derive(Clone)]
pub(super) struct Grant {
    pub(super) id: i64,
    pub(super) grantee: String,
    pub(super) grantor: String,
    pub(super) grant_option: bool,
    pub(super) kind: GrantKind,
    pub(super) privilege: Privilege,
    pub(super) target: Option<RowTarget>,
    pub(super) dormant: bool,
    pub(super) value: Val,
}

impl Grant {
    pub(super) fn row(&self) -> GrantRow<'_> {
        GrantRow {
            grantor: &self.grantor,
            grantee: &self.grantee,
            privilege: self.privilege,
            target: self.target.as_ref(),
            grant_option: self.grant_option,
            dormant: self.dormant,
        }
    }

    /// Returns what the row gives its grantee, when it is a `Deployment` row.
    pub(super) fn deployed(&self) -> Option<DeployedGrant> {
        (self.kind == GrantKind::Deployment).then(|| DeployedGrant {
            grantee: self.grantee.clone(),
            privilege: self.privilege,
            target: self.target.clone(),
            grant_option: self.grant_option,
            dormant: self.dormant,
        })
    }

    /// Returns the row printed for a refusal, its target in the current names of `schema`.
    pub(super) fn printed(&self, schema: &Schema) -> String {
        let on = self
            .target
            .as_ref()
            .and_then(|t| t.text(schema))
            .map_or_else(String::new, |t| format!(" on `{t}`"));
        format!(
            "`{}`{on} given by `{}` to `{}`",
            self.privilege, self.grantor, self.grantee
        )
    }

    pub(super) fn capability(&self, capability: Capability, name: &str) -> bool {
        self.kind == GrantKind::Deployment
            && self.privilege == Privilege::Capability(capability)
            && self.target.is_none()
            && self.grantee == name
            && !self.dormant
    }
}

/// Returns what the `Deployment` rows of `grants` give.
pub(super) fn deployed<'g>(grants: impl IntoIterator<Item = &'g Grant>) -> Vec<DeployedGrant> {
    grants.into_iter().filter_map(Grant::deployed).collect()
}

/// A deployment grant being given: the identity of its row.
pub(super) struct Given<'a> {
    pub(super) grantor: &'a str,
    pub(super) grantee: &'a str,
    pub(super) privilege: Privilege,
    pub(super) target: Option<&'a RowTarget>,
}

pub(super) struct Tables<'s> {
    schema: &'s Schema,
    call: TxnId,
    grant: Option<Arc<exec::Grant>>,
    pub(super) roles: RelId,
    pub(super) grants: RelId,
    pub(super) credentials: RelId,
    peers: RelId,
    audit: RelId,
}

impl<'s> Tables<'s> {
    /// Returns the row of `id` a deployment grant holds.
    ///
    /// Fail with an internal error when its target names an object the schema lacks.
    pub(super) fn deployment_grant(
        &self,
        id: i64,
        given: &Given<'_>,
        grant_option: bool,
    ) -> Result<Grant, Error> {
        let text = given
            .target
            .map(|t| {
                t.text(self.schema).ok_or_else(|| {
                    Error::internal(Broken::UnresolvedGrant {
                        privilege: given.privilege.name().to_owned(),
                    })
                })
            })
            .transpose()?;
        let row = RoleGrant::deployment(
            id,
            given.privilege,
            text,
            given.grantee.to_owned(),
            given.grantor.to_owned(),
            grant_option,
        );
        let codec = Codec::<RoleGrant>::new(self.schema);
        let (c, row) = codec.grant(&row);
        Ok(Grant {
            id,
            grantee: given.grantee.to_owned(),
            grantor: given.grantor.to_owned(),
            grant_option,
            kind: GrantKind::Deployment,
            privilege: given.privilege,
            target: given.target.cloned(),
            dormant: false,
            value: codec
                .val(self.schema, c, row)
                .map_err(|e| Error::of_exec(self.call, e, |_| None))?,
        })
    }

    /// Hold the row of `given` in `rows`: the row already held gains the option, and otherwise a
    /// row is added.
    pub(super) fn give_row<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
        rows: &mut Vec<Grant>,
        given: &Given<'_>,
        grant_option: bool,
    ) -> Result<(), Error> {
        let held = rows.iter().position(|g| {
            g.kind == GrantKind::Deployment
                && !g.dormant
                && g.grantee == given.grantee
                && g.grantor == given.grantor
                && g.privilege == given.privilege
                && g.target.as_ref() == given.target
        });
        match held {
            Some(i) if rows[i].grant_option || !grant_option => {}
            Some(i) => rows[i] = self.deployment_grant(rows[i].id, given, true)?,
            None => {
                let id = self.next_grant_id(e, tx)?;
                rows.push(self.deployment_grant(id, given, grant_option)?);
            }
        }
        Ok(())
    }

    /// Record the difference between the rows `before` and `after` of `catalog::grants`.
    pub(super) fn write_rows(&self, changes: &mut Changes, before: &[Grant], after: &[Grant]) {
        for old in before {
            if !after.iter().any(|g| g.id == old.id && g.value == old.value) {
                changes.delete(self.grants, old.value.clone());
            }
        }
        for new in after {
            if !before
                .iter()
                .any(|g| g.id == new.id && g.value == new.value)
            {
                changes.insert(self.grants, new.value.clone());
            }
        }
    }

    /// Returns the tables read under `grant`, the grant of the call running `call`, else under a
    /// grant of no budget.
    pub(super) fn new(schema: &'s Schema, call: TxnId, grant: Option<&Arc<exec::Grant>>) -> Self {
        let relation = |id| engine_relation(schema, id);
        Tables {
            schema,
            call,
            grant: grant.cloned(),
            roles: relation(engine_rel::ROLES),
            grants: relation(engine_rel::GRANTS),
            credentials: relation(engine_rel::CREDENTIALS),
            peers: relation(engine_rel::PEER_MAPPINGS),
            audit: relation(engine_rel::AUDIT),
        }
    }

    fn read<R: Runtime>(&self, e: &Entered<'_, R>, tx: &Txn, r: RelId) -> Result<Vec<Val>, Error> {
        e.db.relation_rows(tx, r, self.grant.as_ref())
            .map_err(|error| e.write_error(self.call, error))
    }

    /// Returns each row of `codec`'s relation, read by `codec`, with its value.
    ///
    /// Fail with the damage `codec` finds in a row, which the heap decoded by its declared type.
    fn typed<T: Decode, R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
        codec: &Codec<T>,
    ) -> Result<Vec<(T, Val)>, Error> {
        self.read(e, tx, codec.relation())?
            .into_iter()
            .map(|v| {
                let row = codec
                    .decode_val(self.schema, &v)
                    .map_err(|r: Rot| e.write_error(self.call, write::Rot::Catalog(r).into()))?;
                Ok((row, v))
            })
            .collect()
    }

    pub(super) fn roles<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
    ) -> Result<Vec<Role>, Error> {
        let codec = Codec::<RoleRow>::new(self.schema);
        Ok(self
            .typed(e, tx, &codec)?
            .into_iter()
            .map(|(row, _)| Role {
                id: RoleId(row.id),
                name: row.name,
                created: row.created,
            })
            .collect())
    }

    /// Returns the name of each role, by id.
    pub(super) fn role_names<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
    ) -> Result<BTreeMap<i64, String>, Error> {
        Ok(self
            .roles(e, tx)?
            .into_iter()
            .map(|r| (r.id.0, r.name))
            .collect())
    }

    pub(super) fn find_role<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
        name: &str,
    ) -> Result<Option<Role>, Error> {
        Ok(self.roles(e, tx)?.into_iter().find(|r| r.name == name))
    }

    /// Returns the role a session authenticated as `name`, else fails with `Denied`.
    pub(super) fn role<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
        name: &str,
    ) -> Result<Role, Error> {
        self.find_role(e, tx, name)?
            .ok_or_else(|| denied("the authenticated role no longer exists"))
    }

    /// Returns the role a statement names `name`, else fails with `Invalid` naming it.
    pub(super) fn named_role<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
        name: &str,
    ) -> Result<Role, Error> {
        self.find_role(e, tx, name)?
            .ok_or_else(|| Error::invalid(format!("role `{name}` does not exist")))
    }

    /// Fail with `Invalid`, naming `name`, when no role has that name.
    pub(super) fn grantee<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
        name: &str,
    ) -> Result<(), Error> {
        match self.find_role(e, tx, name)? {
            Some(_) => Ok(()),
            None => Err(Error::invalid(format!(
                "the grantee `{name}` is not a role"
            ))),
        }
    }

    pub(super) fn role_value(&self, role: &Role) -> Result<Val, Error> {
        let codec = Codec::<RoleRow>::new(self.schema);
        let (c, row) = codec.role(role.id.0, &role.name, role.created);
        codec
            .val(self.schema, c, row)
            .map_err(|e| Error::of_exec(self.call, e, |_| None))
    }

    pub(super) fn grants<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
    ) -> Result<Vec<Grant>, Error> {
        let codec = Codec::<RoleGrant>::new(self.schema);
        self.typed(e, tx, &codec)?
            .into_iter()
            .map(|(g, value)| {
                let target = g
                    .target(self.schema, &e.source.grants)
                    .map_err(|err| e.write_error(self.call, err.into()))?;
                Ok(Grant {
                    id: g.id(),
                    grantee: g.grantee().to_owned(),
                    grantor: g.grantor().to_owned(),
                    grant_option: g.grant_option(),
                    kind: g.kind(),
                    privilege: g.privilege(),
                    target,
                    dormant: g.dormant(),
                    value,
                })
            })
            .collect()
    }

    /// Returns a new id of `catalog::roles`.
    pub(super) fn next_role_id<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
    ) -> Result<i64, Error> {
        let highest = self.roles(e, tx)?.iter().map(|r| r.id.0).max();
        self.drawn(e, self.roles, highest)
    }

    /// Returns a new id of `catalog::grants`.
    pub(super) fn next_grant_id<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
    ) -> Result<i64, Error> {
        let highest = self.grants(e, tx)?.iter().map(|g| g.id).max();
        self.drawn(e, self.grants, highest)
    }

    /// Returns a new id of `relation` past `highest`, the highest it holds.
    fn drawn<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        relation: RelId,
        highest: Option<i64>,
    ) -> Result<i64, Error> {
        let floor = highest
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| Error::invalid("the deployment identity range is exhausted"))?;
        e.db.deployment_id(relation, floor)
            .map_err(|error| e.write_error(self.call, error))
    }

    /// Returns the value of each row of `catalog::credentials` of role `role`.
    pub(super) fn credentials_of<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
        role: RoleId,
    ) -> Result<Vec<Val>, Error> {
        let codec = Codec::<CredentialRow>::new(self.schema);
        Ok(self
            .typed(e, tx, &codec)?
            .into_iter()
            .filter(|(c, _)| c.role == role.0)
            .map(|(_, v)| v)
            .collect())
    }

    /// Returns the verifier of role `role`, `None` when it has none.
    pub(super) fn verifier_of<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
        role: RoleId,
    ) -> Result<Option<Verifier>, Error> {
        let codec = Codec::<CredentialRow>::new(self.schema);
        let rows = self.typed(e, tx, &codec)?.into_iter();
        Ok(rows
            .map(|(c, _)| c)
            .find(|c| c.role == role.0)
            .map(|c| c.verifier))
    }

    /// Returns the key of every decoy verifier.
    ///
    /// Fail as malformed when `catalog::decoy` holds no row or more than one.
    pub(super) fn decoy_key<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
    ) -> Result<[u8; 32], Error> {
        let codec = Codec::<DecoyRow>::new(self.schema);
        match &self.typed(e, tx, &codec)?[..] {
            [(row, _)] => Ok(row.key),
            _ => Err(Error::malformed("`catalog::decoy` holds exactly one row")),
        }
    }

    /// Insert the row of id `id` holding role `role`'s verifier `v`.
    pub(super) fn add_credential(
        &self,
        changes: &mut Changes,
        id: i64,
        role: RoleId,
        v: &Verifier,
    ) -> Result<(), Error> {
        let codec = Codec::<CredentialRow>::new(self.schema);
        let iterations = i32::try_from(v.iterations)
            .map_err(|_| Error::invalid("a verifier's iteration count passes I32"))?;
        let (c, fields) = codec.encode(
            k::CREDENTIAL,
            [
                (CREDENTIAL_ID, Val::Int(id)),
                (CREDENTIAL_ROLE, Val::Int(role.0)),
                (CREDENTIAL_SALT, Val::Bytes(Arc::from(v.salt.as_slice()))),
                (CREDENTIAL_ITERATIONS, Val::Int(i64::from(iterations))),
                (CREDENTIAL_STORED, Val::Bytes(Arc::from(&v.stored_key[..]))),
                (CREDENTIAL_SERVER, Val::Bytes(Arc::from(&v.server_key[..]))),
            ],
        );
        changes.insert(self.credentials, Val::ctor(c, fields));
        Ok(())
    }

    /// Returns a new id of `catalog::credentials`.
    pub(super) fn next_credential_id<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
    ) -> Result<i64, Error> {
        let codec = Codec::<CredentialRow>::new(self.schema);
        let highest = self.typed(e, tx, &codec)?.iter().map(|(c, _)| c.id).max();
        self.drawn(e, self.credentials, highest)
    }

    pub(super) fn remove_peer_mappings<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
        changes: &mut Changes,
        name: &str,
    ) -> Result<(), Error> {
        let codec = Codec::<PeerRow>::new(self.schema);
        for (peer, row) in self.typed(e, tx, &codec)? {
            if peer.role == name {
                changes.delete(self.peers, row);
            }
        }
        Ok(())
    }

    /// Delete rule `ordinal` of `listener`. Returns whether it had one.
    pub(super) fn remove_peer_rule<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
        changes: &mut Changes,
        listener: &str,
        ordinal: u64,
    ) -> Result<bool, Error> {
        let codec = Codec::<PeerRow>::new(self.schema);
        let rule = (self.typed(e, tx, &codec)?.into_iter())
            .find(|(p, _)| p.listener == listener && u64::try_from(p.ordinal) == Ok(ordinal));
        Ok(match rule {
            Some((_, row)) => {
                changes.delete(self.peers, row);
                true
            }
            None => false,
        })
    }

    /// Returns the rules of `listener`, in ordinal order.
    pub(super) fn peer_rules<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        tx: &Txn,
        listener: &str,
    ) -> Result<Vec<PeerRow>, Error> {
        let codec = Codec::<PeerRow>::new(self.schema);
        let mut rules: Vec<PeerRow> = (self.typed(e, tx, &codec)?.into_iter())
            .map(|(p, _)| p)
            .filter(|p| p.listener == listener)
            .collect();
        rules.sort_by_key(|p| p.ordinal);
        Ok(rules)
    }

    /// Insert the row of rule `p`.
    pub(super) fn add_peer(&self, changes: &mut Changes, p: &PeerRow) -> Result<(), Error> {
        let codec = Codec::<PeerRow>::new(self.schema);
        let ordinal = i32::try_from(p.ordinal).map_err(|_| {
            Error::invalid(format!("listener `{}` has no ordinal left", p.listener))
        })?;
        let (c, fields) = codec.encode(
            k::PEER_MAPPING,
            [
                (PEER_LISTENER, Val::text(&p.listener)),
                (PEER_ORDINAL, Val::Int(i64::from(ordinal))),
                (PEER_PATTERN, Val::text(&p.pattern)),
                (PEER_ROLE, Val::text(&p.role)),
            ],
        );
        changes.insert(self.peers, Val::ctor(c, fields));
        Ok(())
    }

    /// Record that `role`, running as its own service, made the deployment change `statement`.
    pub(super) fn audit<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        changes: &mut Changes,
        role: &str,
        statement: String,
    ) -> Result<(), Error> {
        let principal = service(self.schema, role);
        let event = vec![(GRANT_STATEMENT, Val::text(&statement))];
        self.audit_row(
            e,
            changes,
            k::AUDIT_GRANT,
            GRANT_HEAD,
            CommitBy {
                role,
                caller: &principal,
                origin: &CallOrigin::AdHoc(text_hash(&statement)),
            },
            event,
        )
    }

    /// Record the authentication attempt `login`.
    pub(super) fn audit_login<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        changes: &mut Changes,
        login: &Login<'_>,
    ) -> Result<(), Error> {
        let principal = match login.failed {
            None => self.printed(&service(self.schema, login.role), self.schema.principal)?,
            Some(_) => {
                let anonymous =
                    (self.schema.ids().ctor_of(k::PRINCIPAL_ANONYMOUS)).ok_or_else(|| {
                        Error::malformed("the prelude's `Principal` is in the schema")
                    })?;
                self.printed(&Val::ctor(anonymous.index(), Vec::new()), anonymous.def())?
            }
        };
        let seq = e.audit_seq()?;
        let fields = vec![
            (LOGIN_SOURCE, Val::text(login.source)),
            (LOGIN_LISTENER, Val::text(login.listener)),
            (LOGIN_OUTCOME, e.sums.outcome(login.failed)),
        ];
        let row = self.event_row(
            e,
            seq,
            k::AUDIT_LOGIN,
            LOGIN_HEAD,
            login.role,
            &principal,
            fields,
        );
        changes.insert(self.audit, row);
        Ok(())
    }

    /// Record that `call` was refused for a lack of privilege.
    pub(super) fn audit_denied<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        changes: &mut Changes,
        call: &CallRow,
    ) -> Result<(), Error> {
        let event = vec![(DENIED_ORIGIN, e.sums.origin(&call.origin))];
        self.audit_row(
            e,
            changes,
            k::AUDIT_DENIED,
            DENIED_HEAD,
            CommitBy {
                role: &call.role,
                caller: &call.caller,
                origin: &call.origin,
            },
            event,
        )
    }

    /// Record that `by` retired `bundle`.
    pub(super) fn audit_retire<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        changes: &mut Changes,
        by: CommitBy<'_>,
        bundle: &str,
    ) -> Result<(), Error> {
        let event = vec![(RETIRE_BUNDLE, Val::text(bundle))];
        self.audit_row(e, changes, k::AUDIT_RETIRE, RETIRE_HEAD, by, event)
    }

    /// Record that `by` archived and removed the rows of
    /// `catalog::audit` through `through` of the commits at or before `reached`, the head digest
    /// `digest` covering them.
    pub(super) fn audit_truncate<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        changes: &mut Changes,
        by: CommitBy<'_>,
        through: i64,
        digest: &[u8],
        reached: Position,
    ) -> Result<(), Error> {
        let reached = write::position_value(reached.stored());
        let event = vec![
            (TRUNCATE_THROUGH, Val::Int(through)),
            (TRUNCATE_DIGEST, Val::Bytes(Arc::from(digest))),
            (TRUNCATE_REACHED, reached),
        ];
        self.audit_row(e, changes, k::AUDIT_TRUNCATE, TRUNCATE_HEAD, by, event)
    }

    /// Record that `by` exported the head digest `digest`.
    pub(super) fn audit_export<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        changes: &mut Changes,
        by: CommitBy<'_>,
        digest: &[u8],
    ) -> Result<(), Error> {
        let event = vec![(EXPORT_DIGEST, Val::Bytes(Arc::from(digest)))];
        self.audit_row(e, changes, k::AUDIT_EXPORT, EXPORT_HEAD, by, event)
    }

    /// Record that `role`, running as its own service, registered `bundle`, which pins `version`.
    pub(super) fn audit_register<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        changes: &mut Changes,
        role: &str,
        bundle: &str,
        version: u64,
    ) -> Result<(), Error> {
        let version = i64::try_from(version)
            .map_err(|_| Error::invalid(format!("bundle {bundle} pins no version an I64 holds")))?;
        let principal = service(self.schema, role);
        let event = vec![
            (REGISTER_BUNDLE, Val::text(bundle)),
            (REGISTER_VERSION, Val::Int(version)),
        ];
        self.audit_row(
            e,
            changes,
            k::AUDIT_REGISTER,
            REGISTER_HEAD,
            CommitBy {
                role,
                caller: &principal,
                origin: &CallOrigin::Textless,
            },
            event,
        )
    }

    /// Returns the `Call` row numbered `seq` of `call`, `failed` its error unless it succeeded.
    pub(super) fn call_row<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        seq: i64,
        call: &CallRow,
        failed: Option<&Error>,
    ) -> Result<Val, Error> {
        let args = call.args.unwrap_or_default();
        let fields = vec![
            (CALL_ORIGIN, e.sums.origin(&call.origin)),
            (CALL_ARGS, Val::Bytes(Arc::from(args.as_slice()))),
            (CALL_OUTCOME, e.sums.outcome(failed)),
            (CALL_REASON, e.sums.reason(self.schema, failed)),
        ];
        let principal = self.printed(&call.caller, self.schema.principal)?;
        Ok(self.event_row(
            e,
            seq,
            k::AUDIT_CALL,
            CALL_HEAD,
            &call.role,
            &principal,
            fields,
        ))
    }

    /// Returns the `Commit` row numbered `seq` of `by`, of the change set whose encoding hashes to
    /// `digest`, its position all ones.
    pub(super) fn commit_row<R: Runtime>(
        &self,
        e: &Engine<R>,
        seq: i64,
        by: &Stated,
        digest: [u8; 32],
    ) -> Val {
        let fields = vec![
            (COMMIT_POSITION, Val::ctor(0, vec![Val::Int(-1); 3])),
            (COMMIT_ORIGIN, e.sums.origin(&by.origin)),
            (COMMIT_CHANGES, Val::Bytes(Arc::from(&digest[..]))),
        ];
        self.event_row(
            e,
            seq,
            k::AUDIT_COMMIT,
            COMMIT_HEAD,
            &by.role,
            &by.principal,
            fields,
        )
    }

    fn audit_row<R: Runtime>(
        &self,
        e: &Entered<'_, R>,
        changes: &mut Changes,
        ctor: CatCtorId,
        head: Head,
        by: CommitBy<'_>,
        event: Vec<(Field, Val)>,
    ) -> Result<(), Error> {
        let by = self.stated(&by)?;
        let seq = e.audit_seq()?;
        let row = self.event_row(e, seq, ctor, head, &by.role, &by.principal, event);
        changes.insert(self.audit, row);
        changes.by = Some(by);
        Ok(())
    }

    /// Returns what the audit rows of `by` state of it.
    pub(super) fn stated(&self, by: &CommitBy<'_>) -> Result<Stated, Error> {
        Ok(Stated {
            role: by.role.to_owned(),
            principal: self.printed(by.caller, self.schema.principal)?,
            origin: by.origin.clone(),
        })
    }

    fn event_row<R: Runtime>(
        &self,
        e: &Engine<R>,
        seq: i64,
        ctor: CatCtorId,
        head: Head,
        role: &str,
        principal: &str,
        event: Vec<(Field, Val)>,
    ) -> Val {
        let mut fields = vec![
            (head.seq, Val::Int(seq)),
            (head.at, Val::Instant(e.clock())),
            (head.role, Val::text(role)),
            (head.principal, Val::text(principal)),
        ];
        fields.extend(event);
        let (c, fields) = AUDIT.encode(ctor, fields);
        Val::ctor(c, fields)
    }

    /// Returns the canonical text of `principal`, a value of type `def`.
    pub(super) fn printed(&self, principal: &Val, def: TypeId) -> Result<String, Error> {
        let ty = Ty::Data {
            def,
            args: Vec::new(),
            ctors: None,
        };
        print(principal, &Form::of(self.schema, &ty))
            .map_err(|_| Error::malformed("a principal prints"))
    }

    pub(super) fn audit_relation(&self) -> RelId {
        self.audit
    }
}

/// What a call runs, as the `origin` of its audit rows states it.
#[derive(Clone, Debug)]
pub(in super::super) enum CallOrigin {
    /// A query or transaction of `bundle` by ordinal, 0 for a refused bind.
    Registered { bundle: String, query: i32 },
    /// A schema function called directly.
    Function { name: String },
    /// Ad hoc text by its hash.
    AdHoc([u8; 32]),
    /// The commit of a transaction its client ran statement by statement, in process or over a
    /// session.
    Interactive,
    /// The commit of a migration producing schema version `version`.
    Migration { version: i64 },
    /// A change no text states: a registration, or one the engine makes by itself.
    Textless,
}

/// An authentication attempt as its `Login` audit row states it: the role the Hello names, the
/// mechanism it names, the listener that accepted the connection, and `failed` the error unless
/// the role was proven.
#[derive(Clone, Copy, Debug)]
pub struct Login<'l> {
    pub role: &'l str,
    pub source: &'l str,
    pub listener: &'l str,
    pub failed: Option<&'l Error>,
}

/// What an audit row states: the role, the caller it ran for as it prints, and what ran.
#[derive(Clone)]
pub(in super::super) struct Stated {
    pub(in super::super) role: String,
    pub(in super::super) principal: String,
    pub(in super::super) origin: CallOrigin,
}

/// The role and the caller an audit row states, and what ran.
#[derive(Clone, Copy)]
pub(in super::super) struct CommitBy<'c> {
    pub(in super::super) role: &'c str,
    pub(in super::super) caller: &'c Val,
    pub(in super::super) origin: &'c CallOrigin,
}

/// Returns the `Service` principal of role `name`.
pub(in crate::api) fn service(schema: &Schema, name: &str) -> Val {
    Val::ctor(
        schema.engine_ctors().service().index(),
        vec![Val::text(name)],
    )
}

/// Returns the canonical text of the schema owner's principal, the `Service` of its role.
pub(in crate::api) fn owner_principal(schema: &Schema) -> Result<String, Error> {
    let t = Tables::new(schema, TxnId::NONE, None);
    t.printed(&service(schema, OWNER_ROLE), schema.principal)
}

/// A row of `catalog::credentials`: role `role`'s SCRAM verifier.
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) struct CredentialRow {
    id: i64,
    role: i64,
    pub(super) verifier: Verifier,
}

const CREDENTIAL: Fields = ctor_fields(
    k::CREDENTIAL,
    &[
        "id",
        "role",
        "salt",
        "iterations",
        "stored_key",
        "server_key",
    ],
);
const CREDENTIAL_ID: Field = field(CREDENTIAL, "id");
const CREDENTIAL_ROLE: Field = field(CREDENTIAL, "role");
const CREDENTIAL_SALT: Field = field(CREDENTIAL, "salt");
const CREDENTIAL_ITERATIONS: Field = field(CREDENTIAL, "iterations");
const CREDENTIAL_STORED: Field = field(CREDENTIAL, "stored_key");
const CREDENTIAL_SERVER: Field = field(CREDENTIAL, "server_key");

impl Relation for relation::Credentials {
    type Row = CredentialRow;
}

impl Decode for CredentialRow {
    type Relation = relation::Credentials;
    const CTORS: &'static [Ctor<CredentialRow>] = &[Ctor::new(CREDENTIAL, |r| {
        let key = |f| -> Result<[u8; 32], Rot> { r.bytes(f)?.try_into().map_err(|_| r.bad(f)) };
        Ok(CredentialRow {
            id: r.int(CREDENTIAL_ID)?,
            role: r.int(CREDENTIAL_ROLE)?,
            verifier: Verifier {
                salt: r.bytes(CREDENTIAL_SALT)?.to_vec(),
                iterations: u32::try_from(r.int32(CREDENTIAL_ITERATIONS)?)
                    .map_err(|_| r.bad(CREDENTIAL_ITERATIONS))?,
                stored_key: key(CREDENTIAL_STORED)?,
                server_key: key(CREDENTIAL_SERVER)?,
            },
        })
    })];
}

/// The row of `catalog::decoy`: the key of every decoy verifier.
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) struct DecoyRow {
    pub(super) key: [u8; 32],
}

const DECOY: Fields = ctor_fields(k::DECOY, &["key"]);
const DECOY_KEY: Field = field(DECOY, "key");

impl DecoyRow {
    /// Returns the stored constructor and fields of the row holding `key`.
    pub(super) fn encoded(codec: &Codec<DecoyRow>, key: &[u8; 32]) -> (u32, Vec<Value>) {
        codec.encode(k::DECOY, [(DECOY_KEY, Value::Bytes(key.to_vec()))])
    }
}

impl Relation for relation::Decoy {
    type Row = DecoyRow;
}

impl Decode for DecoyRow {
    type Relation = relation::Decoy;
    const CTORS: &'static [Ctor<DecoyRow>] = &[Ctor::new(DECOY, |r| {
        Ok(DecoyRow {
            key: r
                .bytes(DECOY_KEY)?
                .try_into()
                .map_err(|_| r.bad(DECOY_KEY))?,
        })
    })];
}

/// A row of `catalog::peer_mappings`: a rule of a listener, by its ordinal, mapping the peers its
/// pattern matches to a role.
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) struct PeerRow {
    pub(super) listener: String,
    pub(super) ordinal: i64,
    pub(super) pattern: String,
    pub(super) role: String,
}

const PEER: Fields = ctor_fields(k::PEER_MAPPING, &["listener", "ordinal", "pattern", "role"]);
const PEER_LISTENER: Field = field(PEER, "listener");
const PEER_ORDINAL: Field = field(PEER, "ordinal");
const PEER_PATTERN: Field = field(PEER, "pattern");
const PEER_ROLE: Field = field(PEER, "role");

impl Relation for relation::PeerMappings {
    type Row = PeerRow;
}

impl Decode for PeerRow {
    type Relation = relation::PeerMappings;
    const CTORS: &'static [Ctor<PeerRow>] = &[Ctor::new(PEER, |r| {
        Ok(PeerRow {
            listener: r.text(PEER_LISTENER)?.to_owned(),
            ordinal: r.int32(PEER_ORDINAL)?,
            pattern: r.text(PEER_PATTERN)?.to_owned(),
            role: r.text(PEER_ROLE)?.to_owned(),
        })
    })];
}

#[cfg(test)]
#[path = "tests/tables.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/outcome.rs"]
mod outcome_tests;

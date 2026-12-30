use std::sync::Arc;

use crate::api::entered::Enters;
use crate::catalog::Origin;
use crate::exec::Grant;
use crate::runtime::Runtime;
use crate::write::Txn;

use super::super::bundle::{self, BundleWriter, Claim, Registrant, Stored};
use super::super::error::RejectReason;
use super::super::migrate::lifted;
use super::super::registered::{self, Checked, Over, Owed, Registration};
use super::super::text::{DynRows, Payer, Prepared};
use super::super::{Engine, Entered, Error, OWNER_ID, OWNER_ROLE};
use super::store;
use super::tables::{self, Tables};
use super::{RoleAuthority, RoleSession, denied};

impl<R: Runtime> RoleAuthority<R> {
    /// Register the bundle file `bundle` as the role of `session`. Returns its row of
    /// `catalog::bundles`.
    ///
    /// Postconditions:
    /// - Every check of registration passes, or the registration is refused and changes
    ///   nothing. A bundle registered before registers again only as its owner or the schema
    ///   owner. The role the bundle runs as holds with grant option every relation grant
    ///   what the bundle runs uses and holds `read_files` if it reads files, unless that
    ///   role is the schema owner; and the bundle's
    ///   family has no owner, or the session's role owns it, or is the schema owner.
    /// - A bundle with no successful registration runs as the session's role; one registered
    ///   before keeps its owner.
    /// - The first successful registration of a family makes the session's role its owner,
    ///   durably, with the bundle.
    pub fn register(
        &self,
        session: &RoleSession<R>,
        bundle: &Registration,
    ) -> Result<DynRows, Error> {
        let e = self.engine.upgrade().ok_or_else(Error::closed)?;
        let e = &e.call()?;
        let by = Registrant {
            id: session.id.0,
            name: &session.name,
        };
        let writer = e.own_writer()?;
        e.register(&writer, by, bundle, None, &|t, e, tx| {
            self.checked(session, t, e, tx)
        })
    }
}

/// What a registration confirms in its transaction before it writes.
type Confirm<'c, R> = dyn Fn(&Tables<'_>, &Entered<'_, R>, &Txn) -> Result<(), Error> + 'c;

impl<R: Runtime> Entered<'_, R> {
    /// Register the bundle file `bundle` as [`RoleAuthority::register`] does, as the role `by`,
    /// once `confirm` passes in the registration's transaction, its rows charged to `grant`, or to
    /// a grant of their own. Returns its row of `catalog::bundles`.
    fn register(
        &self,
        writer: &BundleWriter<'_, R>,
        by: Registrant<'_>,
        bundle: &Registration,
        grant: Option<&Arc<Grant>>,
        confirm: &Confirm<'_, R>,
    ) -> Result<DynRows, Error> {
        let e = self;
        let stored = e.deployed.read(&e.rt);
        let payer = registered::payer_of_new(bundle)?;
        let (checked, claim) = decide(e, by, bundle, &payer, &stored)?;
        let family = &claim.row.header.family;
        let family_owner = stored.deployed.families.get(family).copied();
        drop(stored);
        let checked = Arc::new(checked);
        let mut held = None;
        let body = &mut |e: &Entered<'_, R>, tx: &Txn, id, changes: &mut store::Changes| {
            let t = Tables::new(e.schema(), id, None);
            confirm(&t, e, tx)?;
            let by_name = by.name;
            let by = by.id;
            let roles = t.role_names(e, tx)?;
            let bundle = &claim.row.header.name;
            let name = |id, owned: &str| registered::role_name(&roles, id, owned);
            if claim.owned && claim.owner != by && by != OWNER_ID {
                let owner = name(claim.owner, &format!("bundle {bundle}"))?;
                return Err(denied(format!("bundle {bundle} is owned by role {owner}")));
            }
            if let Some(owner) = family_owner
                && owner != by
                && by != OWNER_ID
            {
                let owner = name(owner, &format!("family {family}"))?;
                return Err(denied(format!("family {family} is owned by role {owner}")));
            }
            if claim.owner != OWNER_ID {
                let runs_as = name(claim.owner, &format!("bundle {bundle}"))?;
                let rows = t.grants(e, tx)?;
                let deployed = tables::deployed(&rows);
                let lacks =
                    registered::Lacking::new(&e.source.grants, &deployed).of(&checked, &runs_as)?;
                if !lacks.is_empty() {
                    return Err(denied(lacks.join("\n")));
                }
            }
            let mut write = |relation, insert, row| {
                if insert {
                    changes.insert(relation, row);
                } else {
                    changes.delete(relation, row);
                }
            };
            claim.rows(e.schema(), &mut write);
            let deployed = e.deployed.read(&e.rt);
            let call_id = |c: &Checked, name: &str| {
                let claimed = claim.calls.iter().find(|(_, r)| r.name == name);
                claimed
                    .map(|(id, _)| *id)
                    .or_else(|| deployed.call_id(c.name(), name))
            };
            // A transaction that runs again plans again, under the same rest.
            let planned = e.replan_in(
                tx,
                &[&*checked],
                Owed::Both,
                Some(&payer),
                &call_id,
                &mut write,
            );
            let planned = planned.map_err(|err| e.write_error(id, err))?;
            let header = &claim.row.header;
            let drops = (e.catalog)
                .drops_held(&header.name, header.pins)
                .map_err(|err| e.catalog_error(id, err))?;
            if !drops.is_empty() {
                let mut after = Stored::clone(&deployed);
                claim.record(&mut after);
                held = Some(after.pending_drops(e.schema(), drops).map_err(lifted)?);
            }
            t.audit_register(e, changes, by_name, &header.name, header.pins)?;
            let w = tx
                .catalog_writer()
                .expect("a write transaction of the write path has an id");
            e.deployment
                .insert(&e.pager, e.db.txns(), w, &claim.facts)
                .map_err(|err| e.catalog_error(id, err))?;
            Ok(planned)
        };
        store::run_holding(e, grant, body, &mut |planned, h, at| {
            planned.install(&[&checked], h, at);
            serve(writer, checked.clone(), &claim);
        })?;
        if let Some((relation, rows)) = held {
            e.db.add_volatile(relation, rows);
        }
        Ok(e.bundle_rows(&claim.row))
    }
}

impl<R: Runtime> Entered<'_, R> {
    /// Register the bundle file at `path` as the role issuing `p`, the schema owner when no role
    /// issues it, under the call's `grant`, the file read within the file roots when `confined`.
    /// Returns its row of `catalog::bundles`.
    ///
    /// Fail as [`Engine::read_text`] fails; with `Invalid` naming `path` when the file is no
    /// bundle file this engine registers; with `Denied` when the issuing role no longer exists or
    /// another role takes its name before the registration commits; and as
    /// [`Entered::register`] fails for the role.
    pub(in crate::api) fn register_file(
        &self,
        writer: &BundleWriter<'_, R>,
        path: &str,
        p: &Prepared,
        grant: &Arc<Grant>,
        confined: bool,
    ) -> Result<DynRows, Error> {
        let text = self.read_text(path, confined)?;
        let bundle = Registration::bundle(text.as_str()).map_err(|e| match e {
            Error::Rejected {
                reason: RejectReason::Invalid { detail },
            } => Error::invalid(format!("{path}: {detail}")),
            other => other,
        })?;
        let Some(issuer) = &p.issuer else {
            let owner = Registrant {
                id: OWNER_ID,
                name: OWNER_ROLE,
            };
            return self.register(writer, owner, &bundle, Some(grant), &|_, _, _| Ok(()));
        };
        let name = issuer.role.as_str();
        let id = store::run(self, false, &mut |e, tx, txn, _| {
            Ok(Tables::new(e.schema(), txn, None).role(e, tx, name)?.id)
        })?;
        let by = Registrant { id: id.0, name };
        self.register(writer, by, &bundle, Some(grant), &|t, e, tx| {
            if t.role(e, tx, name)?.id == id {
                Ok(())
            } else {
                Err(denied(
                    "the role session no longer names its authenticated role",
                ))
            }
        })
    }
}

/// Returns the checked registration of `bundle` over `stored` as the role `by`, and its writes.
fn decide<R: Runtime>(
    e: &Engine<R>,
    by: Registrant<'_>,
    bundle: &Registration,
    payer: &Payer,
    stored: &Stored,
) -> Result<(Checked, Claim), Error> {
    if bundle.header().is_none() {
        return Err(Error::invalid(format!(
            "`{}` is no bundle file; only a bundle registers through a role session",
            bundle.name()
        )));
    }
    let now = e.clock();
    let s = *e.settings.lock(&e.rt);
    let over = Over::new(&e.source, &e.compiled, &e.hash, &e.held_drops);
    let checked = registered::registration(
        &over,
        bundle,
        payer,
        stored,
        now,
        &s,
        &mut Default::default(),
    )?;
    let passed = checked
        .passed()
        .expect("a bundle's registration has a header");
    let claim = bundle::claim(stored, &passed, by, Origin::Command, now, &s);
    Ok((checked, claim))
}

/// Deployment state a role owns.
pub(super) enum Owned {
    Family(String),
    /// A bundle that is not retired.
    Bundle(String),
}

impl std::fmt::Display for Owned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Owned::Family(name) => write!(f, "family {name}"),
            Owned::Bundle(name) => write!(f, "bundle {name}"),
        }
    }
}

impl<R: Runtime> Engine<R> {
    /// Returns the first deployment state the role of id `id` owns: a family, else a bundle that
    /// is not retired.
    pub(super) fn ownership(&self, id: i64) -> Option<Owned> {
        let deployed = self.deployed.read(&self.rt);
        let families = &deployed.deployed.families;
        if let Some((family, _)) = families.iter().find(|(_, o)| **o == id) {
            return Some(Owned::Family(family.clone()));
        }
        deployed
            .bundles
            .values()
            .find(|r| deployed.owner_of(r) == id && !r.retired())
            .map(|r| Owned::Bundle(r.header.name.clone()))
    }
}

/// Serve `checked`, whose claim has committed.
fn serve<R: Runtime>(writer: &BundleWriter<'_, R>, checked: Arc<Checked>, claim: &Claim) {
    let e = writer.engine();
    writer.change(|s| claim.record(s));
    let mut explained = (*e.explained()).clone();
    checked.explained(&mut explained);
    let mut served = e.registered.lock(&e.rt);
    served.retain(|c| c.name() != checked.name());
    served.push(checked);
    drop(served);
    // A text checked against these bundles finds each in the registrations served.
    *e.bundles.lock(&e.rt) = Arc::new(explained);
}

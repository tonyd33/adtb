use crate::catalog::{Catalog, Codec, Rewrite, RoleRow};
use crate::mvcc::Transactions;
use crate::runtime::Runtime;
use adtb_store::storage::Pager;

use super::super::cause::Corruption;
use super::super::{OWNER_ID, OWNER_ROLE, OpenError, corrupt, micros};
use super::tables::DecoyRow;

/// Write the schema owner's row of `catalog::roles` when the file holds no role, and a row of
/// `catalog::decoy` holding a key drawn from the runtime when the file holds none, in one
/// transaction.
///
/// Fail as corrupt when the file holds roles but not the schema owner.
pub(in crate::api) fn initialize<R: Runtime>(
    catalog: &Catalog,
    pager: &Pager<R>,
    txns: &Transactions<R>,
) -> Result<(), OpenError> {
    let schema = catalog.schema();
    let codec = Codec::<RoleRow>::new(schema);
    let held = catalog.committed_roles(pager, txns).map_err(corrupt)?;
    let mut writes = Vec::new();
    if !held.values().any(|name| name == OWNER_ROLE) {
        if !held.is_empty() {
            return Err(corrupt(Corruption::NoSchemaOwner));
        }
        let row = codec.role(OWNER_ID, OWNER_ROLE, micros(pager.wall()));
        writes.push(Rewrite {
            relation: codec.relation(),
            deleted: Vec::new(),
            inserted: vec![row],
        });
    }
    let decoy = Codec::<DecoyRow>::new(schema);
    if catalog
        .committed(pager, txns, &decoy)
        .map_err(corrupt)?
        .is_empty()
    {
        let mut key = [0; 32];
        pager.rt().fill(&mut key);
        writes.push(Rewrite {
            relation: decoy.relation(),
            deleted: Vec::new(),
            inserted: vec![DecoyRow::encoded(&decoy, &key)],
        });
    }
    if writes.is_empty() {
        return Ok(());
    }
    catalog
        .deploy(pager, txns, &writes)
        .map(drop)
        .map_err(corrupt)
}

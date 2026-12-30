use std::collections::{BTreeMap, BTreeSet};

use crate::catalog::{Catalog, Reader};
use crate::mvcc::Transactions;
use crate::runtime::Runtime;
use adtb_store::storage::Pager;

use super::super::bundle::Stored;
use super::super::error::Error;
use super::super::stated::Hashes;
use super::super::{OpenError, corrupt};
use super::check::checked;
use super::{Live, Over, Pins, Registration, catalog_error, definer, payer, pinned};

/// Register as a reader of `catalog` each bundle of `regs` that `live` names, at the version it
/// pins, its owner as `stored` records it. Returns those bundles.
fn readers(
    catalog: &mut Catalog,
    hash: &Hashes,
    regs: &[Registration],
    live: &BTreeSet<String>,
    stored: &Stored,
    roles: &BTreeMap<i64, String>,
) -> Result<Vec<Live>, OpenError> {
    let mut out = Vec::new();
    let mut pins = Pins::default();
    let compiled = catalog.compiled().clone();
    for r in regs {
        let Some((h, at)) = r.header.as_ref().filter(|(h, _)| live.contains(&h.name)) else {
            continue;
        };
        let refused = |reason: Error| OpenError::RegistrationRefused {
            bundle: r.name.clone(),
            reason,
        };
        let now = Over::new(catalog.source(), &compiled, hash);
        let payer = payer(r, stored).map_err(refused)?;
        let (c, source) = match pinned(&now, h, *at, &r.text, &mut pins).map_err(refused)? {
            Some(pin) => (
                payer.pay(r, |r| checked(&pin.over(), &r)),
                pin.source.clone(),
            ),
            None => (
                payer.pay(r, |r| checked(&now, &r)),
                catalog.source().clone(),
            ),
        };
        let c = c.map_err(refused)?;
        let reader = c.reader().expect("a bundle's registration has a header");
        catalog
            .register(reader)
            .map_err(|e| refused(catalog_error(catalog.schema(), e)))?;
        let definer = definer(stored, &h.name, roles).map_err(refused)?;
        out.push(Live {
            checked: c,
            source,
            definer,
        });
    }
    Ok(out)
}

/// Register as a reader of `catalog` each bundle of `live`, as [`readers`] does where `pager` writes.
/// Returns those bundles.
pub(in crate::api) fn live<R: Runtime>(
    catalog: &mut Catalog,
    pager: &Pager<R>,
    txns: &Transactions<R>,
    hash: &Hashes,
    regs: &[Registration],
    live: &BTreeSet<String>,
    stored: &Stored,
) -> Result<Vec<Live>, OpenError> {
    if !pager.opens_unwritten() {
        let roles = catalog.committed_roles(pager, txns).map_err(corrupt)?;
        return readers(catalog, hash, regs, live, stored, &roles);
    }
    for name in live {
        let pins = stored.bundles[name].header.pins;
        (catalog.register(Reader::pinned(name.clone(), pins))).map_err(corrupt)?;
    }
    Ok(Vec::new())
}

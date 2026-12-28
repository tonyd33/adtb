use std::collections::{BTreeMap, BTreeSet};

use crate::catalog::Catalog;

use super::super::OpenError;
use super::super::bundle::Stored;
use super::super::error::Error;
use super::super::stated::Hashes;
use super::check::checked;
use super::{Live, Over, Pins, Registration, catalog_error, definer, payer, pinned};

/// Register as a reader of `catalog` each bundle of `regs` that `live` names, at the version it
/// pins, its owner as `stored` records it. Returns those bundles.
pub(in crate::api) fn readers(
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
        let held = catalog.held_keys();
        let now = Over::new(catalog.source(), &compiled, hash, &held);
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

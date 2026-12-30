//! What each live bundle of a dump holds of the drops its log makes, derived from the log: a dump
//! names the version a bundle pins and not when it was registered.

use std::collections::BTreeMap;

use adtb_lang::evolve::Source;
use adtb_lang::schema::Schema;

use super::Catalog;
use super::ids::{CatFieldId, CatRelId, rel_id, relation};
use super::pending::key_fields;
use super::readers::{Pinned, rule_ids, schema_at, unique_ids};

/// The bundles that hold drops of one migration, by name, each with the drops it holds.
#[derive(Debug, Default)]
pub(crate) struct Holds(BTreeMap<String, Pinned>);

/// Returns whether the key `schema` gives relation `id` implies the key `old` of it.
pub(super) fn keeps_key(schema: &Schema, id: CatRelId, old: &[CatFieldId]) -> bool {
    relation(schema, id)
        .and_then(|r| key_fields(schema, r, &schema.relation(r).key))
        .is_some_and(|new| new.iter().all(|f| old.contains(f)))
}

/// Returns, by the version that makes them, the drops the bundles of `pins`, each at the version it
/// pins, hold at the last version of `source`: of each object of the pinned version that the last
/// one lacks, though it has its relation, the last drop.
///
/// A bundle pinned to a version `source` does not hold holds none.
pub(crate) fn holds(source: &Source, pins: &BTreeMap<String, u64>) -> BTreeMap<u64, Holds> {
    let mut out = BTreeMap::<u64, Holds>::new();
    let versions: Vec<_> = (1..=source.version())
        .map_while(|v| schema_at(source, v))
        .collect();
    let Some((now, _)) = versions.split_last() else {
        return out;
    };
    for (bundle, &pinned) in pins {
        let Some(schema) = pinned.checked_sub(1).and_then(|v| versions.get(v as usize)) else {
            continue;
        };
        let mut hold = |has: &dyn Fn(&Schema) -> bool, add: &dyn Fn(&mut Pinned) -> bool| {
            let had = versions.iter().rposition(has).map(|at| at + 1);
            if let Some(had) = had.filter(|&had| had < versions.len()) {
                let holds = &mut out.entry(had as u64 + 1).or_default().0;
                add(holds.entry(bundle.clone()).or_default());
            }
        };
        for id in rule_ids(schema) {
            hold(&|s| rule_ids(s).contains(&id), &|p| {
                p.constraints.insert(id)
            });
        }
        let uniques = unique_ids(schema);
        for ((r, _), id) in schema.ids().index_ids() {
            if uniques.contains(&id) && relation(now, rel_id(schema, r)).is_some() {
                hold(&|s| unique_ids(s).contains(&id), &|p| p.uniques.insert(id));
            }
        }
        for (r, id) in schema.ids().relation_ids() {
            let old = key_fields(schema, r, &schema.relation(r).key);
            if let Some(old) = old.filter(|_| relation(now, id).is_some()) {
                hold(&|s| keeps_key(s, id, &old), &|p| p.relations.insert(id));
            }
        }
    }
    out
}

impl Catalog {
    /// Make the bundles of `holds` the only live readers.
    pub(crate) fn hold(&mut self, holds: Holds) {
        self.readers.live = holds.0;
    }
}

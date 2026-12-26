//! The rows a migration leaves in the catalog relations of objects keyed by id: each row of the
//! version before kept by id, its `dropped` set to the migration's version exactly where the
//! schema after holds no object of that id. And the pages the structures it leaves start from.

use std::collections::{BTreeMap, BTreeSet};

use adtb::Database;
use adtb::testing::{Object, Pid};
use adtb_lang::ids::{CatalogIds, Space};
use adtb_reference::Value;
use adtb_sim::SimRuntime;

use super::super::Got;
use super::{CATALOG, Finding, found};

/// The catalog relations of objects keyed by id with a `dropped` field, with the id space of
/// their objects.
const KEPT: [(&str, Space); 10] = [
    ("types", Space::Shared),
    ("constructors", Space::Shared),
    ("fields", Space::Field),
    ("relations", Space::Shared),
    ("named_sets", Space::Set),
    ("indexes", Space::Index),
    ("constraints", Space::Constraint),
    ("functions", Space::Function),
    ("defaults", Space::Default),
    ("computed", Space::Computed),
];

/// Returns how many rows of `after` were judged and how many of them migration `version` set
/// `dropped` on, `before` and `after` the catalog relations of [`CATALOG`] before and after it,
/// and `ids` the catalog ids of the schema after it.
///
/// Fail when a row of `before` is not in `after`, when a row's `dropped` is not the version
/// before's but where the migration dropped its object, or when it is `None` exactly where `ids`
/// holds no object of the row's id.
pub(super) fn kept(
    before: &[Got],
    after: &[Got],
    ids: &CatalogIds,
    version: u64,
) -> Result<(usize, usize), Finding> {
    let (mut judged, mut set) = (0, 0);
    for (name, space) in KEPT {
        let at = CATALOG
            .iter()
            .position(|r| *r == name)
            .expect("every relation kept by id is one the search reads");
        let was = rows(name, &before[at])?;
        let now = rows(name, &after[at])?;
        if let Some(id) = was.keys().find(|id| !now.contains_key(id)) {
            return Err(found(
                "a migration deletes the catalog row of an object",
                format!("catalog::{name} {id}"),
            ));
        }
        for (&id, &now_dropped) in &now {
            let held = ids.holds(space, id);
            let want = match (held, was.get(&id).copied()) {
                (true, _) => None,
                (false, Some(Some(v))) => Some(v),
                (false, _) => Some(version),
            };
            if now_dropped != want {
                return Err(found(
                    "a catalog row's dropped version is not where the migration left its object",
                    format!(
                        "catalog::{name} {id}: dropped {now_dropped:?}, wants {want:?}, \
                         after migration {version}"
                    ),
                ));
            }
            judged += 1;
            if was.get(&id) == Some(&None) && now_dropped == Some(version) {
                set += 1;
            }
        }
    }
    Ok((judged, set))
}

/// Returns the id and dropped version of each row of catalog relation `name`, read as `got`.
fn rows(name: &str, got: &Got) -> Result<BTreeMap<u64, Option<u64>>, Finding> {
    let Got::Rows(rows) = got else {
        return Err(found(
            "a catalog relation does not read",
            format!("catalog::{name}: {got:?}"),
        ));
    };
    rows.iter()
        .map(|row| {
            let id = field(row, "id").and_then(key);
            let dropped = match field(row, "dropped") {
                Some(Value::Ctor(_, fs)) if fs.is_empty() => Some(None),
                Some(Value::Ctor(_, fs)) if fs.len() == 1 && fs[0].0 == "value" => {
                    key(&fs[0].1).map(Some)
                }
                _ => None,
            };
            id.zip(dropped).ok_or_else(|| {
                found(
                    "a catalog row has no id or dropped version",
                    format!("catalog::{name}: {row:?}"),
                )
            })
        })
        .collect()
}

fn field<'a>(row: &'a Value, name: &str) -> Option<&'a Value> {
    match row {
        Value::Ctor(_, fs) | Value::Record(fs) => fs.iter().find(|(n, _)| n == name).map(|f| &f.1),
        _ => None,
    }
}

fn key(v: &Value) -> Option<u64> {
    match v {
        Value::Key(k) => match **k {
            Value::Int(n) => u64::try_from(n).ok(),
            _ => None,
        },
        _ => None,
    }
}

/// Returns the page each heap, large-value store and index of `db`, and its page of id counters,
/// starts from.
pub(super) fn roots(db: &Database<SimRuntime>) -> Result<BTreeSet<Pid>, Finding> {
    let t = db.testing();
    let engine = [
        Object::CatalogRows,
        Object::CatalogRowsLarge,
        Object::Sequences,
    ];
    (t.objects().into_iter().chain(engine))
        .map(|o| t.root(o))
        .collect::<Result<_, _>>()
        .map_err(|e| found("a structure has no root page", format!("{e:?}")))
}

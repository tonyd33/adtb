//! `Catalog::mismatches` over edits of the stored rows of every catalog relation the log decides:
//! each row deleted, added or changed in a column is named by its relation and key.

use std::collections::{BTreeMap, BTreeSet};

use adtb_lang::textual::key_names;
use adtb_lang::types::{RelId, Ty};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::catalog::LOGGED;
use adtb_testkit::profile::{assert_reached, every_case, spread};

use crate::catalog::rows::StoredRow;
use crate::catalog::{Catalog, Migrating, Mismatch, Snapshot, delete_rows};
use crate::exec;
use crate::key::Value;
use crate::mvcc::{Scope, Transactions};
use crate::test_world::{finished, options};
use adtb_store::storage::Pager;

use super::lifecycle::rel;

const LOG: [&str; 4] = [
    "module app
add module app
add type Name = new Text where scalar_len(self) > 0
add type Tone ordered = Low | High
add type Shape { id: Key shapes, name: Text, tag: Name, tone: Tone }
  = Circle { r: I64 }
  | Square { s: I64, of: Key shapes }
add relation shapes : Shape key id generate sequence
  unique (name)
  index (lower(name)) in Circle
add set Round of shapes = Circle
add default shapes.tone = Low
add computed shapes.shown: Text = self.name ++ \"!\"
add check positive on shapes.Circle (r > 0)
add constraint named = from s in shapes where s.name == \"x\" select s
define fn area (x: Shape) -> I64 = match x
  | Circle c -> 3 * c.r * c.r
  | Square q -> q.s * q.s
define fn names () -> Set { n: Text } = from s in shapes select { n: s.name }
store names key n
",
    "module app
add type Gone = { id: Key gones, at: I64 }
add relation gones : Gone key id generate sequence
  index (at)
add constructor Shape.Oval { a: I64 } joins shapes.Round
  arm area: Oval o -> o.a
",
    "module app
drop relation gones
drop type Gone
drop set Round of shapes
rename field Shape.Circle.r to radius
enable shapes.Oval
",
    "module app
revert 0003
",
];

/// The columns of `catalog::` relations whose text a verify does not compare, by relation, as
/// the specification of `verify` lists them.
const UNCOMPARED: [(&str, &[&str]); 7] = [
    ("types", &["over"]),
    ("fields", &["field_type"]),
    ("indexes", &["clause"]),
    ("constraints", &["text"]),
    ("functions", &["signature", "body"]),
    ("defaults", &["text"]),
    ("computed", &["field_type", "text"]),
];

/// The rows of each relation the default run edits, evenly spread over it; `deep` edits
/// [`DEEP_ROWS`].
const ROWS: u64 = 4;
const DEEP_ROWS: u64 = 40;

/// One edit of the stored rows of a relation: `from` deleted, `to` inserted, and what a
/// comparison then says of it. `kind` names the relation and the change, and why nothing is said.
struct Edit {
    rel: RelId,
    kind: String,
    what: String,
    from: Option<StoredRow>,
    to: Option<StoredRow>,
    says: Option<String>,
}

struct World<'a> {
    pager: &'a Pager<SimRuntime>,
    catalog: &'a Catalog,
    txns: &'a Transactions<SimRuntime>,
}

impl World<'_> {
    fn rows(&self, r: RelId) -> Vec<StoredRow> {
        let hold = self.txns.take(Scope::Every).expect("a snapshot");
        let at = Snapshot::new(self.pager, self.txns, &hold, None);
        self.catalog.rows(&at, r).expect("the rows read")
    }

    fn mismatches(&self) -> BTreeSet<String> {
        let hold = self.txns.take(Scope::Every).expect("a snapshot");
        let found = self.catalog.mismatches(self.pager, self.txns, &hold);
        let found = found
            .expect("the log resolves and the rows decode")
            .into_iter();
        found
            .map(|u| match u {
                Mismatch::Row(row) => row,
                Mismatch::Page(e) => panic!("no page is damaged: {e}"),
            })
            .collect()
    }

    /// Delete the first row of each pair of `rows` and insert the second, in one transaction.
    fn write<'r>(
        &self,
        rows: impl Iterator<Item = (RelId, &'r Option<StoredRow>, &'r Option<StoredRow>)>,
    ) {
        let begun = self.txns.begin(self.pager).expect("a transaction");
        let hold = self.txns.take(Scope::Every).expect("a snapshot");
        let m = Migrating {
            pager: self.pager,
            txns: self.txns,
            x: begun.xid(),
            hold,
            top: Default::default(),
        };
        for (r, from, to) in rows {
            if let Some((c, row)) = from {
                let heap = self.catalog.heap(r, *c);
                delete_rows(&m, heap, std::slice::from_ref(row)).expect("deleted");
            }
            if let Some((c, row)) = to {
                self.catalog.insert(&m, r, *c, row).expect("inserted");
            }
        }
        drop(m);
        self.txns
            .commit(self.pager, begun)
            .expect("committed")
            .done();
    }

    /// Returns the edits of rows of `catalog::{name}`, evenly spread with one of each constructor,
    /// live and dropped, and of a generated constraint: each row deleted, added under another
    /// key, given another constructor of the same columns, and changed in each column but its
    /// key's, those of each row apart.
    fn edits(&self, name: &str) -> Vec<std::vec::IntoIter<Edit>> {
        let schema = self.catalog.schema();
        let r = rel(self.catalog, "catalog", name);
        let keys = key_names(schema, r);
        let columns = UNCOMPARED.iter().find(|(n, _)| *n == name);
        let uncompared = columns.map_or(&[][..], |(_, columns)| columns);
        let generated: BTreeSet<i64> = schema
            .ids()
            .rule_ids()
            .map(|(_, id)| id.raw() as i64)
            .collect();
        let mut out = Vec::new();
        let most = if every_case() { DEEP_ROWS } else { ROWS };
        let rows = self.rows(r);
        let is_gone = |(c, row): &StoredRow| {
            let fields = exec::row(schema, r, *c);
            let at = fields.iter().position(|(n, _)| n == "dropped");
            at.is_some_and(|at| matches!(row[at], Value::Sum { ctor: 1, .. }))
        };
        let of_rule = |row: &[Value]| {
            name == "constraints" && matches!(row[0], Value::I64(id) if generated.contains(&id))
        };
        let mut picked: BTreeSet<usize> = spread(&(0..rows.len()).collect::<Vec<_>>(), most)
            .into_iter()
            .collect();
        let mut classes = BTreeSet::new();
        for (at, row) in rows.iter().enumerate() {
            if classes.insert((row.0, is_gone(row), of_rule(&row.1))) {
                picked.insert(at);
            }
        }
        for at in picked {
            let mut edits = Vec::new();
            let (c, row) = &rows[at];
            let fields = exec::row(schema, r, *c);
            let gone = is_gone(&rows[at]);
            let shown = |row: &[Value]| {
                let part = |k: &String| {
                    let at = fields
                        .iter()
                        .position(|(n, _)| n == k)
                        .expect("a key field");
                    match row[at] {
                        Value::I64(n) => format!("{k} {n}"),
                        Value::I32(n) => format!("{k} {n}"),
                        ref v => panic!("a key of catalog::{name} is an integer: {v:?}"),
                    }
                };
                format!(
                    "catalog::{name} {}",
                    keys.iter().map(part).collect::<Vec<_>>().join(", ")
                )
            };
            let mut edit = |what: &str, from, to, says| {
                edits.push(Edit {
                    rel: r,
                    kind: format!("{name}: {what}"),
                    what: format!("{what} of {}", shown(row)),
                    from,
                    to,
                    says,
                });
            };
            let was = || Some((*c, row.clone()));
            edit(
                "delete",
                was(),
                None,
                Some(format!("{}: no row, the log gives one", shown(row))),
            );
            for (i, (column, ty)) in fields.iter().enumerate() {
                let mut to = row.clone();
                to[i] = changed(ty, &row[i]);
                if keys.contains(column) {
                    if *column == keys[0] {
                        let says = format!("{}: the log gives no such row", shown(&to));
                        edit("add", None, Some((*c, to)), Some(says));
                    }
                    continue;
                }
                let says = format!("{}: {column} differs from the log's", shown(row));
                let unsaid = if gone && column != "dropped" {
                    " of a dropped object"
                } else if column == "name" && of_rule(row) {
                    " of a generated constraint"
                } else if uncompared.contains(&column.as_str()) {
                    " as printed"
                } else {
                    ""
                };
                let says = unsaid.is_empty().then_some(says);
                edit(&format!("{column}{unsaid}"), was(), Some((*c, to)), says);
            }
            if name == "fields" {
                let says = format!("{}: constructor differs from the log's", shown(row));
                edit(
                    "constructor",
                    was(),
                    Some((1 - c, row.clone())),
                    (!gone).then_some(says),
                );
            }
            out.push(edits.into_iter());
        }
        out
    }
}

/// Returns a value of type `ty` other than `v`.
fn changed(ty: &Ty, v: &Value) -> Value {
    let first = |fields: &[Value]| {
        let mut fields = fields.to_vec();
        fields[0] = changed(ty, &fields[0]);
        fields
    };
    match v {
        Value::I64(n) => Value::I64(n + 1_000_000),
        Value::I32(n) => Value::I32(n + 1000),
        Value::Text(t) => Value::Text(format!("{t}x")),
        Value::Bytes(b) => {
            let mut b = b.clone();
            b[0] ^= 1;
            Value::Bytes(b)
        }
        Value::Record(fields) => Value::Record(first(fields)),
        Value::Sum { ctor, fields } if !fields.is_empty() => Value::Sum {
            ctor: *ctor,
            fields: first(fields),
        },
        Value::Sum { ctor, .. } => match ty {
            Ty::Data { args, .. } if !args.is_empty() => Value::Sum {
                ctor: 1,
                fields: vec![Value::I64(1)],
            },
            _ => Value::Sum {
                ctor: ctor ^ 1,
                fields: Vec::new(),
            },
        },
        v => panic!("no catalog row holds {v:?}"),
    }
}

/// A comparison of the stored rows of `catalog::` with the log finds nothing after each
/// migration and names exactly each row edited since, by relation, key and column, over every
/// relation the log decides.
#[test]
fn an_edited_row_of_a_logged_catalog_relation_is_named_by_relation_key_and_column() {
    let mut sim = Sim::new(41, Config::default());
    let mut ran: BTreeMap<String, usize> = BTreeMap::new();
    finished(&mut sim, |rt| {
        let pager = Pager::create(rt.clone(), &options(256)).expect("create");
        let (mut catalog, txns) = Catalog::create(rt, &pager).expect("the catalog");
        for text in LOG {
            catalog
                .migrate(&pager, &txns, text)
                .expect("the migration applies");
            let world = World {
                pager: &pager,
                catalog: &catalog,
                txns: &txns,
            };
            assert_eq!(BTreeSet::new(), world.mismatches(), "after `{text}`");
        }
        let world = World {
            pager: &pager,
            catalog: &catalog,
            txns: &txns,
        };
        let relations = LOGGED.iter().chain(&["migration_ops", "migration_clauses"]);
        let mut edits: Vec<_> = relations.flat_map(|name| world.edits(name)).collect();
        loop {
            let round: Vec<Edit> = edits.iter_mut().filter_map(Iterator::next).collect();
            if round.is_empty() {
                break;
            }
            world.write(round.iter().map(|e| (e.rel, &e.from, &e.to)));
            let want: BTreeSet<String> = round.iter().filter_map(|e| e.says.clone()).collect();
            let what: Vec<&str> = round.iter().map(|e| e.what.as_str()).collect();
            assert_eq!(want, world.mismatches(), "{what:#?}");
            world.write(round.iter().map(|e| (e.rel, &e.to, &e.from)));
            for e in round {
                *ran.entry(e.kind).or_default() += 1;
            }
        }
        assert_eq!(
            BTreeSet::new(),
            world.mismatches(),
            "after the edits are undone"
        );
        let migrations = rel(&catalog, "catalog", "migrations");
        let fields = exec::row(catalog.schema(), migrations, 0);
        let at = |name: &str| {
            fields
                .iter()
                .position(|(n, _)| n == name)
                .expect("a column")
        };
        let (version, text) = (at("version"), at("text"));
        let stored = world.rows(migrations);
        let first = stored
            .into_iter()
            .find(|(_, row)| row[version] == Value::I64(1));
        let first = first.expect("a row of version 1");
        let mut other = first.clone();
        other.1[text] = Value::Text("module app".into());
        let mut extra = first.clone();
        extra.1[version] = Value::I64(9);
        let edits = [(Some(first), Some(other)), (None, Some(extra))];
        world.write(edits.iter().map(|(from, to)| (migrations, from, to)));
        let want = [
            "catalog::migrations version 1: text differs from the log's",
            "catalog::migrations version 9: the log holds no such version",
        ];
        assert_eq!(BTreeSet::from(want.map(str::to_owned)), world.mismatches());
    });
    let of = |kind: String| ran.get(&kind).copied().unwrap_or_default();
    for name in LOGGED.iter().chain(&["migration_ops", "migration_clauses"]) {
        assert_reached(name, of(format!("{name}: delete")), 1);
        assert_reached(name, of(format!("{name}: add")), 1);
    }
    for (name, columns) in UNCOMPARED {
        for column in columns {
            assert_reached(column, of(format!("{name}: {column} as printed")), 1);
        }
    }
    assert_reached("a constructor", of("fields: constructor".into()), 1);
    let generated = "constraints: name of a generated constraint";
    assert_reached(generated, of(generated.into()), 1);
    for kind in [
        "types: name",
        "constructors: name",
        "relations: name",
        "fields: name",
        "named_sets: name",
        "indexes: kind",
        "constraints: text",
    ] {
        assert_reached(kind, of(format!("{kind} of a dropped object")), 1);
    }
}

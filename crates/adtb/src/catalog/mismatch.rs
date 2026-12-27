//! Compare the rows the file holds of each `catalog::` relation the log decides with those the
//! log gives.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use adtb_lang::evolve::Source;
use adtb_lang::ids::{EngineRel, engine_rel};
use adtb_lang::schema::{KeyKind, Schema};
use adtb_lang::types::RelId;

use crate::exec;
use crate::key::{Value, hex_digits};
use crate::mvcc::{Hold, Transactions};
use crate::runtime::Runtime;
use adtb_store::storage::{PageError, Pager};

use super::ids::engine_relation;
use super::migration::key_fields;
use super::read::Snapshot;
use super::rows::{self, Rows, StoredRow, dropped_at};
use super::{
    Catalog, Checked, Codec, Error, MigrationRow, oplog, relation_name, unresolved, values,
};

/// The columns of text the engine prints from a declaration, which an engine that prints it
/// otherwise stored in another form of the same meaning.
const PRINTED: [(EngineRel, &[&str]); 7] = [
    (engine_rel::TYPES, &["over"]),
    (engine_rel::FIELDS, &["field_type"]),
    (engine_rel::INDEXES, &["clause"]),
    (engine_rel::CONSTRAINTS, &["text"]),
    (engine_rel::FUNCTIONS, &["signature", "body"]),
    (engine_rel::DEFAULTS, &["text"]),
    (engine_rel::COMPUTED, &["field_type", "text"]),
];

/// What a comparison of the stored catalog rows with the log's meets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Mismatch {
    /// A row that is absent, that the log does not give or that differs from the one it gives, by
    /// its relation and key.
    Row(String),
    /// A page that did not read, whose relation is not compared.
    Page(PageError),
}

/// Returns the relation of `catalog::` that holds a row of each object of kind `kind`.
fn relation_of(kind: KeyKind) -> EngineRel {
    match kind {
        KeyKind::Type => engine_rel::TYPES,
        KeyKind::Ctor => engine_rel::CONSTRUCTORS,
        KeyKind::Relation => engine_rel::RELATIONS,
        KeyKind::Field => engine_rel::FIELDS,
        KeyKind::Set => engine_rel::NAMED_SETS,
        KeyKind::Function => engine_rel::FUNCTIONS,
        KeyKind::Constraint | KeyKind::Rule => engine_rel::CONSTRAINTS,
        KeyKind::Computed => engine_rel::COMPUTED,
        KeyKind::Key
        | KeyKind::Unique
        | KeyKind::Index
        | KeyKind::IntervalIndex
        | KeyKind::Implied => engine_rel::INDEXES,
        KeyKind::Generated | KeyKind::Default => engine_rel::DEFAULTS,
    }
}

/// The version that dropped each object the log dropped, by its relation and its id.
type Dropped = BTreeMap<EngineRel, BTreeMap<u64, u64>>;

/// Returns the version of the log of `source` that dropped each object it dropped.
fn dropped(source: &Source) -> Dropped {
    let held = |s: &Source| -> BTreeSet<(EngineRel, u64)> {
        let ids = s.ids().iter();
        ids.map(|(k, &id)| (relation_of(k.kind()), id)).collect()
    };
    let mut out = Dropped::new();
    let mut before = BTreeSet::new();
    let after = source
        .log()
        .iter()
        .skip(1)
        .map(|l| (l.number() - 1, l.before()));
    for (version, after) in after.chain([(source.version(), source)]) {
        let after = held(after);
        for &(r, id) in before.difference(&after) {
            out.entry(r).or_default().insert(id, version);
        }
        before = after;
    }
    out
}

impl Catalog {
    /// Returns, for each `catalog::` relation the log decides, what differs between the rows
    /// `hold` sees and those the log gives, the hash and text of each migration included. The
    /// columns [`PRINTED`] lists are not compared, nor the name of a constraint the schema
    /// generates, nor of a dropped object any column but `dropped`. A relation with a quarantined
    /// heap is not compared.
    ///
    /// Fail when the log does not resolve or a stored row does not decode.
    pub(crate) fn mismatches<R: Runtime>(
        &self,
        pager: &Pager<R>,
        txns: &Transactions<R>,
        hold: &Hold,
    ) -> Result<Vec<Mismatch>, Error> {
        let schema = self.schema();
        let at = Snapshot::new(pager, txns, hold, None);
        let mut out = Vec::new();
        let mut stored = |r: RelId| match self.rows(&at, r) {
            Ok(rows) => Ok(Some(rows)),
            Err(Error::Page(e)) => {
                out.push(Mismatch::Page(e));
                Ok(None)
            }
            Err(Error::Quarantined(..)) => Ok(None),
            Err(e) => Err(e),
        };
        let mut found = Vec::new();
        let migrations = Codec::<MigrationRow>::new(schema);
        let rows = stored(migrations.relation())?;
        let operators = self.unchained(&migrations, rows, &mut found)?;
        let (engine, own) = (Checked::engine_rows()?, self.objects());
        let gone = dropped(&self.source);
        let none = BTreeMap::new();
        for rel in rows::LOGGED {
            let r = engine_relation(schema, rel);
            let Some(rows) = stored(r)? else { continue };
            // The version's own rows hold the state of each constructor a field holds, the
            // engine's among them.
            let engine = engine.get(&r).filter(|_| rel != engine_rel::VALUE_STATES);
            let given = [engine, own.get(&r), operators.get(&r)];
            let given = given.into_iter().flatten().flatten();
            let gone = gone.get(&rel).unwrap_or(&none);
            compare(schema, r, given, &rows, gone, &mut found);
        }
        out.extend(found.into_iter().map(Mismatch::Row));
        Ok(out)
    }

    /// Returns the rows of each migration's operators and, unless `rows` is `None`, adds to
    /// `found` each version whose row among `rows`, those of `catalog::migrations`, is absent or
    /// holds another hash or text than the log gives, and each row of no version.
    fn unchained(
        &self,
        codec: &Codec<MigrationRow>,
        rows: Option<Vec<StoredRow>>,
        found: &mut Vec<String>,
    ) -> Result<Rows, Error> {
        let schema = self.schema();
        let at = |version: u64| format!("catalog::migrations version {version}");
        let read = rows.is_some();
        let names = exec::row(schema, codec.relation(), 0);
        let mut hashes = BTreeMap::new();
        for (c, fields) in rows.into_iter().flatten() {
            let row = codec.decode(c, &fields)?;
            let version = row.version();
            hashes.insert(version, *row.hash());
            let at_version = usize::try_from(version).ok().and_then(|v| v.checked_sub(1));
            let logged = at_version.and_then(|at| self.source.log().get(at));
            let Some(m) = logged.filter(|m| m.number() == version) else {
                found.push(format!("{}: the log holds no such version", at(version)));
                continue;
            };
            let mut stored = names.iter().zip(&fields);
            let text = Value::Text(m.text().to_owned());
            if !stored.any(|((n, _), v)| n == "text" && *v == text) {
                found.push(format!("{}: text differs from the log's", at(version)));
            }
        }
        let mut operators = rows::Builder::new(schema, &self.source);
        let unchained = oplog::unchained(&self.source, &hashes, |version, ops| {
            operators.migration(&oplog::LOG, version, ops);
        })
        .map_err(unresolved)?;
        for u in unchained.iter().filter(|_| read) {
            let (at, chained) = (at(u.version), hex_digits(&u.chained));
            found.push(match &u.stored {
                Some(h) => format!(
                    "{at}: stored hash {}, the log hashes {chained}",
                    hex_digits(h)
                ),
                None => format!("{at}: no row, the log hashes {chained}"),
            });
        }
        Ok(operators.into_rows())
    }
}

/// Add to `found` each row of relation `r` of `schema` that `given`, the rows of the version, and
/// `gone`, the version that dropped each dropped object by its id, give and `stored` lacks or
/// holds otherwise, and each that `stored` holds and neither gives.
fn compare<'g>(
    schema: &Schema,
    r: RelId,
    given: impl Iterator<Item = &'g StoredRow>,
    stored: &[StoredRow],
    gone: &BTreeMap<u64, u64>,
    found: &mut Vec<String>,
) {
    let ctors = schema.ty(schema.relation(r).elem_def).ctors().len();
    let mut by_ctor: Vec<Vec<&StoredRow>> = vec![Vec::new(); ctors];
    for row in given {
        by_ctor[row.0 as usize].push(row);
    }
    // A heap holds most rows in the order the version gives them: only the others are looked up.
    let mut next = vec![0; ctors];
    let mut others = Vec::new();
    for row in stored {
        let c = row.0 as usize;
        if by_ctor[c].get(next[c]).is_some_and(|g| g.1 == row.1) {
            next[c] += 1;
        } else {
            others.push(row);
        }
    }
    let left = by_ctor.iter().zip(next).flat_map(|(rows, n)| &rows[n..]);
    let left: Vec<&StoredRow> = left.copied().collect();
    if others.is_empty() && left.is_empty() && gone.is_empty() {
        return;
    }
    let ctors = 0..ctors as u32;
    let columns: Vec<_> = ctors.clone().map(|c| exec::row(schema, r, c)).collect();
    let places: Vec<Vec<usize>> = ctors.map(|c| key_fields(schema, r, c)).collect();
    let key = |(c, row): &StoredRow| -> Vec<Value> {
        (places[*c as usize].iter())
            .map(|&i| row[i].clone())
            .collect()
    };
    let shown = |key: &[Value]| {
        let names = adtb_lang::textual::key_names(schema, r);
        let parts = names.iter().zip(key).map(|(n, v)| format!("{n} {v}"));
        format!(
            "{} {}",
            relation_name(schema, r),
            parts.collect::<Vec<_>>().join(", ")
        )
    };
    let printed = PRINTED
        .iter()
        .find(|(p, _)| engine_relation(schema, *p) == r)
        .map_or(&[][..], |(_, names)| names);
    let generated: HashSet<Vec<Value>> = if r == engine_relation(schema, engine_rel::CONSTRAINTS) {
        let rules = schema.ids().rule_ids();
        rules.map(|(_, id)| vec![rows::key(id.raw())]).collect()
    } else {
        HashSet::new()
    };
    let mut given: HashMap<Vec<Value>, &StoredRow> =
        left.into_iter().map(|w| (key(w), w)).collect();
    let mut gone: HashMap<Vec<Value>, u64> = gone
        .iter()
        .map(|(&id, &v)| (vec![rows::key(id)], v))
        .collect();
    let dropped = dropped_at(schema, r);
    for row in others {
        let k = key(row);
        let (c, fields) = row;
        let mut differ = Vec::new();
        if let Some(want) = given.remove(&k) {
            if want.0 != *c {
                found.push(format!("{}: constructor differs from the log's", shown(&k)));
                continue;
            }
            for (i, (name, _)) in columns[*c as usize].iter().enumerate() {
                let skipped =
                    printed.contains(&name.as_str()) || (name == "name" && generated.contains(&k));
                if want.1[i] != fields[i] && !skipped {
                    differ.push(name.clone());
                }
            }
        } else if let (Some(version), Some(at)) = (gone.remove(&k), &dropped) {
            if fields[at[*c as usize].dropped] != values::some(rows::key(version)) {
                differ.push("dropped".to_owned());
            }
        } else {
            found.push(format!("{}: the log gives no such row", shown(&k)));
        }
        if !differ.is_empty() {
            found.push(format!(
                "{}: {} differs from the log's",
                shown(&k),
                differ.join(", ")
            ));
        }
    }
    for k in given.keys().chain(gone.keys()) {
        found.push(format!("{}: no row, the log gives one", shown(k)));
    }
}

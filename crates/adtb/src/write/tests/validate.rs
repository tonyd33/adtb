//! A restore's fill and validation, which hold a morsel of rows and spill the rows and keys they
//! compare: over drawn dumps, valid, repeating a row and violating each kind of constraint, a
//! restore of a valid dump holds each drawn row once and one entry of each index for it, and any
//! other is refused with the violation the draw made of the constraint of least name.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use adtb_lang::schema::Schema;
use adtb_lang::textual::{Document, read_document};
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::Rng;
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, sweep};
use adtb_testkit::search::Files;

use crate::exec::Val;
use crate::key::Value;
use crate::test_world::open;
use crate::testing::dump::{BATCH_LIMIT, write_rows};
use crate::{
    ArchiveTarget, CallOptions, Database, Error, Log, OpenOptions, RejectReason, Report,
    RestorePoint, restore_in,
};
use adtb_store::storage;

const FILE: &str = "app.adt";
const DUMP: &str = "d";
const EDITED: &str = "e";
const COPY: &str = "copy.adt";
const APP: &str = r#"module app
add module app
add type User = { id: Key users, name: Text }
add relation users : User key id generate sequence unique (name)
add type Shape { name: Text } = Circle { r: I64 } | Square { side: I64 }
add relation shapes : Shape key name
add type Email = new Text where scalar_len(self) > 2
add type Pin = { id: I64, owner: Key users, email: Email }
add relation pins : Pin key id
add check round on shapes.Circle (r > 0)
add constraint named = from u in users where u.name == "" select u
"#;

/// The data entries a drawn dump states, by relation, constructor name and constructor.
const DATA: [(&str, &str, u32); 4] = [
    ("app::users", "User", 0),
    ("app::shapes", "Circle", 0),
    ("app::shapes", "Square", 1),
    ("app::pins", "Pin", 0),
];

/// The indexes of the schema, by relation and clause, each with the entries of [`DATA`] it ranges
/// over and the place of its key among the fields of a row.
const INDEXES: [(&str, &str, &[usize], usize); 4] = [
    ("app::users", "key id", &[0], 0),
    ("app::users", "unique (name)", &[0], 1),
    ("app::shapes", "key name", &[1, 2], 0),
    ("app::pins", "key id", &[3], 0),
];

/// The kinds of violation a drawn dump may hold, in the order `seed` picks them, each with the
/// name of the constraint it breaks.
const KINDS: [(&str, &str); 6] = [
    ("key", "app::users.key"),
    ("unique", "app::users.unique(name)"),
    ("reference", "app::pins.Pin.owner"),
    ("domain", "app::Email.domain"),
    ("check", "app::round"),
    ("constraint", "app::named"),
];

fn log() -> Log {
    Log::new(vec![APP.to_owned()])
}

fn no_create() -> OpenOptions {
    OpenOptions {
        create: None,
        ..open::options(2)
    }
}

/// Returns a device holding an empty database of `APP` and its dump at `DUMP`, and its schema.
fn dumped() -> &'static (Files, Schema) {
    static DUMPED: OnceLock<(Files, Schema)> = OnceLock::new();
    DUMPED.get_or_init(|| {
        let mut sim = Sim::new(1, Config::default());
        let schema = process::run(&mut sim, |rt| {
            let db = open::opened(&rt, FILE, &log(), &open::options(2));
            let schema = Schema::clone(&db.schema());
            db.query_text(&format!("dump to \"{DUMP}\""), &[], &CallOptions::default())
                .unwrap();
            db.close().unwrap();
            schema
        });
        (sim.files(), schema)
    })
}

/// The kind of draw that repeats a row of an entry, written a record batch a row.
const REPEATED: u64 = 7;

/// A drawn row: its text in a dump, and the fields a heap stores of it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Row {
    text: String,
    stored: Vec<Value>,
}

fn user(id: u64, name: &str) -> Row {
    Row {
        text: format!(r#"User {{ id: users.key({id}), name: "{name}" }}"#),
        stored: vec![int(id), Value::Text(name.into())],
    }
}

/// Returns a row of constructor `ctor`, whose field after the name is `field`.
fn shape(ctor: &str, field: &str, name: &str, n: u64) -> Row {
    Row {
        text: format!(r#"{ctor} {{ name: "{name}", {field}: {n} }}"#),
        stored: vec![Value::Text(name.into()), int(n)],
    }
}

fn pin(id: u64, owner: u64, email: &str) -> Row {
    Row {
        text: format!(r#"Pin {{ id: {id}, owner: users.key({owner}), email: Email("{email}") }}"#),
        stored: vec![int(id), int(owner), Value::Text(email.into())],
    }
}

fn int(n: u64) -> Value {
    Value::I64(i64::try_from(n).expect("a drawn number is small"))
}

/// What a drawn dump holds.
struct Drawn {
    /// The rows of each entry of [`DATA`].
    rows: [Vec<Row>; 4],
    /// The entry whose first row is repeated last, of every draw of kind [`REPEATED`] and at
    /// random.
    repeated: Option<usize>,
    /// The kinds of violation it holds, as places in [`KINDS`], each with the rows that break its
    /// constraint and their entry of [`DATA`].
    broken: BTreeMap<usize, (usize, Vec<Row>)>,
}

/// Returns the dump drawn from `seed`: valid rows, then a violation of the kind `seed` picks, or
/// of each kind at random when it picks none.
fn drawn(seed: u64) -> Drawn {
    let mut rng = Rng::new(seed);
    let users = 2 + rng.below(5);
    let mut rows: [Vec<Row>; 4] = Default::default();
    for i in 1..=users {
        rows[0].push(user(i, &format!("u{i}")));
        rows[1].push(shape("Circle", "r", &format!("c{i}"), i));
        rows[2].push(shape("Square", "side", &format!("s{i}"), i));
        rows[3].push(pin(i, 1 + i % users, "a@b"));
    }
    let forced = seed % 8;
    let add = |kind: u64, rng: &mut Rng| forced == kind || (forced == 0 && rng.below(3) == 0);
    let n = users + 1;
    let mut broken = BTreeMap::new();
    let mut breaks = |kind: usize, entry: usize, row: Row, beside: Option<Row>| {
        rows[entry].push(row.clone());
        broken.insert(kind, (entry, beside.into_iter().chain([row]).collect()));
    };
    if add(1, &mut rng) {
        breaks(0, 0, user(1, "other"), Some(user(1, "u1")));
    }
    if add(2, &mut rng) {
        breaks(1, 0, user(n, "u1"), Some(user(1, "u1")));
    }
    if add(3, &mut rng) {
        breaks(2, 3, pin(n, 50 + rng.below(3), "a@b"), None);
    }
    if add(4, &mut rng) {
        breaks(3, 3, pin(n + 1, 1, "x"), None);
    }
    if add(5, &mut rng) {
        let name = format!("z{}", rng.below(2));
        breaks(4, 1, shape("Circle", "r", &name, 0), None);
    }
    if add(6, &mut rng) {
        breaks(5, 0, user(n + 2, ""), None);
    }
    let repeated =
        (forced == REPEATED || rng.below(4) == 0).then(|| usize::try_from(rng.below(4)).unwrap());
    if let Some(at) = repeated {
        let first = rows[at][0].clone();
        rows[at].push(first);
    }
    Drawn {
        rows,
        repeated,
        broken,
    }
}

/// Returns the document holding `rows`, of the relation of entry `at` of [`DATA`].
fn read(schema: &Schema, at: usize, rows: &[Row]) -> Document<Val> {
    let lines: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
    let doc = format!("data {}\n{}\n", DATA[at].0, lines.join("\n"));
    read_document(schema, &doc).unwrap()
}

impl Drawn {
    /// Returns what a restore of the dump ends in, a domain reporting the values outside it and
    /// any other constraint the rows that break it: the rows and index entries of [`held`], or the
    /// kind of violation it is refused for and the refusal.
    fn expected(&self) -> Result<Vec<String>, (&'static str, Error)> {
        let least = self.broken.iter().min_by_key(|(kind, _)| KINDS[**kind].1);
        if let Some((&at, (entry, rows))) = least {
            let (kind, constraint) = KINDS[at];
            let reason = if kind == "key" {
                RejectReason::KeyViolation {
                    relation: DATA[*entry].0.to_owned(),
                    key: "users.key(1)".to_owned(),
                }
            } else {
                let reported: Vec<Val> = if kind == "domain" {
                    let email = |r: &Row| match &r.stored[2] {
                        Value::Text(t) => Val::Text(t.as_str().into()),
                        other => panic!("a pin's email is text: {other:?}"),
                    };
                    rows.iter().map(email).collect()
                } else {
                    read(&dumped().1, *entry, rows).rows.into_iter().collect()
                };
                RejectReason::Violated {
                    constraint: constraint.to_owned(),
                    report: Report::of_rows(reported),
                    redacted: 0,
                }
            };
            return Err((kind, Error::Rejected { reason }));
        }
        let stored: Vec<BTreeMap<&str, &Vec<Value>>> = (self.rows.iter())
            .map(|rows| rows.iter().map(|r| (r.text.as_str(), &r.stored)).collect())
            .collect();
        let mut out = Vec::new();
        for ((relation, ctor, _), rows) in DATA.iter().zip(&stored) {
            out.extend(
                rows.values()
                    .map(|row| line(&format!("{relation}.{ctor}"), &[], row)),
            );
        }
        for (relation, clause, entries, key) in INDEXES {
            let rows = entries.iter().flat_map(|&at| stored[at].values());
            out.extend(rows.map(|row| {
                line(
                    &format!("{relation} {clause}"),
                    std::slice::from_ref(&row[key]),
                    row,
                )
            }));
        }
        out.sort();
        Ok(out)
    }
}

/// Returns the line that `held` lists for `row` in `structure`, under `key` in an index.
fn line(structure: &str, key: &[Value], row: &[Value]) -> String {
    format!("{structure} {key:?} {row:?}")
}

/// Returns the device of [`dumped`] with the dump written again at `EDITED`, each data entry
/// holding the rows of `drawn`, a record batch of each row or of them all as `seed` draws, and
/// whether a repeated row is in another record batch than its first.
fn edited(seed: u64, drawn: &Drawn) -> (Files, bool) {
    let (files, schema) = dumped();
    let mut sim = Sim::with_files(seed, Config::default(), files.clone());
    let mut rng = Rng::new(seed ^ 0x5eed);
    let mut across = false;
    process::run(&mut sim, |rt| {
        let (manifest, mut entries) = storage::read_dump(&rt, DUMP, None).unwrap();
        for (at, rows) in drawn.rows.iter().enumerate() {
            let (relation, ctor_name, ctor) = DATA[at];
            let doc = read(schema, at, rows);
            let rows: Vec<&Val> = rows
                .iter()
                .map(|row| {
                    let one = read(schema, at, std::slice::from_ref(row)).rows;
                    doc.rows.get(one.first().unwrap()).unwrap()
                })
                .collect();
            let apart = rng.below(2) == 0 || (seed % 8 == REPEATED && drawn.repeated == Some(at));
            across |= apart && drawn.repeated == Some(at);
            let limit = if apart { 1 } else { BATCH_LIMIT };
            let stream = write_rows(schema, doc.relation, ctor, rows, limit);
            entries.insert(format!("data/{relation}.{ctor_name}.arrows"), stream);
        }
        let entries: Vec<(String, Vec<u8>)> = entries.into_iter().collect();
        storage::write_dump(
            &rt,
            None,
            EDITED,
            manifest.envelope,
            manifest.snapshot,
            &entries,
            None,
        )
        .unwrap();
    });
    (sim.files(), across)
}

/// Returns how a restore of `EDITED` of `files` ends: what [`held`] lists of the database it
/// makes, else the refusal.
fn restored(files: &Files, seed: u64) -> Result<Vec<String>, Error> {
    let mut sim = Sim::with_files(seed, Config::default(), files.clone());
    process::run(&mut sim, |rt: SimRuntime| {
        let archive = ArchiveTarget::path(EDITED).unwrap();
        restore_in(
            rt.clone(),
            &archive,
            COPY,
            RestorePoint::Latest,
            &no_create(),
        )?;
        let db = open::opened(&rt, COPY, &log(), &no_create());
        let held = held(&db);
        db.close().unwrap();
        Ok(held)
    })
}

/// Returns the rows of each heap of `DATA` of `db` and the entries of each of `INDEXES`, each
/// entry as its key and the row it names, a row or entry held twice listed twice.
fn held(db: &Database<SimRuntime>) -> Vec<String> {
    let t = db.testing();
    let mut rows = BTreeMap::new();
    let mut out = Vec::new();
    for (relation, ctor, _) in DATA {
        let heap = t.heap(relation, ctor).unwrap();
        for v in t.versions(heap, None).unwrap() {
            out.push(line(&format!("{relation}.{ctor}"), &[], &v.row));
            rows.insert(v.tid, v.row);
        }
    }
    for (relation, clause, ..) in INDEXES {
        let index = t.index(relation, clause).unwrap();
        for e in t.all_entries(index).unwrap() {
            out.push(line(&format!("{relation} {clause}"), &e.key, &rows[&e.tid]));
        }
    }
    out.sort();
    out
}

#[test]
fn a_restore_holds_each_row_of_a_valid_dump_once_and_refuses_any_other_for_its_violation() {
    let mut accepted = 0;
    let mut across = 0;
    let mut refused: BTreeMap<&str, usize> = BTreeMap::new();
    for seed in sweep(0..16) {
        let drawn = drawn(seed);
        let (files, repeated) = edited(seed, &drawn);
        let got = restored(&files, seed);
        match drawn.expected() {
            Ok(held) => {
                assert_eq!(Ok(held), got, "seed {seed}");
                accepted += 1;
                across += usize::from(repeated);
            }
            Err((kind, refusal)) => {
                assert_eq!(Err(refusal), got, "seed {seed}");
                *refused.entry(kind).or_default() += 1;
            }
        }
    }
    assert_reached("an accepted dump", accepted, 1);
    assert_reached("an accepted dump repeating a row across batches", across, 1);
    for (kind, _) in KINDS {
        let n = refused.get(kind).copied().unwrap_or_default();
        assert_reached(&format!("a dump refused for a {kind}"), n, 1);
    }
}

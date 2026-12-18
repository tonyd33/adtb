//! A restore's validation, which holds a morsel of rows and spills the keys it compares, against
//! the validation that held each relation whole: over drawn dumps, valid and violating each kind
//! of constraint, the two accept the same dumps and refuse the rest with the same violation.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use adtb_lang::schema::Schema;
use adtb_lang::textual::read_document;
use adtb_sim::{Config, Sim, SimRuntime};
use adtb_testkit::Rng;
use adtb_testkit::process;
use adtb_testkit::profile::{assert_reached, sweep};
use adtb_testkit::search::Files;

use crate::catalog::arrows::{BATCH_LIMIT, write_rows};
use crate::exec::Val;
use crate::storage;
use crate::test_world::open;
use crate::write::restore::whole;
use crate::{
    ArchiveTarget, CallOptions, Error, Log, OpenOptions, RejectReason, RestorePoint, restore_in,
};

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

/// The kinds of violation a drawn dump may hold, each with the refusal's name for it.
const KINDS: [(&str, &str); 6] = [
    ("key", "key"),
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

/// Returns the rows of each data entry a dump drawn from `seed` holds, as text: valid rows, then
/// a violation of the kind `seed` picks, if any, and each other kind at random; with a row of
/// users repeated exactly for the last kind.
fn drawn(seed: u64) -> BTreeMap<usize, Vec<String>> {
    let mut rng = Rng::new(seed);
    let users = 2 + rng.below(5);
    let mut out: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for i in 1..=users {
        out.entry(0)
            .or_default()
            .push(format!(r#"User {{ id: users.key({i}), name: "u{i}" }}"#));
        out.entry(1)
            .or_default()
            .push(format!(r#"Circle {{ name: "c{i}", r: {i} }}"#));
        out.entry(2)
            .or_default()
            .push(format!(r#"Square {{ name: "s{i}", side: {i} }}"#));
        out.entry(3).or_default().push(format!(
            r#"Pin {{ id: {i}, owner: users.key({}), email: Email("a@b") }}"#,
            1 + i % users
        ));
    }
    let forced = seed % 8;
    let add = |kind: u64, rng: &mut Rng| forced == kind || rng.below(6) == 0;
    let n = users + 1;
    if add(1, &mut rng) {
        out.get_mut(&0)
            .unwrap()
            .push(r#"User { id: users.key(1), name: "other" }"#.to_owned());
    }
    if add(2, &mut rng) {
        out.get_mut(&0)
            .unwrap()
            .push(format!(r#"User {{ id: users.key({n}), name: "u1" }}"#));
    }
    if add(3, &mut rng) {
        let owner = 50 + rng.below(3);
        out.get_mut(&3).unwrap().push(format!(
            r#"Pin {{ id: {n}, owner: users.key({owner}), email: Email("a@b") }}"#
        ));
    }
    if add(4, &mut rng) {
        out.get_mut(&3).unwrap().push(format!(
            r#"Pin {{ id: {}, owner: users.key(1), email: Email("x") }}"#,
            n + 1
        ));
    }
    if add(5, &mut rng) {
        out.get_mut(&1)
            .unwrap()
            .push(format!(r#"Circle {{ name: "z{}", r: 0 }}"#, rng.below(2)));
    }
    if add(6, &mut rng) {
        out.get_mut(&0)
            .unwrap()
            .push(format!(r#"User {{ id: users.key({}), name: "" }}"#, n + 2));
    }
    if add(7, &mut rng) {
        out.get_mut(&0)
            .unwrap()
            .push(r#"User { id: users.key(1), name: "u1" }"#.to_owned());
    }
    out
}

/// Returns the device of [`dumped`] with the dump written again at `EDITED`, each data entry
/// holding the rows `seed` draws, a record batch of each row or of them all as `seed` draws.
fn edited(seed: u64) -> Files {
    let (files, schema) = dumped();
    let mut sim = Sim::with_files(seed, Config::default(), files.clone());
    let mut rng = Rng::new(seed ^ 0x5eed);
    process::run(&mut sim, |rt| {
        let (manifest, mut entries) = storage::read_dump(&rt, DUMP, None).unwrap();
        for (at, lines) in drawn(seed) {
            let (relation, ctor_name, ctor) = DATA[at];
            let doc = format!("data {relation}\n{}\n", lines.join("\n"));
            let doc = read_document::<Val>(schema, &doc).unwrap();
            let rows: Vec<&Val> = lines
                .iter()
                .map(|l| {
                    let one = read_document::<Val>(schema, &format!("data {relation}\n{l}\n"));
                    let row = one.unwrap().rows.into_iter().next().unwrap();
                    doc.rows.get(&row).unwrap()
                })
                .collect();
            let limit = if rng.below(2) == 0 { 1 } else { BATCH_LIMIT };
            let stream = write_rows(schema, doc.relation, ctor, rows, limit);
            entries.insert(format!("data/{relation}.{ctor_name}.arrows"), stream);
        }
        let entries: Vec<(String, Vec<u8>)> = entries.into_iter().collect();
        storage::write_dump(
            &rt,
            (None, EDITED),
            manifest.envelope,
            manifest.snapshot,
            &entries,
            None,
        )
        .unwrap();
    });
    sim.files()
}

/// Returns how a restore of `EDITED` of `files` ends, validating each relation whole when
/// `whole`.
fn restored(files: &Files, seed: u64, whole: bool) -> Result<(), Error> {
    whole::choose(whole);
    let mut sim = Sim::with_files(seed, Config::default(), files.clone());
    let got = process::run(&mut sim, |rt: SimRuntime| {
        let archive = ArchiveTarget::path(EDITED).unwrap();
        restore_in(rt, &archive, COPY, RestorePoint::Latest, &no_create()).map(drop)
    });
    whole::choose(false);
    got
}

#[test]
fn a_bounded_validation_accepts_and_refuses_each_drawn_dump_as_the_whole_one() {
    let mut accepted = 0;
    let mut refused: BTreeMap<&str, usize> = BTreeMap::new();
    for seed in sweep(0..16) {
        let files = edited(seed);
        let whole = restored(&files, seed, true);
        let bounded = restored(&files, seed, false);
        assert_eq!(whole, bounded, "seed {seed}");
        match &whole {
            Ok(()) => accepted += 1,
            Err(Error::Rejected {
                reason: RejectReason::KeyViolation { .. },
            }) => *refused.entry("key").or_default() += 1,
            Err(Error::Rejected {
                reason: RejectReason::Violated { constraint, .. },
            }) => {
                let kind = KINDS.iter().find(|(_, name)| name == constraint);
                let (kind, _) = kind.unwrap_or_else(|| panic!("seed {seed}: {constraint}"));
                *refused.entry(kind).or_default() += 1;
            }
            Err(e) => panic!("seed {seed}: {e:?}"),
        }
    }
    assert_reached("an accepted dump", accepted, 1);
    for (kind, _) in KINDS {
        let n = refused.get(kind).copied().unwrap_or_default();
        assert_reached(&format!("a dump refused for a {kind}"), n, 1);
    }
}

//! The version hash of migrations differing in one object an operator names.

use std::collections::{BTreeMap, BTreeSet};

use adtb_lang::evolve::Source;
use adtb_lang::parse::{Options, parse_migration};

use super::super::oplog::{self, Log};

const PAIRS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/catalog/tests/hash_pairs.txt"
);

/// A migration with slots, and the fillings of its slots.
struct Pair {
    name: String,
    text: String,
    with: Vec<Vec<String>>,
}

/// Returns the `base` migrations and the pairs of the file at `PAIRS`.
fn pairs() -> (Vec<String>, Vec<Pair>) {
    let text = std::fs::read_to_string(PAIRS).unwrap_or_else(|e| panic!("{PAIRS}: {e}"));
    let (mut base, mut pairs) = (Vec::new(), Vec::<Pair>::new());
    let mut lines = text.lines().filter(|l| !l.starts_with('#')).peekable();
    while let Some(head) = lines.next() {
        let mut body = String::new();
        while let Some(l) = lines.next_if(|l| l.starts_with("  ")) {
            body.push_str(&l[2..]);
            body.push('\n');
        }
        match head.split_once(' ').unwrap_or((head, "")) {
            ("base", _) => base.push(body),
            ("pair", name) => pairs.push(Pair {
                name: name.to_owned(),
                text: body,
                with: Vec::new(),
            }),
            ("with", slots) => {
                let pair = pairs.last_mut().expect("a `with` line follows a `pair`");
                pair.with
                    .push(slots.split(" ; ").map(str::to_owned).collect());
            }
            _ => panic!("{PAIRS}: an unknown line `{head}`"),
        }
    }
    (base, pairs)
}

fn migrated(from: &Source, text: &str) -> Result<Source, String> {
    let file = parse_migration(text, Options::default())
        .ok()
        .map_err(|ds| format!("{ds:?}"))?;
    from.migrate(&file, text).map_err(|f| match f {
        adtb_lang::evolve::Failed::Refused(r) => (r.operators.iter())
            .chain(r.recheck.iter().map(|d| &d.diag))
            .map(|d| d.message.as_str())
            .collect::<Vec<_>>()
            .join("; "),
        adtb_lang::evolve::Failed::Broken(b) => format!("{b:?}"),
    })
}

/// Returns the name of each constructor of the catalog's `Operator`, in declaration order.
fn operators() -> Vec<String> {
    let schema = super::super::engine_declarations();
    let m = schema.module_named("catalog").expect("the catalog module");
    let t = schema.module(m).types["Operator"];
    (schema.ty(t).ctors().iter())
        .map(|c| c.name.clone())
        .collect()
}

/// Returns the constructors of `Operator` the operators of the last migration of `src` log.
fn logged(src: &Source, names: &[String]) -> BTreeSet<String> {
    let log = Log::new(super::super::engine_declarations());
    (oplog::operators(&log, src, src.version()).iter())
        .map(|row| match row.op() {
            crate::key::Value::Sum { ctor, .. } => names[*ctor as usize].clone(),
            other => panic!("an operator is a sum: {other:?}"),
        })
        .collect()
}

#[test]
fn migrations_naming_different_objects_hash_otherwise() {
    adtb_testkit::profile::sample_memos();
    let mut src = Source::default();
    for (name, text) in [
        ("geo-1.2.adtx", "type Cell = { lat: F64, lon: F64 }"),
        ("geo-b.adtx", "type Cell = { lat: F64, lon: F64, alt: F64 }"),
        ("tz-2026b.tzif", "zones"),
    ] {
        src.packages.insert(name.into(), text.into());
    }
    let (base, pairs) = pairs();
    let names = operators();
    for text in &base {
        src = migrated(&src, text).unwrap_or_else(|e| panic!("the base applies: {text}\n{e}"));
    }
    let judge = |pair: &Pair| {
        let names = &names;
        let mut hashes = Vec::new();
        let mut kinds = BTreeSet::new();
        let mut unapplied = Vec::new();
        for with in &pair.with {
            let mut text = pair.text.clone();
            for (i, slot) in with.iter().enumerate() {
                text = text.replace(&format!("{{{i}}}"), slot);
            }
            let after = match migrated(&src, &text) {
                Ok(after) => after,
                Err(e) => {
                    unapplied.push(format!("`{}` with {with:?}: {e}", pair.name));
                    continue;
                }
            };
            let hash = oplog::chained_last([0; 32], &after).expect("the migration resolves");
            kinds.extend(logged(&after, names));
            hashes.push((with, hash));
        }
        let alike: Vec<String> = (hashes.iter().enumerate())
            .flat_map(|(i, (a, h))| {
                (hashes[i + 1..].iter())
                    .filter(move |(_, k)| k == h)
                    .map(move |(b, _)| format!("`{}` with {a:?} and {b:?}", pair.name))
            })
            .collect();
        (kinds, alike, unapplied)
    };
    let judged: Vec<_> = std::thread::scope(|scope| {
        let workers: Vec<_> = (pairs.iter())
            .map(|p| scope.spawn(move || judge(p)))
            .collect();
        (workers.into_iter())
            .map(|w| w.join().expect("a judging thread"))
            .collect()
    });
    let mut reached = BTreeMap::<String, usize>::new();
    let (mut alike, mut unapplied) = (Vec::new(), Vec::new());
    for ((kinds, a, u), pair) in judged.into_iter().zip(&pairs) {
        unapplied.extend(u);
        assert!(
            pair.with.len() >= 2,
            "`{}` fills its slots twice",
            pair.name
        );
        for k in kinds {
            *reached.entry(k).or_default() += 1;
        }
        alike.extend(a);
    }
    assert!(unapplied.is_empty(), "refused:\n{}", unapplied.join("\n"));
    assert!(alike.is_empty(), "hashed alike:\n{}", alike.join("\n"));
    for name in &names {
        let count = reached.get(name).copied().unwrap_or(0);
        adtb_testkit::profile::assert_reached(name, count, 1);
    }
}

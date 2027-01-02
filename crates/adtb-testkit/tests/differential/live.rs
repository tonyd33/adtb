//! Contract: a migration that commits under a live bundle leaves a file that opens and serves the
//! bundle its answers, and every row takes the fill of each operator, whatever the layout the
//! migration ends with.

use super::*;

const FIRST: &str = "module app
add module app
add type P = L | M
add type V = { a: I64, p: P }
add type Box a = { x: a, y: I64 }
add type T { id: I64, n: I64 } = A { v: V, b: Box I64, c: Box P } | B { v: V }
add relation ts : T key id
add type W { n: I64 } = C | D
add type H = { id: I64, w: W }
add relation hs : H key id
";

const ROWS: [&str; 2] = [
    "insert ts from [A { id: 1, n: 1, v: V { a: 7, p: L }, b: Box { x: 8, y: 0 }, c: Box { x: M, y: 0 } }, B { id: 2, n: 2, v: V { a: 9, p: M } }]",
    "insert hs from [H { id: 1, w: C { n: 1 } }, H { id: 2, w: D { n: 2 } }]",
];

/// A query: its result, its text and the kind of [`OPERATORS`] that moves the type of the rows it
/// reads.
type Asked = (&'static str, &'static str, char);

/// The queries of each live bundle, and the first field it reads that reaches `P`.
const BUNDLES: [(&[Asked], &str); 3] = [
    (
        &[
            ("I64", "from i in [1] select i", ' '),
            ("I64", "from h in hs select h.id", 'W'),
        ],
        "",
    ),
    (
        &[
            ("I64", "from t in ts.A select t.b.x", 'T'),
            ("I64", "from t in ts select t.id", 'T'),
        ],
        "",
    ),
    (
        &[
            ("T", "from t in ts select t", 'T'),
            ("P", "from t in ts.A select t.c.x", 'T'),
        ],
        "ts.A.v",
    ),
];

/// The operators of a migration, by kind, and the rows they left without their fill. `#` is a
/// number no other migration of the case has.
const OPERATORS: [(char, &str, &str); 9] = [
    (
        'N',
        "add type E# = Q# | R#\nadd field V.e#: E# fill R#",
        "from t in ts.A where t.v.e# != R# select t.id",
    ),
    (
        'G',
        "add type G# = { z: I64 }\nadd field Box.g#: Option G# fill Some { value: G# { z: # } }",
        "from t in ts.A where t.b.g# != Some { value: G# { z: # } } or t.c.g# == None select t.id",
    ),
    (
        'A',
        "add field V.k#: I64 fill #\nadd field V.j#: I64 fill match | V v -> v.k#",
        "from t in ts.A where t.v.j# != # select t.id",
    ),
    ('D', "add field Box.k#: I64 fill #\ndrop field Box.k#", ""),
    (
        'R',
        "rename field V.a to a#\nrename field V.p to a\nrename field V.a to p\nrename field V.a# to a",
        "",
    ),
    (
        'S',
        "add type K# = X# | Y#\nadd constructor P.O# { k: K# }",
        "",
    ),
    ('E', "add constructor P.S#\nenable P.S#", ""),
    (
        'T',
        "move field T.n to T.(B)\nmove field T.B.n to T fill match | A _ -> #",
        "from t in ts.A where t.n != # select t.id",
    ),
    (
        'W',
        "move field W.n to W.(D)\nmove field W.D.n to W fill match | C _ -> #",
        "from h in hs where h.id == 1 and h.w.n != # select h.id",
    ),
];

fn opened(
    rt: SimRuntime,
    log: &[String],
    bundle: &Registration,
) -> Result<Database<SimRuntime>, OpenError> {
    let options = OpenOptions {
        registrations: vec![bundle.clone()],
        ..creating()
    };
    Database::open_in(rt, "differential.adt", &Log::new(log.to_vec()), &options)
}

/// Returns the answers of `bundle` over `log` on an open after the one that applies its last
/// migration, and the rows each of `wrong` returns; the refusal of that migration.
fn reopened(
    sim: &mut Sim,
    log: &[String],
    bundle: &Registration,
    wrong: &[String],
) -> Result<(Vec<String>, Vec<String>), OpenError> {
    process(sim, |rt| opened(rt, log, bundle).map(close))?;
    let shown = log.join("\n");
    Ok(process(sim, |rt| {
        let db = opened(rt, log, bundle)
            .unwrap_or_else(|e| panic!("no open after a commit: {e:?}\n{shown}"));
        let got = called(&db, bundle.name()).unwrap_or_else(|e| panic!("{e}\n{shown}"));
        let rows = |w: &String| ad_hoc(&db, w).unwrap_or_else(|| panic!("`{w}` fails\n{shown}"));
        let left = wrong.iter().flat_map(rows).collect();
        close(db);
        (got, left)
    }))
}

#[test]
fn a_migration_under_a_live_bundle_leaves_a_file_that_opens_and_serves_it() {
    let source = adtb_lang::signature::replay([FIRST]).expect("the log replays");
    let hash = migrations::hex(&adtb::version_hash(&source).expect("the log resolves"));
    let mut reached = std::collections::BTreeMap::new();
    for (seed, at) in seeds_of(1).flat_map(|s| (0..BUNDLES.len()).map(move |b| (s, b))) {
        let (queries, field) = BUNDLES[at];
        let refuses = |k: char| (k == 'E' && !field.is_empty()) || queries.iter().any(|q| q.2 == k);
        let rng = &mut Rng::new(seed * 7 + at as u64);
        let mut sim = Sim::new(seed, Config::default());
        let mut log = vec![FIRST.to_owned()];
        let mut text = format!("bundle b-1.0 pins 1 ({hash}) edition \"2026-10\"\nimport app\n");
        for (i, (result, query, _)) in queries.iter().enumerate() {
            text.push_str(&format!("query q{i} () -> Set {result} = {query}\n"));
        }
        let bundle = Registration::bundle(&text).expect("the bundle parses");
        let first = process(&mut sim, |rt| {
            let db = opened(rt, &log, &bundle).expect("the bundle registers");
            write(&db, &ROWS.map(str::to_owned));
            let got = called(&db, bundle.name()).expect("the bundle is served");
            close(db);
            got
        });
        let mut left: Vec<usize> = (0..OPERATORS.len()).collect();
        while !left.is_empty() {
            let drawn: Vec<_> = (0..left.len().min(1 + rng.below(6) as usize))
                .map(|_| OPERATORS[left.swap_remove(rng.below(left.len() as u64) as usize)])
                .collect();
            let n = (10 + left.len()).to_string();
            let fresh = |(i, t): (usize, &str)| t.replace('#', &format!("{n}{i}"));
            let ops: Vec<String> = drawn.iter().map(|o| o.1).enumerate().map(fresh).collect();
            let wrong = drawn
                .iter()
                .map(|o| o.2)
                .enumerate()
                .filter(|(_, w)| !w.is_empty());
            let wrong: Vec<String> = wrong.map(fresh).collect();
            log.push(format!("module app\n{}\n", ops.join("\n")));
            let moved = drawn.iter().position(|o| o.0 != 'E' && refuses(o.0));
            let enabled = drawn.iter().position(|o| refuses(o.0));
            let refusal = moved.or(enabled).map(|at| {
                let lines: Vec<&str> = ops[at].lines().collect();
                let (op, why) = if moved.is_some() {
                    let i = queries.iter().position(|q| q.2 == drawn[at].0).expect("a query");
                    (lines[0], format!("bundle b-1.0 pins 1: `q{i}` has no translation: it reaches what the operator changes, and this engine does not translate across it"))
                } else {
                    let ctor = lines[1].trim_start_matches("enable ");
                    (lines[1], format!("`enable {ctor}` is refused: bundle b-1.0, pinned at version 1, reads {field}, whose type reaches {ctor}; a bundle stops blocking only when it is released"))
                };
                format!("migration {} is refused: `{op}`: {why}", log.len())
            });
            let shown = || format!("seed {seed} under {queries:?}:\n{}", log.join("\n"));
            let got = reopened(&mut sim, &log, &bundle, &wrong).map_err(|e| e.to_string());
            let want = refusal.clone().map_or(Ok((first.clone(), Vec::new())), Err);
            assert_eq!(want, got, "{}", shown());
            if refusal.is_some() {
                log.pop();
            }
            for o in drawn {
                let refused = refuses(o.0);
                if refusal.is_some() && !refused {
                    left.extend(OPERATORS.iter().position(|x| x.0 == o.0));
                    continue;
                }
                *reached.entry((o.0, refused)).or_insert(0) += 1;
            }
        }
    }
    println!("{reached:?}");
    for (kind, ..) in OPERATORS {
        profile::assert_reached(
            &format!("{kind} committed"),
            reached.get(&(kind, false)).copied().unwrap_or(0),
            1,
        );
    }
    for kind in ['E', 'T', 'W'] {
        profile::assert_reached(
            &format!("{kind} refused"),
            reached.get(&(kind, true)).copied().unwrap_or(0),
            1,
        );
    }
}

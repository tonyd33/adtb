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
add type U = { id: I64, t: Tag P }
add relation us : U key id
";

const ROWS: [&str; 3] = [
    "insert ts from [A { id: 1, n: 1, v: V { a: 7, p: L }, b: Box { x: 8, y: 0 }, c: Box { x: M, y: 0 } }, B { id: 2, n: 2, v: V { a: 9, p: M } }]",
    "insert hs from [H { id: 1, w: C { n: 1 } }, H { id: 2, w: D { n: 2 } }]",
    "insert us from [U { id: 1, t: L }, U { id: 2, t: M }]",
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
            ("Tag P", "from u in us select u.t", ' '),
        ],
        "us.t",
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
const OPERATORS: [(char, &str, &str); 10] = [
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
        'C',
        "add constructor P.C#\nadd field U.c#: Tag P fill C#",
        "",
    ),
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
    options: &OpenOptions,
) -> Result<Database<SimRuntime>, OpenError> {
    Database::open_in(rt, "differential.adt", &Log::new(log.to_vec()), options)
}

/// Returns the answers of the bundle of `options` over `log` on an open after the one that applies its last
/// migration, and the rows each of `wrong` returns; the refusal of that migration.
fn reopened(
    sim: &mut Sim,
    log: &[String],
    options: &OpenOptions,
    wrong: &[String],
) -> Result<(Vec<String>, Vec<String>), OpenError> {
    process(sim, |rt| opened(rt, log, options).map(close))?;
    let shown = log.join("\n");
    Ok(process(sim, |rt| {
        let db = opened(rt, log, options)
            .unwrap_or_else(|e| panic!("no open after a commit: {e:?}\n{shown}"));
        let got = called(&db, "web-1.0").unwrap_or_else(|e| panic!("{e}\n{shown}"));
        let rows = |w: &String| ad_hoc(&db, w).unwrap_or_else(|| panic!("`{w}` fails\n{shown}"));
        let left = wrong.iter().flat_map(rows).collect();
        close(db);
        (got, left)
    }))
}

#[test]
fn a_migration_under_a_live_bundle_leaves_a_file_that_opens_and_serves_it() {
    let mut reached = std::collections::BTreeMap::new();
    for (seed, at) in seeds_of(1).flat_map(|s| (0..BUNDLES.len()).map(move |b| (s, b))) {
        let (queries, field) = BUNDLES[at];
        let refuses = |k: char| {
            k == 'C' || (k == 'E' && !field.is_empty()) || queries.iter().any(|q| q.2 == k)
        };
        let rng = &mut Rng::new(seed * 7 + at as u64);
        let mut sim = Sim::new(seed, Config::default());
        let mut log = vec![FIRST.to_owned()];
        let mut text = String::new();
        for (i, (result, query, _)) in queries.iter().enumerate() {
            text.push_str(&format!("query q{i} () -> Set ({result}) = {query}\n"));
        }
        let options = pinned::pinned_to(FIRST, &text);
        let first = process(&mut sim, |rt| {
            let db = opened(rt, &log, &options).expect("the bundle registers");
            write(&db, &ROWS.map(str::to_owned));
            let got = called(&db, "web-1.0").expect("the bundle is served");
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
            let moved = drawn
                .iter()
                .position(|o| !matches!(o.0, 'C' | 'E') && refuses(o.0));
            let enabled = drawn.iter().position(|o| o.0 == 'E' && refuses('E'));
            let closed = drawn.iter().position(|o| o.0 == 'C');
            let refusal = moved.or(enabled).or(closed).map(|at| {
                let lines: Vec<&str> = ops[at].lines().collect();
                let (op, why) = if moved.is_some() {
                    let i = queries.iter().position(|q| q.2 == drawn[at].0).expect("a query");
                    (lines[0], format!("bundle web-1.0 pins 1: `q{i}` has no translation: it reaches what the operator changes, and this engine does not translate across it"))
                } else if enabled.is_none() {
                    let ctor = lines[0].trim_start_matches("add constructor ");
                    (lines[1], format!("us: it gives a value of `{ctor}`, which is declared; enable it in the same migration"))
                } else {
                    let ctor = lines[1].trim_start_matches("enable ");
                    (lines[1], format!("`enable {ctor}` is refused: bundle web-1.0, pinned at version 1, reads {field}, whose type reaches {ctor}; a bundle stops blocking only when it is released"))
                };
                format!("migration {} is refused: `{op}`: {why}", log.len())
            });
            let shown = || format!("seed {seed} under {queries:?}:\n{}", log.join("\n"));
            let got = reopened(&mut sim, &log, &options, &wrong).map_err(|e| e.to_string());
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
    for (kind, ..) in OPERATORS.iter().filter(|o| o.0 != 'C') {
        profile::assert_reached(
            &format!("{kind} committed"),
            reached.get(&(*kind, false)).copied().unwrap_or(0),
            1,
        );
    }
    for kind in ['C', 'E', 'T', 'W'] {
        profile::assert_reached(
            &format!("{kind} refused"),
            reached.get(&(kind, true)).copied().unwrap_or(0),
            1,
        );
    }
}

/// The rows a transaction writes with a tag it takes from a row, and the constructors the tag can
/// be of, by letter.
const TAKES: [(&str, &str); 9] = [
    (
        "insert rs from (from p in ps.A select R { id: p.id + 9, t: tag(p) })",
        "A",
    ),
    (
        "insert rs from (from p in ps.(A | C) select R { id: p.id + 9, t: tag(p) })",
        "AC",
    ),
    (
        "insert rs from (from p in ps select R { id: p.id + 9, t: match p | A a -> tag(a) | B _ -> C | C _ -> C })",
        "AC",
    ),
    (
        "insert rs from (from p in ps where tag(p) == A select R { id: p.id + 9, t: A })",
        "A",
    ),
    (
        "insert rs from (from p in ps select R { id: p.id + 9, t: tag(p) })",
        "ABC",
    ),
    (
        "insert rs from (from h in hs select R { id: h.id + 9, t: tag(h.p) })",
        "ABC",
    ),
    (
        "insert rs { id: 10, t: A } unless conflict on key else update old set { old with t: new.t }",
        "A",
    ),
    (
        "insert rs from (from p in ps.(A | C) select R { id: p.id + 9, t: tag(p) }) unless conflict on key else update old set { old with t: new.t }",
        "AC",
    ),
    (
        "insert rs from (from h in hs select R { id: h.id + 9, t: tag(h.p) }) unless conflict on key else update old set { old with t: new.t }",
        "ABC",
    ),
];

/// The values a transaction inserts as field `p` of `H`, whose fill takes the tag of it, and the
/// constructors the value can be, by letter.
const GIVES: [(&str, &str, &str); 3] = [
    ("", "A { id: 1 }", "A"),
    ("", "C { id: 1 }", "C"),
    ("p: P", "p", "ABC"),
];

#[test]
fn a_bundle_that_takes_a_tag_stops_only_what_closes_a_constructor_the_tagged_value_can_be() {
    let first = "module app
add module app
add type P { id: I64 } = A | B | C
add relation ps : P key id
add type R = { id: I64, t: Tag P }
add relation rs : R key id
add type H = { id: I64, p: P }
add relation hs : H key id
";
    let rows = [
        "insert ps.A { id: 1 }",
        "insert hs { id: 1, p: A { id: 1 } }",
    ];
    let taken = TAKES.map(|(body, can)| (String::new(), body.to_owned(), can));
    let given = GIVES.map(|(param, value, can)| {
        let body = format!("insert hs {{ id: 10, p: {value} }}");
        (param.to_owned(), body, can)
    });
    let (mut closed, mut kept, mut called_on) = (0, 0, 0);
    let all = || taken.iter().chain(&given);
    let closes = [("deprecate", "deprecated"), ("disable", "declared")];
    for (i, (op, stage)) in closes.into_iter().enumerate() {
        for (param, body, can) in all().skip(i).step_by(2) {
            let fills = body.contains("hs {");
            let text = format!("txn w ({param}) -> I64 = transact\n  {body}\n  return 0\n");
            let options = pinned::pinned_to(first, &text);
            let mut sim = Sim::new(1, Config::default());
            let mut log = vec![first.to_owned()];
            let mut step = |op: &str, why: Option<String>| {
                log.push(format!("module app\n{op}\n"));
                let at = log.len();
                let want = why.map_or(Ok(()), |why| {
                    Err(format!("migration {at} is refused: `{op}`: bundle web-1.0 pins 1: `w` has no translation: {why}"))
                });
                let got = process(&mut sim, |rt| opened(rt, &log, &options).map(close));
                let got = got.map_err(|e| e.to_string());
                assert_eq!(want, got, "{body}\n{}", log.join("\n"));
                if want.is_err() {
                    log.pop();
                }
            };
            if fills {
                let add = "add field H.t: Tag P fill match | H h -> tag(h.p)";
                step(add, None);
            }
            step("add constructor P.Z", None);
            for c in ["A", "B", "C"] {
                let stops = can.contains(c);
                let why = format!("it writes `P.{c}`, which is {stage} now");
                step(&format!("{op} P.{c}"), stops.then_some(why));
                *if stops { &mut closed } else { &mut kept } += 1;
            }
            if !param.is_empty() || !fills && !can.contains('A') {
                continue;
            }
            let (rel, tag) = if fills { ("hs", *can) } else { ("rs", "A") };
            process(&mut sim, |rt| {
                let db = opened(rt, &log, &options).unwrap_or_else(|e| panic!("{body}: {e}"));
                if !fills {
                    write(&db, &rows.map(str::to_owned));
                }
                called(&db, "web-1.0").unwrap_or_else(|e| panic!("{body}: {e}"));
                let held = ad_hoc(
                    &db,
                    &format!("from r in {rel} where r.t == {tag} select r.id"),
                );
                assert_eq!(Some(vec!["Int(10)".to_owned()]), held, "{body}");
                close(db);
            });
            called_on += 1;
        }
    }
    profile::assert_reached("a call under a constructor closed since", called_on, 1);
    profile::assert_reached("a constructor the tag can be of", closed, 1);
    profile::assert_reached("a constructor the tag cannot be of", kept, 1);
}

const CTORS: [&str; 3] = ["A", "B", "C"];

/// The constructors of `R` with field `f`, in its header where `up`, and what a row of each takes.
#[derive(Clone, Default)]
struct Placed {
    up: bool,
    at: Vec<usize>,
    takes: [u64; 3],
}

impl Placed {
    /// Draw an operator on the field, its fill numbers from `v` on, and apply it. Returns its text
    /// and its kind.
    fn step(&mut self, rng: &mut Rng, v: u64) -> (String, &'static str) {
        let one = rng.below(3) as usize;
        if self.up {
            self.at = (0..=rng.below(3) as usize).map(|i| (one + i) % 3).collect();
            self.up = false;
            let to: Vec<&str> = self.at.iter().map(|&c| CTORS[c]).collect();
            return (format!("move field R.f to R.({})", to.join(" | ")), "down");
        }
        let Some(&c) = self.at.first() else {
            (self.at, self.takes) = (vec![one], [v; 3]);
            return (format!("add field R.{}.f: I64 fill {v}", CTORS[one]), "add");
        };
        if self.at.len() > 1 {
            self.at.remove(0);
            return (format!("drop field R.{}.f", CTORS[c]), "drop");
        }
        (
            format!("move field R.{}.f to R fill {}", CTORS[c], self.raise(v)),
            "up",
        )
    }

    /// Put the field in the header. Returns the fill of each constructor that lacks it.
    fn raise(&mut self, v: u64) -> String {
        let mut fill = "match".to_owned();
        for c in (0..3).filter(|c| !self.at.contains(c)) {
            self.takes[c] = v + c as u64;
            fill += &format!(" | {} _ -> {}", CTORS[c], self.takes[c]);
        }
        (self.up, self.at) = (true, vec![0, 1, 2]);
        fill
    }
}

#[test]
fn a_pinned_insert_takes_what_the_operator_that_gave_its_constructor_the_field_fills() {
    let first = "module app
add module app
add type R { id: I64 } = A { n: I64 } | B { n: I64 } | C { n: I64 }
add relation rs : R key id
";
    let rows = "insert rs from [A { id: 1, n: 1 }, B { id: 2, n: 1 }, C { id: 3, n: 1 }]";
    let text = format!("txn w () -> I64 = transact\n  {rows}\n  return 0\n");
    let options = pinned::pinned_to(first, &text);
    let mut reached = std::collections::BTreeMap::new();
    for seed in seeds_of(1) {
        let rng = &mut Rng::new(seed);
        let mut sim = Sim::new(seed, Config::default());
        let mut log = vec![first.to_owned()];
        let mut placed = Placed::default();
        let mut undo: Option<(Placed, &str)> = None;
        let mut undone = Vec::new();
        for v in (100..3_000).step_by(100) {
            if v >= 800 && undone.len() == 2 && undo.is_none() {
                break;
            }
            let (text, kind) = if let Some((was, kind)) = undo.take() {
                let mut text = format!("revert {:04}", log.len());
                if kind == "down" && placed.at.len() < 3 {
                    text += &format!("\n  fill R.{}.f = ", CTORS[placed.at[0]]);
                    text += &placed.raise(v);
                } else {
                    placed = was;
                }
                (text, format!("revert {kind}"))
            } else {
                let before = placed.clone();
                let (text, kind) = placed.step(rng, v);
                // The revert of a move that names a later constructor first takes no fill.
                let whole = placed.at.len() == 3 || placed.at.is_sorted();
                let new = !undone.contains(&kind);
                if whole && new && (kind == "down" || kind == "up") {
                    undo = Some((before, kind));
                    undone.push(kind);
                }
                (text, kind.to_owned())
            };
            *reached.entry(kind).or_insert(0) += 1;
            log.push(format!("module app\n{text}\n"));
            let shown = || format!("seed {seed}:\n{}", log.join("\n"));
            process(&mut sim, |rt| {
                let db = opened(rt, &log, &options).unwrap_or_else(|e| panic!("{e}\n{}", shown()));
                called(&db, "web-1.0").unwrap_or_else(|e| panic!("{e}\n{}", shown()));
                for &c in &placed.at {
                    let text = format!("from r in rs.{} select r.f", CTORS[c]);
                    let want = Some(vec![format!("Int({})", placed.takes[c])]);
                    assert_eq!(want, ad_hoc(&db, &text), "{} {}", CTORS[c], shown());
                }
                write(&db, &["delete r in rs".to_owned()]);
                close(db);
            });
        }
    }
    println!("{reached:?}");
    for kind in ["down", "up", "revert down", "revert up"] {
        profile::assert_reached(kind, reached.get(kind).copied().unwrap_or(0), 1);
    }
}
